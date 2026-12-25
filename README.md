# ssh2socks

English | [简体中文](README.zh-CN.md)

A small desktop app for SSH tunnels built on your `~/.ssh/config`: one click starts a SOCKS5 proxy (`ssh -D`), a local port forward (`ssh -L`) or a remote port forward (`ssh -R`). It can also edit your SSH config and manage your keys.
Written in Rust with Tauri v2. Installers and binaries are a few MB. Runs on Windows, macOS and Linux.

## Features

- Reads hosts from `~/.ssh/config`, including `Include` files, with search
- Four tunnel types:
  - **SOCKS5 proxy**: opens a SOCKS5 proxy on this machine; traffic leaves through the server
  - **HTTP proxy**: the same, as an HTTP proxy (`CONNECT` and plain `http://` requests), for programs that don't take a SOCKS proxy. The app listens on the port you choose and passes everything on to an `ssh -D` SOCKS5 proxy it starts on a private port
  - **Local forward**: maps a port on the server, or on the server's LAN, to `127.0.0.1:<port>` on this machine
  - **Remote forward**: publishes a local port on the server's `0.0.0.0:<port>` so others can reach it
  - Both forward types have an "Open" button that opens the http address in your browser
- New servers' host keys are trusted automatically on first connect (`StrictHostKeyChecking=accept-new`), so it never hangs on a yes/no prompt. A changed key for a known host is still refused, with a hint on how to fix it
- Jump hosts too: options on the command line don't reach the ssh started by ProxyJump / ProxyCommand, so before connecting the app looks each jump host up in known_hosts and, if it is new, connects to it once with accept-new to record its key. At startup it also adds `StrictHostKeyChecking accept-new` under `Host *` in `~/.ssh/config` (a new `Host *` section at the end if there is none). An existing value other than `ask` (e.g. `yes` or `no`) is left alone
- Start or stop tunnels one at a time, or all at once
- Reconnects automatically (exponential backoff from 1s to 30s), with `ServerAliveInterval` keepalives
- Reconnects right away after the computer wakes from sleep or moves to another network (the local address changes), instead of waiting for keepalives to time out. When the network comes back after an outage, tunnels that are waiting to retry go at once; a connection that survived is left alone
- **Autostart**: each tunnel can connect when the app starts, and "Launch at login" (top right, or the tray menu) starts the app in the tray when you log in. Only one copy runs: opening the app again shows the running window
- **Use a SOCKS proxy** (the "Use…" button):
  - Set it as the system proxy in one click. The current settings are saved first and put back when the tunnel stops, when the app quits, or on the next launch if it crashed. A setting someone else changed in the meantime is left as it is
  - Windows: WinINet settings (`socks=127.0.0.1:<port>`, used by Edge, Chrome and most apps). macOS: the SOCKS proxy of every enabled network service (`networksetup`). Linux: GNOME-based desktops (`gsettings`)
  - Copy ready-made settings for bash / zsh, PowerShell, cmd, git and curl (`socks5h://`, so host names are resolved on the server too)
  - An HTTP proxy has the same button with `http://127.0.0.1:<port>` settings (`http_proxy` / `https_proxy`); setting the system proxy is for SOCKS tunnels only
- Health check every 30 seconds:
  - SOCKS and HTTP proxy: fetches the probe URL through the proxy. An `http://` URL gets a full HTTP request; for `https://` a successful SOCKS CONNECT counts as up (no TLS handshake)
  - Local forward: checks whether a forwarded connection is dropped right away (which happens when the server can't reach the target)
  - Remote forward: checks that the local service is running, then connects to `server:port` from this machine
- Errors show up right away: every log line is timestamped, the list shows the latest error, and a connection that isn't up after 10 seconds is noted in the log. After 45 seconds the attempt is abandoned and retried
- Shows where a connection is stuck: the log names the step (TCP connect, SSH version exchange, key exchange, login, or reaching the target through the jump host), which host it is waiting on (jump host or server), and likely causes. Connections that fail also record how far they got, and the ssh version is logged
- **SSH config editor** ("SSH config" tab):
  - View, add, edit and delete hosts in `~/.ssh/config` (alias, hostname, user, port, identity file)
  - Connect directly, through a jump host (`ProxyJump`), or with a `ProxyCommand`. Templates cover a jump host, a SOCKS5 proxy, an HTTP proxy and ncat
  - Only the edited host's fields are changed. Comments, other options, `Include`/`Match` blocks and line endings are left as they are. The file is backed up to `config.ssh2socks.bak` before each save
  - New hosts are added at the end of the file, just before a trailing `Host *` / `Match all` section (ssh uses the first value it finds, so a host placed after `Host *` would lose the options `Host *` also sets)
  - "Test connection" checks that key-based login works. The config file can also be opened in your system editor
- **Key management** ("Keys" tab):
  - Lists `~/.ssh/*.pub` with type, SHA256 fingerprint and comment. View or copy a public key in one click
  - Generate key pairs: Ed25519 or RSA (2048 / 3072 / 4096), with your own file name and comment and an optional passphrase. `ssh-keygen` is not needed
  - Import existing key pairs from files or pasted text. OpenSSH format and RSA PEM (PKCS#1 / PKCS#8) are supported; encrypted private keys need their passphrase
  - Each import is checked step by step, and the result of each step is shown: parse the private key → decrypt it with the passphrase → match it to the public key → sign with the private key and verify with the public key → encrypt with the public key and decrypt with the private key (RSA uses OAEP; Ed25519 is mapped to X25519 for a key exchange)
  - No duplicates: saving is refused if the file name is taken, or if the same key (same fingerprint) already exists under another name. Existing files are never overwritten
  - Private keys are saved with mode `600` (Linux / macOS)
- English and Chinese interface, including error messages, logs and the tray menu. English by default; switch with the "EN / 中" button at the top right
- Light and dark themes: follow the system, or pick one with the theme button (◐ / ☀ / ☾) at the top right. Both choices are remembered
- Lives in the system tray; closing the window keeps tunnels running
- Each tunnel's ssh runs in its own Job Object (Windows) or process group (Linux / macOS). Stopping or retrying a tunnel also ends its `ProxyJump` / `ProxyCommand` helper processes, and everything is cleaned up on exit
- If the app itself is killed or crashes: on Windows the Job Object still ends every ssh; on Linux / macOS, `SIGTERM` / `SIGINT` / `SIGHUP` are handled like Quit, and on the next launch any ssh left behind is stopped. It is only stopped when its pid, exact start time, name and boot all match what was recorded, so an unrelated process that reused the pid is never touched

## Terminal UI

The same executable also manages the tunnels in a terminal, without a desktop:

```bash
ssh2socks tui        # terminal UI
ssh2socks --help
```

- The list shows each tunnel's state, what it forwards and the probe result; the log of the selected tunnel is below it
- `↑↓` select, `Enter` start / stop, `S` / `X` start all / stop all, `a` add, `e` edit, `d` delete, `p` use as the system proxy, `PgUp` / `PgDn` scroll the log, `l` switch language, `q` quit
- It shares `tunnels.json` with the window and behaves the same: auto reconnect, reconnect after sleep or a network change, jump host keys, `accept-new` under `Host *`, cleaning up leftover ssh processes
- The window and the terminal UI manage the same tunnels, so only one of them can run at a time; quitting the terminal UI (or closing the terminal, or `kill`) stops every tunnel
- SSH config and keys are still managed in the window only
- On Linux the file is still linked against `libwebkit2gtk-4.1` and friends: a machine without a desktop needs no display, but does need those libraries installed
- Windows: the release build is a GUI program, so `ssh2socks tui` opens a console window of its own. To stay in the current terminal, or over ssh (where no window can be opened), run `ssh2socks-tui` from the install folder; with the portable exe use `cmd /c "ssh2socks.exe tui --here"`
- macOS: the executable is inside the app bundle, `/Applications/ssh2socks.app/Contents/MacOS/ssh2socks tui`

## Requirements

- An OpenSSH client (`ssh` on PATH). Windows 10/11 include one by default
- **Key-based login**. Tunnels run with `BatchMode=yes`, so there is no password prompt. For passphrase-protected keys, add them to ssh-agent with `ssh-add` first
- Windows: the WebView2 runtime (bundled with Windows 11; the installer downloads it if needed)
- Linux: `libwebkit2gtk-4.1` and `libayatana-appindicator3` (the deb/rpm packages pull these in)

## Download

Get the artifacts of any build from [Actions](../../actions), or releases from [Releases](../../releases):

| Platform | Files |
| --- | --- |
| Windows | `*_x64-setup.exe` (NSIS installer), `*.msi`, `*_portable.exe` (single portable file) |
| macOS | `*_universal.dmg`, `*_macos_universal.app.zip` (Intel + Apple Silicon) |
| Linux (x64 and arm64) | `*.AppImage`, `*.deb`, `*.rpm`, `*_linux_x64` / `*_linux_arm64` (plain binary) |

> The macOS build is not notarized. The first time, right-click the app → Open, or run `xattr -cr /Applications/ssh2socks.app`.

## Remote forwards

By default sshd only lets remote forwards listen on the server's `127.0.0.1`. To make them reachable from outside, set this in the server's `/etc/ssh/sshd_config`:

```
GatewayPorts clientspecified   # or yes
```

Restart sshd afterwards, and make sure the server's firewall or cloud security group allows the port.

## Settings file

Compatible with the old Python version. Stored at:

- Linux: `~/.config/ssh2socks/tunnels.json`
- macOS: `~/Library/Application Support/ssh2socks/tunnels.json`
- Windows: `%APPDATA%\ssh2socks\tunnels.json`

Language and theme are saved in `settings.json` in the same folder. While the system proxy points at a tunnel, the previous settings are kept in `sysproxy.json` there.

## Building

Requires stable Rust, Node.js 20+, and the [Tauri system dependencies](https://v2.tauri.app/start/prerequisites/).

```bash
npm ci
npx tauri dev      # run in development
npx tauri build    # package; output goes to src-tauri/target/release/bundle/
```

Tests and checks:

```bash
cd src-tauri
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## CI / releases

`.github/workflows/ci.yml`:

- Every push and PR: fmt, clippy and tests, then builds on Windows, macOS and Linux and uploads the artifacts
- Pushing a `v*` tag (e.g. `git tag v0.6.0 && git push origin v0.6.0`) also creates a GitHub Release with all installers attached

## License

Apache-2.0
