//! Legacy plist renderer; installation and cleanup live in `install`.
use crate::paths::{AppPaths, LAUNCH_AGENT_LABEL, LogDestination};

pub fn render_plist(paths: &AppPaths, port: u16) -> String {
    let binary = escape_xml(&paths.installed_binary.to_string_lossy());
    let log = match &paths.log {
        LogDestination::File(path) => escape_xml(&path.to_string_lossy()),
        LogDestination::Journald { .. } => unreachable!("launchd requires a file log destination"),
    };
    let label = escape_xml(LAUNCH_AGENT_LABEL);

    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{binary}</string>
        <string>serve</string>
        <string>--port</string>
        <string>{port}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ProcessType</key>
    <string>Background</string>
    <key>ThrottleInterval</key>
    <integer>10</integer>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#
    )
}

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::render_plist;
    use crate::paths::AppPaths;
    use std::path::Path;

    #[test]
    fn macos_plist_bytes_unchanged() {
        let paths = AppPaths::for_home(Path::new("/Users/test"));
        assert_eq!(
            render_plist(&paths, 8787).as_bytes(),
            include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/launchd/default.plist"
            ))
        );
    }

    #[test]
    fn renders_launch_agent_plist() {
        let paths = AppPaths::for_home(Path::new("/Users/test"));
        let plist = render_plist(&paths, 8787);
        assert!(plist.contains("dev.darkspire.ssh-port-forwarder"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
        assert!(plist.contains("<key>KeepAlive</key>"));
        assert!(plist.contains("<key>SuccessfulExit</key>"));
        assert!(plist.contains("<false/>"));
        assert!(plist.contains("<key>ProcessType</key>"));
        assert!(plist.contains("<string>Background</string>"));
        assert!(plist.contains("<key>ThrottleInterval</key>"));
        assert!(plist.contains("<integer>10</integer>"));
        assert!(plist.contains("<string>8787</string>"));
        assert!(plist.contains(
            "/Users/test/Library/Application Support/ssh-port-forwarder/bin/ssh-port-forwarder"
        ));
        assert!(plist.contains("/Users/test/Library/Logs/ssh-port-forwarder.log"));
    }

    #[test]
    fn escapes_xml_special_characters_in_paths() {
        let paths = AppPaths::for_home(Path::new("/Users/a&b<c>"));
        let plist = render_plist(&paths, 8787);
        assert!(plist.contains("a&amp;b&lt;c&gt;"));
        assert!(!plist.contains("a&b<c>"));
    }
}
