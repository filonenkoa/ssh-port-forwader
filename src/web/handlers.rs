use askama::Template;
use axum::Json;
use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use serde::Deserialize;
use uuid::Uuid;

use super::AppState;
use crate::assets::{APP_CSS, APP_JS, HTMX_JS};
use crate::manager::{Change, ManagerError};
use crate::model::{TunnelForm, TunnelInput, ValidationErrors, fingerprint};
use crate::ssh_command::parse_ssh_command;
use crate::store::StoreError;
use crate::views::{
    ActionErrorTemplate, DashboardStatus, DashboardTemplate, Filter, FormTemplate, LogTemplate,
    StatusTemplate, SummaryCounts, SummaryTemplate, TunnelRow, blank_form,
};

const MISSING_VERSION: &str = "В форме нет версии проброса. Откройте её заново.";
const STALE: &str = "Проброс уже изменён. Действие отменено.";
const DELETED: &str = "Проброс уже удалён. Действие отменено.";

#[derive(Debug, Default, Deserialize)]
pub struct FlashQuery {
    #[serde(default)]
    pub notice: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub filter: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct FilterQuery {
    #[serde(default)]
    pub filter: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct RowForm {
    #[serde(default)]
    pub csrf: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub enabled: String,
    pub recheck: Option<String>,
}

impl RowForm {
    fn rejection(&self, state: &AppState) -> Option<Response> {
        if !csrf_ok(state, &self.csrf) {
            return Some(session_error());
        }
        if state.manager.is_closing() {
            return Some(StatusCode::SERVICE_UNAVAILABLE.into_response());
        }
        self.version
            .trim()
            .is_empty()
            .then(|| action_error(MISSING_VERSION, StatusCode::UNPROCESSABLE_ENTITY))
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ImportForm {
    pub csrf: String,
    pub command: String,
    draft_name: String,
    draft_enabled: Option<String>,
    draft_ssh_host: String,
    draft_ssh_user: String,
    draft_ssh_port: String,
    draft_identity_file: String,
    draft_local_bind: String,
    draft_local_port: String,
    draft_remote_host: String,
    draft_remote_port: String,
}

pub async fn dashboard(State(state): State<AppState>, Query(query): Query<FlashQuery>) -> Response {
    let filter = Filter::parse(query.filter.as_deref());
    let mut counts = SummaryCounts::default();
    let mut rows = Vec::new();
    state
        .manager
        .visit_statuses(|tunnel, phase, error, lines| {
            counts.count(phase);
            if filter.matches(phase) {
                rows.push(TunnelRow::from_status(
                    tunnel,
                    phase,
                    phase.retry_in_secs(),
                    error,
                    lines,
                ));
            }
        })
        .await;
    let (notice, error) = flash_messages(query.notice, query.error);
    render(DashboardTemplate::from_rows(
        state.csrf.clone(),
        counts,
        filter,
        rows,
        state.startup_warning.clone(),
        notice,
        error,
    ))
}

pub async fn summary(State(state): State<AppState>, Query(query): Query<FilterQuery>) -> Response {
    let views = state.manager.list().await;
    let filter = Filter::parse(query.filter.as_deref());
    render(SummaryTemplate::new(&views, filter))
}

pub async fn dashboard_status(
    State(state): State<AppState>,
    Query(query): Query<FilterQuery>,
    headers: HeaderMap,
) -> Response {
    let filter = Filter::parse(query.filter.as_deref());
    let mut status = DashboardStatus::new(&state.csrf);
    state
        .manager
        .visit_statuses(|tunnel, phase, error, lines| {
            status.observe(filter, tunnel, phase, error, lines);
        })
        .await;
    let update = if_changed(&headers, fingerprint(&status), || status);
    conditional_response(update, |status| Json(status).into_response())
}

fn if_changed<T>(
    headers: &HeaderMap,
    version: String,
    load: impl FnOnce() -> T,
) -> (String, Option<T>) {
    let tag = format!("\"{version}\"");
    let unchanged = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        == Some(&tag);
    (tag, (!unchanged).then(load))
}

fn conditional_response<T>(
    (tag, value): (String, Option<T>),
    render: impl FnOnce(T) -> Response,
) -> Response {
    let response = value.map_or_else(|| StatusCode::NOT_MODIFIED.into_response(), render);
    (
        [
            (header::ETAG, tag.as_str()),
            (header::CACHE_CONTROL, "no-store"),
        ],
        response,
    )
        .into_response()
}

pub async fn tunnel_status(State(state): State<AppState>, Path(id): Path<Uuid>) -> Response {
    match state.manager.view(id).await {
        Some(view) => render(StatusTemplate::new(&view)),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

pub async fn tunnel_log(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
) -> Response {
    let update = state
        .manager
        .inspect_log(id, |tunnel, phase, error, lines| {
            let error = LogTemplate::error_text(phase, error);
            let config = tunnel.config_tag();
            // Compare borrowed contents, including a rolling full buffer. Only copy
            // changed lines out of the lock; render the HTML after releasing it.
            let log = if_changed(&headers, fingerprint(&(&config, error, lines)), || {
                LogTemplate::from_lines(&tunnel.name, error, lines.iter().cloned().collect())
            });
            (config, log)
        })
        .await;
    update.map_or_else(
        || StatusCode::NOT_FOUND.into_response(),
        |(config, log)| {
            (
                [("X-Tunnel-Config", config)],
                conditional_response(log, render),
            )
                .into_response()
        },
    )
}

pub async fn new_tunnel(State(state): State<AppState>) -> Response {
    let form = blank_form(&state.csrf);
    render(FormTemplate::new(
        "Новый проброс",
        "/tunnels",
        form,
        None,
        String::new(),
    ))
}

pub async fn import_tunnel(
    State(state): State<AppState>,
    Form(form): Form<ImportForm>,
) -> Response {
    if !csrf_ok(&state, &form.csrf) {
        return session_error();
    }

    match parse_ssh_command(&form.command) {
        Ok(imported) => {
            let mut imported_form = blank_form(&state.csrf);
            imported_form.name = imported.name;
            imported_form.ssh_host = imported.ssh_host;
            imported_form.ssh_user = imported.ssh_user.unwrap_or_default();
            imported_form.ssh_port = imported
                .ssh_port
                .map(|port| port.to_string())
                .unwrap_or_default();
            imported_form.identity_file = imported.identity_file.unwrap_or_default();
            imported_form.local_bind = imported.local_bind;
            imported_form.local_port = imported.local_port.to_string();
            imported_form.remote_host = imported.remote_host;
            imported_form.remote_port = imported.remote_port.to_string();
            imported_form.enabled = Some("1".to_string());

            import_form_response(
                imported_form,
                String::new(),
                "Команда разобрана, поля заполнены. Проброс появится только после сохранения."
                    .to_string(),
                form.command,
                StatusCode::OK,
            )
        }
        Err(error) => import_form_response(
            TunnelForm {
                csrf: state.csrf.clone(),
                name: form.draft_name,
                enabled: form.draft_enabled,
                ssh_host: form.draft_ssh_host,
                ssh_user: form.draft_ssh_user,
                ssh_port: form.draft_ssh_port,
                identity_file: form.draft_identity_file,
                local_bind: form.draft_local_bind,
                local_port: form.draft_local_port,
                remote_host: form.draft_remote_host,
                remote_port: form.draft_remote_port,
                ..TunnelForm::default()
            },
            error.to_string(),
            String::new(),
            form.command,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    }
}

pub async fn edit_tunnel(State(state): State<AppState>, Path(id): Path<Uuid>) -> Response {
    match state.manager.get(id).await {
        Some(tunnel) => {
            let form = TunnelForm::from_tunnel(&tunnel, &state.csrf);
            render(FormTemplate::new(
                "Редактировать проброс",
                format!("/tunnels/{id}"),
                form,
                None,
                String::new(),
            ))
        }
        None => redirect("/?error=not_found"),
    }
}

pub async fn create_tunnel(
    State(state): State<AppState>,
    Form(form): Form<TunnelForm>,
) -> Response {
    if !csrf_ok(&state, &form.csrf) {
        return session_error();
    }
    if state.manager.is_closing() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }

    let input = match TunnelInput::from_form_at(&form, &state.home) {
        Ok(input) => input,
        Err(errors) => {
            return form_response(
                "Новый проброс",
                "/tunnels",
                form,
                Some(&errors),
                String::new(),
                StatusCode::UNPROCESSABLE_ENTITY,
            );
        }
    };

    // A resubmitted form must target the same row. The manager serializes
    // creates by ID and rejects an ID that is already present.
    let Some(id) = form.create_id else {
        return form_response(
            "Новый проброс",
            "/tunnels",
            form,
            None,
            "В форме нет идентификатора создания. Проверьте поля и сохраните ещё раз.".into(),
            StatusCode::UNPROCESSABLE_ENTITY,
        );
    };
    match state.manager.change(id, None, Change::Create(input)).await {
        Err(ManagerError::ShuttingDown) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Ok(()) => redirect("/?notice=created"),
        Err(ManagerError::Stale) => action_error(
            "Эта форма уже сохранена. Проверьте список пробросов.",
            StatusCode::CONFLICT,
        ),
        Err(error @ (ManagerError::Apply(_) | ManagerError::Store(StoreError::Durability(_)))) => {
            mutation_error(error)
        }
        Err(ManagerError::Conflict) => form_response(
            "Новый проброс",
            "/tunnels",
            form,
            Some(&conflict_errors()),
            String::new(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        Err(error) => form_response(
            "Новый проброс",
            "/tunnels",
            form,
            None,
            save_error(error),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    }
}

pub async fn update_tunnel(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Form(form): Form<TunnelForm>,
) -> Response {
    if !csrf_ok(&state, &form.csrf) {
        return session_error();
    }
    if state.manager.is_closing() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }

    let action = format!("/tunnels/{id}");
    let draft_error = |form, message, status, show_current| {
        let mut template = FormTemplate::new("Редактировать проброс", &action, form, None, message);
        template.show_current = show_current;
        render_with_status(template, status)
    };
    if form.version.trim().is_empty() {
        return draft_error(
            form,
            MISSING_VERSION.into(),
            StatusCode::UNPROCESSABLE_ENTITY,
            true,
        );
    }
    let input = match TunnelInput::from_form_at(&form, &state.home) {
        Ok(input) => input,
        Err(errors) => {
            // Invalid drafts never reach change(), which checks valid edits
            // against the version again inside the serialized mutation.
            match state.manager.get(id).await {
                None => return draft_error(form, DELETED.into(), StatusCode::CONFLICT, false),
                Some(row) if row.config_tag() != form.version => {
                    return draft_error(form, STALE.into(), StatusCode::CONFLICT, true);
                }
                Some(_) => {}
            }
            return form_response(
                "Редактировать проброс",
                action,
                form,
                Some(&errors),
                String::new(),
                StatusCode::UNPROCESSABLE_ENTITY,
            );
        }
    };

    match state
        .manager
        .change(id, Some(form.version.clone()), Change::Update(input))
        .await
    {
        Err(ManagerError::ShuttingDown) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        Ok(()) => redirect("/?notice=updated"),
        Err(error @ (ManagerError::Apply(_) | ManagerError::Store(StoreError::Durability(_)))) => {
            mutation_error(error)
        }
        Err(ManagerError::Stale) => draft_error(form, STALE.into(), StatusCode::CONFLICT, true),
        Err(ManagerError::NotFound) => {
            draft_error(form, DELETED.into(), StatusCode::CONFLICT, false)
        }
        Err(ManagerError::Conflict) => form_response(
            "Редактировать проброс",
            action,
            form,
            Some(&conflict_errors()),
            String::new(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        Err(error) => draft_error(
            form,
            save_error(error),
            StatusCode::INTERNAL_SERVER_ERROR,
            false,
        ),
    }
}

pub async fn toggle_tunnel(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Form(form): Form<RowForm>,
) -> Response {
    if let Some(response) = form.rejection(&state) {
        return response;
    }

    let enabled = match form.enabled.as_str() {
        "0" => false,
        "1" => true,
        _ => {
            return action_error(
                "Не указано, включить или выключить проброс.",
                StatusCode::UNPROCESSABLE_ENTITY,
            );
        }
    };

    match state
        .manager
        .change(id, Some(form.version), Change::SetEnabled(enabled))
        .await
    {
        Ok(()) => redirect(if enabled {
            "/?notice=enabled"
        } else {
            "/?notice=disabled"
        }),
        Err(ManagerError::Conflict) => redirect("/?error=conflict"),
        Err(error) => mutation_error(error),
    }
}

pub async fn retry_tunnel(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Form(form): Form<RowForm>,
) -> Response {
    if let Some(response) = form.rejection(&state) {
        return response;
    }

    let (change, location) = match form.recheck.as_deref() {
        None => (Change::Retry, "/?notice=retried"),
        Some("1") => (Change::Recheck, "/?notice=rechecked"),
        _ => {
            return action_error(
                "Неверный параметр проверки.",
                StatusCode::UNPROCESSABLE_ENTITY,
            );
        }
    };
    match state.manager.change(id, Some(form.version), change).await {
        Ok(()) => redirect(location),
        Err(ManagerError::Disabled) => redirect("/?error=disabled_tunnel"),
        Err(error) => mutation_error(error),
    }
}

pub async fn delete_tunnel(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Form(form): Form<RowForm>,
) -> Response {
    if let Some(response) = form.rejection(&state) {
        return response;
    }

    match state
        .manager
        .change(id, Some(form.version), Change::Delete)
        .await
    {
        Ok(()) => redirect("/?notice=deleted"),
        Err(error) => mutation_error(error),
    }
}

pub async fn healthz() -> &'static str {
    "ok"
}

pub async fn app_css() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/css; charset=utf-8")], APP_CSS)
}

pub async fn app_js() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        APP_JS,
    )
}

pub async fn htmx_js() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        HTMX_JS,
    )
}

fn csrf_ok(state: &AppState, token: &str) -> bool {
    token == state.csrf
}

fn session_error() -> Response {
    action_error(
        "Не удалось подтвердить сессию. Возможно, сервис был перезапущен. Изменения не внесены. Откройте форму заново из списка пробросов.",
        StatusCode::FORBIDDEN,
    )
}

fn save_error(error: ManagerError) -> String {
    match error {
        ManagerError::Store(StoreError::Unverified(_)) => error.to_string(),
        _ => format!("Не удалось сохранить проброс: {error}"),
    }
}

fn action_error(message: &'static str, status: StatusCode) -> Response {
    render_with_status(ActionErrorTemplate { message }, status)
}

fn mutation_error(error: ManagerError) -> Response {
    match error {
        ManagerError::ShuttingDown => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        ManagerError::Stale => action_error(STALE, StatusCode::CONFLICT),
        ManagerError::NotFound => action_error(DELETED, StatusCode::CONFLICT),
        ManagerError::Apply(_) => redirect("/?error=apply"),
        ManagerError::Store(StoreError::Durability(_)) => redirect("/?error=durability"),
        ManagerError::Store(StoreError::Unverified(_)) => redirect("/?error=unverified"),
        ManagerError::Store(_) => redirect("/?error=save"),
        _ => redirect("/?error=internal"),
    }
}

fn conflict_errors() -> ValidationErrors {
    let mut errors = ValidationErrors::default();
    errors.add(
        "local_port",
        "Этот локальный порт уже используется другим включённым пробросом",
    );
    errors
}

fn form_response(
    heading: &str,
    action: impl Into<String>,
    form: TunnelForm,
    errors: Option<&ValidationErrors>,
    general_error: String,
    status: StatusCode,
) -> Response {
    let template = FormTemplate::new(heading, action, form, errors, general_error);
    render_with_status(template, status)
}

fn import_form_response(
    form: TunnelForm,
    import_error: String,
    import_notice: String,
    import_command: String,
    status: StatusCode,
) -> Response {
    let template = FormTemplate::new("Новый проброс", "/tunnels", form, None, String::new())
        .with_import(import_error, import_notice, import_command);
    render_with_status(template, status)
}

fn render<T: Template>(template: T) -> Response {
    render_with_status(template, StatusCode::OK)
}

fn render_with_status<T: Template>(template: T, status: StatusCode) -> Response {
    match template.render() {
        Ok(html) => (status, Html(html)).into_response(),
        Err(error) => {
            tracing::error!(%error, "failed to render template");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Не удалось отобразить страницу",
            )
                .into_response()
        }
    }
}

fn redirect(location: &str) -> Response {
    Redirect::to(location).into_response()
}

fn flash_messages(notice: Option<String>, error: Option<String>) -> (String, String) {
    let notice = match notice.as_deref() {
        Some("created") => "Проброс создан.".to_string(),
        Some("updated") => "Проброс сохранён.".to_string(),
        Some("enabled") => "Проброс включён.".to_string(),
        Some("disabled") => "Проброс выключен.".to_string(),
        Some("retried") => "Повторная попытка запущена.".to_string(),
        Some("rechecked") => "Запрошена повторная проверка готовности.".to_string(),
        Some("deleted") => "Проброс удалён.".to_string(),
        _ => String::new(),
    };

    let error = match error.as_deref() {
        Some("conflict") => {
            "Этот локальный порт уже используется другим включённым пробросом.".to_string()
        }
        Some("disabled_tunnel") => {
            "Проброс выключен. Сначала включите его, затем повторите попытку.".to_string()
        }
        Some("not_found") => "Проброс не найден. Возможно, он уже был удалён.".to_string(),
        Some("save") => "Не удалось сохранить изменения. Проверьте доступ к файлу конфигурации.".to_string(),
        Some("apply") => "Изменения сохранены, но не применены. Подробности в логе сервиса.".to_string(),
        Some("durability") => "Изменения сохранены, но при сбое системы данные могут быть потеряны. Подробности в логе сервиса.".to_string(),
        Some("unverified") => "После публикации не удалось подтвердить содержимое файла. Изменения заблокированы. Проверьте конфигурацию и перезапустите сервис.".to_string(),
        Some("internal") => {
            "Не удалось выполнить действие. Подробности в логе сервиса.".to_string()
        }
        _ => String::new(),
    };

    (notice, error)
}
