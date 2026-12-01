//! The `eframe::App` shell: tabs, sidebar, modals and the tokio runtime.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use egui::epaint;
use egui::{
    Align2, Color32, Context, CornerRadius, CursorIcon, FontData, FontDefinitions, FontFamily,
    FontId, FontTweak, Margin, Pos2, Rect, Response, Sense, StrokeKind, Ui, Vec2,
};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::config::{Palette, Protocol, Session, Store};
use crate::i18n::{self, Lang};
use crate::ssh::client::{
    Challenge, ConnectOptions, Connection, Prompter, Reply, Request, TermEvent, TermSink,
};
use crate::ssh::monitor::{Monitor, ServerInfo, DEFAULT_INTERVAL};
use crate::ssh::transfer::Queue;
use crate::ssh::{local::LocalPty, Backend};
pub use crate::startup::Startup;
use crate::t;
use crate::terminal::Emulator;
use crate::ui::browser::Browser;
use crate::ui::dialogs::{self, ChallengeBuffer};
use crate::ui::sidebar::{self, Sidebar};
use crate::ui::terminal::{self as term_widget, Grid, Style as TermStyle};
use crate::ui::theme;
use crate::update;
use crate::util::{human_rate, human_size, human_uptime};

/// How far a tab has got.
#[derive(Clone, Debug)]
pub enum Status {
    Connecting,
    Running,
    Closed(Option<u32>),
    Failed(String),
}

impl Status {
    fn label(&self) -> String {
        match self {
            Status::Connecting => t!("connecting...").into(),
            Status::Running => t!("connected").into(),
            Status::Closed(None) => t!("closed").into(),
            Status::Closed(Some(code)) => t!("exit code {0}", code),
            Status::Failed(err) => err.clone(),
        }
    }

    fn is_live(&self) -> bool {
        matches!(self, Status::Connecting | Status::Running)
    }
}

/// What a tab shows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TabKind {
    /// An interactive shell (SSH or local).
    Terminal,
    /// A standalone SFTP browser.
    Sftp,
    /// An SCP transfer session.
    Scp,
}

/// One entry of the tab strip.
pub struct Tab {
    pub kind: TabKind,
    pub session: Session,
    pub emu: Arc<Mutex<Emulator>>,
    pub backend: Arc<Mutex<Option<Backend>>>,
    /// Filled in by the connect task, read by the browser and the status bar.
    pub conn: Arc<Mutex<Option<Connection>>>,
    pub status: Arc<Mutex<Status>>,
    /// Live server statistics for the status bar.
    pub monitor: Monitor,
    pub view: term_widget::State,
    pub browser: Option<Browser>,
    pub show_browser: bool,
    pub bell_seen: u64,
    pub flash: f64,
}

impl Tab {
    /// The name shown in the tab strip.
    ///
    /// A remote tab _is_ the session it was opened from, so the name the user
    /// gave it wins over whatever the shell reports about itself. A local
    /// shell has no saved name worth showing, so its tab follows the program
    /// running inside it.
    fn title(&self) -> String {
        if !self.session.protocol.is_remote() {
            let emu = self.emu.lock().unwrap();
            if !emu.title.is_empty() {
                return emu.title.clone();
            }
        }
        self.session.title()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseTabs {
    Current,
    Others,
    Left,
    Right,
}

impl CloseTabs {
    /// Descending indices keep later removals from changing earlier targets.
    fn targets(self, index: usize, count: usize) -> Vec<usize> {
        if index >= count {
            return Vec::new();
        }
        (0..count)
            .rev()
            .filter(|&target| match self {
                Self::Current => target == index,
                Self::Others => target != index,
                Self::Left => target < index,
                Self::Right => target > index,
            })
            .collect()
    }
}

fn tab_close_menu(ui: &mut Ui, index: usize, count: usize) -> Option<CloseTabs> {
    let mut action = None;
    for (label, mode, enabled) in [
        (t!("Close current"), CloseTabs::Current, index < count),
        (t!("Close others"), CloseTabs::Others, count > 1),
        (t!("Close to the left"), CloseTabs::Left, index > 0),
        (
            t!("Close to the right"),
            CloseTabs::Right,
            index + 1 < count,
        ),
    ] {
        if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
            action = Some(mode);
            ui.close();
        }
    }
    action
}

/// A question the engine asked, waiting for the user.
struct Pending {
    request: Request,
    buffer: ChallengeBuffer,
}

/// Which folder operation a name prompt belongs to.
enum NameKind {
    NewFolder,
    RenameFolder(String),
}

struct NamePrompt {
    title: String,
    value: String,
    kind: NameKind,
}

struct WorkspaceRunData {
    command: String,
    cwd: String,
    timeout_secs: u64,
    job_id: Option<u64>,
    status: String,
    stdout: String,
    stderr: String,
    exit_code: Option<i32>,
    error: Option<String>,
    running: bool,
}

struct WorkspaceRunner {
    conn: Connection,
    data: Arc<Mutex<WorkspaceRunData>>,
}

/// The application.
pub struct App {
    #[cfg(windows)]
    instance: Option<crate::instance::Instance>,
    store: Store,
    palette: Palette,
    runtime: Arc<tokio::runtime::Runtime>,
    ctx: Option<Context>,
    tabs: Vec<Tab>,
    active: usize,
    sidebar: Sidebar,
    queue: Queue,
    prompter: Prompter,
    prompts: mpsc::UnboundedReceiver<Request>,
    pending: Option<Pending>,
    editor: Option<dialogs::SessionEditor>,
    editor_index: Option<usize>,
    confirm_close: Option<Vec<usize>>,
    name_prompt: Option<NamePrompt>,
    workspace_runner: Option<WorkspaceRunner>,
    show_settings: bool,
    security: Option<super::security::SecurityDialog>,
    sync: Option<super::sync::SyncDialog>,
    import: Option<super::import::ImportDialog>,
    deferred_startup: Option<Startup>,
    storage_error: Option<String>,
    jumpserver_report: Option<std::sync::mpsc::Receiver<anyhow::Result<crate::jumpserver::Report>>>,
    jumpserver_notice: Option<String>,
    show_transfers: bool,
    show_about: bool,
    /// The online updater: what GitHub last said, and how a download is going.
    updater: update::Updater,
    show_update: bool,
    /// The answer already folded into the settings file, so one check is
    /// written once rather than on every frame.
    update_seen: Option<std::time::SystemTime>,
    /// When a check last failed. A machine with no network should be asked
    /// again in a few minutes, not on every frame.
    update_failed_at: Option<std::time::SystemTime>,
    /// Set once the new binaries are on disk: `on_exit` starts the program.
    restarting: bool,
    /// The terminal grid every tab shares.
    grid: Grid,
    /// The `line_spacing` `grid` was measured against, so a change to it is
    /// noticed without measuring the grid on every frame.
    spacing: f32,
    /// The scale factor `grid` was measured at: a window that moves to another
    /// monitor has its rows measured again, not only its font.
    scale: f32,
    font: FontId,
    cursor_on: bool,
    blink_at: f64,

    dirty: bool,
}

impl App {
    /// Build the shell from the eframe creation context.
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        Self::with_startup(cc, Startup::default())
    }

    /// Build the shell and queue whatever the command line asked for.
    pub fn with_startup(cc: &eframe::CreationContext<'_>, startup: Startup) -> Self {
        #[cfg(target_os = "windows")]
        super::windows_caption::initialize(cc);
        let store = Store::load();
        // The copies a previous update moved aside go now, while nothing is
        // holding them open.
        update::cleanup_backups();
        i18n::set(resolve_lang(&store.config.language));
        let palette = store.config.palette();
        let font = FontId::monospace(store.config.font_size);
        setup_fonts(cc, &store.config.font_family, store.config.font_size);
        // The font atlas only exists after the first `Context::run`, so the
        // cell metrics are measured on the first frame instead of here.
        let grid = Grid::default();
        let spacing = 0.0;
        let scale = 0.0;
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(4)
                .build()
                .expect("tokio runtime"),
        );
        let (prompter, prompts) = Prompter::channel();
        let security = super::security::SecurityDialog::initial(&store);
        let deferred_startup =
            (store.sessions_locked() && startup.session.is_some()).then(|| startup.clone());
        let storage_error = store
            .session_error
            .as_ref()
            .map(|_| t!("Cannot read sessions.toml; the file will not be overwritten").to_string());
        // A connection launched by JumpServer must never close its own caller.
        let jumpserver_report = if startup.connection.as_ref().is_some_and(|s| s.jumpserver) {
            None
        } else {
            let (tx, rx) = std::sync::mpsc::channel();
            let ctx = cc.egui_ctx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(crate::jumpserver::configure());
                ctx.request_repaint();
            });
            Some(rx)
        };
        let mut app = Self {
            #[cfg(windows)]
            instance: None,
            store,
            palette,
            runtime,
            ctx: Some(cc.egui_ctx.clone()),
            tabs: Vec::new(),
            active: 0,
            sidebar: Sidebar::default(),
            queue: Queue::new(),
            prompter,
            prompts,
            pending: None,
            editor: None,
            editor_index: None,
            confirm_close: None,
            name_prompt: None,
            workspace_runner: None,
            show_settings: false,
            security,
            sync: None,
            import: None,
            deferred_startup,
            storage_error,
            jumpserver_report,
            jumpserver_notice: None,
            show_transfers: false,
            show_about: false,
            updater: update::Updater::new(),
            show_update: false,
            update_seen: None,
            update_failed_at: None,
            restarting: false,
            grid,
            spacing,
            scale,
            font,
            cursor_on: true,
            blink_at: 0.0,

            dirty: false,
        };
        app.apply_theme(&cc.egui_ctx);
        if app.deferred_startup.is_none() {
            app.startup(&startup);
        }
        cc.egui_ctx.request_repaint();
        app
    }

    #[cfg(windows)]
    pub fn with_instance(mut self, instance: Option<crate::instance::Instance>) -> Self {
        if let (Some(instance), Some(ctx)) = (&instance, &self.ctx) {
            instance.attach(ctx);
        }
        self.instance = instance;
        self
    }

    #[cfg(windows)]
    fn poll_launches(&mut self, ctx: &Context) {
        while let Some(args) = self
            .instance
            .as_ref()
            .and_then(|instance| instance.try_recv())
        {
            // Resolve defaults in the receiving window and preserve the runtime
            // JumpServer flag (Session serialization deliberately omits it).
            self.startup(&args.into_startup(&self.store.config));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
    }

    fn startup(&mut self, startup: &Startup) {
        if let Some(session) = &startup.connection {
            self.launch(session.clone());
            return;
        }
        if let Some(name) = &startup.session {
            if let Some(index) = self.store.sessions.iter().position(|s| &s.name == name) {
                let session = self.store.sessions[index].clone();
                self.launch(session);
                return;
            }
            log::warn!("no saved session called {name}");
        }
        if let Some(destination) = &startup.host {
            let mut session = self.store.config.new_session(Protocol::Ssh);
            if let Some((user, host)) = destination.split_once('@') {
                session.username = user.to_string();
                session.host = host.to_string();
            } else {
                session.host = destination.clone();
            }
            session.name = session.target();
            self.launch(session);
            return;
        }
        if startup.local {
            let session = self.store.config.new_session(Protocol::Local);
            self.launch(session);
        }
    }

    // -----------------------------------------------------------------------
    // Tabs
    // -----------------------------------------------------------------------

    fn new_tab(&mut self, session: Session) -> usize {
        let (rows, cols) = (session.rows.max(2), session.cols.max(2));
        let scrollback = self.store.config.scrollback;
        let mut emu = Emulator::new(rows, cols, scrollback);
        // A fresh tab starts on the configured palette; the server may repaint
        // it through OSC 4/10/11/12.
        emu.set_palette_colors(self.palette.foreground, self.palette.background);
        let tab = Tab {
            kind: match session.protocol {
                Protocol::Sftp => TabKind::Sftp,
                Protocol::Scp => TabKind::Scp,
                _ => TabKind::Terminal,
            },
            emu: Arc::new(Mutex::new(emu)),
            backend: Arc::new(Mutex::new(None)),
            conn: Arc::new(Mutex::new(None)),
            status: Arc::new(Mutex::new(Status::Connecting)),
            monitor: Monitor::new(),
            view: term_widget::State::default(),
            browser: match session.protocol {
                Protocol::Sftp | Protocol::Scp => {
                    let mut browser = Browser::new();
                    if session.remote_path.starts_with('/') {
                        browser.path = session.remote_path.clone();
                    }
                    Some(browser)
                }
                _ => None,
            },
            show_browser: session.sftp_panel && session.protocol.is_remote(),
            bell_seen: 0,
            flash: 0.0,
            session,
        };
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        self.active
    }

    /// Start a session exactly like a double-click in the sidebar.
    fn launch(&mut self, session: Session) {
        let index = self.new_tab(session.clone());
        match session.protocol {
            Protocol::Local => self.start_local(index),
            Protocol::Scp => self.start_scp(index),
            _ => self.start_ssh(index),
        }
    }

    fn tab_handles(
        &self,
        index: usize,
    ) -> Option<(
        Arc<Mutex<Emulator>>,
        Arc<Mutex<Option<Backend>>>,
        Arc<Mutex<Status>>,
        Arc<Mutex<Option<Connection>>>,
    )> {
        let tab = self.tabs.get(index)?;
        Some((
            tab.emu.clone(),
            tab.backend.clone(),
            tab.status.clone(),
            tab.conn.clone(),
        ))
    }

    fn sink_for(
        emu: Arc<Mutex<Emulator>>,
        backend: Arc<Mutex<Option<Backend>>>,
        status: Arc<Mutex<Status>>,
        ctx: Context,
    ) -> TermSink {
        TermSink::new(move |event| {
            match event {
                TermEvent::Data(bytes) => {
                    let responses = emu.lock().unwrap().feed(&bytes);
                    if !responses.is_empty() {
                        if let Some(backend) = backend.lock().unwrap().as_ref() {
                            backend.send(responses);
                        }
                    }
                }
                TermEvent::Closed { exit } => {
                    *status.lock().unwrap() = Status::Closed(exit);
                }
            }
            ctx.request_repaint();
        })
    }

    fn start_local(&mut self, index: usize) {
        let Some((emu, backend, status, _)) = self.tab_handles(index) else {
            return;
        };
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        let (rows, cols) = (tab.session.rows, tab.session.cols);
        let ctx = match self.ctx.clone() {
            Some(ctx) => ctx,
            None => return,
        };
        let sink = Self::sink_for(emu, backend.clone(), status.clone(), ctx);
        match LocalPty::spawn(None, cols, rows, sink) {
            Ok(pty) => {
                *backend.lock().unwrap() = Some(Backend::Local(pty));
                *status.lock().unwrap() = Status::Running;
            }
            Err(err) => {
                *status.lock().unwrap() = Status::Failed(format!("{err:#}"));
            }
        }
    }

    /// Connect, then open a shell (SSH) or just the SFTP subsystem (SFTP).
    fn start_ssh(&mut self, index: usize) {
        let Some((emu, backend, status, conn_slot)) = self.tab_handles(index) else {
            return;
        };
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        let session = tab.session.clone();
        let monitor = tab.monitor.clone();
        let want_shell = matches!(session.protocol, Protocol::Ssh | Protocol::Local);
        let runtime = self.runtime.clone();
        let prompter = self.prompter.clone();
        let Some(ctx) = self.ctx.clone() else { return };

        runtime.spawn(async move {
            let opts = ConnectOptions::from_session(&session, prompter);
            let conn = match Connection::connect(opts).await {
                Ok(conn) => conn,
                Err(err) => {
                    *status.lock().unwrap() = Status::Failed(format!("{err:#}"));
                    ctx.request_repaint();
                    return;
                }
            };
            // Publish the authenticated SSH connection before setting up the
            // optional workspace. Workspace forwarding may be unavailable or
            // slow, but must never make the SSH session look disconnected.
            if session.auto_tunnels {
                for tunnel in session.tunnels.clone() {
                    if let Err(err) = conn.start_tunnel(&tunnel).await {
                        log::warn!("tunnel {}: {err}", tunnel.describe());
                    }
                }
            }
            *conn_slot.lock().unwrap() = Some(conn.clone());
            *status.lock().unwrap() = Status::Running;
            let repaint = ctx.clone();
            if !session.jumpserver {
                monitor.attach(conn.clone(), DEFAULT_INTERVAL, move || {
                    repaint.request_repaint();
                });
            }
            ctx.request_repaint();

            if session.workspace.enabled {
                let workspace_conn = conn.clone();
                let workspace_config = session.workspace.clone();
                let workspace_ctx = ctx.clone();
                tokio::spawn(async move {
                    if let Err(err) = workspace_conn.start_workspace(&workspace_config).await {
                        log::warn!("workspace setup failed; keeping SSH connected: {err:#}");
                    }
                    workspace_ctx.request_repaint();
                });
            }

            if !want_shell {
                return;
            }
            let sink = Self::sink_for(emu, backend.clone(), status.clone(), ctx.clone());
            let command = (!session.startup_command.trim().is_empty())
                .then(|| session.startup_command.clone());
            match conn
                .shell(session.cols, session.rows, &session.term, command, sink)
                .await
            {
                Ok(handle) => {
                    if let Some(script) = non_empty(&session.startup_script) {
                        let _ = handle.send(format!("{script}\r").into_bytes());
                    }
                    *backend.lock().unwrap() = Some(Backend::Ssh(handle));
                }
                Err(err) => {
                    *status.lock().unwrap() = Status::Failed(format!("{err:#}"));
                    let _ = backend;
                }
            }
            ctx.request_repaint();
        });
    }

    /// Connect and queue the configured SCP transfer.
    fn start_scp(&mut self, index: usize) {
        let Some((_, _, status, conn_slot)) = self.tab_handles(index) else {
            return;
        };
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        let session = tab.session.clone();
        let monitor = tab.monitor.clone();
        let runtime = self.runtime.clone();
        let prompter = self.prompter.clone();
        let queue = self.queue.clone();
        let Some(ctx) = self.ctx.clone() else { return };

        runtime.spawn(async move {
            let opts = ConnectOptions::from_session(&session, prompter);
            let conn = match Connection::connect(opts).await {
                Ok(conn) => conn,
                Err(err) => {
                    *status.lock().unwrap() = Status::Failed(format!("{err:#}"));
                    ctx.request_repaint();
                    return;
                }
            };
            *conn_slot.lock().unwrap() = Some(conn.clone());
            *status.lock().unwrap() = Status::Running;
            let repaint = ctx.clone();
            monitor.attach(conn.clone(), DEFAULT_INTERVAL, move || {
                repaint.request_repaint();
            });
            ctx.request_repaint();
            if session.workspace.enabled {
                let workspace_conn = conn.clone();
                let workspace_config = session.workspace.clone();
                let workspace_ctx = ctx.clone();
                tokio::spawn(async move {
                    if let Err(err) = workspace_conn.start_workspace(&workspace_config).await {
                        log::warn!("workspace setup failed; keeping SSH connected: {err:#}");
                    }
                    workspace_ctx.request_repaint();
                });
            }
            let remote = session.remote_path.clone();
            let local = PathBuf::from(&session.local_path);
            if local.as_os_str().is_empty() || remote.is_empty() {
                ctx.request_repaint();
                return;
            }
            match session.scp_direction {
                crate::config::ScpDirection::Download => {
                    let dir = if local.is_dir() {
                        local.clone()
                    } else {
                        local
                            .parent()
                            .map(PathBuf::from)
                            .unwrap_or_else(|| PathBuf::from("."))
                    };
                    queue.download(conn.clone(), remote, dir, true);
                }
                crate::config::ScpDirection::Upload => {
                    queue.upload(conn.clone(), local, remote, true);
                }
            }
            ctx.request_repaint();
        });
    }

    fn close_tab(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() {
            return false;
        }
        if self
            .tabs
            .get_mut(index)
            .and_then(|tab| tab.browser.as_mut())
            .is_some_and(|browser| !browser.close_editors())
        {
            return false;
        }
        if let Some(tab) = self.tabs.get_mut(index) {
            tab.monitor.stop();
            if let Some(backend) = tab.backend.lock().unwrap().as_ref() {
                backend.close();
            }
            if let Some(conn) = tab.conn.lock().unwrap().as_ref() {
                let conn = conn.clone();
                self.runtime.spawn(async move { conn.close().await });
            }
        }
        self.tabs.remove(index);
        if index < self.active {
            self.active -= 1;
        } else if self.active >= self.tabs.len() {
            self.active = self.tabs.len().saturating_sub(1);
        }
        // A different close action may remove tabs while confirmation is open.
        self.confirm_close = self.confirm_close.take().and_then(|targets| {
            let remaining: Vec<_> = targets
                .into_iter()
                .filter_map(|target| {
                    if target == index {
                        None
                    } else {
                        Some(if target > index { target - 1 } else { target })
                    }
                })
                .collect();
            (!remaining.is_empty()).then_some(remaining)
        });
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.view.want_focus = true;
        }
        true
    }

    fn request_close_tabs(&mut self, index: usize, mode: CloseTabs) {
        let targets = mode.targets(index, self.tabs.len());
        if targets.is_empty() {
            return;
        }
        if self.store.config.confirm_close
            && targets
                .iter()
                .any(|&target| self.tabs[target].status.lock().unwrap().is_live())
        {
            self.confirm_close = Some(targets);
        } else {
            self.close_tabs(targets);
        }
    }

    fn close_tabs(&mut self, mut targets: Vec<usize>) {
        targets.sort_unstable();
        targets.dedup();
        for index in targets.into_iter().rev() {
            // A tab with pending edits stays open while its editor asks the user.
            self.close_tab(index);
        }
    }
}

/// What a terminal says about a session that is no longer running.
///
/// The status bar goes grey and the grid stops moving, which looks a great deal
/// like a session that is still thinking. One that has ended says so where the
/// user is looking instead, and hands over the way back.
fn closed_notice(ui: &Ui, status: &Status, local: bool) -> Option<term_widget::Notice> {
    let (_, warn, bad, idle) = theme::tones(ui);
    let (text, tone) = match status {
        Status::Connecting | Status::Running => return None,
        // A shell that exits is a courtesy; a peer that hangs up is not.
        Status::Closed(None) if local => (t!("The shell has exited").to_string(), idle),
        Status::Closed(None) => (t!("The connection was closed").to_string(), warn),
        Status::Closed(Some(code)) => (
            t!("The session ended - exit code {0}", code).to_string(),
            if *code == 0 { idle } else { warn },
        ),
        Status::Failed(err) => (err.clone(), bad),
    };
    let again = if local { t!("Reopen") } else { t!("Reconnect") };
    Some(term_widget::Notice {
        text,
        action: Some(again.to_string()),
        tone,
    })
}

fn non_empty(text: &str) -> Option<String> {
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}
// ---------------------------------------------------------------------------
// Fonts, metrics and theme
// ---------------------------------------------------------------------------

/// The ranges a terminal grid is painted from.
///
/// A face that lacks one of them hands that cell to a fallback whose advance
/// matches the terminal's only by luck, and everything right of it slides along
/// the row. The Consolas that ships with Windows has no eighth blocks and no
/// braille at all, which is enough to tear apart the boxes and bars a
/// monitoring program paints.
const GRID_RANGES: [(u32, u32); 5] = [
    (0x2500, 0x257F), // box drawing: the panels every dashboard is built from
    (0x2580, 0x259F), // blocks, eighths and shades: bars and sparklines
    (0x25A0, 0x25DF), // geometric shapes: bullets, triangles, quadrants
    (0x2190, 0x2193), // the arrows a status line points with
    (0x2800, 0x28FF), // braille: what btop and friends chart with
];

/// The grid characters outside those ranges: the middle dot, degree sign and
/// plus-minus sign that the DEC special graphics set stands in for.
const GRID_STRAYS: [char; 3] = ['\u{00b7}', '\u{00b0}', '\u{00b1}'];

/// Terminal fonts to try, the most complete first.
///
/// Cascadia Mono ships with Windows Terminal and covers the grid on its own, as
/// do Menlo on macOS and the DejaVu family on Linux. Consolas comes last: it is
/// on every Windows, but it is not a complete terminal face.
const TERMINAL_FONTS: [(&str, &str); 9] = [
    ("Cascadia Mono", r"C:\Windows\Fonts\CascadiaMono.ttf"),
    ("Cascadia Code", r"C:\Windows\Fonts\CascadiaCode.ttf"),
    ("Menlo", "/System/Library/Fonts/Menlo.ttc"),
    ("SF Mono", "/System/Library/Fonts/SFMono-Regular.otf"),
    (
        "DejaVu Sans Mono",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    ),
    (
        "Liberation Mono",
        "/usr/share/fonts/liberation-mono/LiberationMono-Regular.ttf",
    ),
    (
        "Noto Sans Mono",
        "/usr/share/fonts/truetype/noto/NotoSansMono-Regular.ttf",
    ),
    (
        "Ubuntu Mono",
        "/usr/share/fonts/truetype/ubuntu/UbuntuMono-R.ttf",
    ),
    ("Consolas", r"C:\Windows\Fonts\consola.ttf"),
];

/// Build the font table: one monospace face that owns the whole grid, then the
/// symbol and East Asian fallbacks, then hand the lot to egui.
fn setup_fonts(cc: &eframe::CreationContext<'_>, family: &str, size: f32) {
    let mut fonts = FontDefinitions::default();
    install_terminal_font(&mut fonts, family, size);
    add_symbol_fallback(&mut fonts);
    if let Some(cjk) = add_cjk_fallback(&mut fonts) {
        tune_cjk_scale(&mut fonts, cjk, size);
    }
    cc.egui_ctx.set_fonts(fonts);
}

/// Put the chosen monospace face at the head of the terminal family.
///
/// The family named in `config.toml` is tried first, then the candidates in
/// coverage order. A face that owns the whole grid needs nothing else; one that
/// only lacks the glyphs which never meet a neighbour - the eighth blocks, the
/// shades and the braille patterns a chart is drawn from - keeps the row when it
/// is the face that was asked for, and borrows those few from a complete partner
/// scaled onto its column (see `install_grid_partner`). A face that has to borrow
/// box drawing gives way to the next candidate: those meet their neighbours, so
/// a borrowed dash puts a seam through every panel. When nothing installed
/// covers the grid, egui's own embedded Hack heads the family: it needs no file,
/// and its metrics are the same on every machine, which is what a grid wants.
fn install_terminal_font(fonts: &mut FontDefinitions, family: &str, size: f32) {
    let wanted = family.trim().to_lowercase();
    let preferred = TERMINAL_FONTS
        .iter()
        .find(|(name, _)| name.to_lowercase() == wanted);
    if !wanted.is_empty() && preferred.is_none() {
        log::info!("no font file for {wanted} among the terminal candidates");
    }
    let ordered = preferred.into_iter().chain(
        TERMINAL_FONTS
            .iter()
            .filter(move |face| Some(*face) != preferred),
    );
    let grid = grid_glyphs();
    let joined = joined_glyphs();
    let needed = grid.len();
    for face in ordered {
        let (name, path) = *face;
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let data = FontData::from_owned(bytes);
        let covered = face_coverage(name, &data, &grid);
        if covered == needed {
            install_head(fonts, name, data);
            log::info!("terminal font: {name}");
            return;
        }
        let borrowed = needed - covered;
        // The family named in `config.toml` is the one that was asked for, so it
        // keeps the row as long as it can paint every glyph that touches its
        // neighbours; say out loud which few are borrowed rather than leaving it
        // to a debug line nobody enables.
        if Some(*face) == preferred.copied() && face_coverage(name, &data, &joined) == joined.len()
        {
            install_head(fonts, name, data);
            match install_grid_partner(fonts, name, size) {
                Some(partner) => {
                    log::info!("terminal font: {name}, {borrowed} grid glyphs from {partner}")
                }
                None => {
                    log::info!(
                        "terminal font: {name}, {borrowed} grid glyphs left to egui's fallbacks"
                    )
                }
            }
            return;
        }
        let level = if Some(face) == preferred {
            log::Level::Info
        } else {
            log::Level::Debug
        };
        log::log!(
            level,
            "{name} is missing {borrowed} of the {needed} grid glyphs"
        );
    }
    log::info!("terminal font: Hack (embedded)");
}

/// Every character a terminal grid is painted from.
fn grid_glyphs() -> Vec<char> {
    GRID_RANGES
        .iter()
        .flat_map(|(first, last)| *first..=*last)
        .filter_map(char::from_u32)
        .chain(GRID_STRAYS)
        .collect()
}

/// The grid characters a face has to own outright: the box drawing that meets a
/// neighbour across a cell boundary, and the DEC stand-ins, which are painted a
/// cell at a time in the same run as the letters beside them. The rest of the
/// grid - blocks, shades, braille, the odd triangle - sits alone in its cell, so
/// a face may borrow those as long as the borrow costs exactly one column.
fn joined_glyphs() -> Vec<char> {
    (GRID_RANGES[0].0..=GRID_RANGES[0].1)
        .filter_map(char::from_u32)
        .chain(GRID_STRAYS)
        .collect()
}

/// Register `name` as the face the terminal grid is painted from.
fn install_head(fonts: &mut FontDefinitions, name: &str, data: FontData) {
    fonts.font_data.insert(name.to_string(), Arc::new(data));
    let list = fonts.families.entry(FontFamily::Monospace).or_default();
    if !list.iter().any(|face| face.as_str() == name) {
        list.insert(0, name.to_string());
    }
}

/// The size the coverage probe measures a glyph at, in points.
const PROBE_SIZE: f32 = 16.0;

/// How many of `glyphs` `data` paints on its own, with no fallback to lean on.
/// A face that has to borrow a glyph charges nothing for it, so a nonzero
/// advance is what "this face owns this cell" means.
///
/// `FontsView::has_glyph` cannot say. It answers by comparing the face holding
/// the glyph against the face holding the replacement glyph, and a family built
/// from a single face only ever has the second: every glyph the face can paint
/// comes back reported as missing, which once left the terminal on its embedded
/// fallback no matter what was installed.
///
/// A private atlas stands in for the one egui builds, because
/// `Context::set_fonts` only takes effect at the start of the next pass and
/// this has to be settled before the first frame is laid out.
fn face_coverage(name: &str, data: &FontData, glyphs: &[char]) -> usize {
    let font = FontId::monospace(PROBE_SIZE);
    measure(&lone_face(name, data), |fonts| {
        glyphs
            .iter()
            .filter(|ch| fonts.glyph_width(&font, **ch) > 0.0)
            .count()
    })
}

/// A font table holding nothing but `data`, so a probe has no fallback to lean
/// on. See [`face_coverage`] for why the probe has to be a table of one.
fn lone_face(name: &str, data: &FontData) -> FontDefinitions {
    let mut definitions = FontDefinitions::default();
    definitions.font_data.clear();
    definitions.families.clear();
    definitions
        .font_data
        .insert(name.to_string(), Arc::new(data.clone()));
    definitions
        .families
        .insert(FontFamily::Monospace, vec![name.to_string()]);
    definitions
}

/// Queue a complete face behind `head` to paint the grid glyphs it cannot.
///
/// A borrowed glyph is laid out at the fallback's own advance, while one column
/// is worth exactly the advance of the face that owns the row: Consolas charges
/// 0.55 em for a glyph where Cascadia charges 0.59 em, so every borrow lands a
/// twentieth of a column off the grid, and a bar built of eighth blocks turns
/// into a staircase. `FontTweak::scale` moves the whole partner face onto the
/// head's column, which is the only way a borrowed cell sits where the grid put
/// it; the vertical cost of the same scale is a few pixels on a glyph that has
/// no neighbour to line up with.
///
/// Returns the partner's name, or `None` when nothing complete is to be had -
/// a machine with a single font installed, say.
fn install_grid_partner(fonts: &mut FontDefinitions, head: &str, size: f32) -> Option<String> {
    let (name, data) = grid_partner(fonts, head)?;
    let column = advance(fonts, 'M', size);
    let own = advance(&lone_face(&name, &data), 'M', size);
    if column <= 0.0 || own <= 0.0 {
        return None;
    }
    let mut data = data;
    data.tweak = FontTweak {
        scale: (column / own).clamp(0.6, 1.6),
        ..Default::default()
    };
    // Under a name of its own: the same face heads the family outright wherever
    // it covers the grid, and that copy has to keep its own scale.
    let registered = format!("{name} grid");
    fonts.font_data.insert(registered.clone(), Arc::new(data));
    let list = fonts.families.entry(FontFamily::Monospace).or_default();
    if !list.iter().any(|face| face == &registered) {
        let after = list
            .iter()
            .position(|face| face == head)
            .map_or(0, |head| head + 1);
        list.insert(after, registered);
    }
    Some(name)
}

/// The first face able to paint the whole terminal grid, other than `skip`.
///
/// An installed face reads better than a scaled one, so the candidates are
/// walked in coverage order; egui's embedded Hack answers when a machine has
/// nothing else, because it needs no file.
fn grid_partner(fonts: &FontDefinitions, skip: &str) -> Option<(String, FontData)> {
    let needed = grid_glyphs().len();
    for (name, path) in TERMINAL_FONTS {
        if name.eq_ignore_ascii_case(skip) {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let data = FontData::from_owned(bytes);
        if face_coverage(name, &data, &grid_glyphs()) == needed {
            return Some((name.to_string(), data));
        }
    }
    let hack = fonts.font_data.get("Hack")?;
    Some(("Hack".to_string(), hack.as_ref().clone()))
}

/// Run `probe` against a throwaway font atlas built from `definitions`.
fn measure<T>(definitions: &FontDefinitions, probe: impl FnOnce(&mut epaint::FontsView) -> T) -> T {
    let mut atlas = epaint::Fonts::new(epaint::TextOptions::default(), definitions.clone());
    probe(&mut atlas.with_pixels_per_point(1.0))
}

/// The width one character has in `definitions`, in points.
fn advance(definitions: &FontDefinitions, ch: char, size: f32) -> f32 {
    let font = FontId::monospace(size);
    measure(definitions, |fonts| fonts.glyph_width(&font, ch))
}

/// egui's bundled proportional font has no arrows, triangles or dingbats, so
/// every toolbar button using one rendered as an empty box. Segoe UI Symbol
/// covers them all in monochrome; DejaVu is the fallback on Linux.
fn add_symbol_fallback(fonts: &mut FontDefinitions) {
    let candidates: [(&str, &str); 3] = [
        ("Segoe UI Symbol", r"C:\Windows\Fonts\seguisym.ttf"),
        (
            "DejaVu Sans",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ),
        ("Apple Symbols", "/System/Library/Fonts/Apple Symbols.ttf"),
    ];
    install_fallback(fonts, &candidates);
}

/// Chinese dates, file names and program messages need an East Asian face, and
/// its metrics have to be known before it can be kept inside the grid.
fn add_cjk_fallback(fonts: &mut FontDefinitions) -> Option<&'static str> {
    let candidates: [(&str, &str); 4] = [
        ("Microsoft YaHei", r"C:\Windows\Fonts\msyh.ttc"),
        ("SimHei", r"C:\Windows\Fonts\simhei.ttf"),
        (
            "Noto Sans CJK SC",
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        ),
        (
            "Hiragino Sans GB",
            "/System/Library/Fonts/Hiragino Sans GB.ttc",
        ),
    ];
    install_fallback(fonts, &candidates)
}

/// Keep the East Asian fallback from overflowing the two cells an ideograph is
/// charged, shrinking a face whose glyphs are too wide to fit them.
///
/// The Latin side comes from the terminal face that now heads the family, so
/// both are measured on one scale. A face that fits is left exactly as it is:
/// `FontTweak::scale` is uniform, so scaling an ideograph up to fill its pair
/// of cells stretches it taller as well as wider, and lines of Chinese end up
/// crowded both ways - the characters touching their neighbours and pressing on
/// the rows above and below. Narrower than two cells is not a problem: the pen
/// is snapped back onto the grid after every glyph anyway (see `append_cells`),
/// so the leftover space is simply left where it falls.
fn tune_cjk_scale(fonts: &mut FontDefinitions, name: &str, size: f32) {
    let latin = advance(fonts, 'M', size);

    let mut probe = fonts.clone();
    probe
        .families
        .insert(FontFamily::Monospace, vec![name.to_string()]);
    let cjk = advance(&probe, '\u{7528}', size);

    let scale = (2.0 * latin / cjk).min(1.0);
    if latin <= 0.0 || cjk <= 0.0 || scale >= 1.0 {
        return;
    }
    let Some(current) = fonts.font_data.get(name) else {
        return;
    };
    let mut tweaked = (**current).clone();
    tweaked.tweak = FontTweak {
        scale,
        ..Default::default()
    };
    fonts.font_data.insert(name.to_string(), Arc::new(tweaked));
}

/// Load the first font that exists and queue it behind the UI fonts.
/// Returns its name so callers can tweak it further.
fn install_fallback(
    fonts: &mut FontDefinitions,
    candidates: &[(&'static str, &'static str)],
) -> Option<&'static str> {
    let &(name, path) = candidates
        .iter()
        .find(|(_, path)| std::path::Path::new(path).exists())?;
    if !fonts.font_data.contains_key(name) {
        let bytes = std::fs::read(path).ok()?;
        fonts
            .font_data
            .insert(name.to_string(), Arc::new(FontData::from_owned(bytes)));
    }
    for family in [FontFamily::Monospace, FontFamily::Proportional] {
        let list = fonts.families.entry(family).or_default();
        if list.iter().any(|f| f == name) {
            continue;
        }
        // Ahead of the colour-emoji fonts: the emoji-icon font hides most of its
        // shapes behind OpenType ligatures, so egui draws a box for them.
        let at = list
            .iter()
            .position(|f| f.starts_with("Noto") || f.starts_with("emoji"))
            .unwrap_or(list.len());
        list.insert(at, name.to_string());
    }
    Some(name)
}

impl App {
    /// Repaint the whole shell with the tokens of the chosen theme.
    fn apply_theme(&self, ctx: &Context) {
        theme::apply(
            ctx,
            self.store.config.theme,
            &self.palette,
            self.store.config.font_size,
        );
        // The native caption follows the theme too, through DWM rather than
        // winit or a self-drawn frame.
        #[cfg(target_os = "windows")]
        super::windows_caption::follow(ctx, &theme::tokens(self.store.config.theme, &self.palette));
    }

    fn sync_config(&mut self, ctx: &Context) {
        let lang = resolve_lang(&self.store.config.language);
        if lang != i18n::current() {
            i18n::set(lang);
            ctx.request_repaint();
        }
        let palette = self.store.config.palette();
        let palette_changed = palette != self.palette;
        let font = FontId::monospace(self.store.config.font_size);
        let font_changed = font != self.font;
        if palette_changed {
            for tab in &self.tabs {
                let mut emu = tab.emu.lock().unwrap();
                emu.set_palette_colors(palette.foreground, palette.background);
            }
            self.palette = palette;
        }
        // The font atlas only exists once a frame is being laid out, which is
        // why the grid is measured here rather than in `with_startup`: the
        // first pass takes it, and so does any pass where the face, its size,
        // the requested line spacing or the scale the rows are drawn at has moved.
        let spacing = self.store.config.line_spacing;
        let scale = ctx.pixels_per_point();
        if font_changed || spacing != self.spacing || scale != self.scale || self.grid.cell.y <= 0.0
        {
            self.grid = Grid::measure(ctx, &font, spacing);
            self.spacing = spacing;
            self.scale = scale;
            self.font = font;
            ctx.request_repaint();
        }
        if palette_changed || font_changed {
            self.apply_theme(ctx);
            ctx.request_repaint();
        }
    }
}

// ---------------------------------------------------------------------------
// eframe::App
// ---------------------------------------------------------------------------

impl eframe::App for App {
    fn logic(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.ctx = Some(ctx.clone());
        #[cfg(windows)]
        self.poll_launches(ctx);
        self.apply_theme(ctx);
        self.poll_prompts();
        self.poll_updater(ctx);
        if self.poll_connections() {
            // A session that went away is worth announcing now rather than the
            // next time the window is touched.
            ctx.request_repaint();
        }
        if self.queue.active() > 0 && !self.show_transfers {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        // A download paints a moving bar, so it asks for its own frames.
        if self.updater.status().busy() {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
        // A session that is supposed to be running is worth another look even
        // while nobody types: a peer that dies outright can leave the shell
        // waiting for a message that will never arrive, and nothing else would
        // ask for the frame that notices it has gone.
        if self
            .tabs
            .iter()
            .any(|tab| tab.status.lock().unwrap().is_live())
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(1_000));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Browser and transfer jobs call `tokio::spawn` straight from the UI.
        let _guard = self.runtime.enter();
        let ctx = ui.ctx().clone();

        if ctx.input(|input| input.viewport().close_requested()) {
            let mut pending_edits = false;
            for tab in &mut self.tabs {
                if let Some(browser) = &mut tab.browser {
                    pending_edits |= !browser.close_editors();
                }
            }
            if pending_edits {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            }
        }

        self.sync_config(&ctx);
        self.record_window_size(&ctx);
        self.tick_blink(&ctx);

        if self.security.is_none() && self.sync.is_none() && self.storage_error.is_none() {
            let shortcuts = self.take_shortcuts(&ctx);
            self.run_shortcuts(shortcuts, &ctx);
        }

        // Only the session on screen is worth polling; the others keep their
        // last sample until they come back into view.
        for (index, tab) in self.tabs.iter().enumerate() {
            let idle = index != self.active
                || !self.store.config.show_statusbar
                || !self.store.config.show_server_monitor
                || tab.session.jumpserver;
            tab.monitor.set_paused(idle);
        }

        self.menu_bar(ui);
        if self.store.config.show_toolbar {
            self.tool_bar(ui);
        }
        if self.store.config.show_statusbar {
            self.status_bar(ui);
        }
        if self.store.config.show_sidebar {
            let width = self.store.config.sidebar_width;
            egui::Panel::left("sidebar")
                .resizable(true)
                .min_size(160.0)
                .default_size(width)
                .show(ui, |ui| {
                    if self.store.sessions_locked() {
                        ui.label(t!(
                            "Without unlocking, new sessions are temporary and will not be saved."
                        ));
                        if ui.button(t!("Unlock")).clicked() {
                            self.security =
                                Some(super::security::SecurityDialog::manage(&self.store));
                        }
                        ui.separator();
                    }
                    // Sessions with a live tab light up in the tree.
                    let live: Vec<String> = self
                        .tabs
                        .iter()
                        .filter(|tab| tab.status.lock().unwrap().is_live())
                        .map(|tab| tab.session.target())
                        .collect();
                    crate::ui::fill_available(ui, |ui| {
                        let actions = self.sidebar.ui(ui, &self.store.sessions, &live);
                        self.apply_sidebar_actions(actions);
                    });
                });
        }

        let surface = ui.visuals().panel_fill;
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(surface).inner_margin(Margin {
                top: 0,
                bottom: 8,
                left: 8,
                right: 8,
            }))
            .show(ui, |ui| {
                self.tab_bar(ui);
                self.tab_content(ui);
            });

        for tab in &mut self.tabs {
            if let Some(browser) = &mut tab.browser {
                browser.editors_ui(&ctx);
            }
        }
        self.dialogs(&ctx);
    }

    fn on_exit(&mut self) {
        if let Err(err) = self.store.save() {
            log::warn!("saving settings: {err}");
        }
        if self.restarting {
            // Release the launch endpoint before starting the updated binary.
            #[cfg(windows)]
            self.instance.take();
            update::relaunch();
        }
    }
}
// ---------------------------------------------------------------------------
// Background state -> UI
// ---------------------------------------------------------------------------

/// An application-wide keyboard shortcut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shortcut {
    NewTab,
    NewSession,
    CloseTab,
    ToggleBrowser,
    ToggleSidebar,
    Copy,
    Paste,
    NextTab,
    PrevTab,
    GotoTab(usize),
    Reconnect,
    Settings,
    Transfers,
}

/// Application shortcuts.
///
/// A shell swallows most bare `Ctrl` chords (`Ctrl+A` beginning of line,
/// `Ctrl+W` delete word, `Ctrl+T` transpose, `Ctrl+L` clear line, ...),
/// so everything the application owns is `Ctrl+Shift` or `Alt` based and
/// plain `Ctrl` chords are always forwarded to the remote side untouched.
fn match_shortcut(key: egui::Key, m: egui::Modifiers) -> Option<Shortcut> {
    use egui::Key as K;
    if m.ctrl && m.shift && !m.alt {
        return match key {
            K::C => Some(Shortcut::Copy),
            K::V => Some(Shortcut::Paste),
            K::T => Some(Shortcut::NewTab),
            K::N => Some(Shortcut::NewSession),
            K::W => Some(Shortcut::CloseTab),
            K::B => Some(Shortcut::ToggleBrowser),
            K::H => Some(Shortcut::ToggleSidebar),
            K::S => Some(Shortcut::Settings),
            K::U => Some(Shortcut::Transfers),
            K::R => Some(Shortcut::Reconnect),
            K::Tab => Some(Shortcut::PrevTab),
            _ => None,
        };
    }
    if m.ctrl && !m.shift && !m.alt {
        return match key {
            K::Tab => Some(Shortcut::NextTab),
            _ => None,
        };
    }

    if m.alt && !m.ctrl && !m.shift {
        if let Some(shortcut) = tab_number(key) {
            return Some(shortcut);
        }
        return match key {
            K::ArrowRight => Some(Shortcut::NextTab),
            K::ArrowLeft => Some(Shortcut::PrevTab),
            _ => None,
        };
    }
    None
}

/// `Alt+1` .. `Alt+9` jump straight to a tab, `Alt+0` to the tenth.
///
/// `Alt` plus a letter is deliberately absent: bash and zsh use `Alt+B`,
/// `Alt+F` and friends to move by word.
fn tab_number(key: egui::Key) -> Option<Shortcut> {
    use egui::Key as K;
    let index = match key {
        K::Num1 => 0,
        K::Num2 => 1,
        K::Num3 => 2,
        K::Num4 => 3,
        K::Num5 => 4,
        K::Num6 => 5,
        K::Num7 => 6,
        K::Num8 => 7,
        K::Num9 => 8,
        K::Num0 => 9,
        _ => return None,
    };
    Some(Shortcut::GotoTab(index))
}

impl App {
    fn poll_prompts(&mut self) {
        if self.pending.is_some() {
            return;
        }
        if let Ok(request) = self.prompts.try_recv() {
            self.pending = Some(Pending {
                request,
                buffer: ChallengeBuffer::default(),
            });
            if let Some(ctx) = self.ctx.clone() {
                ctx.request_repaint();
            }
        }
    }

    /// Fold what the update worker last said into the settings, and ask again
    /// once the answer has gone stale. A first frame that has never asked is
    /// what starts the startup check, so there is only one path to follow.
    fn poll_updater(&mut self, ctx: &Context) {
        let status = self.updater.status();
        if status.checked_at != self.update_seen {
            self.update_seen = status.checked_at;
            let now = std::time::SystemTime::now();
            if status.error.is_some() {
                // An answer that never arrived is not worth writing down - it
                // would buy six hours of silence after one missed flight. It is
                // worth remembering for a few minutes, so that a laptop with no
                // signal is not left asking again on every frame.
                self.update_failed_at = Some(now);
            } else {
                self.update_failed_at = None;
                if let Some(checked) = status.checked_at {
                    self.store.config.last_update_check = update::epoch_seconds(checked);
                    self.dirty = true;
                }
            }
        }
        if self.updater.busy() || !update::is_due(&self.store.config) {
            return;
        }
        const RETRY: std::time::Duration = std::time::Duration::from_secs(5 * 60);
        let due_again = self.update_failed_at.is_none_or(|failed| {
            std::time::SystemTime::now()
                .duration_since(failed)
                .map_or(true, |gone| gone >= RETRY)
        });
        if due_again {
            self.updater.check(ctx);
        }
    }

    /// Close the window with the new binaries already on disk; `on_exit` starts
    /// the program they belong to.
    fn restart_for_update(&mut self) {
        self.restarting = true;
        self.show_update = false;
        if let Some(ctx) = self.ctx.clone() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    /// Notice a connection that died without saying so, and report whether a
    /// session has just ended.
    ///
    /// A transport killed outright - a laptop closed, a server rebooted, a cable
    /// pulled - can leave the shell channel waiting for a message that will never
    /// come, so no event ever tells the interface the session is over. The
    /// transport itself knows, and it is asked here.
    fn poll_connections(&mut self) -> bool {
        let mut ended = false;
        for tab in &mut self.tabs {
            let mut status = tab.status.lock().unwrap();
            if let Status::Running = *status {
                let gone = tab
                    .conn
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|conn| !conn.is_alive());
                if gone {
                    *status = Status::Closed(None);
                    ended = true;
                }
            }
        }
        ended
    }

    fn tick_blink(&mut self, ctx: &Context) {
        let config = &self.store.config;
        if !config.cursor_blink {
            self.cursor_on = true;
            return;
        }
        let now = ctx.input(|i| i.time);
        let interval = config.blink_ms.max(100) as f64 / 1000.0;
        if now - self.blink_at >= interval {
            self.blink_at = now;
            self.cursor_on = !self.cursor_on;
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(config.blink_ms));
    }

    fn record_window_size(&mut self, ctx: &Context) {
        let rect = ctx.content_rect();
        self.store.config.window_width = rect.width().max(400.0);
        self.store.config.window_height = rect.height().max(300.0);
    }

    fn take_shortcuts(&self, ctx: &Context) -> Vec<Shortcut> {
        let mut found = Vec::new();
        ctx.input_mut(|i| {
            let mut index = 0;
            while index < i.events.len() {
                let hit = match i.events[index] {
                    egui::Event::Key {
                        key,
                        pressed: true,
                        modifiers,
                        ..
                    } => match_shortcut(key, modifiers),
                    _ => None,
                };
                if let Some(shortcut) = hit {
                    found.push(shortcut);
                    i.events.remove(index);
                } else {
                    index += 1;
                }
            }
        });
        found
    }

    fn run_shortcuts(&mut self, shortcuts: Vec<Shortcut>, ctx: &Context) {
        for shortcut in shortcuts {
            match shortcut {
                Shortcut::NewTab => {
                    let session = self.store.config.new_session(Protocol::Local);
                    self.launch(session);
                }
                Shortcut::NewSession => {
                    let protocol = self.store.config.default_protocol;
                    let session = self.store.config.new_session(protocol);
                    self.editor = Some(
                        dialogs::SessionEditor::new(session, t!("New session"))
                            .with_store_passwords(self.store.config.store_passwords),
                    );
                    self.editor_index = None;
                }
                Shortcut::CloseTab => self.close_active_tab(),
                Shortcut::ToggleBrowser => self.toggle_browser(),
                Shortcut::ToggleSidebar => {
                    self.store.config.show_sidebar = !self.store.config.show_sidebar;
                }
                Shortcut::Copy => self.copy_selection(ctx),
                Shortcut::Paste => self.paste_clipboard(),
                Shortcut::NextTab => self.cycle_tab(1),
                Shortcut::PrevTab => self.cycle_tab(-1),
                Shortcut::GotoTab(index) => self.goto_tab(index),
                Shortcut::Reconnect => self.reconnect_active(),
                Shortcut::Settings => self.show_settings = true,
                Shortcut::Transfers => self.show_transfers = true,
            }
        }
    }

    /// Close a tab and open the same session again.
    ///
    /// `new_tab` puts the session at the end of the strip and looks at it, so
    /// what the user asked for is what ends up on screen.
    fn reconnect(&mut self, index: usize) {
        let Some(session) = self.tabs.get(index).map(|tab| tab.session.clone()) else {
            return;
        };
        if self.close_tab(index) {
            self.launch(session);
        }
    }

    /// Close the tab on screen and open the same session again.
    fn reconnect_active(&mut self) {
        let index = self.active;
        self.reconnect(index);
    }

    fn cycle_tab(&mut self, delta: isize) {
        if self.tabs.is_empty() {
            return;
        }
        let count = self.tabs.len() as isize;
        self.goto_tab((self.active as isize + delta).rem_euclid(count) as usize);
    }

    fn toggle_browser(&mut self) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            if tab.session.protocol.is_remote() {
                if tab.browser.is_none() {
                    tab.browser = Some(Browser::new());
                }
                tab.show_browser = !tab.show_browser;
            }
        }
    }

    fn copy_selection(&mut self, ctx: &Context) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        if let Some(selection) = tab.view.selection {
            let text = tab
                .emu
                .lock()
                .unwrap()
                .text_between(selection.start, selection.end);
            if !text.is_empty() {
                ctx.copy_text(text);
            }
        }
    }

    fn paste_clipboard(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let Some(text) = term_widget::clipboard_text() else {
            return;
        };
        let state = tab.emu.lock().unwrap().state();
        let bytes = crate::terminal::InputEncoder(state).paste(&text);
        if let Some(backend) = tab.backend.lock().unwrap().as_ref() {
            backend.send(bytes);
        }
    }

    fn close_active_tab(&mut self) {
        self.request_close_tabs(self.active, CloseTabs::Current);
    }

    /// The tab strip shortcuts, kept separate so the tests can prove that a
    /// bare `Ctrl` chord always reaches the shell.
    fn goto_tab(&mut self, index: usize) {
        if index < self.tabs.len() {
            self.active = index;
            self.tabs[index].view.want_focus = true;
        }
    }

    fn apply_sidebar_actions(&mut self, actions: sidebar::Actions) {
        for index in actions.connect {
            if let Some(session) = self.store.sessions.get(index).cloned() {
                self.launch(session);
            }
        }
        if let Some(index) = actions.edit {
            if let Some(session) = self.store.sessions.get(index).cloned() {
                self.editor = Some(
                    dialogs::SessionEditor::new(session, t!("Session properties"))
                        .with_store_passwords(self.store.config.store_passwords),
                );
                self.editor_index = Some(index);
            }
        }
        if let Some(index) = actions.duplicate {
            if let Some(mut session) = self.store.sessions.get(index).cloned() {
                session.name = t!("{0} (copy)", session.name);
                self.store.sessions.push(session);
                self.dirty = true;
            }
        }
        if let Some(index) = actions.delete {
            self.store.remove(index);
            self.dirty = true;
        }
        if let Some((protocol, folder)) = actions.new_session {
            let mut session = self.store.config.new_session(protocol);
            session.folder = folder;
            self.editor = Some(
                dialogs::SessionEditor::new(session, t!("New session"))
                    .with_store_passwords(self.store.config.store_passwords),
            );
            self.editor_index = None;
        }
        if let Some(folder) = actions.new_folder {
            let title = if folder.is_empty() {
                t!("New folder").to_string()
            } else {
                t!("New folder in {0}", folder)
            };
            let value = if folder.is_empty() {
                t!("New folder").to_string()
            } else {
                format!("{folder}/{}", t!("New folder"))
            };
            self.name_prompt = Some(NamePrompt {
                title,
                value,
                kind: NameKind::NewFolder,
            });
        }
        if let Some(folder) = actions.rename_folder {
            self.name_prompt = Some(NamePrompt {
                title: t!("Rename {0}", folder),
                value: folder.clone(),
                kind: NameKind::RenameFolder(folder),
            });
        }
        if let Some(folder) = actions.delete_folder {
            self.store.delete_folder(&folder);
            self.dirty = true;
        }
        if actions.open_settings {
            self.show_settings = true;
        }
        if actions.import_sessions {
            self.import = Some(super::import::ImportDialog::default());
        }
    }
}
// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

impl App {
    fn menu_bar(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        egui::Panel::top("menubar").show(ui, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                egui::menu::MenuButton::new(t!("Session")).ui(ui, |ui| {
                    if ui.button(t!("Import SSH sessions...")).clicked() {
                        self.import = Some(super::import::ImportDialog::default());
                        ui.close();
                    }
                    if ui.button(t!("New local terminal\tCtrl+Shift+T")).clicked() {
                        let session = self.store.config.new_session(Protocol::Local);
                        self.launch(session);
                        ui.close();
                    }
                    if ui.button(t!("New SSH session...\tCtrl+Shift+N")).clicked() {
                        let session = self.store.config.new_session(Protocol::Ssh);
                        self.editor = Some(
                            dialogs::SessionEditor::new(session, t!("New session"))
                                .with_store_passwords(self.store.config.store_passwords),
                        );
                        self.editor_index = None;
                        ui.close();
                    }
                    if ui.button(t!("New SFTP browser")).clicked() {
                        let session = self.store.config.new_session(Protocol::Sftp);
                        self.editor = Some(
                            dialogs::SessionEditor::new(session, t!("New SFTP session"))
                                .with_store_passwords(self.store.config.store_passwords),
                        );
                        self.editor_index = None;
                        ui.close();
                    }
                    ui.separator();
                    if ui.button(t!("Reconnect\tCtrl+Shift+R")).clicked() {
                        self.reconnect_active();
                        ui.close();
                    }
                    if ui.button(t!("Close tab\tCtrl+Shift+W")).clicked() {
                        self.close_active_tab();
                        ui.close();
                    }
                });

                egui::menu::MenuButton::new(t!("Terminal")).ui(ui, |ui| {
                    if ui.button(t!("Copy\tCtrl+Shift+C")).clicked() {
                        self.copy_selection(&ctx);
                        ui.close();
                    }
                    if ui.button(t!("Paste\tCtrl+Shift+V")).clicked() {
                        self.paste_clipboard();
                        ui.close();
                    }
                    ui.separator();
                    if ui.button(t!("Toggle SFTP browser\tCtrl+Shift+B")).clicked() {
                        self.toggle_browser();
                        ui.close();
                    }
                    if ui.button(t!("Toggle sidebar\tCtrl+Shift+H")).clicked() {
                        self.store.config.show_sidebar = !self.store.config.show_sidebar;
                        ui.close();
                    }
                });

                egui::menu::MenuButton::new(t!("Transfers")).ui(ui, |ui| {
                    if ui.button(t!("Show transfer queue")).clicked() {
                        self.show_transfers = true;
                        ui.close();
                    }
                    if ui.button(t!("Clear finished")).clicked() {
                        self.queue.clear_finished();
                        ui.close();
                    }
                });

                egui::menu::MenuButton::new(t!("Settings")).ui(ui, |ui| {
                    if ui.button(t!("Configuration...")).clicked() {
                        self.show_settings = true;
                        ui.close();
                    }
                    for name in Palette::names() {
                        if ui
                            .selectable_label(
                                self.store.config.palette == name,
                                t!("Palette: {0}", name),
                            )
                            .clicked()
                        {
                            self.store.config.palette = name.to_string();
                            ui.close();
                        }
                    }
                });

                egui::menu::MenuButton::new(t!("Help")).ui(ui, |ui| {
                    if ui.button(t!("About ImGoSSH")).clicked() {
                        self.show_about = true;
                        ui.close();
                    }
                    if ui.button(t!("GitHub repository")).clicked() {
                        ui.ctx()
                            .open_url(egui::OpenUrl::same_tab(crate::config::REPOSITORY_URL));
                        ui.close();
                    }
                    if ui.button(t!("Open settings folder")).clicked() {
                        let dir = crate::config::store_dir();
                        let _ = std::fs::create_dir_all(&dir);
                        open_in_file_manager(&dir);
                        ui.close();
                    }
                    ui.separator();
                    if ui.button(t!("Check for updates...")).clicked() {
                        self.show_update = true;
                        // A manual check means the user wants an answer now, so
                        // the six-hour rule is set aside; a running download is
                        // left alone because `check` will not interrupt it.
                        self.updater.check(&ctx);
                        ui.close();
                    }
                });

                // The notice belongs to the bar itself, not to a menu: a new
                // version should be seen without anybody hunting for it.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.update_notice(ui);
                });
            });
        });
    }

    /// The notice at the right end of the menu bar: quiet unless something can
    /// be acted on, and silent about a version the user chose to skip.
    fn update_notice(&mut self, ui: &mut Ui) {
        let status = self.updater.status();
        let muted = theme::muted(ui);
        let (text, hovered) = match status.stage {
            update::Stage::Available => {
                let version = status.available();
                if version
                    .as_ref()
                    .is_some_and(|version| update::is_skipped(&self.store.config, version))
                {
                    return;
                }
                let label = match &version {
                    Some(version) => t!("New version {0}", version.text()).to_string(),
                    None => t!("Update available").to_string(),
                };
                (label, t!("Click to see what is new"))
            }
            update::Stage::Ready => (
                t!("Restart to finish").to_string(),
                t!("The new version is installed"),
            ),
            update::Stage::Downloading => (
                t!("Downloading {0}%", (status.percent() * 100.0) as i32).to_string(),
                t!("Click to watch the download"),
            ),
            update::Stage::Verifying => (
                t!("Checking the checksum").to_string(),
                t!("Click to watch the update"),
            ),
            update::Stage::Installing => (
                t!("Installing the update").to_string(),
                t!("Click to watch the update"),
            ),
            _ => return,
        };
        let noticed = if matches!(
            status.stage,
            update::Stage::Available | update::Stage::Ready
        ) {
            theme::primary(ui, egui::RichText::new(text).size(11.5))
        } else {
            theme::ghost(ui, egui::RichText::new(text).size(11.5).color(muted))
        };
        if noticed.on_hover_text(hovered).clicked() {
            self.show_update = true;
        }
    }

    fn tool_bar(&mut self, ui: &mut Ui) {
        let muted = theme::muted(ui);
        let accent = theme::accent(ui);
        let hover = ui.visuals().widgets.hovered.weak_bg_fill;
        let active = self.queue.active();
        egui::Panel::top("toolbar")
            .frame(theme::bar(ui))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if theme::ghost(ui, t!("\u{1f5a5} SSH"))
                        .on_hover_text(t!("New SSH session"))
                        .clicked()
                    {
                        let session = self.store.config.new_session(Protocol::Ssh);
                        self.editor = Some(
                            dialogs::SessionEditor::new(session, t!("New session"))
                                .with_store_passwords(self.store.config.store_passwords),
                        );
                        self.editor_index = None;
                    }
                    if theme::ghost(ui, t!("\u{25b6} Local"))
                        .on_hover_text(t!("New local terminal"))
                        .clicked()
                    {
                        let session = self.store.config.new_session(Protocol::Local);
                        self.launch(session);
                    }
                    if theme::ghost(ui, t!("\u{1f4c1} SFTP"))
                        .on_hover_text(t!("New SFTP browser"))
                        .clicked()
                    {
                        let session = self.store.config.new_session(Protocol::Sftp);
                        self.editor = Some(
                            dialogs::SessionEditor::new(session, t!("New SFTP session"))
                                .with_store_passwords(self.store.config.store_passwords),
                        );
                        self.editor_index = None;
                    }
                    ui.separator();
                    if theme::ghost(ui, t!("\u{1f4e4} Transfers"))
                        .on_hover_text(t!("Show transfer queue"))
                        .clicked()
                    {
                        self.show_transfers = true;
                    }
                    if active > 0 {
                        let count = t!("{0} transfer(s)", active).to_string();
                        theme::badge(ui, &count, accent, hover);
                    }
                    if theme::ghost(ui, t!("\u{2699} Settings"))
                        .on_hover_text(t!("Configuration..."))
                        .clicked()
                    {
                        self.show_settings = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new(t!("ImGoSSH")).size(12.0).color(muted));
                    });
                });
            });
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        let index = self.active;
        let bar = self.tabs.get(index).map(|tab| {
            let status = tab.status.lock().unwrap().clone();
            let (rows, cols) = tab.emu.lock().unwrap().size();
            let tunnels = tab
                .conn
                .lock()
                .unwrap()
                .as_ref()
                .map(|conn| conn.active_tunnels().len())
                .unwrap_or(0);
            SessionBar {
                status,
                size: format!("{cols} x {rows}"),
                tunnels,
                target: tab.session.target(),
                remote: tab.session.protocol.is_remote(),
                monitor: self.store.config.show_server_monitor
                    && tab.session.protocol.is_remote()
                    && !tab.session.jumpserver,
                info: tab.monitor.snapshot(),
            }
        });
        let muted = theme::muted(ui);
        let (good, warn, bad, idle) = theme::tones(ui);
        egui::Panel::bottom("statusbar")
            .frame(theme::bar(ui))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let Some(bar) = bar else {
                        ui.label(
                            egui::RichText::new(t!(
                                "No session - double-click a session on the left, or press Ctrl+Shift+T"
                            ))
                            .size(12.0)
                            .color(muted),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            version_label(ui, muted);
                        });
                        return;
                    };
                    let live = bar.status.is_live();
                    let color = match &bar.status {
                        Status::Running => good,
                        Status::Connecting => warn,
                        Status::Failed(_) => bad,
                        Status::Closed(_) => idle,
                    };
                    theme::dot(ui, color);
                    ui.label(egui::RichText::new(bar.status.label()).size(12.0).color(color));
                    ui.separator();
                    if bar.remote {
                        ui.label(egui::RichText::new(bar.target).size(12.0).color(muted));
                        ui.separator();
                    }
                    ui.label(egui::RichText::new(bar.size).size(12.0).color(muted));
                    if bar.tunnels > 0 {
                        ui.separator();
                        ui.label(
                            egui::RichText::new(t!("{0} tunnel(s)", bar.tunnels))
                                .size(12.0)
                                .color(muted),
                        );
                    }
                    ui.separator();
                    // The monitor takes whatever room is left and clips rather than
                    // sliding under the version label.
                    let width = (ui.available_width() - 56.0).max(80.0);
                    ui.allocate_ui(Vec2::new(width, ui.available_height()), |ui| {
                        if !bar.monitor {
                            return;
                        }
                        match bar.info.as_ref() {
                            Some(info) => monitor_bar(ui, info),
                            None if live => {
                                ui.label(
                                    egui::RichText::new(t!("reading server stats\u{2026}"))
                                        .size(11.5)
                                        .color(muted),
                                );
                            }
                            None => {}
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        version_label(ui, muted);
                    });
                });
            });
    }

    fn tab_bar(&mut self, ui: &mut Ui) {
        if self.tabs.is_empty() {
            return;
        }
        let (good, warn, bad, idle) = theme::tones(ui);
        let surface = ui.visuals().panel_fill;
        let mut select = None;
        let mut close = None;
        let mut rename = None;
        egui::Frame::new()
            .fill(surface)
            .inner_margin(Margin {
                top: 7,
                bottom: 0,
                left: 0,
                right: 0,
            })
            .show(ui, |ui| {
                egui::ScrollArea::horizontal()
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 3.0;
                            for (index, tab) in self.tabs.iter().enumerate() {
                                let title = tab.title();
                                let short = crate::util::truncate_chars(&title, 24);
                                let label = format!("{} {}", tab.session.protocol.icon(), short);
                                let status = tab.status.lock().unwrap().clone();
                                let dot = match &status {
                                    Status::Running => good,
                                    Status::Connecting => warn,
                                    Status::Failed(_) => bad,
                                    Status::Closed(_) => idle,
                                };
                                let (response, close_button) =
                                    tab_button(ui, &label, dot, index == self.active, index);
                                if close_button.clicked() {
                                    close = Some((index, CloseTabs::Current));
                                } else if response.clicked() {
                                    select = Some(index);
                                }
                                let menu = |ui: &mut Ui,
                                            rename: &mut Option<usize>,
                                            close: &mut Option<(usize, CloseTabs)>| {
                                    if ui.button(t!("Rename tab")).clicked() {
                                        *rename = Some(index);
                                        ui.close();
                                    }
                                    ui.separator();
                                    if let Some(mode) = tab_close_menu(ui, index, self.tabs.len()) {
                                        *close = Some((index, mode));
                                    }
                                };
                                // A right-click answers on either half of the tab.
                                close_button.context_menu(|ui| menu(ui, &mut rename, &mut close));
                                response.context_menu(|ui| menu(ui, &mut rename, &mut close));
                            }
                            if theme::ghost(ui, t!("+"))
                                .on_hover_text(t!("New local terminal"))
                                .clicked()
                            {
                                select = Some(usize::MAX);
                            }
                        });
                    });
                theme::hairline(ui);
            });

        if select == Some(usize::MAX) {
            let session = self.store.config.new_session(Protocol::Local);
            self.launch(session);
            return;
        }
        if let Some(index) = select {
            self.goto_tab(index);
        }
        if let Some(index) = rename {
            if let Some(tab) = self.tabs.get_mut(index) {
                tab.session.name = format!("{} *", tab.session.name);
            }
        }
        if let Some((index, mode)) = close {
            self.request_close_tabs(index, mode);
        }
    }

    fn tab_content(&mut self, ui: &mut Ui) {
        if self.tabs.is_empty() || self.active >= self.tabs.len() {
            if self.tabs.is_empty() {
                self.welcome(ui);
                return;
            }
            self.active = 0;
        }
        let index = self.active;
        let show_browser = self.tabs[index].show_browser;
        let kind = self.tabs[index].kind;
        let workspace_conn = self.tabs[index].conn.lock().unwrap().as_ref().cloned();

        if let Some(error) = self.tabs[index]
            .conn
            .lock()
            .unwrap()
            .as_ref()
            .and_then(Connection::workspace_error)
        {
            let message = if error.contains("sshfs is not installed") {
                "反向工作区未挂载：需要在服务器安装 sshfs".to_string()
            } else {
                format!("反向工作区未启用：{error}")
            };
            ui.colored_label(Color32::YELLOW, message);
        }

        if let Some(info) = workspace_conn.as_ref().and_then(Connection::workspace_info) {
            ui.horizontal_wrapped(|ui| {
                ui.label(t!("Reverse workspace"));
                if info.mounts.len() > 1 {
                    ui.label(t!("{0} mounts", info.mounts.len()));
                }
                if !info.url.is_empty() {
                    ui.label(&info.url);
                }
                if !info.url.is_empty() && ui.button(t!("Copy server setup command")).clicked() {
                    ui.ctx().copy_text(info.setup_command());
                }
                if info.allow_exec
                    && ui.button(t!("Run on client")).clicked()
                    && self.workspace_runner.is_none()
                {
                    if let Some(conn) = workspace_conn.clone() {
                        self.workspace_runner = Some(WorkspaceRunner {
                            conn,
                            data: Arc::new(Mutex::new(WorkspaceRunData {
                                command: String::new(),
                                cwd: String::new(),
                                timeout_secs: 300,
                                job_id: None,
                                status: String::new(),
                                stdout: String::new(),
                                stderr: String::new(),
                                exit_code: None,
                                error: None,
                                running: false,
                            })),
                        });
                    }
                }
            });
            for mount in &info.mounts {
                // Windows canonical paths may carry the internal long-path
                // prefix. It is useful to the filesystem but confusing in a
                // status message, so show the configured path to the user.
                let local_path = mount
                    .local_path
                    .strip_prefix("\\\\?\\")
                    .unwrap_or(&mount.local_path);
                if mount.mounted {
                    ui.label(t!("Mounted {0}:{1}", local_path, mount.remote_path));
                } else if let Some(error) = &mount.error {
                    let message = if error.contains("sshfs is not installed") {
                        format!("{}：挂载失败，需要在服务器安装 sshfs", mount.remote_path)
                    } else {
                        format!("{}：挂载失败：{}", mount.remote_path, error)
                    };
                    ui.colored_label(Color32::YELLOW, message);
                }
            }
        }

        if show_browser && kind == TabKind::Terminal {
            let queue = self.queue.clone();
            let width = self.store.config.sftp_width;
            // The browser docks beside the terminal, on the right.
            let dock = egui::Panel::right("sftp-panel")
                .resizable(true)
                .default_size(width)
                .size_range(260.0..=900.0)
                .show(ui, |ui| {
                    // The dock keeps the width the user left it at: the browser
                    // is clipped to it instead of asking for a wider one.
                    crate::ui::fill_available(ui, |ui| self.browser_pane(ui, index, &queue));
                });
            let docked = dock.response.rect.width().round();
            if (self.store.config.sftp_width - docked).abs() > 1.0 {
                self.store.config.sftp_width = docked;
            }
        }

        match kind {
            TabKind::Terminal => {
                let palette = self.palette.clone();
                let font = self.font.clone();
                let grid = self.grid;
                let cursor_on = self.cursor_on;
                self.terminal_pane(ui, index, &palette, &font, grid, cursor_on);
            }
            TabKind::Sftp => {
                let queue = self.queue.clone();
                self.browser_pane(ui, index, &queue);
            }
            TabKind::Scp => {
                let queue = self.queue.clone();
                self.scp_pane(ui, index, &queue);
            }
        }
    }

    fn terminal_pane(
        &mut self,
        ui: &mut Ui,
        index: usize,
        palette: &Palette,
        font: &FontId,
        grid: Grid,
        cursor_on: bool,
    ) {
        // The server can repaint the palette through OSC 4/10/11/12.
        let palette = self.tabs[index]
            .emu
            .lock()
            .unwrap()
            .effective_palette(palette);
        let style = TermStyle {
            font: font.clone(),
            grid,
            palette: &palette,
            cursor_on,
            pad: 10.0,
            radius: 11.0,
            border: theme::border(ui),
        };
        let status = self.tabs[index].status.lock().unwrap().clone();
        let local = self.tabs[index].session.protocol == Protocol::Local;
        let notice = closed_notice(ui, &status, local);
        let tab = &mut self.tabs[index];
        // Each shell owns its focus/IME identity even when tabs share a pane.
        let (out, response) = ui
            .push_id(Arc::as_ptr(&tab.emu), |ui| {
                term_widget::show(
                    ui,
                    &tab.emu,
                    &tab.backend,
                    &mut tab.view,
                    &style,
                    notice.as_ref(),
                )
            })
            .inner;

        if let Some((rows, cols)) = out.resized {
            if let Some(backend) = tab.backend.lock().unwrap().as_ref() {
                backend.resize(rows, cols);
            }
        }
        if let Some(text) = out.copy {
            ui.ctx().copy_text(text);
        }
        let (resize, osc52) = {
            let mut emu = tab.emu.lock().unwrap();
            (emu.pending_resize.take(), emu.clipboard_request.take())
        };
        if let Some((rows, cols)) = resize {
            if let Some(backend) = tab.backend.lock().unwrap().as_ref() {
                backend.resize(rows, cols);
            }
        }
        if let Some(text) = osc52 {
            ui.ctx().copy_text(text);
        }

        let bell = tab.emu.lock().unwrap().bell;
        if bell != tab.bell_seen {
            tab.bell_seen = bell;
            tab.flash = ui.input(|i| i.time);
        }

        let was_open = response.context_menu_opened();
        let action = terminal_context_menu(&response);
        if was_open && !response.context_menu_opened() {
            tab.view.want_focus = true;
            ui.ctx().request_repaint();
        }
        if let Some(action) = action {
            self.apply_terminal_menu_action(ui.ctx(), index, action);
            return;
        }

        // Last, because opening the session again closes the tab this frame is
        // still drawing.
        if out.restart {
            self.reconnect(index);
        }
    }

    fn browser_pane(&mut self, ui: &mut Ui, index: usize, queue: &Queue) {
        let conn = self.tabs[index].conn.lock().unwrap().clone();
        let status = self.tabs[index].status.lock().unwrap().clone();
        if let Some(browser) = self.tabs[index].browser.as_mut() {
            if conn.is_none() {
                let (muted, accent) = (theme::muted(ui), theme::accent(ui));
                theme::card_with(ui, 10).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(14.0));
                        ui.label(
                            egui::RichText::new(t!("SFTP browser - {0}", status.label()))
                                .size(12.0)
                                .color(if status.is_live() { muted } else { accent }),
                        );
                    });
                });
                ui.add_space(6.0);
            }
            browser.ui(ui, conn.as_ref(), queue);
        } else {
            let mut browser = Browser::new();
            browser.ui(ui, conn.as_ref(), queue);
            self.tabs[index].browser = Some(browser);
        }
    }

    fn scp_pane(&mut self, ui: &mut Ui, index: usize, queue: &Queue) {
        let conn = self.tabs[index].conn.lock().unwrap().clone();
        let status = self.tabs[index].status.lock().unwrap().clone();
        let session = self.tabs[index].session.clone();
        let (good, warn, bad, idle) = theme::tones(ui);
        let (muted, accent) = (theme::muted(ui), theme::accent(ui));
        let color = match &status {
            Status::Running => good,
            Status::Connecting => warn,
            Status::Failed(_) => bad,
            Status::Closed(_) => idle,
        };
        theme::card_with(ui, 10).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                theme::dot(ui, color);
                ui.label(
                    egui::RichText::new(t!("SCP"))
                        .size(12.5)
                        .strong()
                        .color(accent),
                );
                ui.label(egui::RichText::new(status.label()).size(12.0).color(color));
                ui.separator();
                ui.label(
                    egui::RichText::new(session.target())
                        .size(12.0)
                        .color(muted),
                );
                ui.label(
                    egui::RichText::new(format!("{:?}", session.scp_direction))
                        .size(12.0)
                        .color(muted),
                );
                if !session.remote_path.is_empty() {
                    ui.monospace(session.remote_path);
                }
                if !session.local_path.is_empty() {
                    ui.monospace(session.local_path);
                }
            });
        });
        ui.add_space(8.0);
        let jobs = self.queue.jobs();
        if jobs.is_empty() {
            ui.weak(t!(
                "Nothing queued. Fill in the remote and local paths in the session properties."
            ));
        } else {
            ui.horizontal_wrapped(|ui| {
                for job in jobs {
                    let state = job.snapshot();
                    theme::meter(
                        ui,
                        state.percent() / 100.0,
                        190.0,
                        format!("{} {}", job.direction.arrow(), state.current),
                        accent,
                    );
                }
            });
        }
        if conn.is_none() {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(13.0));
                ui.label(
                    egui::RichText::new(t!("connecting..."))
                        .size(12.0)
                        .color(theme::muted(ui)),
                );
            });
        }
        ui.separator();
        self.browser_pane(ui, index, queue);
    }
    fn welcome(&mut self, ui: &mut Ui) {
        let v = ui.visuals();
        let (raised, border, hover, muted, text) = (
            v.window_fill,
            v.widgets.noninteractive.bg_stroke.color,
            v.widgets.hovered.weak_bg_fill,
            theme::muted(ui),
            v.text_color(),
        );
        // The card is a fixed width, so it has to be pushed to the middle of
        // the panel by hand: a left-to-right layout would otherwise park it
        // against the sidebar.
        let full = ui.available_width();
        let width = full.min(600.0);
        let indent = ((full - width) / 2.0).max(0.0);

        let mut action: Option<u8> = None;
        let rows: [(&str, &str, &str); 3] = [
            (
                "\u{25b6}",
                t!("New local terminal"),
                t!("A local shell tab, ready in a blink."),
            ),
            (
                "\u{1f5a5}",
                t!("New SSH session"),
                t!("Password, key or agent - the SFTP pane follows."),
            ),
            (
                "\u{2699}",
                t!("Settings"),
                t!("Theme, colours, fonts and session defaults."),
            ),
        ];
        // The card is content-sized, so its height is known up front and the
        // whole block - card plus the two hint lines - can be centred.
        let card_h =
            36.0 + 44.0 + 18.0 + rows.len() as f32 * 58.0 + (rows.len() as f32 - 1.0) * 8.0;
        let slack = (ui.available_height() - card_h - 62.0).max(0.0) / 2.0;
        ui.add_space(slack.max(12.0));
        ui.horizontal(|ui| {
            ui.add_space(indent);
            ui.allocate_ui_with_layout(
                Vec2::new(width, card_h),
                egui::Layout::top_down(egui::Align::Center),
                |ui| {
                    egui::Frame::new()
                        .fill(raised)
                        .stroke((1.0, border))
                        .corner_radius(CornerRadius::same(14))
                        .inner_margin(Margin::same(18))
                        .show(ui, |ui| {
                            ui.set_width(width - 36.0);
                            ui.horizontal(|ui| {
                                theme::logo(ui, 44.0);
                                ui.add_space(6.0);
                                ui.vertical(|ui| {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new(t!("ImGoSSH"))
                                                .size(22.0)
                                                .strong()
                                                .color(text),
                                        );
                                        let version = format!("v{}", crate::config::APP_VERSION);
                                        theme::badge(ui, &version, muted, hover);
                                    });
                                    ui.label(
                                        egui::RichText::new(t!(
                                            "SSH / SFTP / SCP workstation written in Rust."
                                        ))
                                        .size(12.5)
                                        .color(muted),
                                    );
                                });
                            });
                            ui.add_space(18.0);
                            for (index, (glyph, title, detail)) in rows.iter().enumerate() {
                                if welcome_row(ui, width - 36.0, glyph, title, detail) {
                                    action = Some(index as u8);
                                }
                                if index + 1 < rows.len() {
                                    ui.add_space(8.0);
                                }
                            }
                        });
                },
            );
        });

        ui.add_space(16.0);
        ui.vertical_centered(|ui| {
            let hint = if self.store.sessions.is_empty() {
                t!("Create a session with the + buttons at the bottom of the sessions panel.").to_string()
            } else {
                t!(
                    "{0} saved session(s) - double-click one in the sidebar to connect.",
                    self.store.sessions.len()
                )
            };
            ui.label(egui::RichText::new(hint).size(12.0).color(muted));
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(t!(
                    "Ctrl+Shift+T new terminal - Ctrl+Shift+N new session - Ctrl+Shift+B file browser"
                ))
                .size(11.0)
                .color(muted),
            );
        });

        match action {
            Some(0) => {
                let session = self.store.config.new_session(Protocol::Local);
                self.launch(session);
            }
            Some(1) => {
                let session = self.store.config.new_session(Protocol::Ssh);
                self.editor = Some(
                    dialogs::SessionEditor::new(session, t!("New session"))
                        .with_store_passwords(self.store.config.store_passwords),
                );
                self.editor_index = None;
            }
            Some(2) => self.show_settings = true,
            _ => {}
        }
    }
}

/// The version, kept out of the way in a corner.
fn version_label(ui: &mut Ui, color: Color32) {
    ui.label(
        egui::RichText::new(format!("v{}", crate::config::APP_VERSION))
            .size(11.0)
            .color(color),
    );
}

/// One tab in the strip: a status light, the title and a close box.
///
/// Painted by hand so the selected tab can merge into the panel below it and
/// the close box can show up only on the tab the pointer is on. The close box
/// is its own interactable: it lives inside the tab, and egui hands a click to
/// the box laid out last under the pointer, which is the only way to tell the
/// two apart. A press origin will not do - egui clears it the moment the
/// button is released, so the very frame a click is reported has no origin.
fn tab_button(
    ui: &mut Ui,
    label: &str,
    dot: Color32,
    selected: bool,
    index: usize,
) -> (Response, Response) {
    let v = ui.visuals();
    let (raised, hover, accent, muted, text) = (
        v.window_fill,
        v.widgets.hovered.weak_bg_fill,
        theme::accent(ui),
        theme::muted(ui),
        v.text_color(),
    );
    let font = FontId::proportional(12.5);
    let wanted = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), text)
        .size()
        .x;
    let width = (wanted + 58.0).clamp(112.0, 232.0);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 29.0), Sense::click());
    let close = Rect::from_min_size(
        Pos2::new(rect.right() - 22.0, rect.center().y - 9.0),
        Vec2::splat(17.0),
    );
    let close_button = ui.interact(close, ui.id().with(("tab-close", index)), Sense::click());
    let lit = response.hovered() || close_button.hovered();
    let top = egui::CornerRadius {
        nw: 9,
        ne: 9,
        sw: 0,
        se: 0,
    };
    if selected {
        ui.painter().rect_filled(rect, top, raised);
    } else if lit {
        ui.painter().rect_filled(rect.shrink(1.0), top, hover);
    }
    if selected {
        let bar = Rect::from_min_size(
            Pos2::new(rect.left() + 7.0, rect.bottom() - 2.5),
            Vec2::new(rect.width() - 14.0, 2.0),
        );
        ui.painter().rect_filled(bar, CornerRadius::same(1), accent);
    }
    ui.painter().circle_filled(
        Pos2::new(rect.left() + 12.0, rect.center().y - 1.0),
        3.5,
        dot,
    );
    ui.painter().text(
        Pos2::new(rect.left() + 22.0, rect.center().y - 1.0),
        Align2::LEFT_CENTER,
        label,
        font,
        if selected { text } else { muted },
    );
    if lit || selected {
        if close_button.hovered() {
            ui.painter().circle_filled(close.center(), 8.5, hover);
        }
        ui.painter().text(
            close.center(),
            Align2::CENTER_CENTER,
            "\u{2715}",
            FontId::proportional(10.5),
            if close_button.hovered() { text } else { muted },
        );
    }
    (
        response
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(label),
        close_button
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(t!("Close tab")),
    )
}

/// One row of the welcome card: a glyph tile, a title and a one-line pitch.
///
/// It is painted rather than built out of widgets so the whole row is a single
/// hit target, and the accent border only shows when the pointer is on it.
fn welcome_row(ui: &mut Ui, width: f32, glyph: &str, title: &str, detail: &str) -> bool {
    let v = ui.visuals();
    let (border, hover_border, face, hover_face, accent_dim, on_dim, muted, text) = (
        v.widgets.noninteractive.bg_stroke.color,
        theme::accent(ui),
        v.widgets.inactive.weak_bg_fill,
        v.widgets.hovered.weak_bg_fill,
        theme::accent_dim(ui),
        theme::accent(ui),
        theme::muted(ui),
        v.text_color(),
    );
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 58.0), Sense::click());
    let hovered = response.hovered();
    ui.painter().rect(
        rect,
        CornerRadius::same(11),
        if hovered { hover_face } else { face },
        (1.0, if hovered { hover_border } else { border }),
        StrokeKind::Inside,
    );
    let tile = Rect::from_center_size(
        Pos2::new(rect.left() + 29.0, rect.center().y),
        Vec2::splat(32.0),
    );
    ui.painter()
        .rect_filled(tile, CornerRadius::same(10), accent_dim);
    ui.painter().text(
        tile.center(),
        Align2::CENTER_CENTER,
        glyph,
        FontId::proportional(16.0),
        on_dim,
    );
    let x = tile.right() + 13.0;
    ui.painter().text(
        Pos2::new(x, rect.center().y - 10.0),
        Align2::LEFT_CENTER,
        title,
        FontId::proportional(14.0),
        text,
    );
    ui.painter().text(
        Pos2::new(x, rect.center().y + 10.0),
        Align2::LEFT_CENTER,
        detail,
        FontId::proportional(11.5),
        muted,
    );
    response
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(title)
        .clicked()
}

/// Turn the stored setting into the language to use right now.
pub fn resolve_lang(setting: &str) -> Lang {
    Lang::parse(setting).unwrap_or_else(i18n::detect)
}

/// Everything the status bar needs, lifted out of the active tab up front so
/// drawing it never has to hold a borrow of the tab list.
struct SessionBar {
    status: Status,
    size: String,
    tunnels: usize,
    target: String,
    remote: bool,
    monitor: bool,
    info: Option<ServerInfo>,
}

/// The live server read-out: compact pills that stay quiet until a number
/// is worth worrying about. Host, CPU, memory, traffic, uptime, sessions
/// and disks, laid out left to right in that order.
fn monitor_bar(ui: &mut Ui, info: &ServerInfo) {
    let (good, warn, bad, dim) = theme::tones(ui);
    let accent = theme::accent(ui);
    let tone = |percent: f64| {
        if percent >= 90.0 {
            bad
        } else if percent >= 75.0 {
            warn
        } else {
            good
        }
    };
    let load = format!(
        "load {:.2} / {:.2} / {:.2}",
        info.load[0], info.load[1], info.load[2]
    );
    let note = |ui: &mut Ui, text: String| -> Response {
        ui.label(egui::RichText::new(text).size(11.5).color(dim))
    };

    egui::ScrollArea::horizontal()
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if !info.hostname.is_empty() {
                    let mut hover = load.clone();
                    if !info.kernel.is_empty() {
                        hover = format!("{}{}\n{}", info.os, info.kernel, hover);
                    }
                    ui.label(
                        egui::RichText::new(format!("{} {}", "\u{1f5a5}", info.hostname))
                            .size(11.5)
                            .color(accent),
                    )
                    .on_hover_text(hover);
                    ui.separator();
                }
                theme::meter(
                    ui,
                    (info.cpu / 100.0) as f32,
                    86.0,
                    t!("CPU {0}%", format!("{:.0}", info.cpu)),
                    tone(info.cpu),
                )
                .on_hover_text(load);
                if info.mem_total > 0 {
                    let percent = info.mem_used as f64 / info.mem_total as f64 * 100.0;
                    theme::meter(
                        ui,
                        (percent / 100.0) as f32,
                        140.0,
                        format!(
                            "{} / {}",
                            human_size(info.mem_used),
                            human_size(info.mem_total)
                        ),
                        tone(percent),
                    )
                    .on_hover_text(t!("{0}% of RAM in use", format!("{:.0}", percent)));
                }
                if info.swap_total > 0 {
                    let percent = info.swap_used as f64 / info.swap_total as f64 * 100.0;
                    theme::meter(
                        ui,
                        (percent / 100.0) as f32,
                        116.0,
                        format!(
                            "swap {} / {}",
                            human_size(info.swap_used),
                            human_size(info.swap_total)
                        ),
                        tone(percent),
                    );
                }
                ui.separator();
                note(ui, format!("\u{2191} {}", human_rate(info.tx)))
                    .on_hover_text(t!("Sent since the previous sample"));
                note(ui, format!("\u{2193} {}", human_rate(info.rx)))
                    .on_hover_text(t!("Received since the previous sample"));
                ui.separator();
                note(ui, format!("\u{23f1} {}", human_uptime(info.uptime)))
                    .on_hover_text(t!("Uptime"));
                ui.separator();
                if !info.users.is_empty() {
                    note(ui, format!("\u{1f465} {}", info.users.join(" ")))
                        .on_hover_text(t!("Logged-in accounts"));
                    ui.separator();
                }
                for disk in &info.disks {
                    ui.label(
                        egui::RichText::new(format!("{} {:.0}%", disk.mount, disk.percent))
                            .size(11.5)
                            .color(tone(disk.percent)),
                    )
                    .on_hover_text(t!(
                        "{0} free of {1} ({2}% used)",
                        human_size(disk.free),
                        human_size(disk.total),
                        format!("{:.0}", disk.percent)
                    ));
                }
            });
        });
}
fn open_in_file_manager(path: &std::path::Path) {
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(path).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(path).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(path).spawn();
}
// ---------------------------------------------------------------------------
// Windows and modals
// ---------------------------------------------------------------------------

impl App {
    /// Everything that floats above the panels.
    fn dialogs(&mut self, ctx: &Context) {
        let mut close_transfers = false;
        let mut close_about = false;
        let update_status = self.updater.status();
        let mut update_outcome = dialogs::UpdateOutcome::Nothing;
        egui::Area::new(egui::Id::new("dialogs"))
            .order(egui::Order::Foreground)
            .fixed_pos(egui::Pos2::ZERO)
            .show(ctx, |ui| {
                self.session_editor(ui);
                self.name_prompt_ui(ui);
                self.pending_ui(ui);
                self.confirm_close_ui(ui);
                self.workspace_runner_ui(ui);

                if self.show_settings {
                    let mut settings_open = true;
                    let mut security = false;
                    let mut sync = false;
                    let encrypted = self.store.sessions_encrypted();
                    if dialogs::settings_dialog(
                        ui,
                        &mut self.store.config,
                        &mut settings_open,
                        encrypted,
                        &mut security,
                        &mut sync,
                    ) {
                        self.dirty = true;
                    }
                    if security && (self.store.sessions_writable() || self.store.sessions_locked())
                    {
                        self.security = Some(super::security::SecurityDialog::manage(&self.store));
                    }
                    if sync && self.sync.is_none() {
                        self.sync = Some(super::sync::SyncDialog::default());
                    }
                    if !settings_open {
                        self.show_settings = false;
                    }
                }
                if self.show_transfers && dialogs::transfers_dialog(ui, &self.queue) {
                    close_transfers = true;
                }
                if self.show_about {
                    close_about = dialogs::about_dialog(ui);
                }
                if self.show_update {
                    let mut open = true;
                    // Bytes still moving through SFTP would have the file under
                    // them swapped for another program's, so the update waits
                    // for the queue to empty.
                    let blocked = (self.queue.active() > 0)
                        .then(|| t!("Finish or cancel the transfers first").to_string());
                    update_outcome =
                        dialogs::update_dialog(ui, &update_status, blocked.as_deref(), &mut open);
                    if !open {
                        self.show_update = false;
                    }
                }
            });
        match update_outcome {
            dialogs::UpdateOutcome::Update => self.updater.install(ctx),
            dialogs::UpdateOutcome::Cancel => self.updater.cancel(),
            dialogs::UpdateOutcome::Recheck => self.updater.check(ctx),
            dialogs::UpdateOutcome::Relaunch => self.restart_for_update(),
            dialogs::UpdateOutcome::Skip(version) => {
                self.store.config.skipped_version = version;
                self.show_update = false;
                self.dirty = true;
            }
            dialogs::UpdateOutcome::Nothing => {}
        }
        if close_transfers {
            self.show_transfers = false;
        }
        if close_about {
            self.show_about = false;
        }

        if self.security.is_none() && self.store.needs_encryption_prompt() {
            self.security = super::security::SecurityDialog::initial(&self.store);
        }
        if let Some(dialog) = &mut self.security {
            let was_locked = self.store.sessions_locked();
            if dialog.show(ctx, &mut self.store) {
                self.security = None;
                if was_locked && !self.store.sessions_locked() {
                    self.editor = None;
                    self.editor_index = None;
                }
                if !self.store.sessions_locked() {
                    if let Some(startup) = self.deferred_startup.take() {
                        self.startup(&startup);
                    }
                }
            }
        } else if let Some(dialog) = &mut self.sync {
            match dialog.show(ctx, &mut self.store) {
                super::sync::Action::Keep => {}
                super::sync::Action::Close => self.sync = None,
                super::sync::Action::ChooseLocalEncryption => {
                    self.security = Some(super::security::SecurityDialog::offer(&self.store));
                    ctx.request_repaint();
                }
            }
        }
        if self.security.is_none() && self.sync.is_none() {
            if let Some(dialog) = &mut self.import {
                match dialog.show(ctx, &mut self.store) {
                    super::import::Action::Keep => {}
                    super::import::Action::Close => self.import = None,
                    super::import::Action::ChooseEncryption => {
                        self.security = Some(super::security::SecurityDialog::offer(&self.store));
                        ctx.request_repaint();
                    }
                }
            }
        }
        if let Some(receiver) = &self.jumpserver_report {
            if let Ok(result) = receiver.try_recv() {
                self.jumpserver_report = None;
                self.jumpserver_notice = match result {
                    Ok(report) if report.status == "installed" => Some(t!(
                        "JumpServer connection configured. Restart JumpServer Client to use ImGoSSH. Configuration: {0}", report.path
                    )),
                    Ok(report) if report.status == "error" => Some(t!(
                        "Could not configure JumpServer: {0}", report.detail
                    )),
                    Err(error) => Some(t!("Could not configure JumpServer: {0}", error)),
                    Ok(report) if matches!(report.status.as_str(), "present" | "not_found") => None,
                    Ok(_) => Some(t!("Could not configure JumpServer: {0}", "Unexpected integration result")),
                };
            }
        }
        if self.security.is_none() && self.storage_error.is_none() {
            if let Some(notice) = &self.jumpserver_notice {
                let mut dismiss = false;
                egui::Modal::new(egui::Id::new("jumpserver-notice")).show(ctx, |ui| {
                    ui.set_width(460.0);
                    ui.heading(t!("JumpServer integration"));
                    ui.label(notice);
                    if ui.button(t!("OK")).clicked() {
                        dismiss = true;
                    }
                });
                if dismiss {
                    self.jumpserver_notice = None;
                }
            }
        }
        if self.security.is_none() {
            if let Some(error) = &self.storage_error {
                let mut dismiss = false;
                egui::Modal::new(egui::Id::new("storage-error")).show(ctx, |ui| {
                    ui.set_width(420.0);
                    ui.label(error);
                    if ui.button(t!("OK")).clicked() {
                        dismiss = true;
                    }
                });
                if dismiss {
                    self.storage_error = None;
                }
            }
        }

        if self.dirty {
            if let Err(err) = self.store.save() {
                log::warn!("saving settings: {err}");
                self.storage_error = Some(format!(
                    "{}: {err}",
                    t!("Could not save settings or sessions")
                ));
            }
            self.dirty = false;
        }
    }

    fn workspace_runner_ui(&mut self, ctx: &Context) {
        let Some(runner) = &self.workspace_runner else {
            return;
        };
        let data = runner.data.clone();
        let mut close = false;
        egui::Modal::new(egui::Id::new("workspace-runner")).show(ctx, |ui| {
            ui.set_width(620.0);
            ui.heading(t!("Run on client"));
            let mut start = None;
            {
                let mut state = data.lock().unwrap();
                ui.label(t!("Command"));
                ui.add_enabled(
                    !state.running,
                    egui::TextEdit::singleline(&mut state.command).hint_text("python src/main.py"),
                );
                ui.label(t!("Working directory (relative to shared folder)"));
                ui.add_enabled(
                    !state.running,
                    egui::TextEdit::singleline(&mut state.cwd).hint_text("."),
                );
                ui.horizontal(|ui| {
                    ui.label(t!("Timeout (seconds)"));
                    ui.add_enabled(
                        !state.running,
                        egui::DragValue::new(&mut state.timeout_secs).range(1..=3600),
                    );
                    if ui
                        .add_enabled(
                            !state.running && !state.command.trim().is_empty(),
                            egui::Button::new(t!("Run")),
                        )
                        .clicked()
                    {
                        state.error = None;
                        state.stdout.clear();
                        state.stderr.clear();
                        state.status = t!("starting...").to_string();
                        state.running = true;
                        start =
                            Some((state.command.clone(), state.cwd.clone(), state.timeout_secs));
                    }
                    if ui.button(t!("Close")).clicked() && !state.running {
                        close = true;
                    }
                });
                if let Some(error) = &state.error {
                    ui.colored_label(Color32::YELLOW, error);
                }
                if !state.status.is_empty() {
                    ui.label(format!(
                        "{} {}",
                        state.status,
                        state
                            .exit_code
                            .map(|code| format!("(exit {code})"))
                            .unwrap_or_default()
                    ));
                }
                ui.columns(2, |columns| {
                    columns[0].label(t!("Output"));
                    columns[0].add(
                        egui::TextEdit::multiline(&mut state.stdout)
                            .desired_rows(12)
                            .interactive(false),
                    );
                    columns[1].label(t!("Errors"));
                    columns[1].add(
                        egui::TextEdit::multiline(&mut state.stderr)
                            .desired_rows(12)
                            .interactive(false),
                    );
                });
            }
            if let Some((command, cwd, timeout)) = start {
                let conn = runner.conn.clone();
                let repaint = ctx.clone();
                let state = data.clone();
                tokio::spawn(async move {
                    let result = conn.run_workspace(&command, &cwd, timeout).await;
                    match result {
                        Ok(id) => {
                            state.lock().unwrap().job_id = Some(id);
                            loop {
                                match conn.workspace_job(id).await {
                                    Ok(value) => {
                                        let done = value
                                            .get("status")
                                            .and_then(Value::as_str)
                                            .unwrap_or("failed")
                                            != "running";
                                        let mut current = state.lock().unwrap();
                                        current.status = value
                                            .get("status")
                                            .and_then(Value::as_str)
                                            .unwrap_or("failed")
                                            .into();
                                        current.stdout = value
                                            .get("stdout")
                                            .and_then(Value::as_str)
                                            .unwrap_or("")
                                            .into();
                                        current.stderr = value
                                            .get("stderr")
                                            .and_then(Value::as_str)
                                            .unwrap_or("")
                                            .into();
                                        current.exit_code = value
                                            .get("exit_code")
                                            .and_then(Value::as_i64)
                                            .map(|v| v as i32);
                                        if done {
                                            current.running = false;
                                            break;
                                        }
                                    }
                                    Err(error) => {
                                        state.lock().unwrap().error = Some(format!("{error:#}"));
                                        state.lock().unwrap().running = false;
                                        break;
                                    }
                                }
                                repaint.request_repaint();
                                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                            }
                        }
                        Err(error) => {
                            state.lock().unwrap().error = Some(format!("{error:#}"));
                            state.lock().unwrap().running = false;
                        }
                    }
                    repaint.request_repaint();
                });
            }
        });
        if close {
            self.workspace_runner = None;
        }
    }
    fn session_editor(&mut self, ui: &mut Ui) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        match editor.show(ui) {
            dialogs::EditorOutcome::Keep => {}
            dialogs::EditorOutcome::Save(session) => {
                if !self.store.sessions_writable() {
                    self.storage_error = Some(
                        t!("Session is temporary because sessions.toml is locked or unreadable")
                            .into(),
                    );
                }
                match self.editor_index {
                    Some(index) => {
                        if let Some(existing) = self.store.sessions.get_mut(index) {
                            *existing = session;
                        }
                    }
                    None => self.store.sessions.push(session),
                }
                self.editor = None;
                self.editor_index = None;
                self.dirty = true;
            }
            dialogs::EditorOutcome::Cancel => {
                self.editor = None;
                self.editor_index = None;
            }
        }
    }

    fn name_prompt_ui(&mut self, ui: &mut Ui) {
        let Some(prompt) = &mut self.name_prompt else {
            return;
        };
        let title = prompt.title.clone();
        let mut ok = false;
        let mut cancel = false;
        let mut open = true;
        egui::Window::new(title)
            .id(egui::Id::new("name-prompt"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ui.ctx(), |ui| {
                ui.set_width(320.0);
                ui.horizontal(|ui| {
                    ui.label(t!("Name:"));
                    let field =
                        ui.add_sized([230.0, 0.0], egui::TextEdit::singleline(&mut prompt.value));
                    if !field.has_focus() {
                        field.request_focus();
                    }
                    if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        ok = true;
                    }
                });
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if theme::primary(ui, t!("OK")).clicked() {
                        ok = true;
                    }
                    if ui.button(t!("Cancel")).clicked() {
                        cancel = true;
                    }
                });
            });

        if cancel || !open {
            self.name_prompt = None;
            return;
        }
        if !ok {
            return;
        }

        let Some(done) = self.name_prompt.take() else {
            return;
        };
        let value = done.value.trim().to_string();
        match done.kind {
            NameKind::NewFolder => {
                let mut session = self.store.config.new_session(Protocol::Ssh);
                session.folder = value;
                self.editor = Some(
                    dialogs::SessionEditor::new(session, t!("New session"))
                        .with_store_passwords(self.store.config.store_passwords),
                );
                self.editor_index = None;
            }
            NameKind::RenameFolder(old) => {
                if !value.is_empty() && value != old {
                    self.store.rename_folder(&old, &value);
                    self.dirty = true;
                }
            }
        }
    }
    /// The credential / host-key question the engine is waiting on.
    fn pending_ui(&mut self, ui: &mut Ui) {
        let Some(pending) = &mut self.pending else {
            return;
        };
        let answer = match &pending.request.challenge {
            Challenge::HostKey(info) => {
                let info = info.clone();
                dialogs::host_key_dialog(ui, &info).map(Reply::TrustKey)
            }
            other => {
                let other = other.clone();
                dialogs::challenge_dialog(ui, &other, &mut pending.buffer)
            }
        };
        if let Some(reply) = answer {
            let pending = self.pending.take().expect("pending just checked");
            let _ = pending.request.reply.send(reply);
        }
    }

    fn confirm_close_ui(&mut self, ui: &mut Ui) {
        let Some(targets) = self.confirm_close.as_ref() else {
            return;
        };
        let count = targets.len();
        let mut decision: Option<bool> = None;
        let mut open = true;
        egui::Window::new(if count == 1 {
            t!("Close this session?")
        } else {
            t!("Close these sessions?")
        })
        .id(egui::Id::new("confirm-close"))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ui.ctx(), |ui| {
            ui.set_width(300.0);
            if count == 1 {
                ui.label(t!("The connection is still open. Close the tab anyway?"));
            } else {
                ui.label(t!(
                    "Close {0} tabs and disconnect their active connections?",
                    count
                ));
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if theme::danger(ui, t!("Close")).clicked() {
                    decision = Some(true);
                }
                if ui.button(t!("Keep")).clicked() {
                    decision = Some(false);
                }
            });
        });
        if let Some(yes) = decision {
            let targets = self.confirm_close.take().unwrap_or_default();
            if yes {
                self.close_tabs(targets);
            }
        } else if !open {
            self.confirm_close = None;
        }
    }

    fn apply_terminal_menu_action(
        &mut self,
        ctx: &Context,
        index: usize,
        action: TerminalMenuAction,
    ) {
        match action {
            TerminalMenuAction::Copy => self.copy_selection(ctx),
            TerminalMenuAction::Paste => self.paste_clipboard(),
            TerminalMenuAction::SelectAll => {
                if let Some(tab) = self.tabs.get_mut(index) {
                    let (rows, cols) = tab.emu.lock().unwrap().size();
                    tab.view.selection = Some(term_widget::Selection {
                        start: (0, 0),
                        end: (rows.saturating_sub(1), cols.saturating_sub(1)),
                    });
                }
            }
            TerminalMenuAction::ScrollToBottom => {
                if let Some(tab) = self.tabs.get_mut(index) {
                    tab.emu.lock().unwrap().scroll_to_bottom();
                }
            }
            TerminalMenuAction::ToggleBrowser => {
                self.active = index;
                self.toggle_browser();
            }
            TerminalMenuAction::CloseTab => {
                self.request_close_tabs(index, CloseTabs::Current);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TerminalMenuAction {
    Copy,
    Paste,
    SelectAll,
    ScrollToBottom,
    ToggleBrowser,
    CloseTab,
}

fn terminal_context_menu(response: &egui::Response) -> Option<TerminalMenuAction> {
    let mut action = None;
    response.context_menu(|ui| {
        for (index, group) in [
            [
                (t!("Copy\tCtrl+Shift+C"), TerminalMenuAction::Copy),
                (t!("Paste\tCtrl+Shift+V"), TerminalMenuAction::Paste),
            ],
            [
                (t!("Select all"), TerminalMenuAction::SelectAll),
                (t!("Scroll to bottom"), TerminalMenuAction::ScrollToBottom),
            ],
            [
                (t!("Toggle SFTP browser"), TerminalMenuAction::ToggleBrowser),
                (t!("Close tab\tCtrl+Shift+W"), TerminalMenuAction::CloseTab),
            ],
        ]
        .into_iter()
        .enumerate()
        {
            if index > 0 {
                ui.separator();
            }
            for (label, item) in group {
                if ui.button(label).clicked() {
                    action = Some(item);
                    ui.close();
                }
            }
        }
    });
    action
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    #[test]
    fn jumpserver_handoff_adds_selected_tabs_and_restores_existing_window() {
        use super::*;
        use crate::instance::{Instance, Launch};
        use crate::startup::Args;
        use clap::Parser;

        let (mut app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        let name = format!(r"\\.\pipe\ImGoSSH-ui-test-{}", std::process::id());
        let Launch::Window(instance) =
            Instance::start_at(&name, &Args::try_parse_from(["imgossh"]).unwrap()).unwrap()
        else {
            panic!("expected a window")
        };
        app = app.with_instance(instance);
        app.new_tab(app.store.config.new_session(Protocol::Local));
        let original = app.tabs[0].emu.clone();
        // This reserved local port is not accepting connections; the test
        // exercises tab creation without contacting an external SSH server.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = format!("--port={}", listener.local_addr().unwrap().port());
        for sftp in [false, true] {
            let mut argv = vec![
                "imgossh",
                "--jumpserver",
                "--host=127.0.0.1",
                &port,
                "--username=JMS-test",
                "--password=temporary",
            ];
            if sftp {
                argv.push("--sftp");
            }
            let args = Args::try_parse_from(argv).unwrap();
            assert!(matches!(
                Instance::start_at(&name, &args).unwrap(),
                Launch::Forwarded
            ));
        }
        let mut output = ctx.run_ui(Default::default(), |_| app.poll_launches(&ctx));
        output.textures_delta.clear();
        assert_eq!(app.tabs.len(), 3);
        assert_eq!(app.active, 2);
        assert!(Arc::ptr_eq(&original, &app.tabs[0].emu));
        assert!(matches!(app.tabs[1].kind, TabKind::Terminal));
        assert!(matches!(app.tabs[2].kind, TabKind::Sftp));
        assert!(app.tabs[2].browser.is_some());
        for tab in &app.tabs[1..] {
            assert!(tab.session.jumpserver);
            assert_eq!(tab.session.password, "temporary");
            assert!(!tab.session.use_agent);
            assert!(!tab.session.auto_tunnels);
        }
        assert!(app.store.sessions.is_empty());
        let commands = &output.viewport_output[&egui::ViewportId::ROOT].commands;
        assert!(commands
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::Minimized(false))));
        assert!(commands
            .iter()
            .any(|c| matches!(c, egui::ViewportCommand::Focus)));
        drop(listener);
    }

    fn test_app() -> (super::App, tempfile::TempDir) {
        use super::*;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::load_from(dir.path(), false);
        let palette = store.config.palette();
        let runtime = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(1)
                .build()
                .unwrap(),
        );
        let (prompter, prompts) = Prompter::channel();
        let ctx = Context::default();
        let app = App {
            #[cfg(windows)]
            instance: None,
            store,
            palette,
            runtime,
            ctx: Some(ctx.clone()),
            tabs: Vec::new(),
            active: 0,
            sidebar: Sidebar::default(),
            queue: Queue::new(),
            prompter,
            prompts,
            pending: None,
            editor: None,
            editor_index: None,
            confirm_close: None,
            name_prompt: None,
            workspace_runner: None,
            show_settings: false,
            security: None,
            sync: None,
            deferred_startup: None,
            import: None,
            storage_error: None,
            jumpserver_report: None,
            jumpserver_notice: None,
            show_transfers: false,
            show_about: false,
            updater: update::Updater::new(),
            show_update: false,
            update_seen: None,
            update_failed_at: None,
            restarting: false,
            grid: Grid::default(),
            spacing: 0.0,
            scale: 0.0,
            font: FontId::monospace(14.0),
            cursor_on: true,
            blink_at: 0.0,
            dirty: false,
        };
        (app, dir)
    }

    fn tabs_for_closing(count: usize, active: usize) -> (super::App, tempfile::TempDir) {
        use super::*;
        let (mut app, dir) = test_app();
        app.store.config.confirm_close = false;
        for index in 0..count {
            let mut session = app.store.config.new_session(Protocol::Ssh);
            session.name = format!("tab{index}");
            app.new_tab(session);
        }
        app.active = active;
        (app, dir)
    }

    fn tab_names(app: &super::App) -> Vec<String> {
        app.tabs
            .iter()
            .map(|tab| tab.session.name.clone())
            .collect()
    }

    fn draw_tab_close_ui(
        app: &mut super::App,
        events: Vec<egui::Event>,
        dialog: bool,
    ) -> egui::FullOutput {
        let ctx = app.ctx.clone().unwrap();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 650.0),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                if dialog {
                    app.confirm_close_ui(ui);
                } else {
                    app.tab_bar(ui);
                }
            },
        );
        output.textures_delta.clear();
        output
    }

    fn label_center(output: &egui::FullOutput, labels: &[&str]) -> egui::Pos2 {
        output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if labels.contains(&text.galley.text()) => {
                    Some(text.pos + text.galley.size() / 2.0)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("{labels:?} was not rendered"))
    }

    #[test]
    fn tab_close_menu_actions_use_the_right_clicked_tab_and_close_backends() {
        use super::*;
        use crate::ssh::client::{TermInput, TerminalHandle};
        for (label, expected, closed) in [
            (
                ["Close current", "关闭当前"],
                vec!["tab0", "tab1", "tab3", "tab4"],
                vec![2],
            ),
            (["Close others", "关闭其它"], vec!["tab2"], vec![0, 1, 3, 4]),
            (
                ["Close to the left", "关闭左边"],
                vec!["tab2", "tab3", "tab4"],
                vec![0, 1],
            ),
            (
                ["Close to the right", "关闭右边"],
                vec!["tab0", "tab1", "tab2"],
                vec![3, 4],
            ),
        ] {
            let (mut app, _dir) = tabs_for_closing(5, 4);
            let mut inputs = Vec::new();
            for tab in &mut app.tabs {
                let (backend, input) = TerminalHandle::test_channel();
                *tab.backend.lock().unwrap() = Some(Backend::Ssh(backend));
                inputs.push(input);
            }
            let mut output = draw_tab_close_ui(&mut app, vec![], false);
            for _ in 0..3 {
                output = draw_tab_close_ui(&mut app, vec![], false);
            }
            let tab_label = format!("{} tab2", Protocol::Ssh.icon());
            let pos = label_center(&output, &[&tab_label]);
            draw_tab_close_ui(
                &mut app,
                menu_click(pos, egui::PointerButton::Secondary),
                false,
            );
            let output = draw_tab_close_ui(&mut app, vec![], false);
            let pos = label_center(&output, &label);
            draw_tab_close_ui(
                &mut app,
                menu_click(pos, egui::PointerButton::Primary),
                false,
            );
            assert_eq!(tab_names(&app), expected, "{label:?} closed the wrong tabs");
            for (index, input) in inputs.iter_mut().enumerate() {
                assert_eq!(
                    matches!(input.try_recv(), Ok(TermInput::Eof)),
                    closed.contains(&index)
                );
            }
        }
    }

    #[test]
    fn closing_tabs_preserves_the_active_session_when_it_survives() {
        use super::*;
        for mode in [
            CloseTabs::Current,
            CloseTabs::Others,
            CloseTabs::Left,
            CloseTabs::Right,
        ] {
            for index in 0..5 {
                for active in 0..5 {
                    let (mut app, _dir) = tabs_for_closing(5, active);
                    let identity = app.tabs[active].emu.clone();
                    let survivors: Vec<_> = (0..5)
                        .filter(|&tab| match mode {
                            CloseTabs::Current => tab != index,
                            CloseTabs::Others => tab == index,
                            CloseTabs::Left => tab >= index,
                            CloseTabs::Right => tab <= index,
                        })
                        .collect();
                    app.request_close_tabs(index, mode);
                    let expected: Vec<_> =
                        survivors.iter().map(|tab| format!("tab{tab}")).collect();
                    assert_eq!(
                        tab_names(&app),
                        expected,
                        "{mode:?}, target {index}, active {active}"
                    );
                    assert!(app.active < app.tabs.len());
                    if survivors.contains(&active) {
                        assert!(
                            Arc::ptr_eq(&identity, &app.tabs[app.active].emu),
                            "closing a background tab switched the active session"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn batch_tab_close_confirmation_can_keep_or_close_the_whole_group() {
        use super::*;
        let (mut app, _dir) = tabs_for_closing(5, 2);
        app.store.config.confirm_close = true;
        app.request_close_tabs(2, CloseTabs::Others);
        assert_eq!(app.confirm_close, Some(vec![4, 3, 1, 0]));
        assert_eq!(app.tabs.len(), 5);
        let mut output = draw_tab_close_ui(&mut app, vec![], true);
        for _ in 0..3 {
            output = draw_tab_close_ui(&mut app, vec![], true);
        }
        let pos = label_center(&output, &["Keep", "保留"]);
        draw_tab_close_ui(
            &mut app,
            menu_click(pos, egui::PointerButton::Primary),
            true,
        );
        assert!(app.confirm_close.is_none());
        assert_eq!(app.tabs.len(), 5);
        app.request_close_tabs(2, CloseTabs::Others);
        let mut output = draw_tab_close_ui(&mut app, vec![], true);
        for _ in 0..3 {
            output = draw_tab_close_ui(&mut app, vec![], true);
        }
        let pos = label_center(&output, &["Close", "关闭"]);
        draw_tab_close_ui(
            &mut app,
            menu_click(pos, egui::PointerButton::Primary),
            true,
        );
        assert!(app.confirm_close.is_none());
        assert_eq!(tab_names(&app), ["tab2"]);
        assert_eq!(app.active, 0);
    }

    #[test]
    fn pending_tab_close_confirmation_tracks_indices_after_another_close() {
        use super::*;
        let (mut app, _dir) = tabs_for_closing(5, 1);
        app.store.config.confirm_close = true;
        app.request_close_tabs(1, CloseTabs::Right);
        assert_eq!(app.confirm_close, Some(vec![4, 3, 2]));
        assert!(app.close_tab(0));
        assert_eq!(app.confirm_close, Some(vec![3, 2, 1]));
        let targets = app.confirm_close.take().unwrap();
        app.close_tabs(targets);
        assert_eq!(tab_names(&app), ["tab1"]);
        assert_eq!(app.active, 0);
    }

    #[test]
    fn tab_closing_handles_empty_ranges_invalid_indices_and_last_tab() {
        use super::*;
        let (mut app, _dir) = tabs_for_closing(1, 0);
        for mode in [CloseTabs::Others, CloseTabs::Left, CloseTabs::Right] {
            app.request_close_tabs(0, mode);
            assert_eq!(app.tabs.len(), 1);
            assert!(app.confirm_close.is_none());
        }
        assert!(!app.close_tab(usize::MAX));
        app.request_close_tabs(usize::MAX, CloseTabs::Others);
        assert_eq!(app.tabs.len(), 1);
        app.close_active_tab();
        assert!(app.tabs.is_empty());
        assert_eq!(app.active, 0);
        app.close_active_tab();
        assert!(app.tabs.is_empty());
    }

    #[test]
    fn typing_keeps_the_native_window_layout_stable() {
        use super::*;
        use eframe::App as _;
        let (mut app, _dir) = test_app();
        let ctx = app.ctx.clone().unwrap();
        app.store.config.last_update_check = update::epoch_seconds(std::time::SystemTime::now());
        app.store.config.show_server_monitor = true;
        let session = app.store.config.new_session(Protocol::Ssh);
        app.new_tab(session);
        app.tabs[0].monitor.set_test_info(ServerInfo {
            hostname: "production-server-long-hostname".into(),
            mem_total: 32 * 1024 * 1024 * 1024,
            mem_used: 16 * 1024 * 1024 * 1024,
            users: vec!["admin".repeat(8)],
            ..Default::default()
        });
        *app.tabs[0].status.lock().unwrap() = Status::Running;
        let (handle, mut rx) = crate::ssh::client::TerminalHandle::test_channel();
        *app.tabs[0].backend.lock().unwrap() = Some(Backend::Ssh(handle));
        let mut frame = eframe::Frame::_new_kittest();
        for scale in [1.0, 1.25, 1.5, 2.0] {
            ctx.set_pixels_per_point(scale);
            let mut positions = Vec::new();
            for index in 0..20 {
                let events = if index > 3 {
                    vec![egui::Event::Text("a".into())]
                } else {
                    vec![]
                };
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(1200.0, 760.0),
                        )),
                        time: Some(index as f64 / 10.0),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        app.logic(ui.ctx(), &mut frame);
                        app.ui(ui, &mut frame);
                    },
                );
                output.textures_delta.clear();
                if index > 3 {
                    assert!(
                        output.viewport_output[&egui::ViewportId::ROOT]
                            .commands
                            .iter()
                            .all(|cmd| !matches!(
                                cmd,
                                egui::ViewportCommand::InnerSize(_)
                                    | egui::ViewportCommand::OuterPosition(_)
                                    | egui::ViewportCommand::Decorations(_)
                                    | egui::ViewportCommand::StartDrag
                                    | egui::ViewportCommand::BeginResize(_)
                            )),
                        "typing must not move, resize or reframe the window"
                    );
                }
                let ime = output.platform_output.ime.expect("terminal lost focus");
                positions.push((
                    ime.rect.top(),
                    ime.rect.bottom(),
                    app.tabs[0].emu.lock().unwrap().size(),
                ));
                while let Ok(crate::ssh::client::TermInput::Data(data)) = rx.try_recv() {
                    app.tabs[0].emu.lock().unwrap().feed(&data);
                }
            }
            assert!(
                positions[4..].iter().all(|pos| *pos == positions[4]),
                "layout changes at {scale}x: {positions:?}"
            );
        }
    }

    use super::*;

    // The coverage probe is the whole basis for choosing a face, so it has to see
    // the glyphs a face does own. Asking `has_glyph` instead reported none of
    // them, which quietly left the terminal on the embedded fallback no matter
    // what a machine had installed.
    #[test]
    fn the_coverage_probe_sees_the_glyphs_a_face_owns() {
        // egui's own face ships with the binary, so this says nothing about
        // whatever fonts the machine running the test happens to have.
        let embedded = FontDefinitions::default();
        let hack = &embedded.font_data["Hack"];
        let covered = face_coverage("Hack", hack, &grid_glyphs());
        assert!(covered > 0, "the probe sees no glyph in the embedded face");
        assert!(
            covered < grid_glyphs().len(),
            "the probe claims the embedded face paints every grid glyph"
        );
    }

    /// A terminal face that has to borrow grid glyphs from a fallback paints
    /// them at another advance, and the columns drift. Either the face covers the
    /// whole grid, or egui's own embedded one - which is the same on every machine
    /// - is left to paint it.
    #[test]
    fn the_terminal_font_covers_the_grid_or_defers_to_the_embedded_one() {
        let mut fonts = FontDefinitions::default();
        install_terminal_font(&mut fonts, "", 14.0);
        let head = fonts.families[&FontFamily::Monospace]
            .first()
            .cloned()
            .expect("the monospace family must not be empty");
        let grid = grid_glyphs();
        let covered = face_coverage(&head, &fonts.font_data[&head], &grid) == grid.len();
        assert!(
            covered || head == "Hack",
            "{head} cannot paint the terminal grid"
        );
    }

    /// Whatever heads the family has to paint the glyphs that meet a neighbour
    /// itself, and may only borrow the ones that stand alone in their cell. A
    /// chosen face like Consolas is kept on those terms; an unasked-for one is
    /// not, and egui's embedded face is the last resort, borrowed glyphs and all.
    #[test]
    fn the_terminal_font_owns_the_glyphs_that_join_a_row() {
        for family in ["", "Consolas", "Cascadia Mono", "no-such-font"] {
            let mut fonts = FontDefinitions::default();
            install_terminal_font(&mut fonts, family, 14.0);
            let head = fonts.families[&FontFamily::Monospace]
                .first()
                .cloned()
                .expect("the monospace family must not be empty");
            if head == "Hack" {
                continue;
            }
            let joined = joined_glyphs();
            let data = fonts.font_data[&head].as_ref().clone();
            assert_eq!(
                face_coverage(&head, &data, &joined),
                joined.len(),
                "{head} was chosen for {family:?} but cannot paint box drawing"
            );
        }
    }

    /// A borrowed glyph is laid out at the partner's own advance, so the partner
    /// is scaled onto the head's column: without that, every eighth block in a
    /// progress bar lands a fraction of a cell off the grid.
    #[test]
    fn borrowed_grid_glyphs_cost_one_column() {
        let mut fonts = FontDefinitions::default();
        // The embedded proportional face is a head that owns the Latin letters
        // and precious little of the grid, so the borrow happens on every
        // platform the test runs on, whatever fonts the machine has.
        let head = "Ubuntu-Light";
        let data = fonts.font_data[head].as_ref().clone();
        install_head(&mut fonts, head, data.clone());
        let size = 14.0;
        install_grid_partner(&mut fonts, head, size).expect("egui embeds a grid partner");

        let column = advance(&fonts, 'M', size);
        assert!(column > 0.0, "the head face painted nothing");

        let font = FontId::monospace(size);
        let borrowed: Vec<char> = measure(&lone_face(head, &data), |fonts| {
            grid_glyphs()
                .into_iter()
                .filter(|ch| fonts.glyph_width(&font, *ch) <= 0.0)
                .collect()
        });
        assert!(!borrowed.is_empty(), "the head face owned the grid");

        // What the shaper charges, not what `FontsView::glyph_width` reports:
        // that helper prices a glyph at the face's own size and ignores
        // `FontTweak::scale`, which is the very thing being checked here.
        let off_grid: Vec<(char, f32)> = measure(&fonts, |fonts| {
            borrowed
                .iter()
                .map(|ch| {
                    let width = fonts
                        .layout_no_wrap(ch.to_string(), font.clone(), Color32::WHITE)
                        .size()
                        .x;
                    (*ch, width)
                })
                .filter(|(_, width)| *width <= 0.0 || (width - column).abs() > 0.1)
                .collect()
        });
        assert!(
            off_grid.is_empty(),
            "borrowed glyphs came in off the {column:.2} pt column: {off_grid:?}"
        );
    }

    /// What a terminal would say about a session, drawn from a real `Ui`
    /// because the colours it writes the reason in come from the theme it is
    /// painted in.
    fn noticed(status: &Status, local: bool) -> Option<term_widget::Notice> {
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400.0, 300.0),
            )),
            ..Default::default()
        };
        let mut notice = None;
        let mut output = ctx.run_ui(raw, |ui| {
            notice = closed_notice(ui, status, local);
        });
        // There is no renderer here to apply the font texture to.
        output.textures_delta.clear();
        notice
    }

    /// The grey dot in a corner is not enough. A session that has stopped has to
    /// be explained where the user is looking, in words that fit why it stopped,
    /// with the button that starts it over.
    #[test]
    fn a_session_that_stopped_explains_itself() {
        for status in [Status::Connecting, Status::Running] {
            assert!(
                noticed(&status, false).is_none(),
                "{status:?} is not over yet",
            );
        }

        let peer =
            noticed(&Status::Closed(None), false).expect("a peer that hung up is worth mentioning");
        let shell =
            noticed(&Status::Closed(None), true).expect("a shell that exited is worth mentioning");
        assert_ne!(peer.text, shell.text, "a shell is not a peer");
        assert_ne!(peer.action, shell.action, "reconnecting is not reopening");

        let ended =
            noticed(&Status::Closed(Some(3)), false).expect("an exit code is worth mentioning");
        assert!(
            ended.text.contains('3'),
            "{} says nothing about the exit code",
            ended.text
        );
        let clean =
            noticed(&Status::Closed(Some(0)), false).expect("a clean exit is worth mentioning");
        let failed = noticed(&Status::Failed("no route to host".to_string()), false)
            .expect("a session that never started is worth mentioning");
        assert_eq!(
            failed.text, "no route to host",
            "the reason a session failed is the error itself",
        );
        assert_ne!(clean.tone, failed.tone, "a courtesy is not a failure");
        assert_ne!(ended.tone, failed.tone, "an exit code is not a failure");
    }

    fn mods(ctrl: bool, shift: bool, alt: bool) -> egui::Modifiers {
        egui::Modifiers {
            ctrl,
            shift,
            alt,
            mac_cmd: false,
            command: false,
        }
    }

    /// A shell binds almost every bare `Ctrl` chord, so the application must
    /// leave them alone.
    #[test]
    fn bare_ctrl_chords_reach_the_shell() {
        for key in [
            egui::Key::T,
            egui::Key::N,
            egui::Key::W,
            egui::Key::A,
            egui::Key::B,
            egui::Key::C,
            egui::Key::H,
            egui::Key::K,
            egui::Key::L,
            egui::Key::R,
            egui::Key::U,
            egui::Key::Z,
        ] {
            assert_eq!(
                match_shortcut(key, mods(true, false, false)),
                None,
                "Ctrl+{key:?}"
            );
        }
    }

    #[test]
    fn application_shortcuts_use_ctrl_shift_or_alt() {
        use egui::Key as K;
        assert!(matches!(
            match_shortcut(K::T, mods(true, true, false)),
            Some(Shortcut::NewTab)
        ));
        assert!(matches!(
            match_shortcut(K::W, mods(true, true, false)),
            Some(Shortcut::CloseTab)
        ));
        assert!(matches!(
            match_shortcut(K::C, mods(true, true, false)),
            Some(Shortcut::Copy)
        ));
        assert!(matches!(
            match_shortcut(K::V, mods(true, true, false)),
            Some(Shortcut::Paste)
        ));
        assert!(matches!(
            match_shortcut(K::R, mods(true, true, false)),
            Some(Shortcut::Reconnect)
        ));
        assert!(matches!(
            match_shortcut(K::Tab, mods(true, false, false)),
            Some(Shortcut::NextTab)
        ));
        assert!(matches!(
            match_shortcut(K::Tab, mods(true, true, false)),
            Some(Shortcut::PrevTab)
        ));
        assert!(matches!(
            match_shortcut(K::Num3, mods(false, false, true)),
            Some(Shortcut::GotoTab(2))
        ));
        assert!(matches!(
            match_shortcut(K::Num0, mods(false, false, true)),
            Some(Shortcut::GotoTab(9))
        ));
    }

    /// Alt alone is how readline moves by words; only arrows and digits are ours.
    #[test]
    fn alt_letters_are_left_to_the_shell() {
        for key in [egui::Key::B, egui::Key::F, egui::Key::D, egui::Key::T] {
            assert_eq!(
                match_shortcut(key, mods(false, false, true)),
                None,
                "Alt+{key:?}"
            );
        }
    }

    fn draw_terminal_menu(
        ctx: &Context,
        screen: egui::Rect,
        events: Vec<egui::Event>,
    ) -> (
        Option<egui::Rect>,
        Option<TerminalMenuAction>,
        egui::FullOutput,
    ) {
        let mut rect = None;
        let mut action = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| {
                let response = ui.interact(
                    screen,
                    ui.id().with("terminal"),
                    egui::Sense::click_and_drag(),
                );
                action = terminal_context_menu(&response);
                if response.context_menu_opened() {
                    rect = ctx
                        .read_response(egui::Popup::default_response_id(&response))
                        .map(|popup| popup.rect);
                }
            },
        );
        output.textures_delta.clear();
        (rect, action, output)
    }

    fn menu_click(pos: egui::Pos2, button: egui::PointerButton) -> Vec<egui::Event> {
        let mut events = vec![egui::Event::PointerMoved(pos)];
        events.extend([true, false].map(|pressed| egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }));
        events
    }

    #[test]
    fn terminal_context_menu_closes_on_action_outside_click_and_escape() {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0));
        let ctx = Context::default();
        let open = || {
            draw_terminal_menu(&ctx, screen, vec![]);
            let click = menu_click(screen.center(), egui::PointerButton::Secondary);
            draw_terminal_menu(&ctx, screen, click);
            let (rect, action, output) = draw_terminal_menu(&ctx, screen, vec![]);
            assert!(rect.is_some(), "the right click must open the menu");
            assert_eq!(action, None);
            output
        };

        let output = open();
        let copy = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == t!("Copy\tCtrl+Shift+C") => {
                    Some(text.pos + text.galley.size() / 2.0)
                }
                _ => None,
            })
            .expect("Copy was not rendered");
        let click = menu_click(copy, egui::PointerButton::Primary);
        let (rect, action, _) = draw_terminal_menu(&ctx, screen, click);
        assert_eq!(action, Some(TerminalMenuAction::Copy));
        assert!(rect.is_none());

        open();
        let click = menu_click(egui::pos2(20.0, 20.0), egui::PointerButton::Primary);
        let (rect, action, _) = draw_terminal_menu(&ctx, screen, click);
        assert!(rect.is_none());
        assert_eq!(action, None);

        open();
        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let (rect, action, _) = draw_terminal_menu(&ctx, screen, vec![escape]);
        assert!(rect.is_none());
        assert_eq!(action, None);
    }

    #[test]
    fn terminal_menu_stays_inside_the_viewport_at_the_edges() {
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(800.0, 600.0));
        for pos in [
            screen.right_bottom() - Vec2::splat(2.0),
            egui::pos2(30.0, 598.0),
        ] {
            let ctx = Context::default();
            draw_terminal_menu(&ctx, screen, vec![]);
            draw_terminal_menu(
                &ctx,
                screen,
                menu_click(pos, egui::PointerButton::Secondary),
            );
            draw_terminal_menu(&ctx, screen, vec![]);
            let rect = draw_terminal_menu(&ctx, screen, vec![]).0.unwrap();
            assert!(
                screen.expand(1.0).contains_rect(rect),
                "menu at {pos:?} is clipped: {rect:?}"
            );
        }
    }
}
