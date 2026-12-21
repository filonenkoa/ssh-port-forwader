use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use ssh_port_forwarder::manager::{ManagerOptions, TunnelManager, TunnelState};
use ssh_port_forwarder::store::ConfigStore;
use ssh_port_forwarder::web::{AppState, build_router};
use tempfile::TempDir;
use tower::ServiceExt;

#[path = "support/listener.rs"]
mod listener;

const CSRF: &str = "test-csrf-token";

#[tokio::test]
async fn http_mutation_during_closing() {
    let (_dir, store, manager, router) = setup().await;
    let id = create_tunnel(&router, &store, "saved", false).await;
    let saved = fs::read(store.path()).unwrap();
    manager.begin_shutdown();
    for uri in [
        "/tunnels".to_string(),
        format!("/tunnels/{id}"),
        format!("/tunnels/{id}/toggle"),
        format!("/tunnels/{id}/retry"),
        format!("/tunnels/{id}/delete"),
    ] {
        let response = send(
            &router,
            "POST",
            &uri,
            "127.0.0.1:8787",
            Some(body(&valid_pairs(CSRF, "changed"))),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{uri}");
    }
    for uri in [
        "/tunnels".to_string(),
        format!("/tunnels/{id}"),
        format!("/tunnels/{}/toggle", uuid::Uuid::new_v4()),
    ] {
        let response = send(
            &router,
            "POST",
            &uri,
            "127.0.0.1:8787",
            Some(body(&[("csrf", CSRF)])),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{uri}");
    }
    let response = send(
        &router,
        "POST",
        "/tunnels",
        "127.0.0.1:8787",
        Some(body(&valid_pairs("wrong-csrf", "changed"))),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(fs::read(store.path()).unwrap(), saved);
    manager.shutdown().await.unwrap();
}

fn write_script_with_body(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("ssh");
    fs::write(&path, body).expect("write script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
    path
}

fn default_script(dir: &Path) -> String {
    let pid_file = dir.join("pid");
    format!(
        "#!/bin/sh\necho $$ > '{}'\ntrap 'exit 0' TERM\nsleep 30\n",
        pid_file.display()
    )
}

async fn build_setup(
    dir: TempDir,
    script: PathBuf,
) -> (TempDir, ConfigStore, Arc<TunnelManager>, Router) {
    let store = ConfigStore::new(dir.path().join("config.json"));
    let manager = TunnelManager::new(store.clone(), ManagerOptions::for_tests(script))
        .await
        .expect("manager");
    let state = AppState {
        home: dir.path().to_path_buf(),
        manager: Arc::clone(&manager),
        csrf: CSRF.to_string(),
        port: 8787,
        startup_warning: None,
    };
    let router = build_router(state);
    (dir, store, manager, router)
}

async fn setup() -> (TempDir, ConfigStore, Arc<TunnelManager>, Router) {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = write_script_with_body(dir.path(), &default_script(dir.path()));
    build_setup(dir, script).await
}

async fn setup_with_script(body: &str) -> (TempDir, ConfigStore, Arc<TunnelManager>, Router) {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = write_script_with_body(dir.path(), body);
    build_setup(dir, script).await
}

async fn setup_listener() -> (TempDir, ConfigStore, Arc<TunnelManager>, Router) {
    setup_with_script(&listener::script("")).await
}

async fn fixture_pid(dir: &TempDir) -> u32 {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(contents) = fs::read_to_string(dir.path().join("pid"))
                && let Ok(pid) = contents.trim().parse()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

fn encode(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('&', "%26")
        .replace('=', "%3D")
        .replace('+', "%2B")
        .replace(' ', "+")
}

fn body(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn valid_pairs<'a>(csrf: &'a str, name: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("csrf", csrf),
        ("name", name),
        ("ssh_host", "demo"),
        ("ssh_user", ""),
        ("ssh_port", ""),
        ("identity_file", ""),
        ("local_bind", ""),
        ("local_port", "5901"),
        ("remote_host", ""),
        ("remote_port", "5901"),
        ("enabled", "1"),
    ]
}

async fn send(
    router: &Router,
    method: &str,
    uri: &str,
    host: &str,
    form: Option<String>,
) -> axum::response::Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, host);

    let body = if let Some(form) = form {
        builder = builder.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
        Body::from(form)
    } else {
        Body::empty()
    };

    router
        .clone()
        .oneshot(builder.body(body).expect("request"))
        .await
        .expect("response")
}

async fn text(response: axum::response::Response) -> String {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

async fn page(router: &Router, uri: &str) -> String {
    let response = send(router, "GET", uri, "localhost:8787", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    text(response).await
}

async fn post(router: &Router, uri: &str, pairs: &[(&str, &str)]) -> axum::response::Response {
    send(router, "POST", uri, "localhost:8787", Some(body(pairs))).await
}

fn hidden<'a>(html: &'a str, action: &str, name: &str) -> &'a str {
    let form = html
        .split_once(&format!("action=\"{action}\""))
        .unwrap()
        .1
        .split_once("</form>")
        .unwrap()
        .0;
    form.split_once(&format!("type=\"hidden\" name=\"{name}\" value=\""))
        .unwrap_or_else(|| panic!("missing {name} for {action}"))
        .1
        .split('"')
        .next()
        .unwrap()
}

async fn submit_action(router: &Router, id: uuid::Uuid, action: &str) -> axum::response::Response {
    let html = page(router, "/").await;
    let uri = format!("/tunnels/{id}/{action}");
    let mut pairs = vec![
        ("csrf", hidden(&html, &uri, "csrf")),
        ("version", hidden(&html, &uri, "version")),
    ];
    if action == "toggle" {
        pairs.push(("enabled", hidden(&html, &uri, "enabled")));
    }
    post(router, &uri, &pairs).await
}

async fn wait_connected(manager: &TunnelManager, id: uuid::Uuid) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let connected =
                manager.list().await.into_iter().any(|view| {
                    view.tunnel.id == id && matches!(view.state, TunnelState::Connected)
                });
            if connected {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("tunnel did not connect");
}

async fn wait_stderr(manager: &TunnelManager, id: uuid::Uuid, needle: &str) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let found = manager
                .view(id)
                .await
                .is_some_and(|view| view.stderr_tail.iter().any(|line| line.contains(needle)));
            if found {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("stderr line was not captured");
}

async fn create_tunnel(
    router: &Router,
    store: &ConfigStore,
    name: &str,
    enabled: bool,
) -> uuid::Uuid {
    let port = listener::port().to_string();
    let mut pairs = valid_pairs(CSRF, name);
    let create_id = uuid::Uuid::new_v4().to_string();
    pairs.push(("create_id", &create_id));
    pairs[7] = ("local_port", &port);
    if !enabled {
        pairs[10] = ("enabled", "");
    }
    let response = send(
        router,
        "POST",
        "/tunnels",
        "127.0.0.1:8787",
        Some(body(&pairs)),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    store
        .load()
        .expect("load")
        .config
        .tunnels
        .last()
        .expect("created tunnel")
        .id
}

#[tokio::test]
async fn identity_uses_account_home() {
    let (dir, store, manager, router) = setup().await;
    let mut uri = "/tunnels".to_string();
    let create_id = uuid::Uuid::new_v4().to_string();
    let mut version = String::new();
    for name in ["first key", "second key"] {
        let key = dir.path().join(name);
        fs::write(&key, "fixture").unwrap();
        let identity = format!("~/{name}");
        let mut pairs = valid_pairs(CSRF, "fixture");
        if version.is_empty() {
            pairs.push(("create_id", &create_id));
        }
        pairs.retain(|(field, _)| !matches!(*field, "enabled" | "identity_file"));
        pairs.extend([("identity_file", identity.as_str()), ("version", &version)]);
        assert_eq!(
            post(&router, &uri, &pairs).await.status(),
            StatusCode::SEE_OTHER
        );
        let saved = store.load().unwrap().config.tunnels.remove(0);
        assert_eq!(saved.identity_file.as_deref(), key.to_str());
        uri = format!("/tunnels/{}", saved.id);
        version = saved.config_tag();
    }
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn dashboard_renders_with_security_headers() {
    let (_dir, _store, manager, router) = setup().await;

    let response = send(&router, "GET", "/", "127.0.0.1:8787", None).await;

    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    assert!(
        headers
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("default-src 'none'"))
    );
    assert_eq!(
        headers
            .get(header::X_FRAME_OPTIONS)
            .and_then(|value| value.to_str().ok()),
        Some("DENY")
    );
    assert!(text(response).await.contains("SSH Port Forwarder"));

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn health_endpoint_returns_ok() {
    let (_dir, _store, manager, router) = setup().await;

    let response = send(&router, "GET", "/healthz", "localhost:8787", None).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(text(response).await, "ok");

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejects_post_without_or_with_wrong_csrf() {
    let (_dir, store, manager, router) = setup().await;

    let missing = send(
        &router,
        "POST",
        "/tunnels",
        "127.0.0.1:8787",
        Some(body(&valid_pairs("", "csrf-missing"))),
    )
    .await;
    assert_eq!(missing.status(), StatusCode::FORBIDDEN);

    let wrong = send(
        &router,
        "POST",
        "/tunnels",
        "127.0.0.1:8787",
        Some(body(&valid_pairs("wrong", "csrf-wrong"))),
    )
    .await;
    assert_eq!(wrong.status(), StatusCode::FORBIDDEN);
    let message = text(wrong).await;
    assert!(message.contains("Откройте форму заново"));
    assert!(message.contains("href=\"/\""));
    assert!(!message.contains(CSRF));
    assert!(!message.contains("csrf-wrong"));

    assert!(store.load().expect("load").config.tunnels.is_empty());
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejects_foreign_host_header() {
    let (_dir, _store, manager, router) = setup().await;

    let response = send(&router, "GET", "/", "evil.example", None).await;

    assert_eq!(response.status(), StatusCode::MISDIRECTED_REQUEST);

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn missing_create_id_cannot_publish_an_unprotected_create() {
    let (_dir, store, manager, router) = setup().await;
    let mut fields = valid_pairs(CSRF, "no id");
    fields[10] = ("enabled", "");
    let response = post(&router, "/tunnels", &fields).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(text(response).await.contains("no id"));
    assert!(!store.path().exists());
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn creates_tunnel_from_valid_form() {
    let (_dir, store, manager, router) = setup_listener().await;
    let port = listener::port().to_string();
    let mut pairs = valid_pairs(CSRF, "созданный");
    let html = page(&router, "/tunnels/new").await;
    pairs.push(("create_id", hidden(&html, "/tunnels", "create_id")));
    pairs[7] = ("local_port", &port);

    let response = send(
        &router,
        "POST",
        "/tunnels",
        "127.0.0.1:8787",
        Some(body(&pairs)),
    )
    .await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("/?notice=created")
    );

    let loaded = store.load().expect("load");
    assert_eq!(loaded.config.tunnels.len(), 1);
    assert_eq!(loaded.config.tunnels[0].name, "созданный");
    wait_connected(&manager, loaded.config.tunnels[0].id).await;

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_form_returns_validation_error() {
    let (_dir, store, manager, router) = setup().await;
    let mut pairs = valid_pairs(CSRF, "невалидный");
    pairs[1] = ("name", "");

    let response = send(
        &router,
        "POST",
        "/tunnels",
        "127.0.0.1:8787",
        Some(body(&pairs)),
    )
    .await;

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = text(response).await;
    assert!(html.contains("Укажите название"));
    assert!(html.contains("action=\"/tunnels/import\""));
    assert!(store.load().expect("load").config.tunnels.is_empty());

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_edit_keeps_draft() {
    let (_dir, store, manager, router) = setup().await;
    let id = create_tunnel(&router, &store, "original", true).await;
    let uri = format!("/tunnels/{id}");
    let html = page(&router, &format!("{uri}/edit")).await;
    let version = hidden(&html, &uri, "version");
    let mut pairs = valid_pairs(CSRF, "other tab");
    pairs.push(("version", version));
    assert_eq!(
        post(&router, &uri, &pairs).await.status(),
        StatusCode::SEE_OTHER
    );
    pairs[1] = ("name", "my draft");
    pairs[2] = ("ssh_host", "draft-host");
    for port in ["6012", "6012", "70000"] {
        pairs[9] = ("remote_port", port);
        let response = post(&router, &uri, &pairs).await;
        assert_eq!(store.load().unwrap().config.tunnels[0].name, "other tab");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let draft = text(response).await;
        assert!(draft.contains("изменён"));
        assert!(draft.contains(&format!("href=\"{uri}/edit\"")));
        assert_eq!(hidden(&draft, &uri, "version"), version);
        for value in ["my draft", "draft-host", port] {
            assert!(draft.contains(&format!("value=\"{value}\"")));
        }
    }
    assert_eq!(manager.get(id).await.unwrap().name, "other tab");
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_delete_and_retry_rejected() {
    let (dir, store, manager, router) = setup_listener().await;
    let id = create_tunnel(&router, &store, "original", true).await;
    wait_connected(&manager, id).await;
    let pid = fixture_pid(&dir).await;
    let port = manager.get(id).await.unwrap().local_port.to_string();
    let uri = format!("/tunnels/{id}");
    let html = page(&router, "/").await;
    let version = hidden(&html, &format!("{uri}/retry"), "version");
    assert_eq!(hidden(&html, &format!("{uri}/delete"), "version"), version);
    let mut pairs = valid_pairs(CSRF, "other tab");
    pairs[7] = ("local_port", &port);
    pairs.push(("version", version));
    assert_eq!(
        post(&router, &uri, &pairs).await.status(),
        StatusCode::SEE_OTHER
    );
    let intent = [("csrf", CSRF), ("version", version)];
    let retry = post(&router, &format!("{uri}/retry"), &intent).await;
    let delete = post(&router, &format!("{uri}/delete"), &intent).await;
    assert_eq!([retry.status(), delete.status()], [StatusCode::CONFLICT; 2]);
    for response in [retry, delete] {
        let message = text(response).await;
        assert!(message.contains("изменён"));
        assert!(message.contains("href=\"/\""));
    }
    assert_eq!(store.load().unwrap().config.tunnels[0].name, "other tab");
    assert_eq!(manager.get(id).await.unwrap().name, "other tab");
    assert_eq!(
        manager.view(id).await.unwrap().state,
        TunnelState::Connected
    );
    assert_eq!(fixture_pid(&dir).await, pid);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn deleted_row_explains_conflict() {
    let (_dir, store, manager, router) = setup().await;
    let id = create_tunnel(&router, &store, "original", false).await;
    let html = page(&router, "/").await;
    let mut pairs = valid_pairs(CSRF, "unsaved draft");
    pairs.push((
        "version",
        hidden(&html, &format!("/tunnels/{id}/delete"), "version"),
    ));
    manager.delete(id).await.unwrap();
    for suffix in ["", "/delete", "/retry", "/toggle"] {
        let response = post(&router, &format!("/tunnels/{id}{suffix}"), &pairs).await;
        assert_eq!(response.status(), StatusCode::CONFLICT, "{suffix}");
        let message = text(response).await;
        assert!(message.contains("удалён"));
        assert!(message.contains("href=\"/\""));
        if suffix.is_empty() {
            assert!(message.contains("unsaved draft"));
        }
    }
    assert!(store.load().unwrap().config.tunnels.is_empty());
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn two_disable_requests_never_enable() {
    let (_dir, store, manager, router) = setup().await;
    let id = create_tunnel(&router, &store, "switch", true).await;
    let uri = format!("/tunnels/{id}/toggle");
    let html = page(&router, "/").await;
    let mut pairs = [
        ("csrf", CSRF),
        ("version", hidden(&html, &uri, "version")),
        ("enabled", hidden(&html, &uri, "enabled")),
    ];
    assert_eq!(
        post(&router, &uri, &pairs).await.status(),
        StatusCode::SEE_OTHER
    );
    let repeated = post(&router, &uri, &pairs).await;
    assert!(!store.load().unwrap().config.tunnels[0].enabled);
    assert_eq!(repeated.status(), StatusCode::CONFLICT);
    let refreshed = page(&router, "/").await;
    pairs[1] = ("version", hidden(&refreshed, &uri, "version"));
    assert_eq!(
        post(&router, &uri, &pairs).await.status(),
        StatusCode::SEE_OTHER
    );
    assert!(!manager.get(id).await.unwrap().enabled);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn missing_mutation_intent_is_rejected() {
    let (_dir, store, manager, router) = setup().await;
    let id = create_tunnel(&router, &store, "original", true).await;
    let saved = fs::read(store.path()).unwrap();
    for suffix in ["", "/delete", "/retry", "/toggle"] {
        let uri = format!("/tunnels/{id}{suffix}");
        assert_eq!(
            post(&router, &uri, &[("csrf", "wrong")]).await.status(),
            StatusCode::FORBIDDEN
        );
        let response = post(&router, &uri, &valid_pairs(CSRF, "changed")).await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY, "{uri}");
    }
    assert_eq!(fs::read(store.path()).unwrap(), saved);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn switch_requires_binary_target() {
    let (_dir, store, manager, router) = setup().await;
    let id = create_tunnel(&router, &store, "original", false).await;
    let saved = fs::read(store.path()).unwrap();
    let html = page(&router, "/").await;
    let uri = format!("/tunnels/{id}/toggle");
    let mut pairs = vec![("csrf", CSRF), ("version", hidden(&html, &uri, "version"))];
    for target in [None, Some(""), Some("true"), Some("2")] {
        pairs.truncate(2);
        if let Some(target) = target {
            pairs.push(("enabled", target));
        }
        assert_eq!(
            post(&router, &uri, &pairs).await.status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    assert_eq!(fs::read(store.path()).unwrap(), saved);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_delete_publication_is_distinct_from_apply_failure() {
    let (_dir, store, manager, router) = setup().await;
    let id = create_tunnel(&router, &store, "saved", false).await;
    fs::rename(store.path(), store.path().with_extension("bak")).unwrap();
    fs::create_dir(store.path()).unwrap();

    let response = submit_action(&router, id, "delete").await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    let message = page(&router, location).await;
    assert!(message.contains("Не удалось сохранить"));
    assert!(!message.contains("сохранены, но не применены"));
    assert!(manager.get(id).await.is_some());
    let apply = page(&router, "/?error=apply").await;
    assert!(apply.contains("сохранены, но не применены"));
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn updates_existing_tunnel() {
    let (_dir, store, manager, router) = setup().await;
    let id = create_tunnel(&router, &store, "до", true).await;

    let mut pairs = valid_pairs(CSRF, "после");
    let edit = page(&router, &format!("/tunnels/{id}/edit")).await;
    pairs.push((
        "version",
        hidden(&edit, &format!("/tunnels/{id}"), "version"),
    ));
    pairs[7] = ("local_port", "5902");
    pairs[9] = ("remote_port", "5902");
    pairs[10] = ("enabled", "");
    let update = send(
        &router,
        "POST",
        &format!("/tunnels/{id}"),
        "127.0.0.1:8787",
        Some(body(&pairs)),
    )
    .await;

    assert_eq!(update.status(), StatusCode::SEE_OTHER);
    let loaded = store.load().expect("load");
    assert_eq!(loaded.config.tunnels[0].name, "после");
    assert_eq!(loaded.config.tunnels[0].local_port, 5902);
    assert!(!loaded.config.tunnels[0].enabled);

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn toggles_tunnel_off_and_on() {
    let (_dir, store, manager, router) = setup_listener().await;
    let id = create_tunnel(&router, &store, "toggle", true).await;
    wait_connected(&manager, id).await;

    let off = submit_action(&router, id, "toggle").await;
    assert_eq!(off.status(), StatusCode::SEE_OTHER);
    assert!(!store.load().expect("load").config.tunnels[0].enabled);

    let on = submit_action(&router, id, "toggle").await;
    assert_eq!(on.status(), StatusCode::SEE_OTHER);
    assert!(store.load().expect("load").config.tunnels[0].enabled);

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn retries_tunnel_and_redirects() {
    let (dir, store, manager, router) = setup_listener().await;
    let id = create_tunnel(&router, &store, "retry", true).await;
    wait_connected(&manager, id).await;
    let pid = fixture_pid(&dir).await;

    let response = submit_action(&router, id, "retry").await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("/?notice=retried")
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while fixture_pid(&dir).await == pid {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    wait_connected(&manager, id).await;
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn recheck_keeps_pid() {
    let (dir, store, manager, router) = setup_with_script(&listener::script(
        "while [ ! -f allow ]; do sleep 0.02; done",
    ))
    .await;
    let id = create_tunnel(&router, &store, "delayed", true).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while manager.view(id).await.unwrap().state == TunnelState::Starting {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let pid = fixture_pid(&dir).await;
    let html = page(&router, "/?filter=progress").await;
    assert!(html.contains("Готовность не подтверждена"));
    assert!(html.contains("Проверить снова"));
    assert!(!html.contains("href=\"http://"));
    let json: serde_json::Value =
        serde_json::from_str(&page(&router, "/api/status?filter=progress").await).unwrap();
    assert_eq!(json["counts"]["active"], 0);
    assert_eq!(json["counts"]["progress"], 1);
    assert_eq!(json["rows"][0]["state"], "unconfirmed");
    let reason = json["rows"][0]["reason"].as_str().unwrap();
    assert!(!reason.is_empty() && html.contains(reason));
    let uri = format!("/tunnels/{id}/retry");
    let mut pairs = [("csrf", CSRF), ("version", "stale"), ("recheck", "1")];
    assert_eq!(
        post(&router, &uri, &pairs).await.status(),
        StatusCode::CONFLICT
    );
    pairs[1].1 = hidden(&html, &uri, "version");
    assert!(html.contains("name=\"recheck\" value=\"1\" data-recheck>Проверить снова"));
    fs::write(dir.path().join("allow"), "").unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while !dir.path().join("listening").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(
        page(&router, "/")
            .await
            .contains("Готовность не подтверждена")
    );
    assert_eq!(
        post(&router, &uri, &pairs).await.status(),
        StatusCode::SEE_OTHER
    );
    wait_connected(&manager, id).await;
    assert_eq!(fixture_pid(&dir).await, pid);
    let active = page(&router, "/?filter=active").await;
    assert!(active.contains("href=\"http://"));
    assert!(active.contains("data-recheck hidden"));
    manager.shutdown().await.unwrap();
    assert!(!dir.path().join("unexpected-connection").exists());
}

#[tokio::test]
async fn deletes_tunnel() {
    let (_dir, store, manager, router) = setup().await;
    let id = create_tunnel(&router, &store, "delete", false).await;

    let response = submit_action(&router, id, "delete").await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(store.load().expect("load").config.tunnels.is_empty());

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn toggle_reports_local_port_conflict() {
    let (_dir, store, manager, router) = setup().await;
    let mut enabled = valid_pairs(CSRF, "first");
    let first_id = uuid::Uuid::new_v4().to_string();
    enabled.push(("create_id", &first_id));
    let first = send(
        &router,
        "POST",
        "/tunnels",
        "127.0.0.1:8787",
        Some(body(&enabled)),
    )
    .await;
    assert_eq!(first.status(), StatusCode::SEE_OTHER);

    let mut disabled = valid_pairs(CSRF, "second");
    let create_id = uuid::Uuid::new_v4().to_string();
    disabled.push(("create_id", &create_id));
    disabled[10] = ("enabled", "");
    let second = send(
        &router,
        "POST",
        "/tunnels",
        "127.0.0.1:8787",
        Some(body(&disabled)),
    )
    .await;
    assert_eq!(second.status(), StatusCode::SEE_OTHER);
    let tunnels = store.load().expect("load").config.tunnels;
    let second_id = tunnels[1].id;

    let response = submit_action(&router, second_id, "toggle").await;

    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok()),
        Some("/?error=conflict")
    );
    assert!(!store.load().expect("load").config.tunnels[1].enabled);

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn dashboard_filters_rows_and_ignores_unknown_filter() {
    let (_dir, store, manager, router) = setup_listener().await;
    let active_id = create_tunnel(&router, &store, "tunnel-active-marker", true).await;
    wait_connected(&manager, active_id).await;
    create_tunnel(&router, &store, "tunnel-disabled-marker", false).await;

    let response = send(&router, "GET", "/?filter=disabled", "127.0.0.1:8787", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = text(response).await;
    assert!(html.contains("tunnel-disabled-marker"));
    assert!(!html.contains("tunnel-active-marker"));
    assert!(html.contains("filter=disabled"));

    let response = send(&router, "GET", "/?filter=bogus", "127.0.0.1:8787", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = text(response).await;
    assert!(html.contains("tunnel-active-marker"));
    assert!(html.contains("tunnel-disabled-marker"));

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn dashboard_status_refresh_returns_one_snapshot_without_log_contents() {
    let (dir, store, manager, router) =
        setup_with_script(&listener::script("echo 'fixture log line' >&2")).await;
    let id = create_tunnel(&router, &store, "watched", true).await;
    wait_connected(&manager, id).await;
    wait_stderr(&manager, id, "fixture log line").await;
    let off = create_tunnel(&router, &store, "paused", false).await;
    let uri = "/api/status?filter=active";
    let response = send(&router, "GET", uri, "localhost:8787", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let tag = response.headers()[header::ETAG].clone();
    let json = text(response).await;
    assert!(!json.contains("fixture log line"));
    let data: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(data["counts"]["all"], 2);
    assert_eq!(data["counts"]["active"], 1);
    assert_eq!(data["counts"]["disabled"], 1);
    let rows = data["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["id"], id.to_string());
    assert_eq!(rows[0]["label"], "Подключён");
    assert_eq!(rows[0]["lines"], 1);
    assert!(!json.contains(&off.to_string()));

    let refresh = || {
        Request::get(uri)
            .header(header::HOST, "localhost:8787")
            .header(header::IF_NONE_MATCH, &tag)
            .body(Body::empty())
            .unwrap()
    };
    let unchanged = router.clone().oneshot(refresh()).await.unwrap();
    assert_eq!(unchanged.status(), StatusCode::NOT_MODIFIED);
    assert!(text(unchanged).await.is_empty());
    // Same tunnels after a service restart, but forms from the old page can no
    // longer be submitted with their old CSRF token.
    let restarted = build_router(AppState {
        home: dir.path().to_path_buf(),
        manager: Arc::clone(&manager),
        csrf: "new-session".into(),
        port: 8787,
        startup_warning: None,
    });
    let restarted = restarted.oneshot(refresh()).await.unwrap();
    assert_eq!(restarted.status(), StatusCode::OK);
    let restarted: serde_json::Value = serde_json::from_str(&text(restarted).await).unwrap();
    assert_ne!(restarted["session"], data["session"]);
    manager.set_enabled(id, false).await.unwrap();
    let changed = router.oneshot(refresh()).await.unwrap();
    assert_eq!(changed.status(), StatusCode::OK);
    let data: serde_json::Value = serde_json::from_str(&text(changed).await).unwrap();
    assert_eq!(data["counts"]["disabled"], 2);
    assert!(data["rows"].as_array().unwrap().is_empty());
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn advanced_ssh_fields_open_for_imported_values_and_validation_errors() {
    let (_dir, store, manager, router) = setup().await;
    let blank = text(send(&router, "GET", "/tunnels/new", "localhost:8787", None).await).await;
    assert!(blank.contains("<details class=\"ssh-options\">"));
    let imported = send(
        &router,
        "POST",
        "/tunnels/import",
        "localhost:8787",
        Some(body(&[
            ("csrf", CSRF),
            ("command", "ssh -p 2222 -L 5433:db:5432 alice@staging"),
        ])),
    )
    .await;
    let imported = text(imported).await;
    assert!(imported.contains("<details class=\"ssh-options\" open>"));
    assert!(imported.contains("только после сохранения"));
    let mut pairs = valid_pairs(CSRF, "invalid port");
    pairs[4] = ("ssh_port", "65536");
    let invalid = send(
        &router,
        "POST",
        "/tunnels",
        "localhost:8787",
        Some(body(&pairs)),
    )
    .await;
    assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let invalid = text(invalid).await;
    assert!(invalid.contains("<details class=\"ssh-options\" open>"));
    assert!(invalid.contains("id=\"ssh_port-error\""));
    assert!(store.load().unwrap().config.tunnels.is_empty());
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn dashboard_contains_focused_fragment_hooks() {
    let (_dir, store, manager, router) = setup_listener().await;
    let id = create_tunnel(&router, &store, "hooks", true).await;
    wait_connected(&manager, id).await;

    let response = send(&router, "GET", "/", "127.0.0.1:8787", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = text(response).await;

    for expected in [
        "filter=active".to_string(),
        format!("status-{id}"),
        format!("log-{id}"),
        "/api/status?filter=all".to_string(),
        format!("/partials/tunnels/{id}/log"),
        format!("aria-controls=\"log-{id}\""),
    ] {
        assert!(html.contains(&expected), "missing {expected}");
    }

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn summary_fragment_returns_counts_for_all_states() {
    let (_dir, store, manager, router) = setup_listener().await;
    let active_id = create_tunnel(&router, &store, "summary-active", true).await;
    wait_connected(&manager, active_id).await;
    create_tunnel(&router, &store, "summary-disabled", false).await;

    let response = send(
        &router,
        "GET",
        "/partials/summary?filter=active",
        "127.0.0.1:8787",
        None,
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let html = text(response).await;
    for expected in [
        "data-total=\"2\"",
        "data-active=\"1\"",
        "data-progress=\"0\"",
        "data-error=\"0\"",
        "data-disabled=\"1\"",
        "data-filter=\"active\"",
    ] {
        assert!(html.contains(expected), "missing {expected}");
    }

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn status_fragment_returns_current_state_and_404() {
    let (_dir, store, manager, router) = setup_listener().await;
    let id = create_tunnel(&router, &store, "status", true).await;
    wait_connected(&manager, id).await;

    let response = send(
        &router,
        "GET",
        &format!("/partials/tunnels/{id}/status"),
        "127.0.0.1:8787",
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(text(response).await.contains("Подключён"));

    let response = send(
        &router,
        "GET",
        &format!("/partials/tunnels/{}/status", uuid::Uuid::new_v4()),
        "127.0.0.1:8787",
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn log_fragment_shows_empty_state_and_404() {
    let (_dir, store, manager, router) = setup_listener().await;
    let id = create_tunnel(&router, &store, "log-empty", true).await;
    wait_connected(&manager, id).await;

    let response = send(
        &router,
        "GET",
        &format!("/partials/tunnels/{id}/log"),
        "127.0.0.1:8787",
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(text(response).await.contains("SSH пока ничего не сообщил"));

    let response = send(
        &router,
        "GET",
        &format!("/partials/tunnels/{}/log", uuid::Uuid::new_v4()),
        "127.0.0.1:8787",
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn log_fragment_streams_stderr_lines() {
    let (_dir, store, manager, router) = setup_with_script(&listener::script(
        "echo 'debug1: Local connections to 127.0.0.1:5901' >&2",
    ))
    .await;
    let id = create_tunnel(&router, &store, "log-chatty", true).await;
    wait_connected(&manager, id).await;
    wait_stderr(&manager, id, "debug1:").await;

    let response = send(
        &router,
        "GET",
        &format!("/partials/tunnels/{id}/log"),
        "127.0.0.1:8787",
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(text(response).await.contains("debug1: Local connections"));

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn dashboard_and_log_agree_after_rollover() {
    let reason = "я".repeat(90);
    let (_dir, store, manager, router) = setup_with_script(&format!(
        "#!/bin/sh\ni=0\nwhile [ \"$i\" -lt 199 ]; do echo \"line-$i\" >&2; i=$((i+1)); done\n\
         echo 'Permission denied' >&2\necho '{reason}' >&2\necho '   ' >&2\nexit 255\n"
    ))
    .await;
    let id = create_tunnel(&router, &store, "diagnostics", true).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        while manager.view(id).await.unwrap().state != TunnelState::Error {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let view = manager.view(id).await.unwrap();
    assert_eq!(view.stderr_tail.len(), 200);
    assert_eq!(view.stderr_tail[0], "line-1");
    assert_eq!(view.stderr_tail[199], reason);
    let log_url = format!("/partials/tunnels/{id}/log");
    let log = send(&router, "GET", &log_url, "localhost:8787", None).await;
    let html = text(log).await;
    assert!(html.contains(&format!("role=\"alert\">{reason}</div>")));
    assert!(html.contains(&format!("line-198\nPermission denied\n{reason}\n")));
    let status = send(&router, "GET", "/api/status", "localhost:8787", None).await;
    let json: serde_json::Value = serde_json::from_str(&text(status).await).unwrap();
    assert_eq!(json["rows"][0]["reason"], format!("{}…", "я".repeat(79)));
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn log_validator_tracks_route_even_when_log_is_identical() {
    let (_dir, store, manager, router) = setup().await;
    let id = create_tunnel(&router, &store, "quiet", false).await;
    let uri = format!("/partials/tunnels/{id}/log");
    let tag = manager.get(id).await.unwrap().config_tag();
    let first = send(&router, "GET", &uri, "localhost:8787", None).await;
    let refresh = || {
        router.clone().oneshot(
            Request::get(&uri)
                .header("host", "localhost:8787")
                .header(header::IF_NONE_MATCH, &first.headers()[header::ETAG])
                .body(Body::empty())
                .unwrap(),
        )
    };
    let unchanged = refresh().await.unwrap();
    assert_eq!(unchanged.status(), StatusCode::NOT_MODIFIED);
    let mut fields = valid_pairs(CSRF, "quiet");
    fields[10] = ("enabled", "");
    fields.push(("version", &tag));
    let edit = post(&router, &format!("/tunnels/{id}"), &fields).await;
    assert_eq!(edit.status(), StatusCode::SEE_OTHER);
    let changed = refresh().await.unwrap();
    assert_eq!(changed.status(), StatusCode::OK);
    assert_eq!(first.headers()["X-Tunnel-Config"], tag);
    assert_eq!(unchanged.headers()["X-Tunnel-Config"], tag);
    assert_eq!(
        changed.headers()["X-Tunnel-Config"],
        manager.get(id).await.unwrap().config_tag()
    );
    assert_eq!(text(first).await, text(changed).await);
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn full_log_with_new_content_invalidates_the_log_even_when_status_is_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let advance = dir.path().join("advance");
    let script = write_script_with_body(
        dir.path(),
        &listener::script(
            "i=0\nwhile [ \"$i\" -lt 200 ]; do echo \"line-$i\" >&2; i=$((i+1)); done\n\
         (while [ ! -f advance ]; do sleep 0.05; done; echo 'line-200' >&2) &",
        ),
    );
    let (_dir, store, manager, router) = build_setup(dir, script).await;
    let id = create_tunnel(&router, &store, "rolling-log", true).await;
    wait_connected(&manager, id).await;
    wait_stderr(&manager, id, "line-199").await;
    let before = page(&router, "/").await;
    let log_url = format!("/partials/tunnels/{id}/log");
    let log = send(&router, "GET", &log_url, "localhost:8787", None).await;
    let status = send(&router, "GET", "/api/status", "localhost:8787", None).await;
    let refresh = |uri: &str, previous: &axum::response::Response| {
        Request::get(uri)
            .header(header::HOST, "localhost:8787")
            .header(header::IF_NONE_MATCH, &previous.headers()[header::ETAG])
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(
        router
            .clone()
            .oneshot(refresh(&log_url, &log))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_MODIFIED
    );
    fs::write(advance, "").unwrap();
    wait_stderr(&manager, id, "line-200").await;
    let after = page(&router, "/").await;
    let action = format!("/tunnels/{id}/retry");
    assert_eq!(
        hidden(&before, &action, "version"),
        hidden(&after, &action, "version")
    );
    assert_eq!(
        router
            .clone()
            .oneshot(refresh("/api/status", &status))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_MODIFIED
    );
    let changed = router.oneshot(refresh(&log_url, &log)).await.unwrap();
    assert_eq!(changed.status(), StatusCode::OK);
    let html = text(changed).await;
    assert!(html.contains("line-200\n"));
    assert!(!html.contains("line-0\n"));
    assert!(html.contains("data-line-count=\"200\""));
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn dashboard_html_has_redesign_hooks() {
    let (_dir, store, manager, router) = setup_listener().await;
    let id = create_tunnel(&router, &store, "redesign-hooks", true).await;
    wait_connected(&manager, id).await;

    let response = send(&router, "GET", "/", "127.0.0.1:8787", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = text(response).await;

    for expected in [
        "class=\"topbar\"",
        "class=\"summary\"",
        "class=\"filters\"",
        "class=\"tunnel-table\"",
        "Новый проброс",
        "Из команды",
        "Все",
        "Активны",
        "В процессе",
        "Ошибки",
        "Выключены",
        "aria-label=\"Скопировать локальный адрес\"",
        "Журнал SSH",
        "К содержимому",
        "<dialog",
    ] {
        assert!(html.contains(expected), "missing {expected}");
    }

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn form_html_has_preview_hooks() {
    let (_dir, _store, manager, router) = setup().await;

    let response = send(&router, "GET", "/tunnels/new", "127.0.0.1:8787", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = text(response).await;

    for expected in [
        "class=\"form-layout\"",
        "class=\"form-preview\"",
        "data-preview-local",
        "data-preview-ssh",
        "data-preview-remote",
        "Вставить SSH-команду",
        "maxlength=\"4096\"",
        "SSH-подключение",
        "Локальный проброс",
    ] {
        assert!(html.contains(expected), "missing {expected}");
    }

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn import_panel_is_shown_only_for_create_form() {
    let (_dir, store, manager, router) = setup().await;

    let response = send(&router, "GET", "/tunnels/new", "127.0.0.1:8787", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = text(response).await;
    for expected in [
        "Вставить SSH-команду",
        "maxlength=\"4096\"",
        "Команда не выполняется",
    ] {
        assert!(html.contains(expected), "missing {expected}");
    }

    let id = create_tunnel(&router, &store, "edit-without-import", false).await;
    let response = send(
        &router,
        "GET",
        &format!("/tunnels/{id}/edit"),
        "127.0.0.1:8787",
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!text(response).await.contains("Вставить SSH-команду"));

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn imports_ssh_command_into_create_form() {
    let (_dir, store, manager, router) = setup().await;

    let response = send(
        &router,
        "POST",
        "/tunnels/import",
        "127.0.0.1:8787",
        Some(body(&[
            ("csrf", CSRF),
            ("command", "ssh -L 18080:127.0.0.1:18080 demo.user@demo-2"),
        ])),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let html = text(response).await;
    for expected in [
        "demo-2",
        "demo.user",
        "18080",
        "Команда разобрана",
        "value=\"demo-2:18080\"",
        "name=\"command\"",
    ] {
        assert!(html.contains(expected), "missing {expected}");
    }
    assert!(store.load().expect("load").config.tunnels.is_empty());

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejects_import_with_multiple_forwards_and_preserves_command() {
    let (_dir, store, manager, router) = setup().await;
    let command = "ssh -L 8080:host:80 -L 8081:host:81 host";

    let response = send(
        &router,
        "POST",
        "/tunnels/import",
        "127.0.0.1:8787",
        Some(body(&[("csrf", CSRF), ("command", command)])),
    )
    .await;

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = text(response).await;
    assert!(html.contains("только один -L"));
    assert!(html.contains(command));
    assert!(store.load().expect("load").config.tunnels.is_empty());

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejects_import_without_csrf() {
    let (_dir, store, manager, router) = setup().await;

    let response = send(
        &router,
        "POST",
        "/tunnels/import",
        "127.0.0.1:8787",
        Some(body(&[
            ("command", "ssh -L 8080:host:80 host"),
            ("csrf", ""),
        ])),
    )
    .await;

    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(store.load().expect("load").config.tunnels.is_empty());

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn import_command_length_counts_characters() {
    let (_dir, store, manager, router) = setup().await;
    let command = "ssh -L 8080:host:80 сервер";
    let command = format!("{command:<4096}");
    let mut pairs = [
        ("csrf", CSRF),
        ("command", command.as_str()),
        ("draft_name", "ручной"),
    ];
    let response = post(&router, "/tunnels/import", &pairs).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(text(response).await.contains("value=\"сервер:8080\""));

    let command = format!("{command} ");
    pairs[1] = ("command", &command);
    let response = post(&router, "/tunnels/import", &pairs).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let html = text(response).await;
    assert!(html.contains("4096"));
    assert!(html.contains(&command));
    assert!(html.contains("value=\"ручной\""));
    assert!(!store.path().exists());
    manager.shutdown().await.unwrap();
}

fn input_value<'a>(html: &'a str, name: &str) -> &'a str {
    let input = html.split_once(&format!("name=\"{name}\"")).unwrap().1;
    let input = input.split_once('>').unwrap().0;
    input
        .split_once("value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap()
}

#[tokio::test]
async fn import_error_preserves_draft() {
    let (_dir, store, manager, router) = setup().await;
    let command = "ssh -L 8080:db:80 -L 8081:db:81 stage";
    let draft = [
        ("draft_name", "черновик"),
        ("draft_local_bind", ""),
        ("draft_local_port", "70000"),
        ("draft_ssh_host", "dev"),
        ("draft_ssh_user", "user"),
        ("draft_ssh_port", "2222"),
        ("draft_identity_file", "~/test key"),
        ("draft_remote_host", "::1"),
        ("draft_remote_port", "5432"),
    ];
    let mut pairs = vec![("csrf", CSRF), ("command", command)];
    pairs.extend(draft);
    for checked in [false, true] {
        if checked {
            pairs.push(("draft_enabled", "1"));
        }
        let response = post(&router, "/tunnels/import", &pairs).await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let html = text(response).await;
        assert!(html.contains(command));
        for (field, value) in draft {
            let name = field.strip_prefix("draft_").unwrap();
            assert_eq!(input_value(&html, name), value, "{name}");
        }
        assert_eq!(html.contains("value=\"1\" checked"), checked);
    }
    assert!(!store.path().exists());
    assert!(manager.list().await.is_empty());
    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn explicit_empty_bind_rejected() {
    let (_dir, store, manager, router) = setup().await;
    let response = post(
        &router,
        "/tunnels/import",
        &[("csrf", CSRF), ("command", "ssh -L :8080:db:80 stage")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(text(response).await.contains("Укажите локальный адрес"));
    assert!(!store.path().exists());
    manager.shutdown().await.unwrap();
}

// Submit the actual proposed fields, with "Запустить сразу" unchecked.
async fn import_then_save(command: &str) -> ssh_port_forwarder::model::Tunnel {
    let (_dir, store, manager, router) = setup().await;
    let response = post(
        &router,
        "/tunnels/import",
        &[("csrf", CSRF), ("command", command)],
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let html = text(response).await;
    assert!(!store.path().exists());
    assert!(manager.list().await.is_empty());
    let fields = [
        "name",
        "local_bind",
        "local_port",
        "ssh_host",
        "ssh_user",
        "ssh_port",
        "identity_file",
        "remote_host",
        "remote_port",
    ];
    let mut pairs = vec![("csrf", hidden(&html, "/tunnels", "csrf"))];
    pairs.push(("create_id", hidden(&html, "/tunnels", "create_id")));
    pairs.extend(fields.map(|name| (name, input_value(&html, name))));
    let saved = post(&router, "/tunnels", &pairs).await;
    assert_eq!(saved.status(), StatusCode::SEE_OTHER);
    assert!(!fs::read_to_string(store.path()).unwrap().contains(command));
    let mut tunnels = store.load().unwrap().config.tunnels;
    assert_eq!(tunnels.len(), 1);
    manager.shutdown().await.unwrap();
    tunnels.pop().unwrap()
}

#[tokio::test]
async fn long_import_name_can_be_saved() {
    let host = format!("{}.{}.test", "я".repeat(45), "x".repeat(46));
    let tunnel = import_then_save(&format!("ssh -L 38111:db:80 {host}")).await;
    assert_eq!(tunnel.ssh_host, host);
    assert_eq!(tunnel.local_bind, "127.0.0.1");
    assert!(tunnel.name.chars().count() <= 80);
    assert!(tunnel.name.starts_with('я'));
    assert!(tunnel.name.ends_with(":38111"));
}

#[tokio::test]
async fn import_ipv6_round_trip() {
    let tunnel = import_then_save("ssh -L [::1]:38112:[2001:db8::2]:80 user@[2001:db8::1]").await;
    assert_eq!(tunnel.name, "[2001:db8::1]:38112");
    assert_eq!(tunnel.ssh_host, "2001:db8::1");
    assert_eq!(tunnel.ssh_user.as_deref(), Some("user"));
    assert_eq!(tunnel.local_bind, "::1");
    assert_eq!(tunnel.local_port, 38112);
    assert_eq!(tunnel.remote_host, "2001:db8::2");
    assert_eq!(tunnel.remote_port, 80);
}

#[tokio::test]
async fn import_route_rejects_get() {
    let (_dir, _store, manager, router) = setup().await;

    let response = send(&router, "GET", "/tunnels/import", "127.0.0.1:8787", None).await;

    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);

    manager.shutdown().await.unwrap();
}

#[tokio::test]
async fn serves_embedded_assets() {
    let (_dir, _store, manager, router) = setup().await;

    for (path, content_type) in [
        ("/assets/app.css", "text/css"),
        ("/assets/app.js", "javascript"),
        ("/assets/htmx.min.js", "javascript"),
    ] {
        let response = send(&router, "GET", path, "127.0.0.1:8787", None).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let actual = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(actual.contains(content_type), "{path}: {actual}");
        assert!(!text(response).await.is_empty(), "{path}");
    }

    manager.shutdown().await.unwrap();
}
