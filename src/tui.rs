//! Ratatui front-end over the same verbs as the CLI.
//! Keys: j/k move, enter/a agent, s ssh, b boot, x kill, B snapshot base,
//! R reset, n new (name prompt), l logs, r refresh, q quit.
//! SSH sessions live in tabs: Enter/s opens (or focuses) an agent/shell tab,
//! T opens a new shell tab for the selected VM. Inside a session:
//! Ctrl-] back to the dashboard (tabs stay alive), Ctrl-T new shell tab,
//! Ctrl-W close tab, Alt-1..9 / Alt-[ ] / Ctrl-PgUp/PgDn switch tabs.

use crate::spec::{Res, Spec};
use crate::term::Session;
use crate::vm::*;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::ExecutableCommand;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, List, ListItem, ListState, Paragraph};
use ratatui::Terminal;
use std::io::{stdout, Stdout, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

// --- palette: phosphor terminal --------------------------------------------
const VOID: Color = Color::Rgb(3, 8, 10);
const PANEL: Color = Color::Rgb(7, 16, 18);
const NEON: Color = Color::Rgb(0, 255, 170);
const CYAN: Color = Color::Rgb(0, 220, 255);
const AMBER: Color = Color::Rgb(255, 180, 0);
const HOT: Color = Color::Rgb(255, 60, 160);
const WHITE: Color = Color::Rgb(230, 245, 240);
const DIM: Color = Color::Rgb(72, 104, 100);
const SEL_BG: Color = Color::Rgb(0, 64, 54);

const LOGO: [&str; 6] = [
    " ██████╗ ███████╗████████╗██████╗ ██╗",
    " ██╔══██╗██╔════╝╚══██╔══╝██╔══██╗██║",
    " ██████╔╝█████╗     ██║   ██████╔╝██║",
    " ██╔═══╝ ██╔══╝     ██║   ██╔══██╗██║",
    " ██║     ███████╗   ██║   ██║  ██║██║",
    " ╚═╝     ╚══════╝   ╚═╝   ╚═╝  ╚═╝╚═╝",
];

#[derive(Clone, Copy, PartialEq)]
enum State {
    Running,
    Stopped,
    ImportedUp,
    ImportedDown,
    Creating,
}

#[derive(Clone)]
enum PendingAction {
    Boot(String),
    Reset(String),
    Create(String),
}

impl PendingAction {
    fn verb(&self) -> &'static str {
        match self {
            PendingAction::Boot(_) => "start",
            PendingAction::Reset(_) => "reset",
            PendingAction::Create(_) => "create",
        }
    }
    fn name(&self) -> &str {
        match self {
            PendingAction::Boot(n) | PendingAction::Reset(n) | PendingAction::Create(n) => n,
        }
    }
}

/// One open SSH session, shown as a tab. Tabs stay alive while detached
/// to the dashboard or while another tab is in front.
struct Tab {
    label: String,
    vm: String,
    agent: bool,
    session: Session,
}

struct App {
    specs: Vec<Spec>,
    states: Vec<State>,
    selected: usize,
    show_logs: bool,
    prompt_new: bool,
    input: String,
    status: String,
    status_err: bool,
    /// In-TUI sudo password prompt (no blocking outside the dashboard).
    auth_prompt: bool,
    auth_input: String,
    pending: Option<PendingAction>,
    /// Name + time of a VM we just asked to start; drives live status.
    booting: Option<(String, Instant)>,
    /// Embedded PTY ssh sessions, one per tab. All stay connected in the
    /// background; only the active one is drawn.
    tabs: Vec<Tab>,
    /// Index of the tab in front (retained while on the dashboard).
    active_tab: usize,
    /// Whether the dashboard is showing a session instead of the VM list.
    in_session: bool,
    /// Background worker (create/start/reset); keeps the TUI responsive and
    /// streams progress notes into the status line.
    job_notes: Option<mpsc::Receiver<String>>,
    job_done: Option<mpsc::Receiver<Result<(), String>>>,
    job_action: Option<PendingAction>,
    job_note: String,
    job_spinner: usize,
    /// Full error text from the last failed job, shown in the log pane.
    error_text: Option<String>,
}

impl App {
    fn refresh(&mut self, ctx: &Ctx) {
        self.specs.clear();
        self.states.clear();
        for (spec, dir) in discover(ctx) {
            let state = if spec.imported {
                if is_reachable(&spec) { State::ImportedUp } else { State::ImportedDown }
            } else if is_running(&dir, &spec.name).is_some() {
                State::Running
            } else {
                State::Stopped
            };
            self.specs.push(spec);
            self.states.push(state);
        }
        if self.selected >= self.specs.len() && !self.specs.is_empty() {
            self.selected = self.specs.len() - 1;
        }
    }
    fn current(&self) -> Option<&Spec> { self.specs.get(self.selected) }
    fn current_name(&self) -> Option<String> { self.current().map(|s| s.name.clone()) }
    fn set_status(&mut self, ok: bool, msg: String) {
        self.status = msg;
        self.status_err = !ok;
    }
    fn state_for(&self, name: &str) -> Option<State> {
        self.specs.iter().position(|s| s.name == name).map(|i| self.states[i])
    }
    fn is_creating(&self, name: &str) -> bool {
        matches!(&self.job_action, Some(PendingAction::Create(n)) if n == name)
    }
    /// Periodic refresh so rows/status update after boot without pressing r.
    fn tick(&mut self, ctx: &Ctx) {
        self.refresh(ctx);
        if let Some((name, since)) = self.booting.clone() {
            match self.state_for(&name) {
                Some(State::Running) | Some(State::ImportedUp) => {
                    self.booting = None;
                    self.set_status(true, format!("{name} is running — press Enter to open its agent"));
                }
                _ if since.elapsed() > Duration::from_secs(20) => {
                    self.booting = None;
                    self.set_status(false, format!("{name} did not come up — press [l] to read the log"));
                }
                _ => {
                    self.set_status(true, format!("starting {name}…"));
                }
            }
        }
    }
    fn viewing_session(&self) -> bool {
        self.in_session && !self.tabs.is_empty() && self.active_tab < self.tabs.len()
    }
    fn active_vm(&self) -> Option<String> {
        self.tabs.get(self.active_tab).map(|t| t.vm.clone())
    }
    fn activate_tab(&mut self, idx: usize) {
        if idx < self.tabs.len() {
            self.active_tab = idx;
            self.in_session = true;
        }
    }
    fn next_tab(&mut self) {
        if !self.tabs.is_empty() {
            self.active_tab = (self.active_tab + 1) % self.tabs.len();
            self.in_session = true;
        }
    }
    fn prev_tab(&mut self) {
        if !self.tabs.is_empty() {
            self.active_tab = if self.active_tab == 0 { self.tabs.len() - 1 } else { self.active_tab - 1 };
            self.in_session = true;
        }
    }
    /// Kill and drop the active tab's ssh; focus moves to its neighbour.
    fn close_active_tab(&mut self) {
        if self.tabs.is_empty() {
            self.in_session = false;
            return;
        }
        let idx = self.active_tab.min(self.tabs.len() - 1);
        self.tabs.remove(idx);
        if self.tabs.is_empty() {
            self.active_tab = 0;
            self.in_session = false;
        } else {
            self.active_tab = idx.min(self.tabs.len() - 1);
        }
    }
    /// Pump every tab (so background sessions keep their screen current) and
    /// drop tabs whose ssh has exited. Returns true if the tab in front died.
    fn pump_tabs(&mut self) -> bool {
        for tab in &mut self.tabs {
            tab.session.pump();
        }
        let closed: Vec<usize> = self.tabs.iter().enumerate()
            .filter(|(_, t)| t.session.is_closed())
            .map(|(i, _)| i)
            .collect();
        if closed.is_empty() {
            return false;
        }
        let old_active = self.active_tab;
        let active_closed = closed.contains(&old_active);
        let survivors: Vec<usize> = (0..self.tabs.len()).filter(|i| !closed.contains(i)).collect();
        for &i in closed.iter().rev() {
            self.tabs.remove(i);
        }
        if self.tabs.is_empty() {
            self.active_tab = 0;
            self.in_session = false;
        } else {
            let target_old = survivors.iter().copied().find(|&i| i >= old_active)
                .or_else(|| survivors.last().copied())
                .unwrap_or(0);
            self.active_tab = survivors.iter().position(|&i| i == target_old).unwrap_or(0);
        }
        active_closed
    }
    fn spin_job(&mut self) {
        if self.job_done.is_some() {
            const FRAMES: [&str; 4] = ["⠋", "⠙", "⠹", "⠸"];
            self.job_spinner = (self.job_spinner + 1) % FRAMES.len();
            self.status = format!(
                "{} {}…",
                FRAMES[self.job_spinner],
                self.job_note.trim_end_matches('…')
            );
            self.status_err = false;
        }
    }
}

fn sudo_cached() -> bool {
    Command::new("sudo")
        .args(["-n", "true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Feed the password to `sudo -S -v` without letting it print to the TUI.
fn sudo_authenticate(password: &str) -> bool {
    let mut child = match Command::new("sudo")
        .args(["-S", "-v", "--prompt="])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return false,
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{password}");
    }
    child.wait().map(|s| s.success()).unwrap_or(false)
}

fn create_default_vm(ctx: &Ctx, name: &str) -> crate::spec::Res<()> {
    // Reuse an existing shared base image (and its user/boot/agent) when one
    // is registered; otherwise fall back to building the bundled NixOS image.
    let d = default_template(ctx);
    let spec = Spec {
        name: name.to_string(),
        index: 0,
        ram: "8G".into(),
        cores: 4,
        disk: "40G".into(),
        user: d.user,
        agent: d.agent,
        workspace: ctx.vm_dir(name).join("workspace").display().to_string(),
        base_image: d.base_image,
        imported: false,
        external_ip: None,
        ssh_port: None,
        allow: default_allows(),
        allow_all: false,
        services: vec![],
        http_allow: vec![],
        http_bump: false,
        dns: d.dns,
        display: "none".into(),
        boot: d.boot,
    };
    new_vm(ctx, spec)
}

/// Start an action on a worker thread so the TUI keeps drawing and can show
/// progress while nix/quickemu/network work runs (minutes on first image).
fn start_job(ctx: &Ctx, app: &mut App, action: PendingAction) {
    if app.job_done.is_some() {
        app.set_status(false, "an action is still running — wait for it to finish".into());
        return;
    }
    let (note_tx, note_rx) = mpsc::channel::<String>();
    let (done_tx, done_rx) = mpsc::channel::<Result<(), String>>();
    let mut worker_ctx = ctx.clone();
    worker_ctx.notify = Some(note_tx);
    app.job_notes = Some(note_rx);
    app.job_done = Some(done_rx);
    app.job_action = Some(action.clone());
    app.job_note = format!("{} {}", action.verb(), action.name());
    app.job_spinner = 0;
    app.error_text = None;
    app.show_logs = false;
    app.set_status(true, format!("{}: {}…", action.verb(), action.name()));
    thread::spawn(move || {
        let result = match &action {
            PendingAction::Boot(n) => up(&worker_ctx, n),
            PendingAction::Reset(n) => reset(&worker_ctx, n),
            PendingAction::Create(n) => create_default_vm(&worker_ctx, n),
        }
        .map_err(|e| e.to_string());
        let _ = done_tx.send(result);
    });
}

fn on_job_done(ctx: &Ctx, app: &mut App, action: PendingAction, result: Result<(), String>) {
    match result {
        Ok(()) => match action {
            PendingAction::Boot(name) | PendingAction::Reset(name) => {
                app.refresh(ctx);
                if matches!(app.state_for(&name), Some(State::Running) | Some(State::ImportedUp)) {
                    app.booting = None;
                    app.set_status(true, format!("{name} is running — press Enter to open its agent"));
                } else {
                    app.booting = Some((name.clone(), Instant::now()));
                    app.set_status(true, format!("starting {name}…"));
                }
            }
            PendingAction::Create(name) => {
                app.refresh(ctx);
                app.booting = None;
                app.set_status(true, format!("{name} created — press [b] to start it"));
            }
        },
        Err(err) => {
            let first = err.lines().next().unwrap_or("failed");
            let short: String = if first.chars().count() > 90 {
                format!("{}…", first.chars().take(90).collect::<String>())
            } else {
                first.to_string()
            };
            app.set_status(false, format!("{} {} failed: {short}", action.verb(), action.name()));
            app.error_text = Some(format!("{} {} failed:\n\n{err}", action.verb(), action.name()));
            app.refresh(ctx);
            // Surface the full (often multi-line nix) error in the log pane.
            app.show_logs = true;
        }
    }
}

/// Drain worker messages into the status line; returns true while busy.
fn pump_job(ctx: &Ctx, app: &mut App) -> bool {
    if app.job_done.is_none() {
        return false;
    }
    // Progress notes.
    let mut notes = Vec::new();
    if let Some(rx) = &app.job_notes {
        loop {
            match rx.try_recv() {
                Ok(n) => notes.push(n),
                Err(_) => break,
            }
        }
    }
    for note in notes {
        app.job_note = note.trim_end_matches('…').to_string();
    }
    // Completion / failure.
    let mut done: Option<Result<(), String>> = None;
    let mut disconnected = false;
    if let Some(rx) = &app.job_done {
        match rx.try_recv() {
            Ok(r) => done = Some(r),
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => disconnected = true,
        }
    }
    if let Some(result) = done {
        app.job_done = None;
        app.job_notes = None;
        if let Some(action) = app.job_action.take() {
            on_job_done(ctx, app, action, result);
        }
    } else if disconnected {
        app.job_done = None;
        app.job_notes = None;
        app.job_action = None;
        app.set_status(false, "background action ended unexpectedly".into());
    }
    // Keep the VM list live while a job runs (new VM appears as CREATING).
    if app.job_done.is_some() {
        app.refresh(ctx);
    }
    app.job_done.is_some()
}

/// Run an action that needs root: authenticate inside the TUI if sudo's
/// cached ticket is missing, otherwise start it on the worker thread.
fn privileged(ctx: &Ctx, app: &mut App, action: PendingAction) {
    if sudo_cached() {
        start_job(ctx, app, action);
    } else {
        app.pending = Some(action);
        app.auth_prompt = true;
        app.auth_input.clear();
        app.show_logs = false;
        app.set_status(false, "administrator password required".into());
    }
}

fn panel(title: &str, color: Color) -> Block<'static> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color))
        .style(Style::default().bg(PANEL))
        .title(Span::styled(format!(" {title} "), Style::default().fg(color).add_modifier(Modifier::BOLD)))
}

fn state_badge(s: State) -> (&'static str, &'static str, Color) {
    match s {
        State::Running => ("●", "RUNNING", NEON),
        State::Stopped => ("○", "STOPPED", DIM),
        State::ImportedUp => ("◆", "EXTERNAL", AMBER),
        State::ImportedDown => ("◇", "EXTERNAL", DIM),
        State::Creating => ("◌", "CREATING", AMBER),
    }
}

fn draw(f: &mut ratatui::Frame, ctx: &Ctx, app: &mut App) {
    // An open ssh session takes over the whole dashboard.
    if app.viewing_session() {
        let labels: Vec<String> = app.tabs.iter().map(|t| t.label.clone()).collect();
        let active = app.active_tab;
        if let Some(tab) = app.tabs.get_mut(active) {
            crate::term::draw(f, &mut tab.session, &labels, active, f.area());
        }
        return;
    }

    // Hacker console background.
    let area = f.area();
    f.render_widget(Block::default().style(Style::default().bg(VOID)), area);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(7), Constraint::Min(0), Constraint::Length(4)])
        .split(area);

    // ---- header: logo + telemetry -----------------------------------------
    let head = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
        .split(chunks[0]);

    let mut logo_lines: Vec<Line> = LOGO
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let color = if i % 2 == 0 { NEON } else { CYAN };
            Line::from(Span::styled(format!(" {l}"), Style::default().fg(color).add_modifier(Modifier::BOLD)))
        })
        .collect();
    logo_lines.push(Line::from(vec![
        Span::styled("  ▰▰▰ ", Style::default().fg(HOT)),
        Span::styled("disposable sandboxes for coding agents", Style::default().fg(WHITE).add_modifier(Modifier::BOLD)),
    ]));
    f.render_widget(Paragraph::new(logo_lines), head[0]);

    let total = app.specs.len();
    let running = app.states.iter().filter(|s| matches!(s, State::Running | State::ImportedUp)).count();
    let imported = app.specs.iter().filter(|s| s.imported).count();
    let telemetry = vec![
        Line::from(vec![
            Span::styled("▚  STATUS   ", Style::default().fg(DIM)),
            Span::styled(if running > 0 { "ACTIVE" } else { "IDLE" }, Style::default().fg(if running > 0 { NEON } else { AMBER }).add_modifier(Modifier::BOLD)),
        ]),
        Line::from(vec![
            Span::styled("▚  VMS      ", Style::default().fg(DIM)),
            Span::styled(format!("{total}"), Style::default().fg(WHITE).add_modifier(Modifier::BOLD)),
            Span::styled("  running ", Style::default().fg(DIM)),
            Span::styled(format!("{running}"), Style::default().fg(NEON).add_modifier(Modifier::BOLD)),
            Span::styled("  external ", Style::default().fg(DIM)),
            Span::styled(format!("{imported}"), Style::default().fg(AMBER).add_modifier(Modifier::BOLD)),
        ]),
        Line::from(vec![
            Span::styled("▚  LIBRARY  ", Style::default().fg(DIM)),
            Span::styled(ctx.root.display().to_string(), Style::default().fg(CYAN)),
        ]),
        Line::from(vec![
            Span::styled("▚  SESSIONS ", Style::default().fg(DIM)),
            Span::styled(
                if app.tabs.is_empty() { "none — [↵]/[s] opens one".to_string() } else { format!("{} open — [t] switch", app.tabs.len()) },
                Style::default().fg(if app.tabs.is_empty() { DIM } else { NEON }).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("▚  TIP      ", Style::default().fg(DIM)),
            Span::styled("pick a VM, press [↵] to open its agent", Style::default().fg(DIM)),
        ]),
    ];
    f.render_widget(Paragraph::new(telemetry).block(panel("overview", DIM)), head[1]);

    // ---- body: VM list + selected spec -------------------------------------
    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(52), Constraint::Percentage(48)])
        .split(chunks[1]);

    let items: Vec<ListItem> = if app.specs.is_empty() {
        vec![
            ListItem::new(Line::from("")),
            ListItem::new(Line::from(Span::styled(
                "     ┌──────────────────────────────────┐",
                Style::default().fg(DIM),
            ))),
            ListItem::new(Line::from(Span::styled(
                "     │   no virtual machines yet        │",
                Style::default().fg(DIM),
            ))),
            ListItem::new(Line::from(Span::styled(
                "     │   press [n] to create your first │",
                Style::default().fg(DIM),
            ))),
            ListItem::new(Line::from(Span::styled(
                "     └──────────────────────────────────┘",
                Style::default().fg(DIM),
            ))),
        ]
    } else {
        app.specs
            .iter()
            .zip(app.states.iter())
            .map(|(spec, state)| {
                let creating = app.is_creating(&spec.name);
                let eff = if creating { State::Creating } else { *state };
                let (glyph, label, color) = state_badge(eff);
                let spans = vec![
                    Span::styled(format!("{glyph} "), Style::default().fg(color).add_modifier(Modifier::BOLD)),
                    Span::styled(format!("{:<12}", spec.name), Style::default().fg(WHITE).add_modifier(Modifier::BOLD)),
                    Span::styled(format!(" {:<15}", spec.guest_ip()), Style::default().fg(CYAN)),
                    Span::styled(
                        if creating {
                            format!("{label} · {} cores · {} RAM · {}", spec.cores, spec.ram, spec.disk)
                        } else if spec.imported {
                            format!("{label} · existing VM")
                        } else {
                            format!("{} cores · {} RAM · {}", spec.cores, spec.ram, spec.disk)
                        },
                        Style::default().fg(if creating { AMBER } else { DIM }),
                    ),
                ];
                ListItem::new(Line::from(spans))
            })
            .collect()
    };

    let list = List::new(items)
        .block(panel(&format!("virtual machines · {total}"), NEON))
        .highlight_style(Style::default().bg(SEL_BG).fg(WHITE).add_modifier(Modifier::BOLD))
        .highlight_symbol("▌");
    let mut state = ListState::default();
    if !app.specs.is_empty() {
        state.select(Some(app.selected));
    }
    f.render_stateful_widget(list, body[0], &mut state);

    // detail pane
    let detail = match app.current() {
        None => vec![
            Line::from(""),
            Line::from(Span::styled("  No VM selected", Style::default().fg(DIM))),
            Line::from(Span::styled("  Create one with [n] to get started.", Style::default().fg(DIM))),
        ],
        Some(spec) => {
            let (_, label, color) = state_badge(app.states[app.selected]);
            let endpoint = format!("{}@{}", spec.user, spec.guest_ip());
            let mut lines = vec![
                Line::from(vec![
                    Span::styled("  Name       ", Style::default().fg(DIM)),
                    Span::styled(spec.name.clone(), Style::default().fg(WHITE).add_modifier(Modifier::BOLD)),
                ]),
                Line::from(vec![
                    Span::styled("  Status     ", Style::default().fg(DIM)),
                    Span::styled(label.to_string(), Style::default().fg(color).add_modifier(Modifier::BOLD)),
                    Span::styled(if spec.imported { "  · existing VM" } else { "  · managed by petri" }, Style::default().fg(DIM)),
                ]),
                Line::from(vec![
                    Span::styled("  Connect to ", Style::default().fg(DIM)),
                    Span::styled(endpoint, Style::default().fg(CYAN)),
                ]),
                Line::from(vec![
                    Span::styled("  Agent      ", Style::default().fg(DIM)),
                    Span::styled(spec.agent.clone(), Style::default().fg(HOT)),
                    Span::styled("  in ", Style::default().fg(DIM)),
                    Span::styled(if spec.imported { spec.workspace.clone() } else { "/workspace".to_string() }, Style::default().fg(CYAN)),
                ]),
                Line::from(vec![
                    Span::styled("  Resources  ", Style::default().fg(DIM)),
                    Span::styled(if spec.imported { "provided by its host".to_string() } else { format!("{} cores · {} RAM · {} disk", spec.cores, spec.ram, spec.disk) }, Style::default().fg(WHITE)),
                ]),
                Line::from(""),
                Line::from(Span::styled("  ── allowed sites ────────────────────────────────", Style::default().fg(DIM))),
            ];
            if spec.imported {
                lines.push(Line::from(Span::styled("    Not restricted by petri — this VM is managed elsewhere.", Style::default().fg(DIM))));
            } else {
                if spec.allow_all {
                    lines.push(Line::from(Span::styled("    Unrestricted outbound network access", Style::default().fg(AMBER))));
                }
                if !spec.allow_all && spec.allow.is_empty() && spec.http_allow.is_empty() {
                    lines.push(Line::from(Span::styled("    (no internet access)", Style::default().fg(DIM))));
                }
                for a in &spec.allow {
                    lines.push(Line::from(vec![
                        Span::styled("    → ", Style::default().fg(NEON)),
                        Span::styled(format!("{:<26}", a.host), Style::default().fg(WHITE)),
                        Span::styled(format!("port {}", a.port), Style::default().fg(CYAN)),
                    ]));
                }
                for h in &spec.http_allow {
                    lines.push(Line::from(vec![
                        Span::styled("    → ", Style::default().fg(HOT)),
                        Span::styled(format!("{:<6}", h.method), Style::default().fg(CYAN)),
                        Span::styled(format!("{}{}", h.host, h.path), Style::default().fg(WHITE)),
                        Span::styled(if spec.http_bump { "  · full HTTPS check" } else { "  · HTTPS allowed for host" }, Style::default().fg(AMBER)),
                    ]));
                }
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled("  ── reachable apps ───────────────────────────────", Style::default().fg(DIM))));
                if spec.services.is_empty() {
                    lines.push(Line::from(Span::styled("    none", Style::default().fg(DIM))));
                }
                for s in &spec.services {
                    lines.push(Line::from(vec![
                        Span::styled("    → ", Style::default().fg(NEON)),
                        Span::styled(format!("{}:{}", spec.guest_ip(), s.port), Style::default().fg(WHITE)),
                        Span::styled(if s.wg { "  from host & VPN" } else { "  from host" }, Style::default().fg(AMBER)),
                    ]));
                }
            }
            if !app.tabs.is_empty() {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled("  ── open session tabs ────────────────────────────", Style::default().fg(DIM))));
                for (i, tab) in app.tabs.iter().enumerate() {
                    let is_active = i == app.active_tab;
                    lines.push(Line::from(vec![
                        Span::styled(format!("    {}. ", i + 1), Style::default().fg(DIM)),
                        Span::styled(tab.label.clone(), Style::default().fg(if is_active { NEON } else { WHITE }).add_modifier(if is_active { Modifier::BOLD } else { Modifier::empty() })),
                        Span::styled(if is_active { "  ◂ last active — [t] jumps there" } else { "" }, Style::default().fg(DIM)),
                    ]));
                }
            }
            lines
        }
    };
    if app.show_logs {
        let cur = app.current_name();
        let title = match &cur {
            Some(n) => format!("logs · {n} · [l] close"),
            None => "logs".to_string(),
        };
        let block = panel(&title, AMBER);
        let inner = block.inner(body[1]);
        let lines = log_view(
            ctx,
            cur.as_deref(),
            inner.width as usize,
            inner.height as usize,
            app.error_text.as_deref(),
        );
        f.render_widget(Paragraph::new(lines).block(block), body[1]);
    } else {
        f.render_widget(Paragraph::new(detail).block(panel("details", CYAN)), body[1]);
    }

    // ---- footer: keys / prompt / status ------------------------------------
    let footer_block = panel("petri", DIM);
    let footer_inner: Rect = footer_block.inner(chunks[2]);
    f.render_widget(footer_block, chunks[2]);

    let status_line = Line::from(vec![
        Span::styled(
            if app.status_err { "  ✗ " } else { "  ▸ " },
            Style::default().fg(if app.status_err { HOT } else { NEON }).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            {
                let first = app.status.lines().next().unwrap_or("");
                if first.chars().count() > 110 {
                    format!("{}…", first.chars().take(110).collect::<String>())
                } else if app.status.lines().count() > 1 {
                    format!("{first} (see [l] logs)")
                } else {
                    first.to_string()
                }
            },
            Style::default().fg(if app.status_err { HOT } else { WHITE }),
        ),
    ]);

    let input_line = if app.auth_prompt {
        let bullets = "●".repeat(app.auth_input.chars().count());
        Line::from(vec![
            Span::styled(" Authentication required ▸ ", Style::default().fg(HOT).add_modifier(Modifier::BOLD)),
            Span::styled("sudo password: ", Style::default().fg(DIM)),
            Span::styled(format!("{bullets}█"), Style::default().fg(NEON).add_modifier(Modifier::BOLD)),
            Span::styled("   [enter] confirm  [esc] cancel", Style::default().fg(DIM)),
        ])
    } else if app.prompt_new {
        Line::from(vec![
            Span::styled(" New VM ▸ ", Style::default().fg(HOT).add_modifier(Modifier::BOLD)),
            Span::styled("name: ", Style::default().fg(DIM)),
            Span::styled(format!("{}█", app.input), Style::default().fg(NEON).add_modifier(Modifier::BOLD)),
            Span::styled("   [enter] create  [esc] cancel", Style::default().fg(DIM)),
        ])
    } else {
        key_hints()
    };
    f.render_widget(Paragraph::new(vec![input_line, status_line]), footer_inner);
}

fn key_hints() -> Line<'static> {
    let pairs = [
        ("j/k", "move"),
        ("↵", "agent"),
        ("s", "ssh"),
        ("t", "next tab"),
        ("T", "new shell tab"),
        ("b", "start"),
        ("x", "stop"),
        ("R", "reset"),
        ("n", "new"),
        ("l", "logs"),
        ("r", "refresh"),
        ("q", "quit"),
    ];
    let mut spans = Vec::new();
    for (i, (k, d)) in pairs.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(" ", Style::default().fg(DIM)));
        }
        spans.push(Span::styled(format!("[{k}]"), Style::default().fg(NEON).add_modifier(Modifier::BOLD)));
        spans.push(Span::styled(format!(" {d}"), Style::default().fg(DIM)));
    }
    Line::from(spans)
}

/// Open an SSH session to `name` in a new tab rendered inside the dashboard:
/// agent (`agent: true` → tmux session with the configured agent) or plain
/// shell. Without `force_new`, an existing tab for the same VM+kind is
/// focused instead of spawning a duplicate; existing tabs are never dropped.
fn open_session(
    ctx: &Ctx,
    app: &mut App,
    term: &Terminal<CrosstermBackend<Stdout>>,
    name: &str,
    agent: bool,
    force_new: bool,
) {
    if !force_new {
        if let Some(idx) = app.tabs.iter().position(|t| t.vm == name && t.agent == agent) {
            let label = app.tabs[idx].label.clone();
            app.activate_tab(idx);
            app.show_logs = false;
            app.set_status(true, format!("{label} — [Ctrl-]] dashboard · [Ctrl-T] new tab · [Ctrl-W] close"));
            return;
        }
    }
    let ready = matches!(app.state_for(name), Some(State::Running) | Some(State::ImportedUp));
    if !ready {
        app.set_status(false, format!("{name} is not running — press [b] to start it"));
        return;
    }
    let Ok((spec, dir)) = load(ctx, name) else {
        app.set_status(false, format!("could not load {name}"));
        return;
    };
    let (remote, kind) = if agent {
        let cwd = if spec.imported { spec.workspace.as_str() } else { "/workspace" };
        (agent_remote(&crate::spec::agent_command(&spec.agent), cwd), "agent")
    } else {
        (shell_remote(), "shell")
    };
    let cmd = ssh_command(&spec, &dir, true, &remote);
    // Reserve rows for the tab bar + hint line drawn by term::draw.
    let (rows, cols) = match term.size() {
        Ok(s) => (s.height.saturating_sub(2).max(2), s.width.max(20)),
        Err(_) => (24, 80),
    };
    let dup = app.tabs.iter().filter(|t| t.vm == name && t.agent == agent).count();
    let label = if dup == 0 { format!("{name}·{kind}") } else { format!("{name}·{kind}#{}", dup + 1) };
    match Session::spawn(cmd, rows, cols) {
        Ok(sess) => {
            app.tabs.push(Tab { label: label.clone(), vm: name.to_string(), agent, session: sess });
            app.active_tab = app.tabs.len() - 1;
            app.in_session = true;
            app.show_logs = false;
            app.set_status(true, format!("{label} — [Ctrl-]] dashboard · [Ctrl-T] new tab · [Ctrl-W] close"));
        }
        Err(e) => app.set_status(false, format!("session failed: {e}")),
    }
}

pub fn run(ctx: &Ctx) -> Res<()> {
    // The TUI draws everything itself: stop vm helpers from printing over it
    // and make them capture subprocess output instead.
    let mut quiet_ctx = ctx.clone();
    quiet_ctx.quiet = true;
    let ctx = &quiet_ctx;

    enable_raw_mode()?;
    let mut out = stdout();
    out.execute(EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(out);
    let mut term = Terminal::new(backend)?;
    let mut app = App {
        specs: vec![],
        states: vec![],
        selected: 0,
        show_logs: false,
        prompt_new: false,
        input: String::new(),
        status: "ready — select a VM and press Enter to open its agent".into(),
        status_err: false,
        auth_prompt: false,
        auth_input: String::new(),
        pending: None,
        booting: None,
        tabs: vec![],
        active_tab: 0,
        in_session: false,
        job_notes: None,
        job_done: None,
        job_action: None,
        job_note: String::new(),
        job_spinner: 0,
        error_text: None,
    };
    app.refresh(ctx);
    let mut last_tick = Instant::now();

    let result: Res<()> = (|| {
        loop {
            // Collect background worker progress (create/boot/reset).
            pump_job(ctx, &mut app);
            // Feed background ssh output into the vt100 screens before drawing;
            // tabs whose ssh exited are reaped, focus moves to a neighbour.
            if app.pump_tabs() {
                if app.tabs.is_empty() {
                    app.set_status(true, "session ended".into());
                } else if app.in_session {
                    let label = app.tabs[app.active_tab].label.clone();
                    app.set_status(true, format!("session ended — now in {label}"));
                }
                app.refresh(ctx);
            }
            term.draw(|f| draw(f, ctx, &mut app))?;

            let timeout = if app.viewing_session() {
                Duration::from_millis(30)
            } else {
                Duration::from_millis(250)
            };
            if !event::poll(timeout)? {
                if !app.viewing_session() {
                    if app.job_done.is_some() {
                        app.spin_job();
                    } else if last_tick.elapsed() >= Duration::from_secs(1) {
                        app.tick(ctx);
                        last_tick = Instant::now();
                    }
                }
                continue;
            }
            if last_tick.elapsed() >= Duration::from_secs(1) {
                app.tick(ctx);
                last_tick = Instant::now();
            }
            let Event::Key(key) = event::read()? else { continue };
            if key.kind != KeyEventKind::Press {
                continue;
            }

            // Keys go to the active tab's ssh session, except the tab chords:
            // Ctrl-] dashboard (tabs stay alive), Ctrl-T/Alt-T new shell tab,
            // Alt-A new agent tab, Ctrl-W/Alt-W close tab, Alt-1..9 jump,
            // Alt-[ / Alt-] (or Alt-←/→, Ctrl-PgUp/PgDn) switch tab.
            if app.viewing_session() {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                let alt = key.modifiers.contains(KeyModifiers::ALT);
                match key.code {
                    // Crossterm reports the legacy Ctrl-] byte (0x1d) as
                    // Char('5')+CONTROL, so accept both spellings.
                    KeyCode::Char(']') | KeyCode::Char('5') if ctrl => {
                        app.in_session = false;
                        app.set_status(true, "dashboard — sessions stay open in tabs · [t] next tab · Enter/[s] focus".into());
                        app.refresh(ctx);
                    }
                    KeyCode::Char('t') if ctrl || alt => {
                        if let Some(vm) = app.active_vm() {
                            open_session(ctx, &mut app, &term, &vm, false, true);
                        }
                    }
                    KeyCode::Char('a') if alt => {
                        if let Some(vm) = app.active_vm() {
                            open_session(ctx, &mut app, &term, &vm, true, true);
                        }
                    }
                    KeyCode::Char('w') if ctrl || alt => {
                        app.close_active_tab();
                        if app.tabs.is_empty() {
                            app.set_status(true, "tab closed — dashboard".into());
                        } else {
                            let label = app.tabs[app.active_tab].label.clone();
                            app.set_status(true, format!("tab closed — now in {label}"));
                        }
                        app.refresh(ctx);
                    }
                    KeyCode::Char('[') if alt => app.prev_tab(),
                    KeyCode::Char(']') if alt => app.next_tab(),
                    KeyCode::Left if alt => app.prev_tab(),
                    KeyCode::Right if alt => app.next_tab(),
                    KeyCode::PageUp if ctrl => app.prev_tab(),
                    KeyCode::PageDown if ctrl => app.next_tab(),
                    KeyCode::Tab if ctrl => app.next_tab(),
                    KeyCode::BackTab if ctrl => app.prev_tab(),
                    KeyCode::Char(c @ '1'..='9') if alt => {
                        app.activate_tab(c as usize - '1' as usize);
                    }
                    _ => {
                        if let Some(tab) = app.tabs.get_mut(app.active_tab) {
                            let bytes = crate::term::encode_key(&key);
                            if !bytes.is_empty() {
                                tab.session.write_input(&bytes);
                            }
                        }
                    }
                }
                continue;
            }

            // While a background action runs, only the log pane toggles.
            if app.job_done.is_some() {
                if key.code == KeyCode::Char('l') {
                    app.show_logs = !app.show_logs;
                    if !app.show_logs {
                        app.error_text = None;
                    }
                } else if key.code == KeyCode::Char('q')
                    || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c'))
                {
                    break;
                }
                app.spin_job();
                continue;
            }

            // Password prompt rendered inside the dashboard (sudo -S -v).
            if app.auth_prompt {
                match key.code {
                    KeyCode::Esc => {
                        app.auth_prompt = false;
                        app.auth_input.clear();
                        app.pending = None;
                        app.set_status(true, "cancelled".into());
                    }
                    KeyCode::Enter => {
                        let password = std::mem::take(&mut app.auth_input);
                        app.auth_prompt = false;
                        if sudo_authenticate(&password) {
                            if let Some(action) = app.pending.take() {
                                start_job(ctx, &mut app, action);
                            }
                        } else {
                            app.pending = None;
                            app.set_status(false, "authentication failed — try the action again".into());
                        }
                    }
                    KeyCode::Backspace => {
                        app.auth_input.pop();
                    }
                    KeyCode::Char(c) => app.auth_input.push(c),
                    _ => {}
                }
                continue;
            }

            if app.prompt_new {
                match key.code {
                    KeyCode::Esc => {
                        app.prompt_new = false;
                        app.input.clear();
                    }
                    KeyCode::Enter => {
                        let name = app.input.trim().to_string();
                        app.prompt_new = false;
                        app.input.clear();
                        if !name.is_empty() {
                            privileged(ctx, &mut app, PendingAction::Create(name));
                        }
                    }
                    KeyCode::Backspace => {
                        app.input.pop();
                    }
                    KeyCode::Char(c) => app.input.push(c),
                    _ => {}
                }
                continue;
            }

            match key.code {
                KeyCode::Char('q') => break,
                KeyCode::Char('j') | KeyCode::Down => {
                    if !app.specs.is_empty() {
                        app.selected = (app.selected + 1) % app.specs.len();
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    if !app.specs.is_empty() {
                        app.selected = if app.selected == 0 { app.specs.len() - 1 } else { app.selected - 1 };
                    }
                }
                KeyCode::Char('r') => {
                    app.refresh(ctx);
                    app.set_status(true, "refreshed".into());
                }
                KeyCode::Char('l') => {
                    app.show_logs = !app.show_logs;
                    if !app.show_logs {
                        app.error_text = None;
                    }
                }
                KeyCode::Char('n') => {
                    app.prompt_new = true;
                    app.input.clear();
                }
                KeyCode::Char('b') => {
                    if let Some(n) = app.current_name() {
                        privileged(ctx, &mut app, PendingAction::Boot(n));
                    }
                }
                KeyCode::Char('x') => {
                    if let Some(n) = app.current_name() {
                        let (ok, msg) = match down(ctx, &n) {
                            Ok(()) => (true, format!("{n} stopped")),
                            Err(e) => (false, format!("{}", e)),
                        };
                        app.set_status(ok, msg);
                        app.refresh(ctx);
                    }
                }
                KeyCode::Char('B') => {
                    if let Some(n) = app.current_name() {
                        let (ok, msg) = match snapshot(ctx, &n, "create", Some("base")) {
                            Ok(()) => (true, format!("{n} snapshot base created")),
                            Err(e) => (false, format!("snapshot failed: {e}")),
                        };
                        app.set_status(ok, msg);
                    }
                }
                KeyCode::Char('R') => {
                    if let Some(n) = app.current_name() {
                        privileged(ctx, &mut app, PendingAction::Reset(n));
                    }
                }
                KeyCode::Enter | KeyCode::Char('a') => {
                    if let Some(n) = app.current_name() {
                        open_session(ctx, &mut app, &term, &n, true, false);
                    }
                }
                KeyCode::Char('s') => {
                    if let Some(n) = app.current_name() {
                        open_session(ctx, &mut app, &term, &n, false, false);
                    }
                }
                KeyCode::Char('t') => {
                    if app.tabs.is_empty() {
                        app.set_status(false, "no open sessions — press Enter or [s] to open one".into());
                    } else {
                        app.next_tab();
                        let label = app.tabs[app.active_tab].label.clone();
                        app.set_status(true, format!("{label} — [Ctrl-]] dashboard · [Ctrl-T] new tab · [Ctrl-W] close"));
                    }
                }
                KeyCode::Char('T') => {
                    if let Some(n) = app.current_name() {
                        open_session(ctx, &mut app, &term, &n, false, true);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    })();

    disable_raw_mode()?;
    stdout().execute(LeaveAlternateScreen)?;
    term.show_cursor()?;
    result
}

/// Tail the VM log for the details pane: wraps long lines to the pane width
/// and shows the newest lines that fit (no horizontal clipping).
fn log_view(
    ctx: &Ctx,
    name: Option<&str>,
    width: usize,
    height: usize,
    error: Option<&str>,
) -> Vec<Line<'static>> {
    // A failed background job takes over the pane so its full error is readable
    // (first lines shown; nix errors start with the cause).
    let (text, tail) = if let Some(err) = error {
        (format!("job failed\n{err}"), false)
    } else {
        let Some(name) = name else {
            return vec![Line::from(Span::styled("  no VM selected", Style::default().fg(DIM)))];
        };
        let log = ctx.vm_dir(name).join(format!("{name}.log"));
        match std::fs::read_to_string(&log) {
            Ok(t) => (t, true),
            Err(_) => {
                return vec![Line::from(Span::styled(
                    format!("  no log for {name} yet (written when the VM starts)"),
                    Style::default().fg(DIM),
                ))]
            }
        }
    };
    let chunk_w = width.saturating_sub(1).max(10);
    let mut visual: Vec<String> = Vec::new();
    for raw in text.lines() {
        let raw = raw.trim_end_matches('\r');
        if raw.is_empty() {
            visual.push(String::new());
            continue;
        }
        // Tabs expand to 4 spaces so console art/Quickemu output stays aligned.
        let expanded = raw.replace('\t', "    ");
        let chars: Vec<char> = expanded.chars().collect();
        for chunk in chars.chunks(chunk_w) {
            visual.push(chunk.iter().collect());
        }
    }
    if visual.is_empty() {
        visual.push("(log is empty)".into());
    }
    let skip = if tail { visual.len().saturating_sub(height.max(1)) } else { 0 };
    visual
        .into_iter()
        .skip(skip)
        .take(height.max(1))
        .map(|l| {
            let low = l.to_ascii_lowercase();
            let color = if low.contains("error") || low.contains("fail") || low.contains("denied") {
                HOT
            } else if low.contains("warn") {
                AMBER
            } else {
                WHITE
            };
            Line::from(Span::styled(format!(" {l}"), Style::default().fg(color)))
        })
        .collect()
}

pub fn default_allows() -> Vec<crate::spec::Allow> {
    vec![
        crate::spec::Allow { host: "api.anthropic.com".into(), port: 443, proto: "tcp".into() },
        crate::spec::Allow { host: "api.openai.com".into(), port: 443, proto: "tcp".into() },
        crate::spec::Allow { host: "cache.nixos.org".into(), port: 443, proto: "tcp".into() },
        crate::spec::Allow { host: "github.com".into(), port: 443, proto: "tcp".into() },
    ]
}
