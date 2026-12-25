//! Tunnel lifecycle: one supervisor task per running tunnel.
//!
//! The supervisor spawns `ssh -N -T` with `-D`, `-L` or `-R`, waits
//! (asynchronously) until the forward is up, runs periodic end-to-end probes
//! while connected, and reconnects with exponential backoff when ssh exits.
//!
//! Readiness: for `-D`/`-L` ssh listens locally, so we poll that port. For
//! `-R` nothing is local; ssh runs with `-v` and we wait for its
//! "remote forward success" debug line (other debug output is dropped).

use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

use crate::models::{ProbeResult, Tunnel, TunnelKind, TunnelState, TunnelView};
use crate::progress::{self, Progress};
use crate::{platform, probe, store, sysproxy};

const PORT_POLL: Duration = Duration::from_millis(300);
const PORT_CHECK_TIMEOUT: Duration = Duration::from_secs(1);
const PROBE_INTERVAL: Duration = Duration::from_secs(30);
const BACKOFF_BASE_MS: u64 = 1_000;
const BACKOFF_MAX_MS: u64 = 30_000;
const MAX_LOG_LINES: usize = 500;
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
/// While ssh has not come up yet, say so in the log this often…
const WAIT_NOTICE: Duration = Duration::from_secs(10);
/// …and give up (then retry) after this long. `ConnectTimeout` only covers
/// the TCP connect, not a hung ProxyCommand / jump host / handshake.
const CONNECT_DEADLINE: Duration = Duration::from_secs(45);
/// How long to wait for ssh's last stderr lines once it has exited.
const STDERR_DRAIN: Duration = Duration::from_secs(1);

pub const EVENT_CHANGED: &str = "tunnel-changed";
pub const EVENT_LOG: &str = "tunnel-log";

#[derive(Clone, Serialize)]
struct LogEvent<'a> {
    id: &'a str,
    line: &'a str,
}

#[derive(Default)]
struct Runtime {
    state: TunnelState,
    probe: Option<ProbeResult>,
    logs: VecDeque<String>,
    stop: Option<watch::Sender<bool>>,
    pid: Option<u32>,
    /// Remote forwards: the server address as this machine reaches it.
    public_host: Option<String>,
    /// Latest error / progress message, shown in the list.
    detail: Option<String>,
}

#[derive(Default)]
struct Inner {
    tunnels: Vec<Tunnel>,
    runtimes: HashMap<String, Runtime>,
}

pub struct Manager {
    app: Option<AppHandle>,
    ssh_program: String,
    inner: Mutex<Inner>,
    /// Bumped to make running tunnels reconnect right away.
    kick: watch::Sender<(u64, Kick)>,
}

/// Why running tunnels should reconnect right away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kick {
    /// The machine woke from sleep.
    Wake,
    /// This machine's address changed (another network).
    NetworkChanged,
    /// The network is back after an outage, on the same address.
    NetworkBack,
}

impl Kick {
    /// After a short outage on the same address a connected ssh may well
    /// have survived, so only waiting / connecting tunnels are hurried.
    fn restarts_connected(self) -> bool {
        self != Kick::NetworkBack
    }

    fn message(self) -> String {
        match self {
            Kick::Wake => tr!(
                "系统从睡眠中唤醒，立即重连",
                "The system woke from sleep, reconnecting now"
            ),
            Kick::NetworkChanged => tr!(
                "网络已变化，立即重连",
                "The network changed, reconnecting now"
            ),
            Kick::NetworkBack => tr!(
                "网络已恢复，立即重连",
                "The network is back, reconnecting now"
            ),
        }
    }
}

enum Event {
    Ready,
    Tick,
    Probe,
    Exited(std::io::Result<std::process::ExitStatus>),
    Stop,
    Kick(Kick),
}

enum Outcome {
    /// Stopped on request.
    Stopped,
    /// ssh exited or could not bind; retry if auto-reconnect is on.
    Failed,
    /// Cannot work at all (ssh missing); do not retry.
    Fatal,
    /// Restarted because of a [`Kick`]; reconnect without waiting.
    Kicked,
}

/// `socks_port`: where `ssh -D` listens, for the kinds that use it.
pub fn ssh_args(t: &Tunnel, socks_port: u16) -> Vec<String> {
    let mut args: Vec<String> = [
        "-N",
        "-T",
        // Verbose output tells how far a connection got (see `progress`);
        // it is parsed, not logged.
        "-v",
        "-o",
        "ExitOnForwardFailure=yes",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
        "-o",
        "ConnectTimeout=10",
        "-o",
        "BatchMode=yes",
        // Trust a server on first contact (instead of the interactive yes/no
        // prompt that BatchMode turns into a failure); a *changed* key is
        // still rejected.
        "-o",
        "StrictHostKeyChecking=accept-new",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let target = crate::probe::host_for_url(&t.target_host);
    match t.kind {
        TunnelKind::Socks | TunnelKind::Http => {
            args.extend(["-D".into(), format!("127.0.0.1:{socks_port}")])
        }
        TunnelKind::Local => args.extend([
            "-L".into(),
            format!("127.0.0.1:{}:{}:{}", t.port, target, t.remote_port),
        ]),
        TunnelKind::Remote => args.extend([
            "-R".into(),
            format!("0.0.0.0:{}:127.0.0.1:{}", t.remote_port, t.port),
        ]),
    }
    args.push(t.host.clone());
    args
}

fn progress_of(p: &Mutex<Progress>) -> std::sync::MutexGuard<'_, Progress> {
    p.lock().unwrap_or_else(|e| e.into_inner())
}

/// Human-readable forward description, also used in logs.
pub fn describe(t: &Tunnel) -> String {
    match t.kind {
        TunnelKind::Socks => tr!(
            "SOCKS5 代理 127.0.0.1:{}",
            "SOCKS5 proxy 127.0.0.1:{}",
            t.port
        ),
        TunnelKind::Http => tr!("HTTP 代理 127.0.0.1:{}", "HTTP proxy 127.0.0.1:{}", t.port),
        TunnelKind::Local => tr!(
            "127.0.0.1:{} → 服务器上的 {}:{}",
            "127.0.0.1:{} → {}:{} on the server",
            t.port,
            crate::probe::host_for_url(&t.target_host),
            t.remote_port
        ),
        TunnelKind::Remote => tr!(
            "服务器 0.0.0.0:{} → 本机 127.0.0.1:{}",
            "server 0.0.0.0:{} → local 127.0.0.1:{}",
            t.remote_port,
            t.port
        ),
    }
}

/// Extra advice for well-known ssh failures.
fn hint_for(line: &str) -> Option<String> {
    if line.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") {
        Some(tr!("提示：服务器主机密钥与 known_hosts 中的记录不一致（服务器重装过，或存在中间人攻击）。确认安全后执行 ssh-keygen -R <主机地址> 删除旧记录再重试。", "Hint: the server's host key does not match the one in known_hosts (the server was reinstalled, or someone is intercepting). Once you are sure it is safe, run ssh-keygen -R <host> to remove the old entry and try again."))
    } else if line.contains("The authenticity of host")
        || line.contains("Host key verification failed")
    {
        Some(tr!("提示：跳板机（ProxyJump / ProxyCommand）的主机密钥未能自动记录。请在终端里执行一次 ssh <跳板机> 并确认密钥，或在 ~/.ssh/config 的 Host * 下加上 StrictHostKeyChecking accept-new。", "Hint: the host key of a jump host (ProxyJump / ProxyCommand) could not be recorded automatically. Run ssh <jump host> once in a terminal and accept the key, or add StrictHostKeyChecking accept-new under Host * in ~/.ssh/config."))
    } else if line.contains("Permission denied (publickey") {
        Some(tr!("提示：需要配置密钥免密登录（例如 ssh-copy-id），本程序无法输入密码。", "Hint: set up key-based login (for example with ssh-copy-id); this app can't enter passwords."))
    } else if line.contains("remote port forwarding failed") {
        Some(tr!("提示：服务器上该端口已被占用，或 sshd 不允许端口转发（AllowTcpForwarding）。", "Hint: the port is already in use on the server, or sshd does not allow port forwarding (AllowTcpForwarding)."))
    } else {
        None
    }
}

/// Effective server address for an ssh_config alias (`ssh -G`), falling back
/// to the alias itself.
async fn resolve_hostname(ssh_program: &str, alias: &str) -> String {
    let mut cmd = Command::new(ssh_program);
    cmd.args(["-G", alias])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    platform::hide_console(&mut cmd);
    if let Ok(Ok(out)) = timeout(RESOLVE_TIMEOUT, cmd.output()).await {
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(host) = text
            .lines()
            .find_map(|l| l.strip_prefix("hostname "))
            .map(str::trim)
            .filter(|h| !h.is_empty())
        {
            return host.to_string();
        }
    }
    alias.to_string()
}

/// True if nothing listens on 127.0.0.1:<port>. std sets SO_REUSEADDR on Unix
/// (ignores TIME_WAIT, still fails on a live listener); on Windows a plain
/// bind fails on any existing listener.
pub fn port_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// A port nothing listens on right now, picked by the system.
fn unused_port() -> Option<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).ok()?;
    Some(listener.local_addr().ok()?.port())
}

/// Ends the task when the value goes away.
struct AbortOnDrop(tauri::async_runtime::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn port_open(port: u16) -> bool {
    // A refused connect takes ~2s on Windows; this runs off the UI thread and
    // is bounded by a timeout so the poll keeps its pace.
    matches!(
        timeout(PORT_CHECK_TIMEOUT, TcpStream::connect(("127.0.0.1", port))).await,
        Ok(Ok(_))
    )
}

fn backoff(attempts: u32) -> Duration {
    let ms = BACKOFF_BASE_MS.saturating_mul(1u64 << attempts.min(16));
    Duration::from_millis(ms.min(BACKOFF_MAX_MS))
}

async fn wait_stop(rx: &mut watch::Receiver<bool>) {
    // Also resolves if the sender is gone.
    let _ = rx.wait_for(|stop| *stop).await;
}

/// The next kick that applies to a tunnel; never if `enabled` is false
/// (auto-reconnect off).
async fn wait_kick(rx: &mut watch::Receiver<(u64, Kick)>, enabled: bool, connected: bool) -> Kick {
    loop {
        if !enabled || rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        let why = rx.borrow_and_update().1;
        if !connected || why.restarts_connected() {
            return why;
        }
    }
}

impl Manager {
    pub fn new(app: Option<AppHandle>, tunnels: Vec<Tunnel>) -> Arc<Self> {
        Self::with_program(app, tunnels, "ssh")
    }

    fn with_program(app: Option<AppHandle>, tunnels: Vec<Tunnel>, ssh: &str) -> Arc<Self> {
        let runtimes = tunnels
            .iter()
            .map(|t| (t.id.clone(), Runtime::default()))
            .collect();
        Arc::new(Self {
            app,
            ssh_program: ssh.to_string(),
            inner: Mutex::new(Inner { tunnels, runtimes }),
            kick: watch::channel((0, Kick::Wake)).0,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ---- queries --------------------------------------------------------
    pub fn views(&self) -> Vec<TunnelView> {
        let inner = self.lock();
        inner.tunnels.iter().map(|t| view_of(&inner, t)).collect()
    }

    pub fn logs(&self, id: &str) -> Vec<String> {
        self.lock()
            .runtimes
            .get(id)
            .map(|r| r.logs.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn connected_summary(&self) -> (usize, usize) {
        let inner = self.lock();
        let connected = inner
            .runtimes
            .values()
            .filter(|r| r.state == TunnelState::Connected)
            .count();
        (connected, inner.tunnels.len())
    }

    /// First port from `start` that no tunnel listens on and is free now.
    pub fn suggest_port(&self, start: u16) -> u16 {
        let inner = self.lock();
        let mut port = start.max(1);
        while port < u16::MAX
            && (inner
                .tunnels
                .iter()
                .any(|t| t.kind.listens_locally() && t.port == port)
                || !port_free(port))
        {
            port += 1;
        }
        port
    }

    /// Browser address for a port forward.
    pub async fn browser_url(&self, id: &str) -> Result<String, String> {
        let tunnel = self
            .tunnel(id)
            .ok_or_else(|| tr!("隧道不存在", "Tunnel not found"))?;
        match tunnel.kind {
            TunnelKind::Socks | TunnelKind::Http => Err(tr!(
                "代理没有可打开的网页地址",
                "A proxy has no web address to open"
            )),
            TunnelKind::Local => Ok(format!("http://127.0.0.1:{}/", tunnel.port)),
            TunnelKind::Remote => {
                let cached = self
                    .lock()
                    .runtimes
                    .get(id)
                    .and_then(|r| r.public_host.clone());
                let host = match cached {
                    Some(h) => h,
                    None => resolve_hostname(&self.ssh_program, &tunnel.host).await,
                };
                Ok(format!(
                    "http://{}:{}/",
                    crate::probe::host_for_url(&host),
                    tunnel.remote_port
                ))
            }
        }
    }

    fn tunnel(&self, id: &str) -> Option<Tunnel> {
        self.lock().tunnels.iter().find(|t| t.id == id).cloned()
    }

    // ---- editing --------------------------------------------------------
    pub fn upsert(&self, tunnel: Tunnel) -> Result<(), String> {
        let mut inner = self.lock();
        if let Some(err) = conflict(&inner.tunnels, &tunnel) {
            return Err(err);
        }
        match inner.tunnels.iter().position(|t| t.id == tunnel.id) {
            Some(i) => {
                if inner
                    .runtimes
                    .get(&tunnel.id)
                    .is_some_and(|r| r.state.active())
                {
                    return Err(tr!(
                        "编辑前请先停止该隧道。",
                        "Stop the tunnel before editing it."
                    ));
                }
                inner.tunnels[i] = tunnel;
            }
            None => {
                inner.runtimes.insert(tunnel.id.clone(), Runtime::default());
                inner.tunnels.push(tunnel);
            }
        }
        persist(&inner.tunnels)
    }

    pub fn remove(&self, id: &str) -> Result<(), String> {
        let mut inner = self.lock();
        if let Some(rt) = inner.runtimes.remove(id) {
            if let Some(stop) = rt.stop {
                let _ = stop.send(true);
            }
        }
        inner.tunnels.retain(|t| t.id != id);
        persist(&inner.tunnels)
    }

    // ---- control --------------------------------------------------------
    pub fn start(self: &Arc<Self>, id: &str) {
        let rx = {
            let mut inner = self.lock();
            let Some(rt) = inner.runtimes.get_mut(id) else {
                return;
            };
            if rt.state.active() {
                return;
            }
            let (tx, rx) = watch::channel(false);
            rt.stop = Some(tx);
            rx
        };
        let me = Arc::clone(self);
        let id = id.to_string();
        tauri::async_runtime::spawn(async move { me.supervise(id, rx).await });
    }

    pub fn stop(&self, id: &str) {
        let had_task = {
            let mut inner = self.lock();
            let Some(rt) = inner.runtimes.get_mut(id) else {
                return;
            };
            match rt.stop.take() {
                Some(tx) => tx.send(true).is_ok(),
                None => false,
            }
        };
        if !had_task {
            self.set_state(id, TunnelState::Stopped);
        }
    }

    /// Start the tunnels marked to connect when the app starts.
    pub fn start_auto(self: &Arc<Self>) {
        let ids: Vec<String> = {
            let inner = self.lock();
            inner
                .tunnels
                .iter()
                .filter(|t| t.auto_start)
                .map(|t| t.id.clone())
                .collect()
        };
        for id in ids {
            self.start(&id);
        }
    }

    /// Make running tunnels (with auto-reconnect) reconnect now.
    pub fn kick(&self, why: Kick) {
        self.kick.send_modify(|k| *k = (k.0 + 1, why));
    }

    /// Point the system proxy at a running SOCKS tunnel, or put the
    /// previous settings back. Blocking (runs system tools).
    pub fn set_system_proxy(&self, id: &str, on: bool) -> Result<(), String> {
        let previous = sysproxy::owner();
        if on {
            let port = {
                let inner = self.lock();
                let tunnel = inner.tunnels.iter().find(|t| t.id == id);
                let active = inner.runtimes.get(id).is_some_and(|r| r.state.active());
                match tunnel {
                    Some(t) if t.kind != TunnelKind::Socks => {
                        return Err(tr!(
                            "只有 SOCKS 代理可以设为系统代理",
                            "Only a SOCKS proxy can be the system proxy"
                        ))
                    }
                    Some(t) if active => t.port,
                    _ => return Err(tr!("请先连接该隧道", "Connect the tunnel first")),
                }
            };
            sysproxy::enable(id, port)?;
            self.log(
                id,
                &tr!(
                    "已将系统代理设为 SOCKS 127.0.0.1:{port}（停止隧道或退出时恢复原设置）",
                    "System proxy set to SOCKS 127.0.0.1:{port} (restored when the tunnel stops or the app quits)"
                ),
            );
            // It may have stopped meanwhile, and nothing would undo it.
            if !self
                .lock()
                .runtimes
                .get(id)
                .is_some_and(|r| r.state.active())
                && sysproxy::release(id)
            {
                self.log(id, &restored_proxy());
            }
        } else if previous.as_deref() == Some(id) {
            sysproxy::disable()?;
            self.log(id, &restored_proxy());
        }
        if let Some(prev) = previous.filter(|p| p != id) {
            self.emit_changed(&prev);
        }
        self.emit_changed(id);
        Ok(())
    }

    pub fn start_all(self: &Arc<Self>) {
        for id in self.ids() {
            self.start(&id);
        }
    }

    pub fn stop_all(&self) {
        for id in self.ids() {
            self.stop(&id);
        }
    }

    /// Synchronous last-resort cleanup when the app exits.
    pub fn kill_all_now(&self) {
        let mut inner = self.lock();
        for rt in inner.runtimes.values_mut() {
            if let Some(tx) = rt.stop.take() {
                let _ = tx.send(true);
            }
            if let Some(pid) = rt.pid.take() {
                platform::terminate_pid(pid);
            }
        }
        drop(inner);
        let _ = sysproxy::disable();
    }

    fn ids(&self) -> Vec<String> {
        self.lock().tunnels.iter().map(|t| t.id.clone()).collect()
    }

    // ---- supervisor -----------------------------------------------------
    async fn supervise(self: Arc<Self>, id: String, mut stop: watch::Receiver<bool>) {
        let mut attempts = 0u32;
        let mut kick = self.kick.subscribe();
        loop {
            let Some(tunnel) = self.tunnel(&id) else {
                return;
            };
            // A kick from before this attempt is already taken care of.
            kick.borrow_and_update();
            self.set_state(&id, TunnelState::Connecting);
            let outcome = if tunnel.kind.listens_locally() && !port_free(tunnel.port) {
                self.note(
                    &id,
                    &tr!("本地端口 {} 已被占用（可能是残留的 ssh 进程或其他程序）", "Local port {} is already in use (maybe a leftover ssh process or another program)",
                        tunnel.port
                    ),
                );
                Outcome::Failed
            } else {
                self.run_once(&tunnel, &mut stop, &mut kick, &mut attempts)
                    .await
            };
            match outcome {
                Outcome::Stopped => break,
                Outcome::Kicked => attempts = 0,
                Outcome::Fatal => {
                    self.finish(&id, TunnelState::Error);
                    return;
                }
                Outcome::Failed if !tunnel.auto_reconnect => {
                    self.finish(&id, TunnelState::Error);
                    return;
                }
                Outcome::Failed => {
                    let delay = backoff(attempts);
                    attempts += 1;
                    self.log(
                        &id,
                        &tr!("{}s 后自动重连…", "Reconnecting in {}s…", delay.as_secs()),
                    );
                    tokio::select! {
                        _ = sleep(delay) => {}
                        why = wait_kick(&mut kick, true, false) => {
                            self.log(&id, &why.message());
                            attempts = 0;
                        }
                        _ = wait_stop(&mut stop) => break,
                    }
                }
            }
        }
        self.finish(&id, TunnelState::Stopped);
    }

    async fn run_once(
        self: &Arc<Self>,
        tunnel: &Tunnel,
        stop: &mut watch::Receiver<bool>,
        kick: &mut watch::Receiver<(u64, Kick)>,
        attempts: &mut u32,
    ) -> Outcome {
        let id = tunnel.id.as_str();
        let target = resolve_hostname(&self.ssh_program, &tunnel.host).await;
        let progress = Arc::new(Mutex::new(Progress::new(&target)));
        if tunnel.kind == TunnelKind::Remote {
            if let Some(rt) = self.lock().runtimes.get_mut(id) {
                rt.public_host = Some(target);
            }
            if port_free(tunnel.port) {
                self.log(
                    id,
                    &tr!(
                        "注意：本机 127.0.0.1:{} 目前没有服务在监听",
                        "Note: nothing is listening on local 127.0.0.1:{} right now",
                        tunnel.port
                    ),
                );
            }
        }
        // Jump hosts don't get our accept-new; record new ones first.
        let log = {
            let me = Arc::clone(self);
            let id = id.to_string();
            move |line: String| me.log(&id, &line)
        };
        tokio::select! {
            () = crate::jumps::trust(&self.ssh_program, &tunnel.host, &log) => {}
            () = wait_stop(stop) => return Outcome::Stopped,
        }
        // An HTTP proxy is ours; ssh's SOCKS proxy behind it gets a port
        // nobody else needs to know.
        let socks_port = match tunnel.kind {
            TunnelKind::Http => match unused_port() {
                Some(port) => port,
                None => {
                    self.note(
                        id,
                        &tr!("找不到可用的本地端口", "No free local port to use"),
                    );
                    return Outcome::Failed;
                }
            },
            _ => tunnel.port,
        };
        let args = ssh_args(tunnel, socks_port);
        let mut cmd = Command::new(&self.ssh_program);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        platform::hide_console(&mut cmd);
        platform::prepare(&mut cmd);
        self.log(id, &format!("$ ssh {}", args.join(" ")));

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                self.note(
                    id,
                    &tr!(
                        "无法启动 ssh：请确认系统已安装 OpenSSH 客户端（{e}）",
                        "Could not start ssh. Make sure the OpenSSH client is installed ({e})"
                    ),
                );
                return Outcome::Fatal;
            }
        };
        // Dropped on every way out of this attempt, taking any ProxyJump /
        // ProxyCommand helpers down with ssh.
        let tree = platform::adopt(&child);
        self.set_pid(id, child.id());
        let (forwarded_tx, mut forwarded) = watch::channel(false);
        let mut stderr_done = None;
        if let Some(stderr) = child.stderr.take() {
            let me = Arc::clone(self);
            let id = id.to_string();
            let progress = Arc::clone(&progress);
            stderr_done = Some(tauri::async_runtime::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut buf = Vec::new();
                while matches!(reader.read_until(b'\n', &mut buf).await, Ok(n) if n > 0) {
                    let line = platform::decode(&buf);
                    let line = line.trim_end();
                    let version = progress_of(&progress).feed(line);
                    if let Some(version) = version {
                        me.log(&id, &version);
                    }
                    if line.starts_with("debug") {
                        if line.contains("remote forward success") {
                            let _ = forwarded_tx.send(true);
                        } else if line.contains("remote forward failure") {
                            me.note(&id, line.trim_start_matches("debug1: "));
                        }
                    } else if !line.trim().is_empty() && !progress::is_chatter(line) {
                        me.note(&id, line);
                        if let Some(hint) = hint_for(line) {
                            me.log(&id, &hint);
                        }
                    }
                    buf.clear();
                }
            }));
        }

        // Phase 1: wait for the forward to come up.
        let ready = async {
            if tunnel.kind.listens_locally() {
                loop {
                    sleep(PORT_POLL).await;
                    if port_open(socks_port).await {
                        break;
                    }
                }
            } else {
                let _ = forwarded.wait_for(|up| *up).await;
                // Sender dropped without success: ssh is exiting; let
                // child.wait() win the select.
                if !*forwarded.borrow() {
                    std::future::pending::<()>().await;
                }
            }
        };
        tokio::pin!(ready);
        let started = Instant::now();
        let event = loop {
            let event = tokio::select! {
                _ = &mut ready => Event::Ready,
                status = child.wait() => Event::Exited(status),
                _ = wait_stop(stop) => Event::Stop,
                why = wait_kick(kick, tunnel.auto_reconnect, false) => Event::Kick(why),
                _ = sleep(WAIT_NOTICE) => Event::Tick,
            };
            if !matches!(event, Event::Tick) {
                break event;
            }
            let waited = started.elapsed().as_secs();
            let (step, hint, last) = {
                let p = progress_of(&progress);
                (p.describe(), p.hint(), p.last_debug().to_string())
            };
            if started.elapsed() >= CONNECT_DEADLINE {
                self.note(
                    id,
                    &tr!(
                        "等待 {}s 仍未连上，卡在：{}。结束本次尝试",
                        "Still not connected after {}s, stuck at: {}. Giving up on this attempt",
                        waited,
                        step
                    ),
                );
                if let Some(hint) = hint {
                    self.log(id, &hint);
                }
                if !last.is_empty() {
                    self.log(id, &tr!("ssh 最后的输出：{}", "Last ssh output: {}", last));
                }
                let _ = self.kill(id, child, tree).await;
                return Outcome::Failed;
            }
            self.note(
                id,
                &tr!(
                    "仍在等待 ssh 建立连接…（已 {}s）当前：{}",
                    "Still waiting for ssh to connect… ({}s so far) now: {}",
                    waited,
                    step
                ),
            );
        };
        match event {
            Event::Exited(status) => {
                // Let the last lines (ssh's error) arrive first. A ProxyJump
                // helper may still hold the pipe open, hence the timeout.
                if let Some(done) = stderr_done {
                    let _ = timeout(STDERR_DRAIN, done).await;
                }
                // ssh's own error may be vague ("Connection reset"); say how
                // far it got.
                let (step, hint) = {
                    let p = progress_of(&progress);
                    (p.describe(), p.hint())
                };
                self.log(
                    id,
                    &tr!("断开前的进度：{}", "Progress before it ended: {}", step),
                );
                if let Some(hint) = hint {
                    self.log(id, &hint);
                }
                return self.exited(id, status);
            }
            Event::Stop => return self.kill(id, child, tree).await,
            Event::Kick(why) => return self.restart(id, why, child, tree).await,
            Event::Ready | Event::Probe | Event::Tick => {}
        }

        // Dropped, and with it the listener and its connections, on every
        // way out of this attempt.
        let _http = if tunnel.kind == TunnelKind::Http {
            match tokio::net::TcpListener::bind(("127.0.0.1", tunnel.port)).await {
                Ok(listener) => Some(AbortOnDrop(tauri::async_runtime::spawn(
                    crate::httpproxy::serve(listener, socks_port),
                ))),
                Err(e) => {
                    self.note(
                        id,
                        &tr!(
                            "无法监听本地端口 {}：{}",
                            "Could not listen on local port {}: {}",
                            tunnel.port,
                            e
                        ),
                    );
                    self.kill(id, child, tree).await;
                    return Outcome::Failed;
                }
            }
        } else {
            None
        };

        *attempts = 0;
        self.set_state(id, TunnelState::Connected);
        self.log(id, &tr!("已就绪：{}", "Ready: {}", describe(tunnel)));

        // Phase 2: connected; probe periodically until ssh exits or we stop.
        let mut ticker = tokio::time::interval(PROBE_INTERVAL);
        loop {
            let event = tokio::select! {
                _ = ticker.tick() => Event::Probe,
                status = child.wait() => Event::Exited(status),
                _ = wait_stop(stop) => Event::Stop,
                why = wait_kick(kick, tunnel.auto_reconnect, true) => Event::Kick(why),
            };
            match event {
                Event::Probe | Event::Ready | Event::Tick => self.spawn_probe(tunnel, socks_port),
                Event::Exited(status) => return self.exited(id, status),
                Event::Stop => return self.kill(id, child, tree).await,
                Event::Kick(why) => return self.restart(id, why, child, tree).await,
            }
        }
    }

    fn exited(&self, id: &str, status: std::io::Result<std::process::ExitStatus>) -> Outcome {
        self.set_pid(id, None);
        let code = match status {
            Ok(s) => s
                .code()
                .map_or_else(|| "signal".to_string(), |c| c.to_string()),
            Err(e) => e.to_string(),
        };
        let line = tr!("ssh 进程退出 (code={code})", "ssh exited (code={code})");
        self.log(id, &line);
        let mut inner = self.lock();
        if let Some(rt) = inner.runtimes.get_mut(id) {
            rt.detail.get_or_insert(line);
        }
        Outcome::Failed
    }

    async fn kill(&self, id: &str, mut child: Child, tree: platform::ProcTree) -> Outcome {
        tree.kill();
        let _ = child.kill().await;
        self.set_pid(id, None);
        Outcome::Stopped
    }

    async fn restart(
        &self,
        id: &str,
        why: Kick,
        child: Child,
        tree: platform::ProcTree,
    ) -> Outcome {
        self.log(id, &why.message());
        self.kill(id, child, tree).await;
        Outcome::Kicked
    }

    fn spawn_probe(self: &Arc<Self>, tunnel: &Tunnel, socks_port: u16) {
        let me = Arc::clone(self);
        let tunnel = tunnel.clone();
        tauri::async_runtime::spawn(async move {
            let id = tunnel.id.clone();
            let result = match tunnel.kind {
                TunnelKind::Socks | TunnelKind::Http => {
                    probe::run_probe(socks_port, &tunnel.probe_url, probe::PROBE_TIMEOUT).await
                }
                TunnelKind::Local => {
                    let target = format!(
                        "{}:{}",
                        probe::host_for_url(&tunnel.target_host),
                        tunnel.remote_port
                    );
                    probe::probe_local_forward(tunnel.port, &target).await
                }
                TunnelKind::Remote => {
                    let host = me
                        .lock()
                        .runtimes
                        .get(&id)
                        .and_then(|r| r.public_host.clone())
                        .unwrap_or_else(|| tunnel.host.clone());
                    probe::probe_remote_forward(tunnel.port, &host, tunnel.remote_port).await
                }
            };
            let changed = {
                let mut inner = me.lock();
                match inner.runtimes.get_mut(&id) {
                    Some(rt) if rt.state == TunnelState::Connected => {
                        let changed = rt.probe.as_ref().map(|p| p.ok) != Some(result.ok);
                        rt.probe = Some(result.clone());
                        changed
                    }
                    _ => return,
                }
            };
            if changed {
                let line = match (result.ok, result.latency_ms) {
                    (true, Some(ms)) => tr!("探测：通（{ms:.0}ms）", "Probe: up ({ms:.0}ms)"),
                    (true, None) => tr!("探测：通", "Probe: up"),
                    (false, _) => tr!("探测失败：{}", "Probe failed: {}", result.message),
                };
                me.log(&id, &line);
            }
            me.emit_changed(&id);
        });
    }

    // ---- state + events -------------------------------------------------
    fn finish(&self, id: &str, state: TunnelState) {
        if let Some(rt) = self.lock().runtimes.get_mut(id) {
            rt.stop = None;
            rt.pid = None;
        }
        if sysproxy::release(id) {
            self.log(id, &restored_proxy());
        }
        self.set_state(id, state);
    }

    fn set_pid(&self, id: &str, pid: Option<u32>) {
        if let Some(rt) = self.lock().runtimes.get_mut(id) {
            rt.pid = pid;
        }
    }

    fn set_state(&self, id: &str, state: TunnelState) {
        {
            let mut inner = self.lock();
            let Some(rt) = inner.runtimes.get_mut(id) else {
                return;
            };
            if rt.state == state {
                return;
            }
            rt.state = state;
            if state != TunnelState::Connected {
                rt.probe = None;
            }
            if matches!(state, TunnelState::Connected | TunnelState::Stopped) {
                rt.detail = None;
            }
        }
        self.emit_changed(id);
    }

    pub fn emit_changed(&self, id: &str) {
        let view = {
            let inner = self.lock();
            inner
                .tunnels
                .iter()
                .find(|t| t.id == id)
                .map(|t| view_of(&inner, t))
        };
        if let (Some(app), Some(view)) = (&self.app, view) {
            let _ = app.emit(EVENT_CHANGED, view);
            crate::update_tray_tooltip(app, self);
        }
    }

    /// Log a line and also show it next to the tunnel in the list.
    fn note(&self, id: &str, line: &str) {
        self.log(id, line);
        {
            let mut inner = self.lock();
            let Some(rt) = inner.runtimes.get_mut(id) else {
                return;
            };
            rt.detail = Some(line.to_string());
        }
        self.emit_changed(id);
    }

    fn log(&self, id: &str, line: &str) {
        let line = format!("[{}] {line}", chrono::Local::now().format("%H:%M:%S"));
        let line = line.as_str();
        {
            let mut inner = self.lock();
            let Some(rt) = inner.runtimes.get_mut(id) else {
                return;
            };
            rt.logs.push_back(line.to_string());
            while rt.logs.len() > MAX_LOG_LINES {
                rt.logs.pop_front();
            }
        }
        if let Some(app) = &self.app {
            let _ = app.emit(EVENT_LOG, LogEvent { id, line });
        }
    }
}

/// Another tunnel already using the port this one needs.
fn conflict(tunnels: &[Tunnel], tunnel: &Tunnel) -> Option<String> {
    let mut others = tunnels.iter().filter(|t| t.id != tunnel.id);
    if tunnel.kind.listens_locally() {
        others
            .find(|t| t.kind.listens_locally() && t.port == tunnel.port)
            .map(|o| {
                tr!(
                    "本地端口 {} 已被隧道「{}」使用",
                    "Local port {} is already used by tunnel \"{}\"",
                    tunnel.port,
                    o.name
                )
            })
    } else {
        others
            .find(|t| {
                t.kind == TunnelKind::Remote
                    && t.host == tunnel.host
                    && t.remote_port == tunnel.remote_port
            })
            .map(|o| {
                tr!(
                    "服务器端口 {} 已被隧道「{}」使用",
                    "Server port {} is already used by tunnel \"{}\"",
                    tunnel.remote_port,
                    o.name
                )
            })
    }
}

fn view_of(inner: &Inner, t: &Tunnel) -> TunnelView {
    let rt = inner.runtimes.get(&t.id);
    TunnelView {
        tunnel: t.clone(),
        state: rt.map(|r| r.state).unwrap_or_default(),
        probe: rt.and_then(|r| r.probe.clone()),
        detail: rt.and_then(|r| r.detail.clone()),
        system_proxy: sysproxy::owner().as_deref() == Some(t.id.as_str()),
    }
}

fn restored_proxy() -> String {
    tr!(
        "已恢复原来的系统代理设置",
        "Restored the previous system proxy settings"
    )
}

fn persist(tunnels: &[Tunnel]) -> Result<(), String> {
    store::save(tunnels).map_err(|e| tr!("保存配置失败：{e}", "Could not save settings: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff(0), Duration::from_secs(1));
        assert_eq!(backoff(3), Duration::from_secs(8));
        assert_eq!(backoff(10), Duration::from_secs(30));
        assert_eq!(backoff(100), Duration::from_secs(30));
    }

    #[test]
    fn detects_busy_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(!port_free(port));
        drop(listener);
        // Other tests running in parallel may briefly get the same port for
        // a connection of their own.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !port_free(port) {
            assert!(Instant::now() < deadline, "port {port} never freed");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn args_end_with_forward_and_host() {
        let t = Tunnel {
            name: "n".into(),
            host: "myhost".into(),
            kind: crate::models::TunnelKind::Socks,
            remote_port: 0,
            target_host: "127.0.0.1".into(),
            port: 1081,
            probe_url: String::new(),
            auto_reconnect: true,
            auto_start: false,
            id: "x".into(),
        };
        let args = ssh_args(&t, t.port);
        assert_eq!(&args[args.len() - 3..], ["-D", "127.0.0.1:1081", "myhost"]);
        assert!(args.contains(&"BatchMode=yes".to_string()));
        assert!(args.contains(&"StrictHostKeyChecking=accept-new".to_string()));

        // The HTTP proxy is ours; ssh listens on the port it is told.
        let http = Tunnel {
            kind: TunnelKind::Http,
            ..t.clone()
        };
        assert_eq!(ssh_args(&http, 40_123)[args.len() - 2], "127.0.0.1:40123");

        let local = Tunnel {
            kind: TunnelKind::Local,
            remote_port: 80,
            target_host: "192.168.1.10".into(),
            ..t.clone()
        };
        let args = ssh_args(&local, 0);
        assert_eq!(
            &args[args.len() - 3..],
            ["-L", "127.0.0.1:1081:192.168.1.10:80", "myhost"]
        );

        let remote = Tunnel {
            kind: TunnelKind::Remote,
            port: 3000,
            remote_port: 8080,
            ..t
        };
        let args = ssh_args(&remote, 0);
        assert_eq!(
            &args[args.len() - 3..],
            ["-R", "0.0.0.0:8080:127.0.0.1:3000", "myhost"]
        );
        assert!(args.contains(&"-v".to_string()));
    }

    #[test]
    fn port_conflicts_depend_on_kind() {
        let base = Tunnel {
            name: "a".into(),
            host: "h".into(),
            kind: TunnelKind::Socks,
            port: 45_001,
            remote_port: 0,
            target_host: "127.0.0.1".into(),
            probe_url: String::new(),
            auto_reconnect: true,
            auto_start: false,
            id: "a".into(),
        };
        let existing = [base.clone()];

        // A local forward on the same local port conflicts…
        let clash = Tunnel {
            kind: TunnelKind::Local,
            id: "b".into(),
            ..base.clone()
        };
        assert!(conflict(&existing, &clash).unwrap().contains("本地端口"));
        // …a remote forward only uses the local port as a target.
        let remote = Tunnel {
            kind: TunnelKind::Remote,
            remote_port: 8080,
            id: "c".into(),
            ..base.clone()
        };
        assert!(conflict(&existing, &remote).is_none());
        // Two remote forwards to the same server port conflict.
        let existing = [remote.clone()];
        let again = Tunnel {
            id: "d".into(),
            port: 4000,
            ..remote
        };
        assert!(conflict(&existing, &again).unwrap().contains("服务器端口"));
    }

    /// End-to-end supervisor test with a fake `ssh` that opens the SOCKS
    /// port after a short "authentication" delay.
    #[cfg(unix)]
    #[test]
    fn supervisor_lifecycle() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Instant;

        let dir = std::env::temp_dir().join(format!("ssh2socks-e2e-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("ssh");
        std::fs::write(
            &fake,
            "#!/usr/bin/env python3\n\
             import socket, sys, time\n\
             if '-G' in sys.argv:\n    print('user x'); print('hostname 127.0.0.1'); sys.exit(0)\n\
             if '-R' in sys.argv:\n\
             \x20   print('debug1: Connecting', file=sys.stderr, flush=True)\n\
             \x20   time.sleep(0.3)\n\
             \x20   print('debug1: remote forward success for: listen 0.0.0.0:1, connect 127.0.0.1:2', file=sys.stderr, flush=True)\n\
             \x20   time.sleep(3600)\n\
             import os, subprocess\n\
             helper = subprocess.Popen(['sleep', '3600'])\n\
             with open(os.path.join(os.path.dirname(sys.argv[0]), 'helpers'), 'a') as f: f.write(f'{helper.pid}\\n')\n\
             port = int(sys.argv[sys.argv.index('-D') + 1].split(':')[1])\n\
             print('fake ssh authenticating', file=sys.stderr, flush=True)\n\
             time.sleep(0.4)\n\
             s = socket.socket()\n\
             s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n\
             s.bind(('127.0.0.1', port))\n\
             s.listen(8)\n\
             while True:\n    s.accept()[0].close()\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let tunnel = Tunnel {
            name: "e2e".into(),
            host: "fake".into(),
            kind: crate::models::TunnelKind::Socks,
            remote_port: 0,
            target_host: "127.0.0.1".into(),
            port,
            probe_url: "http://127.0.0.1/".into(),
            auto_reconnect: true,
            auto_start: false,
            id: "e2e".into(),
        };
        let mgr = Manager::with_program(None, vec![tunnel], fake.to_str().unwrap());
        let state = || mgr.lock().runtimes["e2e"].state;
        let pid = || mgr.lock().runtimes["e2e"].pid;
        let logs = || mgr.logs("e2e").join("\n");
        let wait = |want: TunnelState, secs: u64| {
            let deadline = Instant::now() + Duration::from_secs(secs);
            while state() != want {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {want:?}:\n{}",
                    logs()
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        };

        // Every running ssh is recorded for a later launch's cleanup.
        crate::reaper::init(&dir);
        let run_file = dir.join("run").join(format!("{}.json", std::process::id()));
        let recorded = |pid: u32| {
            std::fs::read_to_string(&run_file)
                .unwrap()
                .contains(&format!("\"pid\":{pid},"))
        };

        // Start -> connected; stderr is captured.
        mgr.start("e2e");
        wait(TunnelState::Connected, 10);
        assert!(recorded(pid().unwrap()));
        assert!(logs().contains("fake ssh authenticating"));
        assert!(logs().contains("已就绪：SOCKS5 代理"));

        // ssh dies -> auto reconnect.
        let first = pid().expect("pid while connected");
        crate::platform::terminate_pid(first);
        wait(TunnelState::Connecting, 5);
        wait(TunnelState::Connected, 10);
        assert!(logs().contains("自动重连"));
        assert_ne!(pid(), Some(first));
        assert!(!recorded(first) && recorded(pid().unwrap()));
        let second = pid().unwrap();

        // Stop, then restart right away: the new process must survive.
        mgr.stop("e2e");
        wait(TunnelState::Stopped, 5);
        mgr.start("e2e");
        wait(TunnelState::Connected, 10);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(state(), TunnelState::Connected);
        let third = pid().unwrap();

        // Woke from sleep: reconnect at once, no backoff.
        mgr.kick(Kick::Wake);
        wait(TunnelState::Connecting, 5);
        wait(TunnelState::Connected, 10);
        assert!(logs().contains("系统从睡眠中唤醒，立即重连"));
        let fourth = pid().unwrap();
        assert_ne!(fourth, third);
        assert!(!recorded(third));
        // The network coming back leaves a working connection alone.
        mgr.kick(Kick::NetworkBack);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!((state(), pid()), (TunnelState::Connected, Some(fourth)));

        mgr.stop("e2e");
        wait(TunnelState::Stopped, 5);
        assert!(!recorded(second) && !recorded(third) && !recorded(fourth));

        // Helpers ssh started (like a ProxyJump `ssh -W`) die with it.
        let helpers = std::fs::read_to_string(dir.join("helpers")).unwrap();
        let helpers: Vec<i32> = helpers.lines().map(|l| l.parse().unwrap()).collect();
        assert!(helpers.len() >= 3, "{helpers:?}");
        let alive = |pid: i32| {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            let exists = unsafe { libc::kill(pid, 0) } == 0;
            exists && !stat.contains(") Z ")
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while helpers.iter().any(|&p| alive(p)) {
            assert!(
                Instant::now() < deadline,
                "helpers left running: {helpers:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        // Port taken by someone else -> reported, not mistaken for ssh.
        let blocker = std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
        mgr.start("e2e");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !logs().contains("已被占用") {
            assert!(
                Instant::now() < deadline,
                "no busy-port message:\n{}",
                logs()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(state(), TunnelState::Connecting);
        mgr.stop("e2e");
        wait(TunnelState::Stopped, 5);
        drop(blocker);

        // HTTP proxy: ours on the tunnel's port, ssh's SOCKS on another one;
        // it answers while connected and goes away with the tunnel.
        let http = Tunnel {
            name: "h".into(),
            host: "fake".into(),
            kind: TunnelKind::Http,
            port,
            remote_port: 0,
            target_host: "127.0.0.1".into(),
            probe_url: "http://127.0.0.1/".into(),
            auto_reconnect: false,
            auto_start: false,
            id: "h".into(),
        };
        let mgr = Manager::with_program(None, vec![http], fake.to_str().unwrap());
        let hstate = || mgr.lock().runtimes["h"].state;
        mgr.start("h");
        let deadline = Instant::now() + Duration::from_secs(10);
        while hstate() != TunnelState::Connected {
            assert!(Instant::now() < deadline, "{}", mgr.logs("h").join("\n"));
            std::thread::sleep(Duration::from_millis(50));
        }
        let hlogs = mgr.logs("h").join("\n");
        assert!(hlogs.contains("已就绪：HTTP 代理"), "{hlogs}");
        assert!(!hlogs.contains(&format!("-D 127.0.0.1:{port} ")), "{hlogs}");
        let ask = |request: &str| {
            use std::io::{Read, Write};
            let mut sock = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            sock.write_all(request.as_bytes()).unwrap();
            let mut reply = String::new();
            let _ = sock.read_to_string(&mut reply);
            reply
        };
        let direct = ask("GET / HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(direct.starts_with("HTTP/1.1 400 "), "{direct}");
        // The fake ssh hangs up on every SOCKS client.
        let through = ask("CONNECT example.com:443 HTTP/1.1\r\n\r\n");
        assert!(through.starts_with("HTTP/1.1 502 "), "{through}");
        mgr.stop("h");
        let deadline = Instant::now() + Duration::from_secs(5);
        while hstate() != TunnelState::Stopped || !port_free(port) {
            assert!(Instant::now() < deadline, "{}", mgr.logs("h").join("\n"));
            std::thread::sleep(Duration::from_millis(50));
        }

        // Remote forward: ready once ssh reports success; debug lines are
        // not logged, the resolved server address is used for the URL.
        let remote = Tunnel {
            name: "r".into(),
            host: "fake".into(),
            kind: TunnelKind::Remote,
            port,
            remote_port: 18080,
            target_host: "127.0.0.1".into(),
            probe_url: String::new(),
            auto_reconnect: false,
            auto_start: false,
            id: "r".into(),
        };
        let mgr = Manager::with_program(None, vec![remote], fake.to_str().unwrap());
        mgr.start("r");
        let deadline = Instant::now() + Duration::from_secs(10);
        while mgr.lock().runtimes["r"].state != TunnelState::Connected {
            assert!(Instant::now() < deadline, "{}", mgr.logs("r").join("\n"));
            std::thread::sleep(Duration::from_millis(50));
        }
        let rlogs = mgr.logs("r").join("\n");
        assert!(rlogs.contains("已就绪：服务器 0.0.0.0:18080"), "{rlogs}");
        assert!(!rlogs.contains("debug1"), "{rlogs}");
        let url = tauri::async_runtime::block_on(mgr.browser_url("r")).unwrap();
        assert_eq!(url, "http://127.0.0.1:18080/");
        mgr.stop("r");

        // Stopping is asynchronous and still rewrites the run file (the ssh
        // is being forgotten), so wait for it; a file written in the middle
        // of the removal makes that fail with "directory not empty".
        let deadline = Instant::now() + Duration::from_secs(5);
        while mgr.lock().runtimes["r"].state != TunnelState::Stopped {
            assert!(Instant::now() < deadline, "{}", mgr.logs("r").join("\n"));
            std::thread::sleep(Duration::from_millis(50));
        }
        while let Err(e) = std::fs::remove_dir_all(&dir) {
            assert!(Instant::now() < deadline, "{e}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A connection that dies mid-way says how far it got, and ssh's `-v`
    /// output itself stays out of the log.
    #[cfg(unix)]
    #[test]
    fn reports_progress_when_ssh_gives_up() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Instant;

        let dir = std::env::temp_dir().join(format!("ssh2socks-prog-{}", crate::models::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("ssh");
        std::fs::write(
            &fake,
            "#!/bin/sh\n\
             [ \"$1\" = -G ] && { echo 'hostname 10.76.0.73'; exit 0; }\n\
             cat >&2 <<'EOF'\n\
             OpenSSH_for_Windows_9.5p1, LibreSSL 3.8.2\n\
             debug1: Executing proxy command: exec ssh -v -W '[10.76.0.73]:22' gate\n\
             debug1: Connecting to 121.43.96.239 [121.43.96.239] port 22.\n\
             debug1: Connection established.\n\
             debug1: Authenticating to 121.43.96.239:22 as 'root'\n\
             debug1: expecting SSH2_MSG_KEX_ECDH_REPLY\n\
             client_loop: send disconnect: Connection reset\n\
             EOF\n\
             exit 255\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tunnel = Tunnel {
            name: "p".into(),
            host: "flabproxy".into(),
            kind: crate::models::TunnelKind::Socks,
            remote_port: 0,
            target_host: "127.0.0.1".into(),
            port: std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port(),
            probe_url: String::new(),
            auto_reconnect: false,
            auto_start: false,
            id: "p".into(),
        };
        let mgr = Manager::with_program(None, vec![tunnel], fake.to_str().unwrap());
        mgr.start("p");
        let logs = || mgr.logs("p").join("\n");
        let deadline = Instant::now() + Duration::from_secs(10);
        // The exit line comes last in that path.
        while !logs().contains("ssh 进程退出") {
            assert!(Instant::now() < deadline, "no progress line:\n{}", logs());
            std::thread::sleep(Duration::from_millis(50));
        }
        let logs = logs();
        assert!(
            logs.contains("断开前的进度：已向跳板机 121.43.96.239:22 发出密钥交换请求"),
            "{logs}"
        );
        assert!(logs.contains("OpenSSH_for_Windows_9.5p1"), "{logs}");
        assert!(logs.contains("Connection reset"), "{logs}");
        assert!(logs.contains("MTU"), "{logs}");
        assert!(!logs.contains("debug1"), "{logs}");
        mgr.stop("p");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
