use std::borrow::Cow;

use askama::Template;
use serde::Serialize;
use uuid::Uuid;

use crate::manager::{TunnelState, TunnelView};
use crate::model::{Tunnel, TunnelForm, ValidationErrors, fingerprint};

const SHORT_ERROR_LIMIT: usize = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    All,
    Active,
    Progress,
    Error,
    Disabled,
}

impl Filter {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw {
            Some("active") => Self::Active,
            Some("progress") => Self::Progress,
            Some("error") => Self::Error,
            Some("disabled") => Self::Disabled,
            _ => Self::All,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Active => "active",
            Self::Progress => "progress",
            Self::Error => "error",
            Self::Disabled => "disabled",
        }
    }

    pub fn matches(self, state: &TunnelState) -> bool {
        match self {
            Self::All => true,
            Self::Active => matches!(state, TunnelState::Connected),
            Self::Progress => matches!(
                state,
                TunnelState::Starting | TunnelState::Unconfirmed | TunnelState::Retrying { .. }
            ),
            Self::Error => matches!(state, TunnelState::Error),
            Self::Disabled => matches!(state, TunnelState::Disabled),
        }
    }
}

#[derive(Template)]
#[template(path = "dashboard.html")]
pub struct DashboardTemplate {
    pub csrf: String,
    pub tunnels: Vec<TunnelRow>,
    pub total: usize,
    pub connected: usize,
    pub progress: usize,
    pub errors_count: usize,
    pub disabled: usize,
    pub filter: String,
    pub startup_warning: String,
    pub notice: String,
    pub error: String,
}

#[derive(Template)]
#[template(path = "_summary.html")]
pub struct SummaryTemplate {
    pub total: usize,
    pub connected: usize,
    pub progress: usize,
    pub errors_count: usize,
    pub disabled: usize,
    pub filter: String,
}

#[derive(Template)]
#[template(path = "_status.html")]
pub struct StatusTemplate {
    pub row: TunnelRow,
}

#[derive(Template)]
#[template(path = "_log.html")]
pub struct LogTemplate {
    pub name: String,
    pub last_error: String,
    pub lines: Vec<String>,
    pub line_count: usize,
}

#[derive(Template)]
#[template(
    source = r#"{% extends "base.html" %}
{% block content %}
<p class="alert error" role="alert">{{ message }}</p>
<a class="button" href="/">Вернуться к списку пробросов</a>
{% endblock %}"#,
    ext = "html"
)]
pub(crate) struct ActionErrorTemplate {
    pub message: &'static str,
}

#[derive(Template)]
#[template(path = "form.html")]
pub struct FormTemplate {
    pub action: String,
    pub heading: String,
    pub form: TunnelForm,
    pub enabled_checked: bool,
    pub name_error: String,
    pub ssh_host_error: String,
    pub ssh_user_error: String,
    pub ssh_port_error: String,
    pub identity_file_error: String,
    pub local_bind_error: String,
    pub local_port_error: String,
    pub remote_host_error: String,
    pub remote_port_error: String,
    pub general_error: String,
    pub show_current: bool,
    pub show_import: bool,
    pub import_error: String,
    pub import_notice: String,
    pub import_command: String,
}

#[derive(Debug, Clone)]
pub struct TunnelRow {
    pub id: String,
    pub config_tag: String,
    pub name: String,
    pub local_endpoint: String,
    pub local_url: Option<String>,
    pub remote_endpoint: String,
    pub ssh_label: String,
    pub enabled: bool,
    pub state_label: String,
    pub state_class: String,
    pub state_detail: String,
    pub short_error: String,
    pub is_active: bool,
    pub is_problem: bool,
    pub log_line_count: usize,
    pub stderr_lines: Vec<String>,
}

#[derive(Serialize, Hash)]
struct StatusText {
    state: &'static str,
    label: Cow<'static, str>,
    detail: Cow<'static, str>,
    reason: String,
}

impl StatusText {
    fn new(state: &TunnelState, retry: Option<u64>, error: Option<&str>) -> Self {
        let (class, label, detail) = match state {
            TunnelState::Disabled => ("disabled", "Выключен".into(), "".into()),
            TunnelState::Starting => ("starting", "Подключение…".into(), "".into()),
            TunnelState::Unconfirmed => (
                "unconfirmed",
                "Готовность не подтверждена".into(),
                "".into(),
            ),
            TunnelState::Connected => {
                ("connected", "Подключён".into(), "SSH-сессия активна".into())
            }
            TunnelState::Retrying { attempt, .. } => (
                "retrying",
                format!("Повтор через {} с", retry.unwrap_or(0)).into(),
                format!("Попытка {attempt}").into(),
            ),
            TunnelState::Error => ("error", "Ошибка".into(), "".into()),
        };
        let reason = short_error(LogTemplate::error_text(state, error));
        Self {
            state: class,
            label,
            detail,
            reason,
        }
    }
}

#[derive(Hash, Serialize)]
struct StatusUpdate {
    id: Uuid,
    config: String,
    #[serde(flatten)]
    text: StatusText,
    lines: usize,
}

#[derive(Default, Hash, Serialize)]
pub(crate) struct DashboardStatus {
    session: String,
    counts: SummaryCounts,
    rows: Vec<StatusUpdate>,
}

impl DashboardStatus {
    pub(crate) fn new(csrf: &str) -> Self {
        Self {
            session: fingerprint(csrf),
            ..Self::default()
        }
    }

    pub(crate) fn observe(
        &mut self,
        filter: Filter,
        tunnel: &Tunnel,
        state: &TunnelState,
        error: Option<&str>,
        lines: usize,
    ) {
        self.counts.count(state);
        if filter.matches(state) {
            self.rows.push(StatusUpdate {
                id: tunnel.id,
                config: tunnel.config_tag(),
                text: StatusText::new(state, state.retry_in_secs(), error),
                lines,
            });
        }
    }
}

impl TunnelRow {
    pub fn from_view(view: &TunnelView) -> Self {
        let mut row = Self::from_status(
            &view.tunnel,
            &view.state,
            view.retry_in_secs,
            view.last_error.as_deref(),
            view.stderr_tail.len(),
        );
        row.stderr_lines.clone_from(&view.stderr_tail);
        row
    }

    pub(crate) fn from_status(
        tunnel: &Tunnel,
        state: &TunnelState,
        retry: Option<u64>,
        error: Option<&str>,
        lines: usize,
    ) -> Self {
        let status = StatusText::new(state, retry, error);
        Self {
            id: tunnel.id.to_string(),
            config_tag: tunnel.config_tag(),
            name: tunnel.name.clone(),
            local_endpoint: format_endpoint(&tunnel.local_bind, tunnel.local_port),
            local_url: local_url(&tunnel.local_bind, tunnel.local_port),
            remote_endpoint: format_endpoint(&tunnel.remote_host, tunnel.remote_port),
            ssh_label: format_ssh_label(tunnel),
            enabled: tunnel.enabled,
            state_label: status.label.into_owned(),
            state_class: status.state.to_string(),
            state_detail: status.detail.into_owned(),
            short_error: status.reason,
            is_active: matches!(state, TunnelState::Connected),
            is_problem: matches!(state, TunnelState::Error | TunnelState::Retrying { .. }),
            log_line_count: lines,
            stderr_lines: Vec::new(),
        }
    }
}

impl DashboardTemplate {
    fn session(&self) -> String {
        fingerprint(&self.csrf)
    }

    pub fn new(
        csrf: String,
        all_views: &[TunnelView],
        filter: Filter,
        filtered_views: &[TunnelView],
        startup_warning: Option<String>,
        notice: String,
        error: String,
    ) -> Self {
        Self::from_rows(
            csrf,
            SummaryCounts::from_views(all_views),
            filter,
            filtered_views.iter().map(TunnelRow::from_view).collect(),
            startup_warning,
            notice,
            error,
        )
    }

    pub(crate) fn from_rows(
        csrf: String,
        counts: SummaryCounts,
        filter: Filter,
        tunnels: Vec<TunnelRow>,
        startup_warning: Option<String>,
        notice: String,
        error: String,
    ) -> Self {
        Self {
            csrf,
            tunnels,
            total: counts.total,
            connected: counts.connected,
            progress: counts.progress,
            errors_count: counts.errors_count,
            disabled: counts.disabled,
            filter: filter.as_str().to_string(),
            startup_warning: startup_warning.unwrap_or_default(),
            notice,
            error,
        }
    }
}

impl SummaryTemplate {
    pub fn new(views: &[TunnelView], filter: Filter) -> Self {
        let counts = SummaryCounts::from_views(views);

        Self {
            total: counts.total,
            connected: counts.connected,
            progress: counts.progress,
            errors_count: counts.errors_count,
            disabled: counts.disabled,
            filter: filter.as_str().to_string(),
        }
    }
}

impl StatusTemplate {
    pub fn new(view: &TunnelView) -> Self {
        Self {
            row: TunnelRow::from_view(view),
        }
    }
}

impl LogTemplate {
    pub fn new(view: &TunnelView) -> Self {
        Self::from_lines(
            &view.tunnel.name,
            Self::error_text(&view.state, view.last_error.as_deref()),
            view.stderr_tail.clone(),
        )
    }

    pub(crate) fn error_text<'a>(state: &TunnelState, error: Option<&'a str>) -> &'a str {
        match state {
            TunnelState::Error | TunnelState::Unconfirmed | TunnelState::Retrying { .. } => error
                .and_then(|e| e.lines().rev().map(str::trim).find(|line| !line.is_empty()))
                .unwrap_or_default(),
            _ => "",
        }
    }

    pub(crate) fn from_lines(name: &str, error: &str, lines: Vec<String>) -> Self {
        Self {
            name: name.into(),
            last_error: error.into(),
            line_count: lines.len(),
            lines,
        }
    }
}

impl FormTemplate {
    fn show_ssh_options(&self) -> bool {
        [
            &self.form.ssh_user,
            &self.form.ssh_port,
            &self.form.identity_file,
            &self.ssh_user_error,
            &self.ssh_port_error,
            &self.identity_file_error,
        ]
        .iter()
        .any(|value| !value.is_empty())
    }

    fn preview_endpoint(&self, host: &str, port: &str) -> String {
        let host = if host.trim().is_empty() {
            "127.0.0.1"
        } else {
            host.trim()
        };
        let port = if port.trim().is_empty() {
            "…"
        } else {
            port.trim()
        };
        format_endpoint(host, port)
    }

    pub fn new(
        heading: impl Into<String>,
        action: impl Into<String>,
        mut form: TunnelForm,
        errors: Option<&ValidationErrors>,
        general_error: String,
    ) -> Self {
        let field_error = |field: &str| {
            errors
                .and_then(|errors| errors.get(field))
                .unwrap_or_default()
                .to_string()
        };
        let action = action.into();
        if action == "/tunnels" {
            form.create_id.get_or_insert_with(Uuid::new_v4);
        }
        Self {
            show_import: action == "/tunnels",
            action,
            heading: heading.into(),
            enabled_checked: form.enabled(),
            form,
            name_error: field_error("name"),
            ssh_host_error: field_error("ssh_host"),
            ssh_user_error: field_error("ssh_user"),
            ssh_port_error: field_error("ssh_port"),
            identity_file_error: field_error("identity_file"),
            local_bind_error: field_error("local_bind"),
            local_port_error: field_error("local_port"),
            remote_host_error: field_error("remote_host"),
            remote_port_error: field_error("remote_port"),
            general_error,
            show_current: false,
            import_error: String::new(),
            import_notice: String::new(),
            import_command: String::new(),
        }
    }

    pub fn with_import(
        mut self,
        import_error: impl Into<String>,
        import_notice: impl Into<String>,
        import_command: impl Into<String>,
    ) -> Self {
        self.show_import = true;
        self.import_error = import_error.into();
        self.import_notice = import_notice.into();
        self.import_command = import_command.into();
        self
    }
}

pub fn blank_form(csrf: &str) -> TunnelForm {
    TunnelForm {
        csrf: csrf.to_string(),
        enabled: Some("1".to_string()),
        local_bind: "127.0.0.1".to_string(),
        remote_host: "127.0.0.1".to_string(),
        ..TunnelForm::default()
    }
}

#[derive(Default, Hash, Serialize)]
pub(crate) struct SummaryCounts {
    #[serde(rename = "all")]
    total: usize,
    #[serde(rename = "active")]
    connected: usize,
    progress: usize,
    #[serde(rename = "error")]
    errors_count: usize,
    disabled: usize,
}

impl SummaryCounts {
    fn from_views(views: &[TunnelView]) -> Self {
        let mut counts = Self::default();
        for view in views {
            counts.count(&view.state);
        }
        counts
    }

    pub(crate) fn count(&mut self, state: &TunnelState) {
        self.total += 1;
        match state {
            TunnelState::Connected => self.connected += 1,
            TunnelState::Starting | TunnelState::Unconfirmed | TunnelState::Retrying { .. } => {
                self.progress += 1
            }
            TunnelState::Error => self.errors_count += 1,
            TunnelState::Disabled => self.disabled += 1,
        }
    }
}

fn format_endpoint(host: &str, port: impl std::fmt::Display) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn local_url(bind: &str, port: u16) -> Option<String> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    // '*' and localhost don't tell us which address family SSH owns.
    let host = match crate::platform::listener::bind_ip(bind)? {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED) => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::UNSPECIFIED) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        address => address,
    };
    Some(format!("http://{}", SocketAddr::new(host, port)))
}

fn format_ssh_label(tunnel: &Tunnel) -> String {
    let mut target = String::new();
    if let Some(user) = &tunnel.ssh_user {
        target.push_str(user);
        target.push('@');
    }
    if let Some(port) = tunnel.ssh_port {
        target.push_str(&format_endpoint(&tunnel.ssh_host, port));
    } else {
        target.push_str(&tunnel.ssh_host);
    }
    target
}

fn short_error(line: &str) -> String {
    let mut chars = line.char_indices();
    if let Some((end, _)) = chars.nth(SHORT_ERROR_LIMIT - 1)
        && chars.next().is_some()
    {
        format!("{}…", &line[..end])
    } else {
        line.to_string()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use uuid::Uuid;

    use super::{Filter, LogTemplate, SummaryTemplate, TunnelRow, local_url};
    use crate::manager::{TunnelState, TunnelView};
    use crate::model::Tunnel;

    fn tunnel(name: &str, local_bind: &str, local_port: u16) -> Tunnel {
        Tunnel {
            id: Uuid::new_v4(),
            name: name.to_string(),
            enabled: true,
            ssh_host: "demo".to_string(),
            ssh_user: Some("alice".to_string()),
            ssh_port: Some(2222),
            identity_file: None,
            local_bind: local_bind.to_string(),
            local_port,
            remote_host: "127.0.0.1".to_string(),
            remote_port: 5901,
        }
    }

    fn view(state: TunnelState, last_error: Option<&str>, stderr_tail: Vec<String>) -> TunnelView {
        TunnelView {
            tunnel: tunnel("tunnel", "127.0.0.1", 5901),
            state,
            last_error: last_error.map(str::to_string),
            stderr_tail,
            retry_in_secs: None,
        }
    }

    #[test]
    fn unknown_filter_falls_back_to_all() {
        assert_eq!(Filter::parse(Some("bogus")), Filter::All);
        assert_eq!(Filter::parse(None), Filter::All);
        assert_eq!(Filter::parse(Some("active")), Filter::Active);
        assert_eq!(Filter::parse(Some("progress")), Filter::Progress);
        assert_eq!(Filter::parse(Some("error")), Filter::Error);
        assert_eq!(Filter::parse(Some("disabled")), Filter::Disabled);
    }

    #[test]
    fn filters_match_expected_states() {
        let retrying = TunnelState::Retrying {
            attempt: 2,
            retry_at: Instant::now(),
        };

        assert!(Filter::All.matches(&TunnelState::Error));
        assert!(Filter::Active.matches(&TunnelState::Connected));
        assert!(!Filter::Active.matches(&TunnelState::Starting));
        assert!(Filter::Progress.matches(&TunnelState::Starting));
        assert!(Filter::Progress.matches(&retrying));
        assert!(Filter::Error.matches(&TunnelState::Error));
        assert!(Filter::Disabled.matches(&TunnelState::Disabled));
        assert!(!Filter::Disabled.matches(&TunnelState::Connected));
    }

    #[test]
    fn connected_ambiguous_bind_never_offers_http_shortcut() {
        use askama::Template;
        // A connected '*' or 'localhost' may be IPv6-only while another
        // process owns the IPv4 port. Neither family is known to this row.
        for bind in ["*", "localhost", "LOCALHOST"] {
            let mut active = view(TunnelState::Connected, None, vec![]);
            active.tunnel.local_bind = bind.into();
            let rows = [active];
            let html = super::DashboardTemplate::new(
                String::new(),
                &rows,
                Filter::All,
                &rows,
                None,
                String::new(),
                String::new(),
            )
            .render()
            .unwrap();
            assert!(html.contains("status connected"));
            assert!(!html.contains("open-service"), "{bind}");
        }
    }

    #[test]
    fn builds_local_url_for_loopback_and_wildcard_binds() {
        assert_eq!(
            local_url("127.0.0.1", 5901).unwrap(),
            "http://127.0.0.1:5901"
        );
        assert_eq!(local_url("::1", 5901).unwrap(), "http://[::1]:5901");
        assert_eq!(local_url("0.0.0.0", 5901).unwrap(), "http://127.0.0.1:5901");
        assert_eq!(local_url("::", 5901).unwrap(), "http://[::1]:5901");
        assert_eq!(
            local_url("192.0.2.20", 8080).unwrap(),
            "http://192.0.2.20:8080"
        );
    }

    #[test]
    fn short_error_uses_last_nonempty_line_and_truncates() {
        let row = TunnelRow::from_view(&view(
            TunnelState::Error,
            Some("первая строка\nвторая строка\n   "),
            Vec::new(),
        ));
        assert_eq!(row.short_error, "вторая строка");

        let exact = "я".repeat(80);
        assert_eq!(
            TunnelRow::from_view(&view(TunnelState::Error, Some(&exact), Vec::new())).short_error,
            exact
        );
        let long_line = "я".repeat(81);
        let row = TunnelRow::from_view(&view(
            TunnelState::Retrying {
                attempt: 3,
                retry_at: Instant::now(),
            },
            Some(&long_line),
            Vec::new(),
        ));
        assert_eq!(row.short_error.chars().count(), 80);
        assert!(row.short_error.ends_with('…'));
    }

    #[test]
    fn connected_row_does_not_show_benign_stderr_warning() {
        let row = TunnelRow::from_view(&view(
            TunnelState::Connected,
            Some("Warning: Permanently added host to the list of known hosts"),
            Vec::new(),
        ));

        assert!(row.short_error.is_empty());
        assert_eq!(row.state_detail, "SSH-сессия активна");
    }

    #[test]
    fn formats_ssh_label() {
        let row = TunnelRow::from_view(&view(TunnelState::Connected, None, Vec::new()));
        assert_eq!(row.ssh_label, "alice@demo:2222");

        let mut plain = view(TunnelState::Connected, None, Vec::new());
        plain.tunnel.ssh_user = None;
        plain.tunnel.ssh_port = None;
        plain.tunnel.ssh_host = "server".to_string();
        assert_eq!(TunnelRow::from_view(&plain).ssh_label, "server");
    }

    #[test]
    fn row_exposes_activity_and_log_metadata() {
        let connected = TunnelRow::from_view(&view(
            TunnelState::Connected,
            None,
            vec!["one".to_string(), "two".to_string()],
        ));
        assert!(connected.is_active);
        assert!(!connected.is_problem);
        assert_eq!(connected.log_line_count, 2);
        assert_eq!(connected.stderr_lines, vec!["one", "two"]);

        let retrying = TunnelRow::from_view(&view(
            TunnelState::Retrying {
                attempt: 2,
                retry_at: Instant::now(),
            },
            None,
            Vec::new(),
        ));
        assert!(!retrying.is_active);
        assert!(retrying.is_problem);
    }

    #[test]
    fn summary_counts_partition_total() {
        let views = vec![
            view(TunnelState::Connected, None, Vec::new()),
            view(TunnelState::Starting, None, Vec::new()),
            view(
                TunnelState::Retrying {
                    attempt: 1,
                    retry_at: Instant::now(),
                },
                None,
                Vec::new(),
            ),
            view(TunnelState::Error, None, Vec::new()),
            view(TunnelState::Disabled, None, Vec::new()),
        ];

        let summary = SummaryTemplate::new(&views, Filter::Progress);

        assert_eq!(summary.total, 5);
        assert_eq!(summary.connected, 1);
        assert_eq!(summary.progress, 2);
        assert_eq!(summary.errors_count, 1);
        assert_eq!(summary.disabled, 1);
        assert_eq!(
            summary.connected + summary.progress + summary.errors_count + summary.disabled,
            summary.total
        );
        assert_eq!(summary.filter, "progress");
    }

    #[test]
    fn log_template_counts_lines() {
        let template = LogTemplate::new(&view(
            TunnelState::Error,
            Some("SSH-процесс завершился"),
            vec!["line 1".to_string(), "line 2".to_string()],
        ));

        assert_eq!(template.name, "tunnel");
        assert_eq!(template.line_count, 2);
        assert_eq!(template.lines, vec!["line 1", "line 2"]);
        assert_eq!(template.last_error, "SSH-процесс завершился");
    }

    #[test]
    fn log_template_uses_only_the_last_error_line() {
        let template = LogTemplate::new(&view(
            TunnelState::Retrying {
                attempt: 4,
                retry_at: Instant::now(),
            },
            Some("first failure\nlast failure"),
            vec!["first failure".to_string(), "last failure".to_string()],
        ));

        assert_eq!(template.last_error, "last failure");
        assert_eq!(template.line_count, 2);
    }

    #[test]
    fn log_template_hides_benign_warning_for_connected_tunnel() {
        let template = LogTemplate::new(&view(
            TunnelState::Connected,
            Some("Warning: Permanently added host to the list of known hosts"),
            vec!["Warning: Permanently added host to the list of known hosts".to_string()],
        ));

        assert!(template.last_error.is_empty());
        assert_eq!(template.line_count, 1);
    }

    #[test]
    fn row_uses_tunnel_bind_for_local_url() {
        let mut custom = view(TunnelState::Connected, None, Vec::new());
        custom.tunnel.local_bind = "::1".to_string();
        custom.tunnel.local_port = 8080;

        let row = TunnelRow::from_view(&custom);
        assert_eq!(row.local_url.unwrap(), "http://[::1]:8080");
    }
}
