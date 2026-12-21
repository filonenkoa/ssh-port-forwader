use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use thiserror::Error;
use uuid::Uuid;

use crate::manager::{ManagerError, ManagerOptions, TunnelManager};
use crate::paths::{AppPaths, PathError, ServePaths};
use crate::platform::{
    instance::{ControlPaths, LockError},
    ssh::{self, SshError},
};
use crate::ssh_config::SshConfigError;

pub mod handlers;
pub mod runtime;

#[derive(Clone)]
pub struct AppState {
    pub manager: Arc<TunnelManager>,
    pub home: PathBuf,
    pub csrf: String,
    pub port: u16,
    pub startup_warning: Option<String>,
}

pub fn build_router(state: AppState) -> Router {
    let port = state.port;

    Router::new()
        .route("/", get(handlers::dashboard))
        .route("/tunnels/new", get(handlers::new_tunnel))
        .route("/tunnels", post(handlers::create_tunnel))
        .route("/tunnels/import", post(handlers::import_tunnel))
        .route("/tunnels/{id}/edit", get(handlers::edit_tunnel))
        .route("/tunnels/{id}", post(handlers::update_tunnel))
        .route("/tunnels/{id}/toggle", post(handlers::toggle_tunnel))
        .route("/tunnels/{id}/retry", post(handlers::retry_tunnel))
        .route("/tunnels/{id}/delete", post(handlers::delete_tunnel))
        .route("/partials/summary", get(handlers::summary))
        .route("/api/status", get(handlers::dashboard_status))
        .route(
            "/partials/tunnels/{id}/status",
            get(handlers::tunnel_status),
        )
        .route("/partials/tunnels/{id}/log", get(handlers::tunnel_log))
        .route("/healthz", get(handlers::healthz))
        .route("/assets/app.css", get(handlers::app_css))
        .route("/assets/app.js", get(handlers::app_js))
        .route("/assets/htmx.min.js", get(handlers::htmx_js))
        .with_state(state)
        .layer(middleware::from_fn(security_headers))
        .layer(middleware::from_fn_with_state(port, host_guard))
}

pub fn generate_csrf_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

pub async fn serve(port: u16) -> Result<(), WebError> {
    serve_with_paths(port, None, None).await
}

/// Process entrypoint: root is refused here by path/account discovery, never
/// bypassed through CLI flags. The CLI owns and exits its runtime after return.
pub async fn serve_with_paths(
    port: u16,
    overrides: Option<ServePaths>,
    ssh: Option<PathBuf>,
) -> Result<(), WebError> {
    let paths = AppPaths::discover_for_serve(overrides.as_ref())?;
    let control = ControlPaths::discover()?;
    let ssh_program = ssh::resolve_program(
        ssh.as_deref(),
        std::env::var_os("SSH_PORT_FORWARDER_SSH").as_deref(),
        std::env::var_os("PATH").as_deref(),
    )?;
    let options = runtime::RuntimeOptions {
        system_ssh_config: ssh::system_config(),
        user_ssh_config: ssh::user_config(&paths.home),
        paths,
        control,
        manager: ManagerOptions {
            ssh_program,
            ..ManagerOptions::default()
        },
        shutdown_budget: Duration::from_secs(8),
        http_drain: Duration::from_secs(1),
        notify_socket: std::env::var_os("NOTIFY_SOCKET"),
    };
    runtime::run(port, options, std::future::pending()).await
}

async fn host_guard(State(port): State<u16>, request: Request, next: Next) -> Response {
    let expected = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();

    if expected.iter().any(|allowed| allowed == host) {
        next.run(request).await
    } else {
        StatusCode::MISDIRECTED_REQUEST.into_response()
    }
}

async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();

    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; script-src 'self'; style-src 'self'; \
             connect-src 'self'; img-src 'self' data:; form-action 'self'; \
             base-uri 'none'; frame-ancestors 'none'",
        ),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );

    response
}

#[derive(Debug, Error)]
pub enum WebError {
    #[error("unsafe application root {path}: {source}")]
    ApplicationRoot {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    Path(#[from] PathError),
    #[error(transparent)]
    Manager(#[from] ManagerError),
    #[error(transparent)]
    SshConfig(#[from] SshConfigError),
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    Ssh(#[from] SshError),
    #[error("cannot register stop signals: {0}")]
    Signal(#[source] io::Error),
    #[error("readiness notification failed: {0}")]
    Notify(#[source] io::Error),
    #[error("runtime cleanup failed: {cleanup}; preceding error: {primary:?}")]
    Cleanup {
        primary: Option<Box<WebError>>,
        cleanup: String,
    },
    #[error("не удалось открыть 127.0.0.1:{port}: {source}")]
    Bind {
        port: u16,
        #[source]
        source: io::Error,
    },
    #[error("HTTP-сервер завершился с ошибкой: {0}")]
    Serve(#[source] io::Error),
}
