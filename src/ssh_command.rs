use std::fmt;
use std::path::Path;

const MAX_COMMAND_LEN: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedTunnel {
    pub name: String,
    pub ssh_host: String,
    pub ssh_user: Option<String>,
    pub ssh_port: Option<u16>,
    pub identity_file: Option<String>,
    pub local_bind: String,
    pub local_port: u16,
    pub remote_host: String,
    pub remote_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportError {
    message: String,
}

impl ImportError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ImportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ImportError {}

#[derive(Default)]
struct ParsedOptions {
    forward: Option<String>,
    ssh_port: Option<u16>,
    ssh_user: Option<String>,
    identity_file: Option<String>,
}

pub fn parse_ssh_command(input: &str) -> Result<ImportedTunnel, ImportError> {
    if input.chars().count() > MAX_COMMAND_LEN {
        return Err(ImportError::new(format!(
            "Команда длиннее {MAX_COMMAND_LEN} символов."
        )));
    }

    let mut tokens = tokenize(input)?;
    if tokens.is_empty() {
        return Err(ImportError::new("Команда пуста. Вставьте SSH-команду."));
    }

    if is_ssh_program(&tokens[0]) {
        tokens.remove(0);
    }

    let mut options = ParsedOptions::default();
    let mut positional = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index].clone();
        if token == "--" {
            positional.extend(tokens[index + 1..].iter().cloned());
            break;
        }
        if token.starts_with('-') && token.len() > 1 {
            parse_option(&tokens, &mut index, &token, &mut options)?;
        } else {
            positional.push(token);
        }
        index += 1;
    }

    let forward = options
        .forward
        .ok_or_else(|| ImportError::new("Не найден локальный проброс -L."))?;
    let (local_bind, local_port, remote_host, remote_port) = parse_forward_spec(&forward)?;

    if positional.is_empty() {
        return Err(ImportError::new("Укажите один SSH-хост."));
    }
    if positional.len() > 1 {
        return Err(ImportError::new(
            "Укажите один хост; найдено несколько позиционных аргументов.",
        ));
    }

    let (ssh_host, host_user) = parse_host(&positional[0], options.ssh_user.as_deref())?;
    let ssh_user = options.ssh_user.or(host_user);
    let name = generated_name(&ssh_host, local_port);

    Ok(ImportedTunnel {
        name,
        ssh_host,
        ssh_user,
        ssh_port: options.ssh_port,
        identity_file: options.identity_file,
        local_bind,
        local_port,
        remote_host,
        remote_port,
    })
}

fn is_ssh_program(token: &str) -> bool {
    token == "ssh"
        || Path::new(token)
            .file_name()
            .is_some_and(|name| name == "ssh")
}

fn parse_option(
    tokens: &[String],
    index: &mut usize,
    token: &str,
    options: &mut ParsedOptions,
) -> Result<(), ImportError> {
    match token {
        "-N" | "-f" | "-T" | "-n" | "-v" | "-vv" | "-vvv" => return Ok(()),
        _ if token.starts_with("-o") => {
            return Err(ImportError::new(
                "Флаг -o не поддерживается. Перенесите опцию в ~/.ssh/config и перезапустите сервис.",
            ));
        }
        "-R" => {
            return Err(ImportError::new(
                "Флаг -R не поддерживается: сервис управляет только локальными пробросами.",
            ));
        }
        "-D" => {
            return Err(ImportError::new(
                "Флаг -D не поддерживается: сервис управляет только локальными пробросами.",
            ));
        }
        _ if token.starts_with("-J") => {
            return Err(ImportError::new(
                "Флаг -J не поддерживается. Настройте ProxyJump в ~/.ssh/config и перезапустите сервис.",
            ));
        }
        _ => {}
    }

    if token == "-L" || token.starts_with("-L") {
        if options.forward.is_some() {
            return Err(ImportError::new(
                "Поддерживается только один -L на команду.",
            ));
        }
        let inline = (token != "-L").then(|| &token[2..]);
        options.forward = Some(take_value(tokens, index, inline, "-L")?);
        return Ok(());
    }

    if token == "-p" || token.starts_with("-p") {
        if options.ssh_port.is_some() {
            return Err(ImportError::new("Флаг -p указан несколько раз."));
        }
        let inline = (token != "-p").then(|| &token[2..]);
        let value = take_value(tokens, index, inline, "-p")?;
        options.ssh_port = Some(parse_port(&value, "SSH-порт")?);
        return Ok(());
    }

    if token == "-l" || token.starts_with("-l") {
        if options.ssh_user.is_some() {
            return Err(ImportError::new("Флаг -l указан несколько раз."));
        }
        let inline = (token != "-l").then(|| &token[2..]);
        let value = take_value(tokens, index, inline, "-l")?;
        validate_user(&value)?;
        options.ssh_user = Some(value);
        return Ok(());
    }

    if token == "-i" || token.starts_with("-i") {
        if options.identity_file.is_some() {
            return Err(ImportError::new("Флаг -i указан несколько раз."));
        }
        let inline = (token != "-i").then(|| &token[2..]);
        let value = take_value(tokens, index, inline, "-i")?;
        if value.is_empty() {
            return Err(ImportError::new("Укажите путь к ключу после -i."));
        }
        if value.starts_with('-') {
            return Err(ImportError::new("Путь к ключу не должен начинаться с «-»."));
        }
        if value.chars().any(char::is_control) {
            return Err(ImportError::new(
                "Путь к ключу содержит управляющие символы.",
            ));
        }
        options.identity_file = Some(value);
        return Ok(());
    }

    Err(ImportError::new(format!("Флаг {token} не поддерживается.")))
}

fn take_value(
    tokens: &[String],
    index: &mut usize,
    inline: Option<&str>,
    flag: &str,
) -> Result<String, ImportError> {
    if let Some(value) = inline {
        if value.is_empty() {
            return Err(ImportError::new(format!("Укажите значение после {flag}.")));
        }
        return Ok(value.to_string());
    }

    *index += 1;
    tokens
        .get(*index)
        .cloned()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ImportError::new(format!("Укажите значение после {flag}.")))
}

fn parse_host(
    token: &str,
    explicit_user: Option<&str>,
) -> Result<(String, Option<String>), ImportError> {
    if token.starts_with("ssh://") {
        return Err(ImportError::new(
            "SSH URI не поддерживается; используйте host или user@host.",
        ));
    }

    let (host_user, raw_host) = match token.split_once('@') {
        Some((user, host)) => {
            if host.contains('@') {
                return Err(ImportError::new(
                    "Хост должен содержать не больше одного символа @.",
                ));
            }
            if user.is_empty() || host.is_empty() {
                return Err(ImportError::new(
                    "Укажите пользователя и хост в формате user@host.",
                ));
            }
            (Some(user.to_string()), host)
        }
        None => (None, token),
    };

    if let (Some(explicit), Some(from_host)) = (explicit_user, host_user.as_deref())
        && explicit != from_host
    {
        return Err(ImportError::new(
            "Пользователь в -l не совпадает с пользователем в user@host.",
        ));
    }

    let ssh_user = explicit_user.map(str::to_string).or(host_user);
    if let Some(user) = &ssh_user {
        validate_user(user)?;
    }

    let ssh_host = strip_ipv6_brackets(raw_host)?;
    validate_host(&ssh_host, "SSH-хост")?;

    Ok((ssh_host, ssh_user))
}

fn parse_forward_spec(spec: &str) -> Result<(String, u16, String, u16), ImportError> {
    if spec.is_empty() {
        return Err(ImportError::new("Укажите локальный проброс после -L."));
    }
    if spec.starts_with('/') || spec.contains(":/") {
        return Err(ImportError::new(
            "Unix-сокеты в -L не поддерживаются; используйте TCP-порты.",
        ));
    }

    let parts = split_forward_spec(spec)?;
    let (bind, local_port, remote_host, remote_port) = match parts.as_slice() {
        [local_port, remote_host, remote_port] => (
            "127.0.0.1".to_string(),
            local_port.clone(),
            remote_host.clone(),
            remote_port.clone(),
        ),
        [bind, local_port, remote_host, remote_port] => (
            bind.clone(),
            local_port.clone(),
            remote_host.clone(),
            remote_port.clone(),
        ),
        _ => {
            return Err(ImportError::new(
                "Не удалось разобрать -L: ожидается [bind:]port:host:hostport.",
            ));
        }
    };

    let local_bind = strip_ipv6_brackets(&bind)?;
    if local_bind.is_empty() {
        return Err(ImportError::new(
            "Укажите локальный адрес в -L. Пустой адрес в OpenSSH открывает доступ со всех интерфейсов.",
        ));
    }
    let remote_host = strip_ipv6_brackets(&remote_host)?;

    if remote_host.is_empty() {
        return Err(ImportError::new("Удалённый хост не указан в -L."));
    }
    if remote_host.contains('/') {
        return Err(ImportError::new(
            "Unix-сокеты в -L не поддерживаются; используйте TCP-порты.",
        ));
    }

    validate_host(&local_bind, "Локальный адрес")?;
    validate_host(&remote_host, "Удалённый хост")?;
    let local_port = parse_port(&local_port, "Локальный порт")?;
    let remote_port = parse_port(&remote_port, "Удалённый порт")?;

    Ok((local_bind, local_port, remote_host, remote_port))
}

fn split_forward_spec(spec: &str) -> Result<Vec<String>, ImportError> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut brackets = 0_u32;

    for character in spec.chars() {
        match character {
            '[' => {
                brackets += 1;
                current.push(character);
            }
            ']' => {
                if brackets == 0 {
                    return Err(ImportError::new(
                        "Некорректный IPv6-адрес в квадратных скобках.",
                    ));
                }
                brackets -= 1;
                current.push(character);
            }
            ':' if brackets == 0 => {
                parts.push(std::mem::take(&mut current));
            }
            _ => current.push(character),
        }
    }

    if brackets != 0 {
        return Err(ImportError::new(
            "Некорректный IPv6-адрес в квадратных скобках.",
        ));
    }
    parts.push(current);
    Ok(parts)
}

fn strip_ipv6_brackets(value: &str) -> Result<String, ImportError> {
    let starts = value.starts_with('[');
    let ends = value.ends_with(']');
    if starts != ends {
        return Err(ImportError::new(
            "Некорректный IPv6-адрес в квадратных скобках.",
        ));
    }
    if starts {
        Ok(value[1..value.len() - 1].to_string())
    } else {
        Ok(value.to_string())
    }
}

fn parse_port(raw: &str, label: &str) -> Result<u16, ImportError> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(ImportError::new(format!("{label} не указан.")));
    }

    match value.parse::<u16>() {
        Ok(0) | Err(_) => Err(ImportError::new("Порт должен быть числом от 1 до 65535.")),
        Ok(port) => Ok(port),
    }
}

fn validate_host(value: &str, label: &str) -> Result<(), ImportError> {
    validate_plain_value(value, label)
}

fn validate_user(value: &str) -> Result<(), ImportError> {
    validate_plain_value(value, "SSH-пользователь")?;
    if value.contains('@') {
        return Err(ImportError::new(
            "SSH-пользователь не должен содержать символ @.",
        ));
    }
    Ok(())
}

fn validate_plain_value(value: &str, label: &str) -> Result<(), ImportError> {
    if value.is_empty() {
        return Err(ImportError::new(format!("{label} не указан.")));
    }
    if value.starts_with('-') {
        return Err(ImportError::new(format!(
            "{label} не должен начинаться с «-»."
        )));
    }
    if value
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(ImportError::new(format!(
            "{label} не должен содержать пробелы или управляющие символы."
        )));
    }
    if value.chars().count() > 253 {
        return Err(ImportError::new(format!("{label} слишком длинный.")));
    }
    Ok(())
}

fn generated_name(host: &str, port: u16) -> String {
    let suffix = format!(":{port}");
    let space = 80 - suffix.len();
    if host.contains(':') {
        let space = space - 2;
        format!("[{host:.space$}]{suffix}")
    } else {
        format!("{host:.space$}{suffix}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quote {
    None,
    Single,
    Double,
}

fn tokenize(input: &str) -> Result<Vec<String>, ImportError> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut quote = Quote::None;
    let mut characters = input.chars();

    while let Some(character) = characters.next() {
        if character == '\\' && quote != Quote::Single {
            let escaped = characters
                .next()
                .ok_or_else(|| ImportError::new("Команда заканчивается символом экранирования."))?;
            // A continuation contributes neither a character nor a word.
            match escaped {
                '\n' => continue,
                '\r' if characters.as_str().starts_with('\n') => {
                    characters.next();
                    continue;
                }
                '$' | '`' | '"' | '\\' => {}
                _ if quote == Quote::Double => current.push('\\'),
                _ => {}
            }
            current.push(escaped);
            started = true;
            continue;
        }
        match quote {
            Quote::None => match character {
                '\'' => {
                    quote = Quote::Single;
                    started = true;
                }
                '"' => {
                    quote = Quote::Double;
                    started = true;
                }
                value if value.is_whitespace() => {
                    if started {
                        tokens.push(std::mem::take(&mut current));
                        started = false;
                    }
                }
                value => {
                    current.push(value);
                    started = true;
                }
            },
            Quote::Single => {
                if character == '\'' {
                    quote = Quote::None;
                } else {
                    current.push(character);
                }
            }
            Quote::Double => match character {
                '"' => quote = Quote::None,
                value => current.push(value),
            },
        }
    }

    if quote != Quote::None {
        return Err(ImportError::new("Незакрытая кавычка в команде."));
    }
    if started {
        tokens.push(current);
    }

    Ok(tokens)
}

#[cfg(test)]
mod tests {
    use super::parse_ssh_command;

    #[test]
    fn parses_the_reference_command() {
        let parsed = parse_ssh_command("ssh -L 18080:127.0.0.1:18080 demo.user@demo-2").unwrap();

        assert_eq!(parsed.name, "demo-2:18080");
        assert_eq!(parsed.ssh_host, "demo-2");
        assert_eq!(parsed.ssh_user.as_deref(), Some("demo.user"));
        assert_eq!(parsed.ssh_port, None);
        assert_eq!(parsed.identity_file, None);
        assert_eq!(parsed.local_bind, "127.0.0.1");
        assert_eq!(parsed.local_port, 18080);
        assert_eq!(parsed.remote_host, "127.0.0.1");
        assert_eq!(parsed.remote_port, 18080);
    }

    #[test]
    fn accepts_command_without_ssh_prefix() {
        let parsed = parse_ssh_command("-L 8080:localhost:80 host").unwrap();

        assert_eq!(parsed.ssh_host, "host");
        assert_eq!(parsed.ssh_user, None);
        assert_eq!(parsed.local_bind, "127.0.0.1");
        assert_eq!(parsed.local_port, 8080);
        assert_eq!(parsed.remote_host, "localhost");
        assert_eq!(parsed.remote_port, 80);
    }

    #[test]
    fn accepts_ssh_path_prefix() {
        let parsed = parse_ssh_command("/usr/bin/ssh -L 8080:host:80 user@server").unwrap();

        assert_eq!(parsed.ssh_host, "server");
        assert_eq!(parsed.ssh_user.as_deref(), Some("user"));
    }

    #[test]
    fn parses_explicit_bind_address() {
        let parsed = parse_ssh_command("ssh -L 0.0.0.0:8080:host:80 host").unwrap();

        assert_eq!(parsed.local_bind, "0.0.0.0");
        assert_eq!(parsed.local_port, 8080);
        assert_eq!(parsed.remote_host, "host");
        assert_eq!(parsed.remote_port, 80);
    }

    #[test]
    fn parses_ipv6_with_brackets() {
        let parsed = parse_ssh_command("ssh -L [::1]:8080:[::1]:80 user@[::1]").unwrap();

        assert_eq!(parsed.local_bind, "::1");
        assert_eq!(parsed.remote_host, "::1");
        assert_eq!(parsed.ssh_host, "::1");
        assert_eq!(parsed.name, "[::1]:8080");
    }

    #[test]
    fn parses_attached_option_values() {
        let parsed =
            parse_ssh_command("ssh -L8080:host:80 -p2222 -luser -i~/.ssh/key user@host").unwrap();

        assert_eq!(parsed.local_port, 8080);
        assert_eq!(parsed.ssh_port, Some(2222));
        assert_eq!(parsed.ssh_user.as_deref(), Some("user"));
        assert_eq!(parsed.identity_file.as_deref(), Some("~/.ssh/key"));
        assert_eq!(parsed.ssh_host, "host");
    }

    #[test]
    fn accepts_option_terminator() {
        let parsed = parse_ssh_command("ssh -L 8080:host:80 -- host").unwrap();

        assert_eq!(parsed.ssh_host, "host");
    }

    #[test]
    fn ignores_safe_noop_flags() {
        let parsed = parse_ssh_command("ssh -N -f -T -n -v -vv -vvv -L 8080:host:80 host").unwrap();

        assert_eq!(parsed.local_port, 8080);
    }

    #[test]
    fn parses_quoted_and_escaped_identity_paths() {
        let quoted =
            parse_ssh_command("ssh -L 8080:host:80 -i \"/Users/me/My Keys/id_ed25519\" host")
                .unwrap();
        let escaped =
            parse_ssh_command("ssh -L 8080:host:80 -i /Users/me/My\\ Keys/id_ed25519 host")
                .unwrap();

        assert_eq!(
            quoted.identity_file.as_deref(),
            Some("/Users/me/My Keys/id_ed25519")
        );
        assert_eq!(
            escaped.identity_file.as_deref(),
            Some("/Users/me/My Keys/id_ed25519")
        );
    }

    #[test]
    fn joins_lf_and_crlf_continuations_without_adding_arguments() {
        for newline in ["\n", "\r\n"] {
            let join = format!("\\{newline}");
            let command = format!(
                "ssh {join}  -L 80{join}80:db:80 {join}  -i \"my {join}key\" user@ser{join}ver{join}"
            );
            let parsed = parse_ssh_command(&command).unwrap();
            assert_eq!(parsed.local_port, 8080);
            assert_eq!(parsed.identity_file.as_deref(), Some("my key"));
            assert_eq!(parsed.ssh_host, "server");
            assert_eq!(parsed.ssh_user.as_deref(), Some("user"));
            assert_error_contains(&join, "пуст");
            assert_error_contains(
                &format!("ssh -L 8080:db:80 -i 'my{join}key' host"),
                "управляющие символы",
            );
        }
    }

    #[test]
    fn double_quotes_preserve_non_shell_escapes_without_expansion() {
        let parsed = parse_ssh_command(
            r#"ssh -L 8080:db:80 -i "keys\dir\ name\\file\"\$\` $HOME $(literal)" host"#,
        )
        .unwrap();
        assert_eq!(
            parsed.identity_file.as_deref(),
            Some(r#"keys\dir\ name\file"$` $HOME $(literal)"#)
        );
    }

    #[test]
    fn escaped_backslash_does_not_continue_a_line() {
        let parsed = parse_ssh_command("ssh -L 8080:db:80 -i key\\\\\nhost").unwrap();
        assert_eq!(parsed.identity_file.as_deref(), Some("key\\"));
        assert_error_contains("ssh -L 8080:db:80 host\\", "экранирования");
    }

    #[test]
    fn rejects_empty_command() {
        assert_error_contains("", "пуст");
    }

    #[test]
    fn rejects_missing_forward() {
        assert_error_contains("ssh user@host", "-L");
    }

    #[test]
    fn rejects_multiple_forwards() {
        assert_error_contains("ssh -L 8080:host:80 -L 8081:host:81 host", "один -L");
    }

    #[test]
    fn rejects_missing_host() {
        assert_error_contains("ssh -L 8080:host:80", "хост");
    }

    #[test]
    fn rejects_multiple_hosts() {
        assert_error_contains("ssh -L 8080:host:80 first second", "один хост");
    }

    #[test]
    fn rejects_unknown_flags() {
        assert_error_contains("ssh -Z -L 8080:host:80 host", "-Z");
    }

    #[test]
    fn rejects_unsupported_options_with_guidance() {
        for option in ["-o Port=2222", "-oPort=2222", "-J jump", "-Jjump"] {
            let command = format!("ssh {option} -L 8080:host:80 host");
            assert_error_contains(&command, "~/.ssh/config");
            assert_error_contains(&command, "перезапустите сервис");
        }
        assert_error_contains("ssh -R 8080:host:80 host", "-R");
        assert_error_contains("ssh -D 1080 host", "-D");
    }

    #[test]
    fn rejects_unix_socket_forwards() {
        assert_error_contains("ssh -L /tmp/socket:host:80 host", "Unix");
        assert_error_contains("ssh -L 8080:/tmp/socket host", "Unix");
    }

    #[test]
    fn rejects_invalid_ports() {
        assert_error_contains("ssh -L 0:host:80 host", "Порт");
        assert_error_contains("ssh -L 65536:host:80 host", "Порт");
        assert_error_contains("ssh -L 8080:host:0 host", "Порт");
        assert_error_contains("ssh -L 8080:host:abc host", "Порт");
        assert_error_contains("ssh -p 0 -L 8080:host:80 host", "порт");
    }

    #[test]
    fn rejects_malformed_forward() {
        assert_error_contains("ssh -L 8080 host", "-L");
        assert_error_contains("ssh -L 8080:host host", "-L");
        assert_error_contains("ssh -L 8080::80 host", "Удалённый хост");
    }

    #[test]
    fn rejects_conflicting_users() {
        assert_error_contains("ssh -l alice bob@host -L 8080:host:80", "пользовател");

        let parsed = parse_ssh_command("ssh -l alice alice@host -L 8080:host:80").unwrap();
        assert_eq!(parsed.ssh_user.as_deref(), Some("alice"));
        assert_eq!(parsed.ssh_host, "host");
    }

    #[test]
    fn rejects_duplicate_options() {
        assert_error_contains("ssh -p 22 -p 2222 -L 8080:host:80 host", "несколько раз");
        assert_error_contains("ssh -i a -i b -L 8080:host:80 host", "несколько раз");
    }

    #[test]
    fn rejects_unterminated_quotes() {
        assert_error_contains("ssh -L 8080:host:80 -i \"broken host", "кавыч");
    }

    #[test]
    fn rejects_commands_longer_than_limit() {
        let mut command = String::from("ssh -L 8080:host:80 ");
        command.push_str(&"a".repeat(4096));

        assert_error_contains(&command, "4096");
    }

    #[test]
    fn uses_host_only_for_generated_name() {
        let parsed = parse_ssh_command("ssh -L 8080:host:80 alice@server").unwrap();

        assert_eq!(parsed.name, "server:8080");
    }

    fn assert_error_contains(input: &str, needle: &str) {
        let error = parse_ssh_command(input).expect_err(input);
        let message = error.to_string();
        assert!(
            message.to_lowercase().contains(&needle.to_lowercase()),
            "expected {message:?} to contain {needle:?}"
        );
    }
}
