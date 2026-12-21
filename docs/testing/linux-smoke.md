# Linux native acceptance: Ubuntu 24.04

**Operator procedure.** The current [verification record](2026-11-10-linux-support-verification.md) has native acceptance **BLOCKED / NOT RUN**. Native acceptance is separate from GitHub Actions. Run on Ubuntu 24.04 with systemd >= 249, real login sessions/user manager, systemctl, busctl, systemd-analyze, OpenSSH client/server, Python 3, curl, util-linux (`flock`), iproute2 (`ss`) and Rust 1.88+.

## Safety and evidence

- Obtain explicit operator approval to provision **disposable** account `spf-acceptance` (examples assume account home `/home/spf-acceptance`) and the external fixtures below. Do not use a working account, SSH keys, VNC, or production services. This document does not authorize an agent to create accounts, change SSH/server configuration or linger, install tools, or start services.
- Application commands run only as that non-root account in a genuine login session, **not sudo/root or merely `su`**. Do not alter manager-global environment, `~/.ssh/config`, or real user keys. Each accepted run needs its own approved disposable infrastructure.
- Use a fresh checkout at the exact candidate commit in that account. Keep source/release binary and `~/spf-evidence` **outside** app roots, so uninstall cannot delete the CLI/evidence. Capture commands, exit statuses, stdout/stderr, timestamps, OS/Rust/systemd versions, MainPID and child PIDs, marker bytes, file hashes/modes, lock device/inodes, and GitHub Actions run URLs. Redact private material; never attach private keys.
- Stop on unexpected results; retain evidence and recovery snapshots. Expected failures below must be nonzero, with the specified reason, not any arbitrary error. A missing tool/bus/fixture is BLOCKED, never PASS. Do not remove lock files to recover.
- Reserve these unused loopback ports with `ss -ltnp` (choose alternatives consistently if occupied): sshd `22222`, marker `18080`, forwarded endpoint `18081`, UI `18787`, new UI `18788`, foreign listener `18789`. Do not use VNC or `nc -z`; prove payload forwarding with HTTP marker bytes.

## 1. Independent fixtures (operator, separate sessions)

The fixtures must survive **all** `spf-acceptance` sessions ending. Use separate administrator sessions/supervision, not children of that user's shell/user manager. Do not change the machine's existing sshd configuration or keys. If prerequisites or permissions are missing, stop and arrange approved provisioning separately.

First, as `spf-acceptance`, generate only the temporary client key (empty disposable `.ssh` is a prerequisite):

```sh
test "$(id -u)" -ne 0
umask 077
mkdir -p "$HOME/spf-fixture" "$HOME/spf-evidence" "$HOME/.ssh"
chmod 700 "$HOME/.ssh"
ssh-keygen -q -t ed25519 -N '' -f "$HOME/spf-fixture/client_ed25519"
```

Then, in an approved administrator session, prepare a separate root-owned fixture directory. Require it to be new, and require the disposable account to allow public-key login (a locked/unusable account is not an application failure):

```sh
test ! -e /run/spf-acceptance-fixture
install -d -m 0755 /run/spf-acceptance-fixture
ssh-keygen -q -t ed25519 -N '' -f /run/spf-acceptance-fixture/host_ed25519
install -m 0644 /home/spf-acceptance/spf-fixture/client_ed25519.pub /run/spf-acceptance-fixture/authorized_keys
cat > /run/spf-acceptance-fixture/sshd_config <<'EOF'
ListenAddress 127.0.0.1
Port 22222
HostKey /run/spf-acceptance-fixture/host_ed25519
PidFile /run/spf-acceptance-fixture/sshd.pid
AuthorizedKeysFile /run/spf-acceptance-fixture/authorized_keys
AllowUsers spf-acceptance
PermitRootLogin no
PubkeyAuthentication yes
AuthenticationMethods publickey
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM no
StrictModes yes
AllowTcpForwarding local
PermitOpen 127.0.0.1:18080
X11Forwarding no
AllowAgentForwarding no
LogLevel VERBOSE
EOF
/usr/sbin/sshd -t -f /run/spf-acceptance-fixture/sshd_config
```

Provision a trusted known_hosts entry from the **locally generated** host public key, not an unauthenticated scan. The target file must not already exist:

```sh
test ! -e /home/spf-acceptance/.ssh/known_hosts
awk '{print "[127.0.0.1]:22222 " $1 " " $2}' /run/spf-acceptance-fixture/host_ed25519.pub > /home/spf-acceptance/.ssh/known_hosts
chown spf-acceptance: /home/spf-acceptance/.ssh/known_hosts
chmod 0600 /home/spf-acceptance/.ssh/known_hosts
/usr/sbin/sshd -D -e -f /run/spf-acceptance-fixture/sshd_config
```

Leave that foreground sshd running in the independent operator session. Ubuntu's existing OpenSSH runtime prerequisites (including `/run/sshd`) must already be provisioned; do not improvise changes to production sshd.

In a second independent operator session start a loopback-only HTTP marker endpoint; this needs no application privileges:

```sh
python3 - <<'PY'
from http.server import BaseHTTPRequestHandler, HTTPServer
class Marker(BaseHTTPRequestHandler):
    def do_GET(self):
        body = b'spf-linux-acceptance-2026-11-10\n'
        self.send_response(200)
        self.send_header('Content-Type', 'text/plain')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)
HTTPServer(('127.0.0.1', 18080), Marker).serve_forever()
PY
```

As `spf-acceptance`, prove authentication and fixture payload first:

```sh
ssh -F /dev/null -o BatchMode=yes -o StrictHostKeyChecking=yes -o IdentitiesOnly=yes \
  -i "$HOME/spf-fixture/client_ed25519" -p 22222 spf-acceptance@127.0.0.1 true
curl --fail --silent --show-error --max-time 5 http://127.0.0.1:18080/
```

Expect exit 0 and the exact marker above. Do not continue if the fixture itself fails.

## 2. Native build, profile and install

In the disposable user's login session, with default XDG values (do not change the manager's environment):

```sh
unset XDG_CONFIG_HOME XDG_DATA_HOME XDG_STATE_HOME
cat /etc/os-release
uname -a
id
rustc --version --verbose
cargo --version
systemctl --version
systemd-analyze --version
busctl --version
git rev-parse HEAD
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
cargo test --locked --test systemd verify_rendered_units -- --ignored --exact
busctl --user --json=short get-property org.freedesktop.systemd1 \
  /org/freedesktop/systemd1 org.freedesktop.systemd1.Manager UnitPath
./target/release/ssh-port-forwarder install --port 18787
systemctl --user is-enabled ssh-port-forwarder.service
systemctl --user is-active ssh-port-forwarder.service
systemctl --user show ssh-port-forwarder.service -p MainPID -p Type -p NotifyAccess -p FragmentPath -p DropInPaths
busctl --user --json=short get-property org.freedesktop.systemd1 \
  /org/freedesktop/systemd1/unit/ssh_2dport_2dforwarder_2eservice \
  org.freedesktop.systemd1.Service ExecStartEx
curl --fail --silent --show-error --max-time 5 http://127.0.0.1:18787/healthz
```

All commands must succeed. UnitPath is JSON `{"type":"as","data":[...]}`. Check its order: `/home/spf-acceptance/.config/systemd/user.control`, runtime `systemd/user.control` and `systemd/transient`, then `/home/spf-acceptance/.config/systemd/user` as the first `systemd/user` entry (after any early generator). The runtime `systemd/user` and data search paths come later. A match only in runtime or data, or an ambiguous profile, must fail before stop. Temporary enablement (`enabled-runtime`) is unsupported and must likewise be rejected before stop.

Expect `enabled`, `active`, nonzero MainPID, `Type=notify`, `NotifyAccess=main`, the owned FragmentPath, no drop-ins. ExecStartEx must have type `a(sasasttttuii)`, one command, correct installed executable/argv (including all three explicit app roots and resolved SSH executable), and flags exactly `["no-env-expand"]`. The rendered unit uses `ExecStart=:`; legacy ExecStart alone does not prove expansion is disabled. `/healthz` must return `ok`, but that alone is not install acceptance.

## 3. Persist an enabled `-L` and prove payload

Open WebUI `http://127.0.0.1:18787` in the disposable session (or an explicitly approved browser connection). Use the existing UI and its CSRF protection, not an invented JSON API. Add and save:

| Field | Value |
| --- | --- |
| Name | `acceptance-marker` |
| SSH host / user / port | `127.0.0.1` / `spf-acceptance` / `22222` |
| Identity file | `/home/spf-acceptance/spf-fixture/client_ed25519` |
| Local bind / port | `127.0.0.1` / `18081` |
| Remote host / port | `127.0.0.1` / `18080` |
| Enabled | checked |

```sh
curl --fail --silent --show-error --max-time 5 http://127.0.0.1:18081/ > "$HOME/spf-evidence/marker-initial"
printf 'spf-linux-acceptance-2026-11-10\n' | cmp - "$HOME/spf-evidence/marker-initial"
python3 - <<'PY'
import json, pathlib
config = json.loads((pathlib.Path.home()/'.config/ssh-port-forwarder/config.json').read_text())
assert config['version'] == 1
assert any(t['name'] == 'acceptance-marker' and t['enabled'] for t in config['tunnels'])
PY
systemctl --user show --property=MainPID --value ssh-port-forwarder.service
pgrep -a -u "$(id -u)" -x ssh
```

Record payload and process IDs; a live ssh/status label is not proof of forwarding. Give a new connection a bounded wait (e.g. 15 seconds); record every retry/failure, do not retry indefinitely.

## 4. Reinstall, port change, foreign listener

Record MainPID and owned SSH child PIDs before **each** install; then:

```sh
./target/release/ssh-port-forwarder install --port 18787
curl --fail --silent --show-error --max-time 5 http://127.0.0.1:18081/
./target/release/ssh-port-forwarder install --port 18788
systemctl --user show --property=MainPID --value ssh-port-forwarder.service
pgrep -a -u "$(id -u)" -x ssh
ss -ltnp
curl --fail --silent --show-error --max-time 5 http://127.0.0.1:18788/healthz
curl --fail --silent --show-error --max-time 5 http://127.0.0.1:18081/
```

Require the same marker after both installs, new main/SSH processes, no surviving old owned SSH children (check recorded PIDs with `ps`, account for PID reuse), no listener on old UI port `18787`, and unchanged saved tunnel. No doubled SSH processes.

In another disposable shell start a deliberately foreign **healthy** HTTP listener on `18789` that responds `ok` even to `/healthz`:

```sh
python3 - <<'PY'
from http.server import BaseHTTPRequestHandler, HTTPServer
class Foreign(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'ok')
HTTPServer(('127.0.0.1', 18789), Foreign).serve_forever()
PY
```

Run `./target/release/ssh-port-forwarder install --port 18789`; require **nonzero**, a managed startup/bind/READY failure and **no success message** despite the foreign healthy response. Check journal and recovery result. When automatic recovery succeeds, require the prior `18788` service/marker again; if recovery fails, preserve its snapshot and follow [Recovery](#recovery), do not call the test PASS. Confirm the foreign process was not killed. Stop only that fixture with Ctrl-C and close its shell before the logout step.

## 5. Full logout/login, not merely closing one shell

The operator must arrange linger **disabled for this disposable account only**, with separate approval; the app never changes linger. Record `loginctl show-user spf-acceptance -p Linger -p Sessions -p State` from the independent administrator session. Require `Linger=no`; if it is yes, this gate is BLOCKED until the operator supplies an approved no-linger profile.

Save pre-logout MainPID/start time and marker outside app roots. Close **all** disposable user's GUI, tty, SSH, tmux/screen and auxiliary sessions, leaving independent fixtures alive. From the administrator session, use `loginctl list-sessions` and `loginctl show-user spf-acceptance -p Sessions -p State -p Linger` (or confirm the user object disappears) to prove zero remaining sessions. Allow the configured user-manager stop delay to expire, require `user@<uid>.service` inactive and old main/SSH PIDs gone. If manager persists, diagnose remaining sessions/linger/delay; do not substitute `systemctl --user restart` or claim logout acceptance.

Log in again normally as `spf-acceptance`, **without manually starting/installing the app**, return to the same checkout and restore only shell test variables if needed:

```sh
systemctl --user is-enabled ssh-port-forwarder.service
systemctl --user is-active ssh-port-forwarder.service
systemctl --user show ssh-port-forwarder.service -p MainPID -p ExecMainStartTimestamp
curl --fail --silent --show-error --max-time 5 http://127.0.0.1:18788/healthz
curl --fail --silent --show-error --max-time 5 http://127.0.0.1:18081/ > "$HOME/spf-evidence/marker-after-login"
printf 'spf-linux-acceptance-2026-11-10\n' | cmp - "$HOME/spf-evidence/marker-after-login"
```

Require new MainPID/start time and the exact payload through the **persisted enabled tunnel**. All login-cycle evidence, not just the final curl, belongs in the verification record.

## 6. Plain uninstall, foreground refusal, final purge

Prepare retention fixtures only in this disposable app profile. The backup below tests retention, not actual corrupt-file recovery:

```sh
umask 077
cp "$HOME/.config/ssh-port-forwarder/config.json" "$HOME/.config/ssh-port-forwarder/config.json.corrupt-acceptance"
printf 'RUST_LOG=ssh_port_forwarder=info\n' > "$HOME/.config/ssh-port-forwarder/environment"
printf 'keep-config-sibling\n' > "$HOME/.config/spf-sibling"
printf 'keep-data-sibling\n' > "$HOME/.local/share/spf-sibling"
printf 'keep-state-sibling\n' > "$HOME/.local/state/spf-sibling"
sha256sum "$HOME/.config/ssh-port-forwarder/"* "$HOME/.local/state/ssh-port-forwarder/ssh_config.sanitized" > "$HOME/spf-evidence/before-uninstall.sha256"
stat -c '%d:%i %a %n' "$HOME/.local/state/ssh-port-forwarder-control/"*.lock > "$HOME/spf-evidence/locks-before"
stat -c '%a %n' "$HOME/.config" "$HOME/.local/share" "$HOME/.local/state" "$HOME/.config/systemd/user" > "$HOME/spf-evidence/shared-modes-before"
./target/release/ssh-port-forwarder uninstall
sha256sum --check "$HOME/spf-evidence/before-uninstall.sha256"
test ! -e "$HOME/.config/systemd/user/ssh-port-forwarder.service"
test ! -e "$HOME/.local/share/ssh-port-forwarder/bin/ssh-port-forwarder"
ss -ltnp
pgrep -a -u "$(id -u)" -x ssh
```

Require hashes unchanged, unit/binary gone, no owned SSH (pgrep exit 1 is expected here), no listeners on `18788`/`18081`; the independent fixture ports remain. Record JSON/backup/environment/sanitized modes `0600`, app dirs `0700`, unit `0644` and binary `0755` **before** removal too.

Run the checkout's binary in the foreground in a second user shell:

```sh
./target/release/ssh-port-forwarder serve --port 18788
```

After readiness and marker success, capture app-file hashes again (the sanitized file may legitimately be regenerated at serve startup). In the first shell run `./target/release/ssh-port-forwarder uninstall --purge`; require **nonzero instance-lock refusal**, not a bus/profile error. All app-file hashes must remain unchanged from that post-start snapshot, the foreground process stays alive, and marker still passes. A different port/XDG/runtime must not bypass the per-UID lock; never unlink it.

Stop foreground with Ctrl-C, wait for its exit and no SSH/listeners, then:

```sh
./target/release/ssh-port-forwarder uninstall --purge
test ! -e "$HOME/.config/ssh-port-forwarder"
test ! -e "$HOME/.local/share/ssh-port-forwarder"
test ! -e "$HOME/.local/state/ssh-port-forwarder"
stat -c '%d:%i %a %n' "$HOME/.local/state/ssh-port-forwarder-control/"*.lock > "$HOME/spf-evidence/locks-after"
cmp "$HOME/spf-evidence/locks-before" "$HOME/spf-evidence/locks-after"
stat -c '%a %n' "$HOME/.config" "$HOME/.local/share" "$HOME/.local/state" "$HOME/.config/systemd/user" > "$HOME/spf-evidence/shared-modes-after"
cmp "$HOME/spf-evidence/shared-modes-before" "$HOME/spf-evidence/shared-modes-after"
cat "$HOME/.config/spf-sibling" "$HOME/.local/share/spf-sibling" "$HOME/.local/state/spf-sibling"
journalctl --user -u ssh-port-forwarder.service -n 30 --no-pager
```

Require all three app roots absent, sibling contents/permissions intact and control directory `0700`/both lock files `0600` with identical device/inodes. SSH fixture keys, known_hosts and original SSH config must be intact. Journald is not vacuumed by purge (historical visibility still depends on host retention). Preserve the evidence, not private keys. Application purge never removes control paths, shared parents or journald.

## 7. Custom XDG and mismatch gate

A shell-only config override is deliberately insufficient. After §6 purge, reinstall in the default profile and record unit/binary hashes, enabled/running state and MainPID. Do not save a tunnel: the empty configuration stays in memory until the first save, so check that `config.json` is absent.

```sh
./target/release/ssh-port-forwarder install --port 18788
test ! -e "$HOME/.config/ssh-port-forwarder/config.json"
sha256sum "$HOME/.config/systemd/user/ssh-port-forwarder.service" \
  "$HOME/.local/share/ssh-port-forwarder/bin/ssh-port-forwarder" > "$HOME/spf-evidence/before-mismatch.sha256"
systemctl --user show ssh-port-forwarder.service -p UnitFileState -p ActiveState -p MainPID
```

Choose an absolute, fresh `/home/spf-acceptance/spf-mismatch/config` whose `systemd/user` directory is **absent** from the actual manager UnitPath:

```sh
XDG_CONFIG_HOME=/home/spf-acceptance/spf-mismatch/config \
XDG_DATA_HOME=/home/spf-acceptance/spf-mismatch/data \
XDG_STATE_HOME=/home/spf-acceptance/spf-mismatch/state \
  ./target/release/ssh-port-forwarder install --port 18787
```

Require nonzero profile/ownership conflict **before** stopping/replacing the existing service. Compare MainPID/state with the recorded values and ensure no candidate binary/unit/recovery files appeared in the mismatch roots (permanent locks may already exist):

```sh
sha256sum --check "$HOME/spf-evidence/before-mismatch.sha256"
test ! -e "$HOME/.config/ssh-port-forwarder/config.json"
systemctl --user show ssh-port-forwarder.service -p UnitFileState -p ActiveState -p MainPID
```

Repeat with `uninstall --purge` under the mismatched environment and require the same preservation, including absence of JSON. Return to the default environment and uninstall/purge the test installation.

For the **positive custom-profile** gate, the operator must supply a *separate* disposable account/session whose user manager was already started with matching absolute custom `XDG_CONFIG_HOME` (and whose systemctl-client profile agrees). Do not use `systemctl --user set-environment`, import-environment, linger changes, symlink workarounds or daemon-reexec to manufacture compatibility inside this procedure. If no compatible manager profile is available, mark this sub-gate BLOCKED, not PASS.

Record its actual account home and three absolute XDG bases; verify the `<custom-config-base>/systemd/user.control` and `<custom-config-base>/systemd/user` pair in the order described in §2. Use those same environment values for install and uninstall; repeat §§2–6 with app roots `<custom-config-base>/ssh-port-forwarder`, `<custom-data-base>/ssh-port-forwarder`, `<custom-state-base>/ssh-port-forwarder`, unit `<custom-config-base>/systemd/user/ssh-port-forwarder.service`, adjusted disposable fixture credentials, and sibling sentinels under each custom base. Require exact marker after restart/login, pinned explicit roots, plain-uninstall retention and exact purge. Control locks must remain under **that account's home** `.local/state/ssh-port-forwarder-control`, never under custom state/runtime. Check that overriding XDG values in the app's EnvironmentFile cannot redirect the explicit serve roots; do not change its SSH/socket settings during the test.

## Recovery

Recovery snapshots are diagnostic evidence, not automatically replayable backups. Read the exact reported paths first:

```sh
cat '/home/spf-acceptance/.local/share/ssh-port-forwarder/recovery-EXAMPLE/metadata.json'
cat '/home/spf-acceptance/.local/share/ssh-port-forwarder/recovery-EXAMPLE/RECOVERY.txt'
systemctl --user status ssh-port-forwarder.service
journalctl --user -u ssh-port-forwarder.service -n 100 --no-pager
```

After confirming owned unit/FragmentPath/ExecStartEx, profile, safe paths and the original cause, an operator may use a **dedicated Bash shell** for the lock sequence below. On any failed command stop without restoring/deleting files; close that shell to release acquired descriptors. Never run the whole RECOVERY.txt as a script:

```bash
exec 9<>/home/spf-acceptance/.local/state/ssh-port-forwarder-control/maintenance.lock
flock --exclusive --nonblock 9
# Proceed only if the preceding command succeeded and ownership is confirmed.
systemctl --user stop ssh-port-forwarder.service
# Proceed only if stop succeeded.
exec 8<>/home/spf-acceptance/.local/state/ssh-port-forwarder-control/instance.lock
flock --exclusive --nonblock 8
# Busy means STOP; never kill a manual instance or unlink either lock.
systemctl --user disable ssh-port-forwarder.service
# While BOTH locks are held, revalidate paths and perform only this snapshot's
# reviewed install -m / absent-file operations from RECOVERY.txt. Not JSON/keys.
systemctl --user daemon-reload
# Restore previous enabled state exactly as metadata/RECOVERY.txt specifies.
flock --unlock 8
exec 8>&-
# Only if the previous service was running:
systemctl --user start ssh-port-forwarder.service
# Confirm READY/state, expected UI and marker; retain maintenance lock meanwhile.
# Only after verified recovery, archive evidence and remove this exact snapshot
# manually as approved; do not broadly remove recovery-* or app directories.
flock --unlock 9
exec 9>&-
```

If stop, ownership, exclusive lock, restore, reload or start cannot be confirmed, retain the snapshot and record the failed and unperformed steps. Do not claim restored service from restored bytes alone. The application will refuse further administrative commands while an orphan snapshot remains. Never alter global manager environment/linger to hide a recovery failure.

## 8. CI and closing the record

Record GitHub Actions results for the pull request and default-branch push using `.github/workflows/ci.yml`. Capture URLs, candidate SHAs, Rust/systemd versions and all command statuses for both Ubuntu and macOS, including the explicit renderer verification on Ubuntu. Track local workflow lint and native acceptance separately.

Maintainer separately configures required status checks in **Settings → Rules → Rulesets** and protects `main` against bypass push. Record evidence of those settings. No agent push/merge/server change is authorized by this document. Before merge, whole-branch review must close fixes, cleanup/lock invariants and native evidence, and confirm unchanged macOS plist/paths/JSON/VNC workaround. Live macOS LaunchAgent/VNC smoke remains NOT RUN until separately authorized on an appropriate disposable profile.

Append actual results to the dated verification record, with every unperformed item explicitly BLOCKED/NOT RUN. Operator cleanup of temporary sshd/HTTP/key/account fixtures is separate from application purge: stop only these fixture processes and dispose only their exact approved resources after evidence is collected. Never touch production SSH/VNC.
