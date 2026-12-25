//! Terminal UI (`ssh2socks tui`): the tunnel list, its logs and the tunnel
//! form, for machines without a desktop or for people who stay in a shell.
//!
//! It runs the same [`Manager`] as the window, in this process, without
//! starting Tauri. Nothing is pushed to it: the screen is redrawn from the
//! manager's state a few times a second.

use std::io::IsTerminal;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, Clear, Paragraph, Row, Table, TableState, Wrap};
use ratatui::{DefaultTerminal, Frame};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::models::{TunnelKind, TunnelState, TunnelView, DEFAULT_PROBE_URL};
use crate::ssh_config::HostEntry;
use crate::tunnel::{self, Manager};
use crate::{i18n, netwatch, platform, ssh_config, store, TunnelInput};

/// How often the screen catches up with the tunnels.
const REFRESH: Duration = Duration::from_millis(200);
/// How long a message stays in the status line.
const STATUS_TTL: Duration = Duration::from_secs(6);
const LOG_PAGE: usize = 10;
const LABEL_WIDTH: usize = 18;

/// Run the terminal UI until the user quits. Returns the exit code.
pub fn run() -> i32 {
    let shown = platform::open_console(std::env::args().any(|a| a == "--here"));
    let prefs = i18n::load_prefs();
    if !prefs.lang.is_empty() {
        i18n::set_english(prefs.lang == "en");
    }
    if !shown {
        platform::print_to_console(&tr!(
            "\nssh2socks: 这里没有桌面（SSH 会话），无法另开窗口。请运行同一目录下的 ssh2socks-tui，\n或者：cmd /c \"ssh2socks.exe tui --here\"\n",
            "\nssh2socks: no desktop here (an ssh session) to open a window on. Run ssh2socks-tui from the same folder,\nor: cmd /c \"ssh2socks.exe tui --here\"\n"
        ));
        return 2;
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        eprintln!(
            "ssh2socks: {}",
            tr!("tui 需要在终端里运行。", "tui needs a terminal.")
        );
        return 2;
    }
    if !crate::lock_instance() {
        eprintln!(
            "ssh2socks: {}",
            tr!(
                "ssh2socks 已经在运行（窗口或另一个终端界面），请先退出它。",
                "ssh2socks is already running (the window, or another terminal UI). Quit it first."
            )
        );
        return 1;
    }
    crate::housekeeping();
    let mgr = Manager::new(None, store::load());
    quit_on_signals(Arc::clone(&mgr));
    mgr.start_auto();
    netwatch::spawn(Arc::clone(&mgr));

    let result = ratatui::try_init().and_then(|mut terminal| {
        let result = App::new(Arc::clone(&mgr)).run(&mut terminal);
        ratatui::restore();
        result
    });
    mgr.kill_all_now();
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("ssh2socks: {e}");
            1
        }
    }
}

/// SIGTERM / SIGHUP (`kill`, the terminal was closed): stop the tunnels and
/// leave, like Quit. Done here rather than by the key loop, which cannot be
/// relied on once the terminal is gone (reading it then never returns).
#[cfg(unix)]
fn quit_on_signals(mgr: Arc<Manager>) {
    use tokio::signal::unix::{signal, SignalKind};
    tauri::async_runtime::spawn(async move {
        let (Ok(mut term), Ok(mut hup)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::hangup()),
        ) else {
            return;
        };
        tokio::select! {
            _ = term.recv() => {}
            _ = hup.recv() => {}
        }
        mgr.kill_all_now();
        ratatui::restore();
        std::process::exit(0);
    });
}

/// Windows: the console window was closed, or the user is logging off. The
/// process is ended right after the handler returns; the job objects take
/// ssh down either way, but the system proxy has to be put back here.
#[cfg(windows)]
fn quit_on_signals(mgr: Arc<Manager>) {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    static MANAGER: std::sync::OnceLock<Arc<Manager>> = std::sync::OnceLock::new();
    unsafe extern "system" fn on_close(_event: u32) -> windows_sys::core::BOOL {
        if let Some(mgr) = MANAGER.get() {
            mgr.kill_all_now();
        }
        // Not handled: let Windows end the process.
        0
    }
    let _ = MANAGER.set(mgr);
    unsafe {
        SetConsoleCtrlHandler(Some(on_close), 1);
    }
}

// ---- tunnel form ------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Name,
    Host,
    Kind,
    Port,
    TargetHost,
    RemotePort,
    ProbeUrl,
    AutoReconnect,
    AutoStart,
}

struct Form {
    id: Option<String>,
    name: String,
    host: String,
    kind: TunnelKind,
    port: String,
    target_host: String,
    remote_port: String,
    probe_url: String,
    auto_reconnect: bool,
    auto_start: bool,
    focus: Field,
    /// Hosts from `~/.ssh/config`, offered with ←/→.
    hosts: Vec<HostEntry>,
    error: Option<String>,
}

impl Form {
    fn new(port: u16, hosts: Vec<HostEntry>) -> Self {
        Self {
            id: None,
            name: String::new(),
            host: String::new(),
            kind: TunnelKind::Socks,
            port: port.to_string(),
            target_host: "127.0.0.1".into(),
            remote_port: String::new(),
            probe_url: DEFAULT_PROBE_URL.into(),
            auto_reconnect: true,
            auto_start: false,
            focus: Field::Name,
            hosts,
            error: None,
        }
    }

    fn edit(view: &TunnelView, hosts: Vec<HostEntry>) -> Self {
        let t = &view.tunnel;
        Self {
            id: Some(t.id.clone()),
            name: t.name.clone(),
            host: t.host.clone(),
            kind: t.kind,
            port: t.port.to_string(),
            target_host: t.target_host.clone(),
            remote_port: match t.remote_port {
                0 => String::new(),
                p => p.to_string(),
            },
            probe_url: t.probe_url.clone(),
            auto_reconnect: t.auto_reconnect,
            auto_start: t.auto_start,
            focus: Field::Name,
            hosts,
            error: None,
        }
    }

    /// The fields that apply to the chosen kind, in display order.
    fn fields(&self) -> Vec<Field> {
        let mut fields = vec![Field::Name, Field::Host, Field::Kind, Field::Port];
        match self.kind {
            TunnelKind::Socks | TunnelKind::Http => fields.push(Field::ProbeUrl),
            TunnelKind::Local => fields.extend([Field::TargetHost, Field::RemotePort]),
            TunnelKind::Remote => fields.push(Field::RemotePort),
        }
        fields.extend([Field::AutoReconnect, Field::AutoStart]);
        fields
    }

    fn label(&self, field: Field) -> String {
        match (field, self.kind) {
            (Field::Name, _) => tr!("名称", "Name"),
            (Field::Host, _) => tr!("SSH 主机", "SSH host"),
            (Field::Kind, _) => tr!("类型", "Type"),
            (Field::Port, TunnelKind::Remote) => tr!("本机服务端口", "Local service port"),
            (Field::Port, _) => tr!("本地端口", "Local port"),
            (Field::TargetHost, _) => tr!("目标地址", "Target address"),
            (Field::RemotePort, TunnelKind::Remote) => tr!("服务器端口", "Server port"),
            (Field::RemotePort, _) => tr!("目标端口", "Target port"),
            (Field::ProbeUrl, _) => tr!("探测地址", "Probe URL"),
            (Field::AutoReconnect, _) => tr!("断线自动重连", "Auto reconnect"),
            (Field::AutoStart, _) => tr!("启动时自动连接", "Connect at start"),
        }
    }

    /// The text being typed, for the fields that take text.
    fn text(&mut self, field: Field) -> Option<&mut String> {
        match field {
            Field::Name => Some(&mut self.name),
            Field::Host => Some(&mut self.host),
            Field::Port => Some(&mut self.port),
            Field::TargetHost => Some(&mut self.target_host),
            Field::RemotePort => Some(&mut self.remote_port),
            Field::ProbeUrl => Some(&mut self.probe_url),
            Field::Kind | Field::AutoReconnect | Field::AutoStart => None,
        }
    }

    fn value(&self, field: Field) -> String {
        let yes_no = |on: bool| {
            if on {
                tr!("[x] 是", "[x] yes")
            } else {
                tr!("[ ] 否", "[ ] no")
            }
        };
        match field {
            Field::Name => self.name.clone(),
            Field::Host => self.host.clone(),
            Field::Kind => format!("< {} >", kind_label(self.kind)),
            Field::Port => self.port.clone(),
            Field::TargetHost => self.target_host.clone(),
            Field::RemotePort => self.remote_port.clone(),
            Field::ProbeUrl => self.probe_url.clone(),
            Field::AutoReconnect => yes_no(self.auto_reconnect),
            Field::AutoStart => yes_no(self.auto_start),
        }
    }

    fn hint(&self) -> String {
        match self.focus {
            Field::Host if self.hosts.is_empty() => tr!(
                "~/.ssh/config 里没有主机，直接输入别名或 user@host",
                "No hosts in ~/.ssh/config: type an alias or user@host"
            ),
            Field::Host => tr!(
                "←/→ 从 ~/.ssh/config 的 {} 个主机中选择，或直接输入",
                "←/→ picks one of the {} hosts in ~/.ssh/config, or type one",
                self.hosts.len()
            ),
            Field::Kind => match self.kind {
                TunnelKind::Socks => tr!(
                    "←/→ 切换。本机开一个 SOCKS5 代理（ssh -D）",
                    "←/→ changes it. A SOCKS5 proxy on this machine (ssh -D)"
                ),
                TunnelKind::Http => tr!(
                    "←/→ 切换。本机开一个 HTTP 代理，背后是 ssh -D 的 SOCKS5",
                    "←/→ changes it. An HTTP proxy on this machine, in front of ssh -D's SOCKS5"
                ),
                TunnelKind::Local => tr!(
                    "←/→ 切换。把服务器一侧的端口映射到本机（ssh -L）",
                    "←/→ changes it. A port on the server side, mapped to this machine (ssh -L)"
                ),
                TunnelKind::Remote => tr!(
                    "←/→ 切换。把本机端口发布到服务器（ssh -R）",
                    "←/→ changes it. A port of this machine, published on the server (ssh -R)"
                ),
            },
            Field::AutoReconnect | Field::AutoStart => tr!("空格切换", "Space toggles it"),
            Field::ProbeUrl => tr!(
                "每 30 秒经代理访问一次，用来判断是否连通",
                "Fetched through the proxy every 30 seconds to tell whether it works"
            ),
            Field::TargetHost => tr!(
                "从服务器看到的地址：127.0.0.1 或它所在局域网里的机器",
                "As seen from the server: 127.0.0.1 or a machine on its network"
            ),
            _ => String::new(),
        }
    }

    fn step(&mut self, forward: bool) {
        let fields = self.fields();
        let at = fields.iter().position(|f| *f == self.focus).unwrap_or(0);
        let n = fields.len();
        self.focus = fields[if forward { at + 1 } else { at + n - 1 } % n];
    }

    /// ←/→ on a field with a fixed set of choices.
    fn cycle(&mut self, forward: bool) {
        match self.focus {
            Field::Kind => {
                const KINDS: [TunnelKind; 4] = [
                    TunnelKind::Socks,
                    TunnelKind::Http,
                    TunnelKind::Local,
                    TunnelKind::Remote,
                ];
                let at = KINDS.iter().position(|k| *k == self.kind).unwrap_or(0);
                self.kind = KINDS[if forward { at + 1 } else { at + 3 } % 4];
            }
            Field::Host if !self.hosts.is_empty() => {
                let n = self.hosts.len();
                let next = match self.hosts.iter().position(|h| h.alias == self.host) {
                    Some(at) => (if forward { at + 1 } else { at + n - 1 }) % n,
                    None if forward => 0,
                    None => n - 1,
                };
                self.host = self.hosts[next].alias.clone();
            }
            Field::AutoReconnect => self.auto_reconnect = !self.auto_reconnect,
            Field::AutoStart => self.auto_start = !self.auto_start,
            _ => {}
        }
    }

    fn type_char(&mut self, c: char) {
        let focus = self.focus;
        match focus {
            Field::AutoReconnect | Field::AutoStart | Field::Kind => {
                if c == ' ' {
                    self.cycle(true);
                }
            }
            Field::Port | Field::RemotePort => {
                if let Some(text) = self.text(focus) {
                    if c.is_ascii_digit() && text.len() < 5 {
                        text.push(c);
                    }
                }
            }
            _ => {
                if let Some(text) = self.text(focus) {
                    if !c.is_control() {
                        text.push(c);
                    }
                }
            }
        }
    }

    /// What the form holds, in the shape the window sends. A port that is
    /// not a number becomes 0, which the shared check rejects.
    fn input(&self) -> TunnelInput {
        let name = match self.name.trim() {
            "" => self.host.trim().to_string(),
            name => name.to_string(),
        };
        TunnelInput {
            id: self.id.clone(),
            name,
            host: self.host.clone(),
            kind: self.kind,
            port: self.port.parse().unwrap_or(0),
            remote_port: match self.kind {
                TunnelKind::Socks | TunnelKind::Http => 0,
                _ => self.remote_port.parse().unwrap_or(0),
            },
            target_host: self.target_host.clone(),
            probe_url: self.probe_url.clone(),
            auto_reconnect: self.auto_reconnect,
            auto_start: self.auto_start,
        }
    }
}

// ---- app ----------------------------------------------------------------------

enum Mode {
    List,
    Form(Box<Form>),
    ConfirmDelete { id: String, name: String },
    ConfirmQuit,
}

struct App {
    mgr: Arc<Manager>,
    views: Vec<TunnelView>,
    selected: usize,
    /// Log lines scrolled up from the newest.
    scroll: usize,
    mode: Mode,
    status: Option<(String, bool, Instant)>,
    quit: bool,
}

impl App {
    fn new(mgr: Arc<Manager>) -> Self {
        let views = mgr.views();
        Self {
            mgr,
            views,
            selected: 0,
            scroll: 0,
            mode: Mode::List,
            status: None,
            quit: false,
        }
    }

    fn run(mut self, terminal: &mut DefaultTerminal) -> std::io::Result<()> {
        while !self.quit {
            self.refresh();
            terminal.draw(|frame| self.draw(frame))?;
            if event::poll(REFRESH)? {
                if let Event::Key(key) = event::read()? {
                    if key.kind == KeyEventKind::Press {
                        self.on_key(key);
                    }
                }
            }
        }
        Ok(())
    }

    fn refresh(&mut self) {
        self.views = self.mgr.views();
        self.selected = self.selected.min(self.views.len().saturating_sub(1));
        if self
            .status
            .as_ref()
            .is_some_and(|(_, _, at)| at.elapsed() > STATUS_TTL)
        {
            self.status = None;
        }
    }

    fn current(&self) -> Option<&TunnelView> {
        self.views.get(self.selected)
    }

    fn say(&mut self, text: String) {
        self.status = Some((text, false, Instant::now()));
    }

    fn fail(&mut self, text: String) {
        self.status = Some((text, true, Instant::now()));
    }

    // ---- keys -------------------------------------------------------------

    fn on_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match std::mem::replace(&mut self.mode, Mode::List) {
            Mode::List => self.on_list_key(key.code, ctrl),
            Mode::Form(form) => self.on_form_key(form, key.code, ctrl),
            Mode::ConfirmDelete { id, name } => match key.code {
                KeyCode::Char('y' | 'Y') | KeyCode::Enter => match self.mgr.remove(&id) {
                    Ok(()) => self.say(tr!("已删除「{name}」", "Deleted \"{name}\"")),
                    Err(e) => self.fail(e),
                },
                _ => {}
            },
            Mode::ConfirmQuit => {
                if matches!(key.code, KeyCode::Char('y' | 'Y') | KeyCode::Enter) {
                    self.quit = true;
                }
            }
        }
    }

    fn on_list_key(&mut self, code: KeyCode, ctrl: bool) {
        let current = self.current().map(|v| (v.tunnel.id.clone(), v.state));
        match code {
            KeyCode::Char('c') if ctrl => self.ask_quit(),
            KeyCode::Char('q') | KeyCode::Esc => self.ask_quit(),
            KeyCode::Up | KeyCode::Char('k') => self.select(self.selected.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => self.select(self.selected + 1),
            KeyCode::Home | KeyCode::Char('g') => self.select(0),
            KeyCode::End | KeyCode::Char('G') => self.select(usize::MAX),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_add(LOG_PAGE),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(LOG_PAGE),
            KeyCode::Char('S') => self.mgr.start_all(),
            KeyCode::Char('X') => self.mgr.stop_all(),
            KeyCode::Char('a' | 'n') => {
                let port = self.mgr.suggest_port(1080);
                self.mode = Mode::Form(Box::new(Form::new(port, ssh_config::load_hosts())));
            }
            KeyCode::Char('l') => self.switch_language(),
            _ => {}
        }
        let Some((id, state)) = current else {
            return;
        };
        match code {
            KeyCode::Enter | KeyCode::Char(' ') if state.active() => self.mgr.stop(&id),
            KeyCode::Enter | KeyCode::Char(' ') => self.mgr.start(&id),
            KeyCode::Char('s') => self.mgr.start(&id),
            KeyCode::Char('x') => self.mgr.stop(&id),
            KeyCode::Char('e') if state.active() => self.fail(tr!(
                "编辑前请先停止该隧道。",
                "Stop the tunnel before editing it."
            )),
            KeyCode::Char('e') => {
                if let Some(view) = self.current() {
                    self.mode = Mode::Form(Box::new(Form::edit(view, ssh_config::load_hosts())));
                }
            }
            KeyCode::Char('d') | KeyCode::Delete => {
                if let Some(view) = self.current() {
                    self.mode = Mode::ConfirmDelete {
                        id,
                        name: view.tunnel.name.clone(),
                    };
                }
            }
            KeyCode::Char('p') => self.toggle_system_proxy(&id),
            _ => {}
        }
    }

    fn on_form_key(&mut self, mut form: Box<Form>, code: KeyCode, ctrl: bool) {
        match code {
            KeyCode::Esc => return,
            KeyCode::Char('c') if ctrl => return,
            KeyCode::Enter => {
                let saved = crate::check_tunnel(form.input()).and_then(|t| {
                    let name = t.name.clone();
                    self.mgr.upsert(t).map(|()| name)
                });
                match saved {
                    Ok(name) => {
                        self.views = self.mgr.views();
                        if form.id.is_none() {
                            self.select(usize::MAX);
                        }
                        self.say(tr!("已保存「{name}」", "Saved \"{name}\""));
                        return;
                    }
                    Err(e) => form.error = Some(e),
                }
            }
            KeyCode::Tab | KeyCode::Down => form.step(true),
            KeyCode::BackTab | KeyCode::Up => form.step(false),
            KeyCode::Left => form.cycle(false),
            KeyCode::Right => form.cycle(true),
            KeyCode::Backspace => {
                let focus = form.focus;
                if let Some(text) = form.text(focus) {
                    text.pop();
                }
            }
            KeyCode::Char('u') if ctrl => {
                let focus = form.focus;
                if let Some(text) = form.text(focus) {
                    text.clear();
                }
            }
            KeyCode::Char(c) if !ctrl => form.type_char(c),
            _ => {}
        }
        self.mode = Mode::Form(form);
    }

    fn select(&mut self, index: usize) {
        let index = index.min(self.views.len().saturating_sub(1));
        if index != self.selected {
            self.selected = index;
            self.scroll = 0;
        }
    }

    fn ask_quit(&mut self) {
        if self.views.iter().any(|v| v.state.active()) {
            self.mode = Mode::ConfirmQuit;
        } else {
            self.quit = true;
        }
    }

    fn switch_language(&mut self) {
        let english = !i18n::is_en();
        i18n::set_english(english);
        let mut prefs = i18n::load_prefs();
        prefs.lang = if english { "en" } else { "zh" }.into();
        if let Err(e) = i18n::save_prefs(&prefs) {
            self.fail(e);
        }
    }

    fn toggle_system_proxy(&mut self, id: &str) {
        let on = !self.current().is_some_and(|v| v.system_proxy);
        match self.mgr.set_system_proxy(id, on) {
            Ok(()) if on => self.say(tr!(
                "系统代理已指向这条隧道",
                "The system proxy now points at this tunnel"
            )),
            Ok(()) => self.say(tr!(
                "系统代理已恢复原设置",
                "The system proxy is back to its previous settings"
            )),
            Err(e) => self.fail(e),
        }
    }

    // ---- drawing ----------------------------------------------------------

    fn draw(&self, frame: &mut Frame) {
        let area = frame.area();
        let wanted = self.views.len() as u16 + 3;
        let table_height = wanted.min((area.height / 2).max(4));
        let [head, table, logs, status, keys] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(table_height),
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(2),
        ])
        .areas(area);

        let (connected, total) = self.mgr.connected_summary();
        frame.render_widget(
            Line::from(vec![
                Span::styled(
                    format!(" ssh2socks {} ", env!("CARGO_PKG_VERSION")),
                    Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED),
                ),
                Span::raw(tr!(
                    "  {connected}/{total} 已连接",
                    "  {connected}/{total} connected"
                )),
            ]),
            head,
        );
        self.draw_table(frame, table);
        self.draw_logs(frame, logs);
        if let Some((text, error, _)) = &self.status {
            let color = if *error { Color::Red } else { Color::Green };
            frame.render_widget(
                Line::styled(format!(" {text}"), Style::new().fg(color)),
                status,
            );
        }
        frame.render_widget(
            Paragraph::new(tr!(
                " ↑↓ 选择  Enter 启动/停止  S 全部启动  X 全部停止  a 新建  e 编辑  d 删除  p 系统代理  PgUp/PgDn 翻日志  l English  q 退出",
                " ↑↓ select  Enter start/stop  S start all  X stop all  a add  e edit  d delete  p system proxy  PgUp/PgDn logs  l 中文  q quit"
            ))
            .style(Style::new().fg(Color::DarkGray))
            .wrap(Wrap { trim: false }),
            keys,
        );

        match &self.mode {
            Mode::List => {}
            Mode::Form(form) => draw_form(frame, area, form),
            Mode::ConfirmDelete { name, .. } => confirm(
                frame,
                area,
                &tr!("删除隧道「{name}」？", "Delete the tunnel \"{name}\"?"),
            ),
            Mode::ConfirmQuit => {
                let n = self.views.iter().filter(|v| v.state.active()).count();
                confirm(
                    frame,
                    area,
                    &tr!(
                        "退出会停止正在运行的 {n} 条隧道。确定退出？",
                        "Quitting stops the {n} running tunnel(s). Quit?"
                    ),
                );
            }
        }
    }

    fn draw_table(&self, frame: &mut Frame, area: Rect) {
        let block = Block::bordered().title(tr!(" 隧道 ", " Tunnels "));
        if self.views.is_empty() {
            frame.render_widget(
                Paragraph::new(tr!(
                    "还没有隧道，按 a 新建一条。",
                    "No tunnels yet. Press a to add one."
                ))
                .block(block),
                area,
            );
            return;
        }
        let header = Row::new([
            tr!("状态", "State"),
            tr!("名称", "Name"),
            tr!("类型", "Type"),
            tr!("SSH 主机", "SSH host"),
            tr!("转发", "Forward"),
            tr!("探测", "Probe"),
            tr!("选项", "Options"),
        ])
        .style(Style::new().add_modifier(Modifier::BOLD));
        let rows = self.views.iter().map(|v| {
            let (state, color) = state_label(v.state);
            let probe = match &v.probe {
                None => Cell::from("-"),
                Some(p) if p.ok => Cell::from(match p.latency_ms {
                    Some(ms) => format!("{ms:.0}ms"),
                    None => tr!("通", "up"),
                })
                .style(Style::new().fg(Color::Green)),
                Some(_) => Cell::from(tr!("不通", "down")).style(Style::new().fg(Color::Red)),
            };
            let mut options = Vec::new();
            if v.tunnel.auto_start {
                options.push(tr!("自启", "auto"));
            }
            if v.system_proxy {
                options.push(tr!("系统代理", "sysproxy"));
            }
            Row::new([
                Cell::from(state).style(Style::new().fg(color)),
                Cell::from(v.tunnel.name.clone()),
                Cell::from(kind_label(v.tunnel.kind)),
                Cell::from(v.tunnel.host.clone()),
                Cell::from(tunnel::describe(&v.tunnel)),
                probe,
                Cell::from(options.join(" ")),
            ])
        });
        let table = Table::new(
            rows,
            [
                Constraint::Length(10),
                Constraint::Fill(2),
                Constraint::Length(8),
                Constraint::Fill(2),
                Constraint::Fill(4),
                Constraint::Length(8),
                Constraint::Length(13),
            ],
        )
        .header(header)
        .block(block)
        .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED));
        let mut state = TableState::default().with_selected(Some(self.selected));
        frame.render_stateful_widget(table, area, &mut state);
    }

    fn draw_logs(&self, frame: &mut Frame, area: Rect) {
        let Some(view) = self.current() else {
            frame.render_widget(Block::bordered().title(tr!(" 日志 ", " Log ")), area);
            return;
        };
        let block = Block::bordered().title(tr!(" 日志：{} ", " Log: {} ", view.tunnel.name));
        let inner = block.inner(area);
        let lines: Vec<String> = self
            .mgr
            .logs(&view.tunnel.id)
            .iter()
            .flat_map(|line| wrap(line, inner.width as usize))
            .collect();
        let height = inner.height as usize;
        let scroll = self.scroll.min(lines.len().saturating_sub(height));
        let end = lines.len() - scroll;
        let shown: Vec<Line> = lines[end.saturating_sub(height)..end]
            .iter()
            .map(|l| Line::raw(l.as_str()))
            .collect();
        let block = if scroll > 0 {
            block.title_bottom(tr!(" ↓ 还有 {scroll} 行 ", " ↓ {scroll} more line(s) "))
        } else {
            block
        };
        frame.render_widget(Paragraph::new(shown).block(block), area);
    }
}

fn draw_form(frame: &mut Frame, area: Rect, form: &Form) {
    let fields = form.fields();
    let title = if form.id.is_some() {
        tr!(" 编辑隧道 ", " Edit tunnel ")
    } else {
        tr!(" 新建隧道 ", " New tunnel ")
    };
    let popup = centered(area, 76, fields.len() as u16 + 7);
    let block = Block::bordered().title(title);
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);

    let mut lines = Vec::new();
    let mut cursor = None;
    for (row, field) in fields.iter().enumerate() {
        let focused = *field == form.focus;
        let label = form.label(*field);
        let pad = LABEL_WIDTH.saturating_sub(label.width());
        let value = form.value(*field);
        let prefix = format!(
            "{}{label}{} ",
            if focused { "> " } else { "  " },
            " ".repeat(pad)
        );
        if focused
            && matches!(
                field,
                Field::Name
                    | Field::Host
                    | Field::Port
                    | Field::TargetHost
                    | Field::RemotePort
                    | Field::ProbeUrl
            )
        {
            cursor = Some(Position::new(
                inner.x + (prefix.width() + value.width()) as u16,
                inner.y + 1 + row as u16,
            ));
        }
        let style = if focused {
            Style::new().add_modifier(Modifier::BOLD)
        } else {
            Style::new()
        };
        lines.push(Line::from(vec![
            Span::styled(prefix, style.fg(Color::Cyan)),
            Span::styled(value, style),
        ]));
    }
    let [body, hint, error, keys] = Layout::vertical([
        Constraint::Length(fields.len() as u16 + 2),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(inner);
    frame.render_widget(
        Paragraph::new(lines).block(Block::new().padding(ratatui::widgets::Padding::vertical(1))),
        body,
    );
    frame.render_widget(
        Line::styled(
            format!("  {}", form.hint()),
            Style::new().fg(Color::DarkGray),
        ),
        hint,
    );
    if let Some(e) = &form.error {
        frame.render_widget(
            Line::styled(format!("  {e}"), Style::new().fg(Color::Red)),
            error,
        );
    }
    frame.render_widget(
        Line::styled(
            tr!(
                "  Tab/↑↓ 换行  Enter 保存  Esc 取消  Ctrl-U 清空",
                "  Tab/↑↓ move  Enter save  Esc cancel  Ctrl-U clear"
            ),
            Style::new().fg(Color::DarkGray),
        ),
        keys,
    );
    if let Some(at) = cursor.filter(|at| inner.contains(*at)) {
        frame.set_cursor_position(at);
    }
}

fn confirm(frame: &mut Frame, area: Rect, question: &str) {
    let text = format!("{question}  (y/n)");
    let popup = centered(area, text.width() as u16 + 4, 3);
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(text)
            .centered()
            .block(Block::bordered().border_style(Style::new().fg(Color::Yellow))),
        popup,
    );
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

fn kind_label(kind: TunnelKind) -> String {
    match kind {
        TunnelKind::Socks => "SOCKS5".into(),
        TunnelKind::Http => "HTTP".into(),
        TunnelKind::Local => tr!("本地转发", "Local"),
        TunnelKind::Remote => tr!("远程转发", "Remote"),
    }
}

fn state_label(state: TunnelState) -> (String, Color) {
    match state {
        TunnelState::Stopped => (tr!("已停止", "stopped"), Color::DarkGray),
        TunnelState::Connecting => (tr!("连接中", "connecting"), Color::Yellow),
        TunnelState::Connected => (tr!("已连接", "connected"), Color::Green),
        TunnelState::Error => (tr!("出错", "error"), Color::Red),
    }
}

/// Break a line into pieces at most `width` columns wide (wide characters
/// count as two).
fn wrap(line: &str, width: usize) -> Vec<String> {
    let width = width.max(2);
    let mut pieces = vec![String::new()];
    let mut used = 0;
    for c in line.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > width {
            pieces.push(String::new());
            used = 0;
        }
        pieces.last_mut().expect("never empty").push(c);
        used += w;
    }
    pieces
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Tunnel;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn tunnel(name: &str, kind: TunnelKind) -> Tunnel {
        Tunnel {
            name: name.into(),
            host: "server".into(),
            kind,
            port: 1080,
            remote_port: 8080,
            target_host: "127.0.0.1".into(),
            probe_url: DEFAULT_PROBE_URL.into(),
            auto_reconnect: true,
            auto_start: true,
            id: name.into(),
        }
    }

    fn screen(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let mut text = String::new();
        for y in 0..height {
            for x in 0..width {
                text.push_str(buffer[(x, y)].symbol());
            }
            text.push('\n');
        }
        text
    }

    fn typed(form: &mut Form, text: &str) {
        text.chars().for_each(|c| form.type_char(c));
    }

    #[test]
    fn wraps_by_display_width() {
        assert_eq!(wrap("abcdef", 4), ["abcd", "ef"]);
        assert_eq!(wrap("探测失败", 4), ["探测", "失败"]);
        assert_eq!(wrap("a探测", 4), ["a探", "测"]);
        assert_eq!(wrap("", 4), [""]);
    }

    #[test]
    fn draws_the_list_and_the_form() {
        let mgr = Manager::new(
            None,
            vec![
                tunnel("proxy", TunnelKind::Socks),
                tunnel("web", TunnelKind::Local),
            ],
        );
        let mut app = App::new(mgr);
        let text = screen(&app, 110, 24);
        assert!(text.contains("proxy") && text.contains("web"), "{text}");
        assert!(text.contains("0/2"), "{text}");

        app.on_key(KeyCode::Char('e').into());
        assert!(matches!(app.mode, Mode::Form(_)));
        assert!(screen(&app, 110, 24).contains(DEFAULT_PROBE_URL));
        // Too small for anything must still not panic.
        screen(&app, 12, 4);
        screen(&app, 1, 1);

        app.on_key(KeyCode::Esc.into());
        app.on_key(KeyCode::Char('d').into());
        assert!(matches!(app.mode, Mode::ConfirmDelete { .. }));
        screen(&app, 60, 10);
        app.on_key(KeyCode::Char('n').into());
        assert!(matches!(app.mode, Mode::List));
        assert_eq!(app.mgr.views().len(), 2);
    }

    #[test]
    fn form_follows_the_kind_and_builds_a_tunnel() {
        let hosts = ["a", "b"].map(|alias| HostEntry {
            alias: alias.into(),
            hostname: String::new(),
        });
        let mut form = Form::new(1080, hosts.to_vec());
        assert!(form.fields().contains(&Field::ProbeUrl));

        form.focus = Field::Host;
        form.cycle(false);
        assert_eq!(form.host, "b");
        form.cycle(true);
        assert_eq!(form.host, "a");

        form.focus = Field::Kind;
        form.cycle(true);
        assert_eq!(form.kind, TunnelKind::Http);
        assert!(form.fields().contains(&Field::ProbeUrl));
        form.cycle(false);
        assert_eq!(form.kind, TunnelKind::Socks);
        form.cycle(false);
        assert_eq!(form.kind, TunnelKind::Remote);
        form.cycle(true);
        form.cycle(true);
        form.cycle(true);
        assert_eq!(form.kind, TunnelKind::Local);
        assert!(!form.fields().contains(&Field::ProbeUrl));
        assert!(form.fields().contains(&Field::TargetHost));

        // No target port yet.
        assert!(crate::check_tunnel(form.input()).is_err());
        form.focus = Field::RemotePort;
        typed(&mut form, "8x0803333");
        assert_eq!(form.remote_port, "80803");
        form.remote_port.pop();
        form.focus = Field::AutoStart;
        typed(&mut form, " ");

        let t = crate::check_tunnel(form.input()).unwrap();
        // The name defaults to the host.
        assert_eq!((t.name.as_str(), t.host.as_str()), ("a", "a"));
        assert_eq!((t.port, t.remote_port), (1080, 8080));
        assert!(t.auto_start && t.auto_reconnect);

        // Every field can be reached, and focus wraps around.
        let n = form.fields().len();
        (0..n).for_each(|_| form.step(true));
        assert_eq!(form.focus, Field::AutoStart);
        form.step(false);
        assert_eq!(form.focus, Field::AutoReconnect);
    }
}
