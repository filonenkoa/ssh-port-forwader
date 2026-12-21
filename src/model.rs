use std::collections::BTreeMap;
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct Tunnel {
    pub id: Uuid,
    pub name: String,
    pub enabled: bool,
    pub ssh_host: String,
    #[serde(default)]
    pub ssh_user: Option<String>,
    #[serde(default)]
    pub ssh_port: Option<u16>,
    #[serde(default)]
    pub identity_file: Option<String>,
    pub local_bind: String,
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
}

pub(crate) fn fingerprint<T: Hash + ?Sized>(value: &T) -> String {
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    format!("{:x}", hash.finish())
}

impl Tunnel {
    pub fn config_tag(&self) -> String {
        fingerprint(self)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TunnelForm {
    #[serde(default)]
    pub create_id: Option<Uuid>,
    #[serde(default)]
    pub csrf: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub enabled: Option<String>,
    #[serde(default)]
    pub ssh_host: String,
    #[serde(default)]
    pub ssh_user: String,
    #[serde(default)]
    pub ssh_port: String,
    #[serde(default)]
    pub identity_file: String,
    #[serde(default)]
    pub local_bind: String,
    #[serde(default)]
    pub local_port: String,
    #[serde(default)]
    pub remote_host: String,
    #[serde(default)]
    pub remote_port: String,
}

impl TunnelForm {
    pub fn enabled(&self) -> bool {
        matches!(self.enabled.as_deref(), Some("1" | "on" | "true"))
    }

    pub fn from_tunnel(tunnel: &Tunnel, csrf: impl Into<String>) -> Self {
        Self {
            create_id: None,
            csrf: csrf.into(),
            version: tunnel.config_tag(),
            name: tunnel.name.clone(),
            enabled: tunnel.enabled.then(|| "1".to_string()),
            ssh_host: tunnel.ssh_host.clone(),
            ssh_user: tunnel.ssh_user.clone().unwrap_or_default(),
            ssh_port: tunnel
                .ssh_port
                .map(|port| port.to_string())
                .unwrap_or_default(),
            identity_file: tunnel.identity_file.clone().unwrap_or_default(),
            local_bind: tunnel.local_bind.clone(),
            local_port: tunnel.local_port.to_string(),
            remote_host: tunnel.remote_host.clone(),
            remote_port: tunnel.remote_port.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelInput {
    pub name: String,
    pub enabled: bool,
    pub ssh_host: String,
    pub ssh_user: Option<String>,
    pub ssh_port: Option<u16>,
    pub identity_file: Option<String>,
    pub local_bind: String,
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
}

impl TunnelInput {
    pub fn from_form(form: &TunnelForm) -> Result<Self, ValidationErrors> {
        Self::from_form_at(form, &dirs::home_dir().unwrap_or_default())
    }

    pub fn from_form_at(form: &TunnelForm, home: &Path) -> Result<Self, ValidationErrors> {
        let mut errors = ValidationErrors::default();

        let name = form.name.trim().to_string();
        if name.is_empty() {
            errors.add("name", "Укажите название проброса");
        } else if name.chars().count() > 80 {
            errors.add("name", "Название не должно быть длиннее 80 символов");
        }

        let ssh_host =
            validate_required_host(&form.ssh_host, "ssh_host", "Укажите SSH-хост", &mut errors);
        let ssh_user = validate_optional_user(&form.ssh_user, &mut errors);
        let ssh_port = parse_port(&form.ssh_port, "ssh_port", false, &mut errors);
        let identity_file = validate_identity_file(&form.identity_file, home, &mut errors);

        let local_bind = if form.local_bind.trim().is_empty() {
            "127.0.0.1".to_string()
        } else {
            validate_required_host(
                &form.local_bind,
                "local_bind",
                "Укажите локальный адрес",
                &mut errors,
            )
        };

        let local_port =
            parse_port(&form.local_port, "local_port", true, &mut errors).unwrap_or_default();

        let remote_host = if form.remote_host.trim().is_empty() {
            "127.0.0.1".to_string()
        } else {
            validate_required_host(
                &form.remote_host,
                "remote_host",
                "Укажите удалённый хост",
                &mut errors,
            )
        };

        let remote_port =
            parse_port(&form.remote_port, "remote_port", true, &mut errors).unwrap_or_default();

        if errors.is_empty() {
            Ok(Self {
                name,
                enabled: form.enabled(),
                ssh_host,
                ssh_user,
                ssh_port,
                identity_file,
                local_bind,
                local_port,
                remote_host,
                remote_port,
            })
        } else {
            Err(errors)
        }
    }

    pub fn into_tunnel(self, id: Uuid) -> Tunnel {
        Tunnel {
            id,
            name: self.name,
            enabled: self.enabled,
            ssh_host: self.ssh_host,
            ssh_user: self.ssh_user,
            ssh_port: self.ssh_port,
            identity_file: self.identity_file,
            local_bind: self.local_bind,
            local_port: self.local_port,
            remote_host: self.remote_host,
            remote_port: self.remote_port,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValidationErrors {
    pub fields: BTreeMap<&'static str, String>,
}

impl ValidationErrors {
    pub fn add(&mut self, field: &'static str, message: impl Into<String>) {
        self.fields.entry(field).or_insert_with(|| message.into());
    }

    pub fn get(&self, field: &str) -> Option<&str> {
        self.fields.get(field).map(String::as_str)
    }

    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }
}

impl fmt::Display for ValidationErrors {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("проверьте заполнение формы")
    }
}

impl std::error::Error for ValidationErrors {}

pub fn validate_unique_enabled_port(
    tunnels: &[Tunnel],
    candidate: &Tunnel,
    exclude: Option<Uuid>,
) -> Result<(), ValidationErrors> {
    if !candidate.enabled {
        return Ok(());
    }

    let conflict = tunnels.iter().any(|tunnel| {
        tunnel.id != candidate.id
            && Some(tunnel.id) != exclude
            && tunnel.enabled
            && tunnel.local_port == candidate.local_port
    });

    if conflict {
        let mut errors = ValidationErrors::default();
        errors.add(
            "local_port",
            "Этот локальный порт уже используется другим включённым пробросом",
        );
        Err(errors)
    } else {
        Ok(())
    }
}

pub fn format_forward_spec(
    local_bind: &str,
    local_port: u16,
    remote_host: &str,
    remote_port: u16,
) -> String {
    format!(
        "{}:{}:{}:{}",
        bracket_ipv6(local_bind),
        local_port,
        bracket_ipv6(remote_host),
        remote_port
    )
}

fn bracket_ipv6(host: &str) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

fn validate_required_host(
    raw: &str,
    field: &'static str,
    empty_message: &str,
    errors: &mut ValidationErrors,
) -> String {
    let value = raw.trim().to_string();
    if value.is_empty() {
        errors.add(field, empty_message);
        return String::new();
    }
    validate_no_whitespace_or_option(value, field, errors)
}

fn validate_optional_user(raw: &str, errors: &mut ValidationErrors) -> Option<String> {
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }

    let value = validate_no_whitespace_or_option(value.to_string(), "ssh_user", errors);
    (!value.is_empty()).then_some(value)
}

fn validate_no_whitespace_or_option(
    value: String,
    field: &'static str,
    errors: &mut ValidationErrors,
) -> String {
    if value.starts_with('-') {
        errors.add(field, "Значение не может начинаться с «-»");
    } else if value
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        errors.add(
            field,
            "Значение не должно содержать пробелы или управляющие символы",
        );
    } else if value.chars().count() > 253 {
        errors.add(field, "Значение слишком длинное");
    }
    value
}

fn parse_port(
    raw: &str,
    field: &'static str,
    required: bool,
    errors: &mut ValidationErrors,
) -> Option<u16> {
    let value = raw.trim();
    if value.is_empty() {
        if required {
            errors.add(field, "Укажите порт");
        }
        return None;
    }

    match value.parse::<u16>() {
        Ok(0) | Err(_) => {
            errors.add(field, "Порт должен быть числом от 1 до 65535");
            None
        }
        Ok(port) => Some(port),
    }
}

fn validate_identity_file(raw: &str, home: &Path, errors: &mut ValidationErrors) -> Option<String> {
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }

    let expanded = if let Ok(relative) = Path::new(value).strip_prefix("~") {
        if home.as_os_str().is_empty() {
            errors.add("identity_file", "Не удалось определить домашнюю директорию");
            return None;
        }
        home.join(relative)
    } else {
        PathBuf::from(value)
    };

    if !expanded.is_absolute() {
        errors.add("identity_file", "Укажите абсолютный путь к ключу");
        return None;
    }
    if !expanded.is_file() {
        errors.add("identity_file", "Файл ключа не найден");
        return None;
    }

    Some(expanded.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::{
        Tunnel, TunnelForm, TunnelInput, format_forward_spec, validate_unique_enabled_port,
    };
    use uuid::Uuid;

    fn valid_form() -> TunnelForm {
        TunnelForm {
            create_id: None,
            csrf: "token".to_string(),
            version: String::new(),
            name: "VNC на demo".to_string(),
            enabled: Some("1".to_string()),
            ssh_host: "demo".to_string(),
            ssh_user: String::new(),
            ssh_port: String::new(),
            identity_file: String::new(),
            local_bind: String::new(),
            local_port: "5901".to_string(),
            remote_host: String::new(),
            remote_port: "5901".to_string(),
        }
    }

    fn tunnel(id: Uuid, enabled: bool, port: u16) -> Tunnel {
        Tunnel {
            id,
            name: "tunnel".to_string(),
            enabled,
            ssh_host: "demo".to_string(),
            ssh_user: None,
            ssh_port: None,
            identity_file: None,
            local_bind: "127.0.0.1".to_string(),
            local_port: port,
            remote_host: "127.0.0.1".to_string(),
            remote_port: port,
        }
    }

    #[test]
    fn accepts_minimal_local_forward() {
        let input = TunnelInput::from_form(&valid_form()).expect("valid form");

        assert_eq!(input.name, "VNC на demo");
        assert!(input.enabled);
        assert_eq!(input.ssh_host, "demo");
        assert_eq!(input.ssh_user, None);
        assert_eq!(input.ssh_port, None);
        assert_eq!(input.identity_file, None);
        assert_eq!(input.local_bind, "127.0.0.1");
        assert_eq!(input.local_port, 5901);
        assert_eq!(input.remote_host, "127.0.0.1");
        assert_eq!(input.remote_port, 5901);
    }

    #[test]
    fn converts_input_to_tunnel() {
        let id = Uuid::new_v4();
        let input = TunnelInput::from_form(&valid_form()).expect("valid form");
        let tunnel = input.into_tunnel(id);

        assert_eq!(tunnel.id, id);
        assert_eq!(tunnel.local_port, 5901);
    }

    #[test]
    fn rejects_empty_required_fields() {
        let mut form = valid_form();
        form.name.clear();
        form.ssh_host.clear();
        form.local_port.clear();
        form.remote_port.clear();

        let errors = TunnelInput::from_form(&form).expect_err("invalid form");

        assert!(errors.get("name").is_some());
        assert!(errors.get("ssh_host").is_some());
        assert!(errors.get("local_port").is_some());
        assert!(errors.get("remote_port").is_some());
    }

    #[test]
    fn rejects_option_injection_in_host() {
        let mut form = valid_form();
        form.ssh_host = "-oProxyCommand=bad".to_string();

        let errors = TunnelInput::from_form(&form).expect_err("invalid host");

        assert!(errors.get("ssh_host").is_some());
    }

    #[test]
    fn rejects_whitespace_in_host_and_user() {
        let mut form = valid_form();
        form.ssh_host = "host name".to_string();
        form.ssh_user = "bad user".to_string();

        let errors = TunnelInput::from_form(&form).expect_err("invalid host/user");

        assert!(errors.get("ssh_host").is_some());
        assert!(errors.get("ssh_user").is_some());
    }

    #[test]
    fn rejects_invalid_ports() {
        for (field, value) in [
            ("local_port", "0"),
            ("local_port", "65536"),
            ("local_port", "abc"),
            ("remote_port", "0"),
            ("ssh_port", "abc"),
        ] {
            let mut form = valid_form();
            match field {
                "local_port" => form.local_port = value.to_string(),
                "remote_port" => form.remote_port = value.to_string(),
                "ssh_port" => form.ssh_port = value.to_string(),
                _ => unreachable!(),
            }

            let errors = TunnelInput::from_form(&form).expect_err(field);
            assert!(errors.get(field).is_some(), "missing error for {field}");
        }
    }

    #[test]
    fn empty_optional_fields_become_none() {
        let input = TunnelInput::from_form(&valid_form()).expect("valid form");

        assert_eq!(input.ssh_user, None);
        assert_eq!(input.ssh_port, None);
        assert_eq!(input.identity_file, None);
    }

    #[test]
    fn validates_identity_file_exists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let key = dir.path().join("id_ed25519");
        std::fs::write(&key, "key").expect("write key");

        let mut form = valid_form();
        form.identity_file = key.display().to_string();
        let input = TunnelInput::from_form(&form).expect("existing key");
        assert_eq!(
            input.identity_file.as_deref(),
            Some(key.to_string_lossy().as_ref())
        );

        form.identity_file = "~/definitely-missing-sshpf-key".to_string();
        let errors = TunnelInput::from_form_at(&form, dir.path()).expect_err("missing key");
        assert!(errors.get("identity_file").is_some());
    }

    #[test]
    fn applies_default_bind_and_remote_hosts() {
        let input = TunnelInput::from_form(&valid_form()).expect("valid form");

        assert_eq!(input.local_bind, "127.0.0.1");
        assert_eq!(input.remote_host, "127.0.0.1");
    }

    #[test]
    fn rejects_duplicate_local_port_between_enabled_tunnels() {
        let first = tunnel(Uuid::new_v4(), true, 5901);
        let second = tunnel(Uuid::new_v4(), true, 5901);

        let errors = validate_unique_enabled_port(&[first], &second, None).expect_err("duplicate");

        assert!(errors.get("local_port").is_some());
        assert!(
            validate_unique_enabled_port(std::slice::from_ref(&second), &second, Some(second.id))
                .is_ok()
        );
    }

    #[test]
    fn allows_duplicate_local_port_when_candidate_is_disabled() {
        let first = tunnel(Uuid::new_v4(), true, 5901);
        let mut second = tunnel(Uuid::new_v4(), false, 5901);
        second.enabled = false;

        assert!(validate_unique_enabled_port(&[first], &second, None).is_ok());
    }

    #[test]
    fn formats_forward_spec_for_ipv4_and_ipv6() {
        assert_eq!(
            format_forward_spec("127.0.0.1", 8080, "127.0.0.1", 80),
            "127.0.0.1:8080:127.0.0.1:80"
        );
        assert_eq!(
            format_forward_spec("::1", 8080, "::1", 80),
            "[::1]:8080:[::1]:80"
        );
    }

    #[test]
    fn form_roundtrips_from_tunnel() {
        let tunnel = tunnel(Uuid::new_v4(), true, 5901);
        let form = TunnelForm::from_tunnel(&tunnel, "token");

        assert_eq!(form.name, tunnel.name);
        assert_eq!(form.local_port, "5901");
        assert!(form.enabled());
        assert_eq!(form.csrf, "token");
        assert!(form.identity_file.is_empty());
    }
}
