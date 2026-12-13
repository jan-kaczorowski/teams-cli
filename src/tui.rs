//! The keyboard-first chat reader.
//!
//! A calm two-pane ledger: chats on the left, the open conversation on the
//! right, a header that always says where you are and a footer that always
//! says what the keys do. Reads run in the background so the keyboard never
//! waits on the network, results are cached per chat, and every screen stays
//! legible without colour (`NO_COLOR`).
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, IsTerminal};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use jiff::{ToSpan, Zoned, tz::TimeZone};
use ratatui::Terminal;
use ratatui::backend::{CrosstermBackend, TestBackend};
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Borders, Clear, List, ListItem, ListState, Padding, Paragraph, Wrap,
};
use serde_json::{Value, json};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::backend::TeamsBackend;
use crate::config;
use crate::desktop::MAX_BODY;
use crate::error::AppError;
use crate::graph::Page;
use crate::render::{self, ChatRow, Entry, View};

/// Records requested per read; the most both backends accept.
const PAGE: u16 = 50;
/// How long a selection must rest before its conversation is fetched, so
/// scrolling through the ledger does not fire a read per row.
const DWELL: Duration = Duration::from_millis(250);
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(300);
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Below this width the ledger and the conversation take turns.
const SPLIT_WIDTH: u16 = 80;
const MIN_WIDTH: u16 = 50;
const MIN_HEIGHT: u16 = 14;
/// How often a live session re-reads the open chat and the chat list. Desktop reads come
/// from the local cache, so they can be frequent; Graph is kept within its rate limits.
const DESKTOP_POLL: (Duration, Duration) = (Duration::from_secs(3), Duration::from_secs(15));
const GRAPH_POLL: (Duration, Duration) = (Duration::from_secs(15), Duration::from_secs(60));
/// Rows the composer grows to before its draft scrolls.
const COMPOSE_ROWS: usize = 5;
/// Lines one ledger entry takes: title, preview and a blank separator.
const CHAT_ROW_HEIGHT: u16 = 3;
/// Conversation lines one mouse-wheel notch scrolls.
const WHEEL_LINES: usize = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TuiExit {
    Quit,
    Authenticate,
}

/// Where chats come from: a connected profile or deterministic sample data.
pub enum Source {
    Live {
        backend: Arc<TeamsBackend>,
        profile: String,
        /// Whether the profile allowed writes at launch; checked again before every send.
        can_send: bool,
    },
    Demo,
}

/// Raw mode and the alternate screen for as long as it lives; with `mouse`, the
/// terminal also reports wheel and clicks instead of turning the wheel into arrow keys.
struct TerminalGuard {
    mouse: bool,
}

impl TerminalGuard {
    fn enter(mouse: bool) -> Result<Self, AppError> {
        enable_raw_mode()?;
        let entered = if mouse {
            execute!(
                io::stdout(),
                EnterAlternateScreen,
                EnableMouseCapture,
                EnableBracketedPaste
            )
        } else {
            execute!(io::stdout(), EnterAlternateScreen, EnableBracketedPaste)
        };
        if let Err(error) = entered {
            let _ = execute!(
                io::stdout(),
                DisableBracketedPaste,
                DisableMouseCapture,
                LeaveAlternateScreen
            );
            let _ = disable_raw_mode();
            return Err(error.into());
        }
        Ok(Self { mouse })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        if self.mouse {
            let _ = execute!(io::stdout(), DisableMouseCapture);
        }
        let _ = execute!(io::stdout(), DisableBracketedPaste, LeaveAlternateScreen);
    }
}

fn require_terminal(hint: &str) -> Result<(), AppError> {
    if io::stdout().is_terminal() && io::stdin().is_terminal() {
        Ok(())
    } else {
        Err(AppError::NonInteractive(format!(
            "`teams tui` needs a terminal; {hint}"
        )))
    }
}

/// Opens the chat reader and returns how the person left it.
pub fn run(source: Source) -> Result<TuiExit, AppError> {
    run_with_watch(source, None, &mut InboxState::default())
}

/// Drafts stay in memory while the CLI steps out of the inbox to reauthenticate.
#[derive(Default)]
pub struct InboxState {
    drafts: HashMap<String, Draft>,
    pending_sends: HashMap<String, PendingSend>,
}

pub fn run_with_watch(
    source: Source,
    mut watch: Option<crate::desktop::ConnectionWatch>,
    saved: &mut InboxState,
) -> Result<TuiExit, AppError> {
    require_terminal("use `teams tui --demo --snapshot` for an inspectable frame")?;
    let color = std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    let mut app = App::new(
        source,
        Theme { color },
        Zoned::now().with_time_zone(TimeZone::system()),
    );
    app.drafts = std::mem::take(&mut saved.drafts);
    app.pending_sends = std::mem::take(&mut saved.pending_sends);
    app.start();
    let _guard = TerminalGuard::enter(true)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    loop {
        app.tick();
        if let Some(result) = watch
            .as_ref()
            .and_then(crate::desktop::ConnectionWatch::result)
        {
            if let Err(error) = result {
                app.startup_failed(&error);
            }
            watch = None;
        }
        terminal.draw(|frame| app.draw(frame))?;
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        let action = match event::read()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => app.handle_key(key),
            Event::Paste(text) => {
                app.paste(&text);
                Action::None
            }
            Event::Mouse(mouse) => {
                app.handle_mouse(mouse);
                Action::None
            }
            _ => Action::None,
        };
        match action {
            Action::None => {}
            Action::Quit => {
                app.preserve_drafts(saved);
                return Ok(TuiExit::Quit);
            }
            Action::Authenticate => {
                app.preserve_drafts(saved);
                return Ok(TuiExit::Authenticate);
            }
        }
    }
}

/// One ANSI-free frame of the demo, for documentation and tests.
pub fn snapshot(width: u16, height: u16) -> Result<String, AppError> {
    let now: Zoned = "2026-10-13T10:15:00+02:00[Europe/Amsterdam]"
        .parse()
        .expect("valid demo clock");
    let mut app = App::new(Source::Demo, Theme { color: false }, now);
    app.start();
    app.open_selected();
    let mut terminal = Terminal::new(TestBackend::new(
        width.max(MIN_WIDTH),
        height.max(MIN_HEIGHT),
    ))
    .expect("test backend is infallible");
    terminal
        .draw(|frame| app.draw(frame))
        .expect("test backend is infallible");
    Ok(buffer_text(terminal.backend().buffer()))
}

fn buffer_text(buffer: &ratatui::buffer::Buffer) -> String {
    let mut output = String::new();
    for y in 0..buffer.area.height {
        let mut line = String::new();
        for x in 0..buffer.area.width {
            line.push_str(buffer[(x, y)].symbol());
        }
        output.push_str(line.trim_end());
        output.push('\n');
    }
    while output.ends_with("\n\n") {
        output.pop();
    }
    output
}

enum Action {
    None,
    Quit,
    Authenticate,
}

enum Outcome {
    DebuggingRequired,
    Restarted(Result<(), AppError>),
    StrayFlags(Vec<String>),
    FlagsCleared(Result<(), AppError>),
    Chats {
        more: bool,
        result: Result<Page, AppError>,
    },
    Messages {
        chat: String,
        older: bool,
        selection_generation: Option<u64>,
        current_generation: Option<u64>,
        result: Result<Page, AppError>,
    },
    Search {
        generation: u64,
        query: String,
        append: bool,
        result: Result<Page, AppError>,
    },
    SearchChat {
        generation: u64,
        query: String,
        chat: String,
        result: Result<Value, AppError>,
    },
    Me(Result<Value, AppError>),
    Delivery {
        chat: String,
        id: String,
        result: Result<Value, AppError>,
    },
    Sent {
        chat: String,
        result: Result<Value, AppError>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DebuggingRestart {
    Offered,
    Confirming,
    Running,
}

/// Cleanup of user-wide WebView2 debugging flags that let other apps hold the port.
#[derive(Clone, PartialEq, Eq)]
struct FlagCleanup {
    stage: Cleanup,
    /// Applications that served the port, to quit and reopen afterwards.
    apps: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cleanup {
    Offered,
    Confirming,
    Running,
    Done,
}

impl FlagCleanup {
    fn apps(&self) -> String {
        if self.apps.is_empty() {
            "the apps that use WebView2".into()
        } else {
            self.apps.join(", ")
        }
    }
}

enum Load {
    Loading,
    Ready,
    Failed { message: String, auth: bool },
}

impl Load {
    fn failed(error: &AppError) -> Self {
        Self::Failed {
            message: error.to_string(),
            auth: matches!(error, AppError::Auth(_)),
        }
    }
}

struct Thread {
    items: Vec<Value>,
    cursor: Option<String>,
    load: Load,
    loading_older: bool,
    /// A newest-page read is in flight, so polls do not stack up.
    fetching: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Focus {
    Chats,
    Thread,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Overlay {
    Help,
    Filter,
    Search,
    ConfirmQuit { chats: usize },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SearchMode {
    Query,
    Results,
}

struct Search {
    query: String,
    executed: String,
    mode: SearchMode,
    items: Vec<Value>,
    list: ListState,
    loading: bool,
    append_pending: bool,
    error: Option<String>,
    next_offset: Option<usize>,
    partial: bool,
    promoting: bool,
    dirty_since: Option<Instant>,
}

impl Search {
    fn new() -> Self {
        Self {
            query: String::new(),
            executed: String::new(),
            mode: SearchMode::Query,
            items: Vec::new(),
            list: ListState::default(),
            loading: false,
            append_pending: false,
            error: None,
            next_offset: None,
            partial: false,
            promoting: false,
            dirty_since: None,
        }
    }

    fn selected(&self) -> Option<&Value> {
        self.list.selected().and_then(|index| self.items.get(index))
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Stage {
    Editing,
    Sending,
    Unconfirmed,
    Checking,
    ConfirmResend,
    ConfirmDiscard,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ReplyTarget {
    chat: String,
    message: String,
    sender: String,
    preview: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Draft {
    text: String,
    reply_target: Option<ReplyTarget>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct PendingSend {
    id: Option<String>,
    reply_target: Option<ReplyTarget>,
}

struct CurrentMessage {
    chat: String,
    message: String,
    pending_older: Option<u64>,
    search_target: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum NavigationDirection {
    Newer,
    Older,
}

struct MessageSelection {
    chat: String,
    message: String,
    pending_older: Option<u64>,
}

/// A draft for one chat; `cursor` is a byte offset into `text`.
struct Compose {
    chat: String,
    text: String,
    cursor: usize,
    stage: Stage,
    reply_target: Option<ReplyTarget>,
}

impl Compose {
    fn insert(&mut self, c: char) {
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        let mut boundaries =
            unicode_segmentation::GraphemeCursor::new(self.cursor, self.text.len(), true);
        if boundaries.is_boundary(&self.text, 0) == Ok(false)
            && let Ok(Some(end)) = boundaries.next_boundary(&self.text, 0)
        {
            self.cursor = end;
        }
    }

    fn backspace(&mut self) {
        if let Some((start, _)) = self.text[..self.cursor].grapheme_indices(true).next_back() {
            self.text.replace_range(start..self.cursor, "");
            self.cursor = start;
        }
    }

    fn delete(&mut self) {
        if let Some(grapheme) = self.text[self.cursor..].graphemes(true).next() {
            let end = self.cursor + grapheme.len();
            self.text.replace_range(self.cursor..end, "");
        }
    }

    fn delete_previous_word(&mut self) {
        let line_start = self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        let mut start = self.cursor;
        while let Some((index, grapheme)) = self.text[line_start..start]
            .grapheme_indices(true)
            .next_back()
        {
            if grapheme.chars().all(char::is_whitespace) {
                start = line_start + index;
            } else {
                break;
            }
        }
        while let Some((index, grapheme)) = self.text[line_start..start]
            .grapheme_indices(true)
            .next_back()
        {
            if grapheme.chars().all(char::is_whitespace) {
                break;
            }
            start = line_start + index;
        }
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    fn delete_to_line_start(&mut self) {
        let start = self.text[..self.cursor]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        self.text.replace_range(start..self.cursor, "");
        self.cursor = start;
    }

    fn delete_to_line_end(&mut self) {
        let end = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |index| self.cursor + index);
        self.text.replace_range(self.cursor..end, "");
    }

    fn left(&mut self) {
        if let Some((start, _)) = self.text[..self.cursor].grapheme_indices(true).next_back() {
            self.cursor = start;
        }
    }

    fn right(&mut self) {
        if let Some(grapheme) = self.text[self.cursor..].graphemes(true).next() {
            self.cursor += grapheme.len();
        }
    }

    fn into_draft(self) -> Draft {
        Draft {
            text: self.text,
            reply_target: self.reply_target,
        }
    }
}

#[derive(Clone, Copy)]
enum Tone {
    Quiet,
    Success,
    Error,
}

struct Notice {
    tone: Tone,
    text: String,
}

impl Notice {
    fn new(tone: Tone, text: impl Into<String>) -> Self {
        Self {
            tone,
            text: text.into(),
        }
    }
}

struct App {
    theme: Theme,
    source: Source,
    outcomes: (mpsc::Sender<Outcome>, mpsc::Receiver<Outcome>),
    now: Zoned,
    account: Option<String>,
    viewer: Option<String>,
    chats: Vec<Value>,
    rows: Vec<ChatRow>,
    chat_cursor: Option<String>,
    chats_load: Load,
    startup_auth_error: Option<String>,
    sending_paused: bool,
    debugging_restart: Option<DebuggingRestart>,
    flag_cleanup: Option<FlagCleanup>,
    loading_more: bool,
    filter: String,
    /// Indices into `rows` that pass the filter, in ledger order.
    visible: Vec<usize>,
    list: ListState,
    selected_at: Option<Instant>,
    threads: HashMap<String, Thread>,
    focus: Focus,
    /// Conversation lines hidden below the viewport; 0 follows the newest.
    scroll: usize,
    thread_height: usize,
    /// Conversation lines above the viewport when scrolled to the newest.
    thread_overflow: usize,
    current_message: Option<CurrentMessage>,
    current_generation: u64,
    current_direction: Option<NavigationDirection>,
    current_ensure_visible: bool,
    current_viewport: Option<(u16, u16)>,
    /// Where the last frame drew the ledger rows and the conversation pane, for the mouse.
    ledger_area: Option<Rect>,
    thread_area: Option<Rect>,
    search_area: Option<Rect>,
    overlay: Option<Overlay>,
    quit_return_overlay: Option<Overlay>,
    help_scroll: usize,
    help_max_scroll: usize,
    help_viewport: usize,
    search: Option<Search>,
    search_generation: u64,
    message_highlight: Option<String>,
    message_selection: Option<MessageSelection>,
    selection_generation: u64,
    notice: Notice,
    frame: usize,
    compose: Option<Compose>,
    /// Closed, unsent drafts per chat; kept in memory only.
    drafts: HashMap<String, Draft>,
    /// Possibly-sent drafts, with desktop correlation IDs when available.
    pending_sends: HashMap<String, PendingSend>,
    /// Set by `r` so its result is announced; quiet reloads say nothing.
    refreshing: bool,
    fetching_chats: bool,
    /// When a newest-page read last succeeded, and whether a refresh has failed since.
    synced_at: Option<Zoned>,
    stale: bool,
    thread_polled: Instant,
    chats_polled: Instant,
}

impl App {
    fn preserve_drafts(&mut self, saved: &mut InboxState) {
        if let Some(compose) = self.compose.take() {
            let chat = compose.chat.clone();
            self.drafts.insert(chat, compose.into_draft());
        }
        saved.drafts = std::mem::take(&mut self.drafts);
        saved.pending_sends = std::mem::take(&mut self.pending_sends);
    }

    fn startup_failed(&mut self, error: &AppError) {
        self.sending_paused |= self.can_send();
        if let Source::Live { can_send, .. } = &mut self.source {
            *can_send = false;
        }
        if matches!(error, AppError::Auth(_)) {
            if let Some(compose) = self.compose.take() {
                let chat = compose.chat.clone();
                self.drafts.insert(chat, compose.into_draft());
            }
            self.search_generation = self.search_generation.wrapping_add(1);
            self.search = None;
            self.overlay = None;
            self.debugging_restart = None;
            self.flag_cleanup = None;
            self.startup_auth_error = Some(error.to_string());
            self.chats_load = Load::failed(error);
            self.notice = Notice::new(Tone::Error, error.to_string());
        } else {
            let message = if self.sending_paused {
                format!("{error} Sending is paused; reopen the inbox to check it again.")
            } else {
                error.to_string()
            };
            self.notice = Notice::new(Tone::Error, message);
        }
    }

    fn new(source: Source, theme: Theme, now: Zoned) -> Self {
        Self {
            theme,
            source,
            outcomes: mpsc::channel(),
            now,
            account: None,
            viewer: None,
            chats: Vec::new(),
            rows: Vec::new(),
            chat_cursor: None,
            chats_load: Load::Loading,
            startup_auth_error: None,
            sending_paused: false,
            debugging_restart: None,
            flag_cleanup: None,
            loading_more: false,
            filter: String::new(),
            visible: Vec::new(),
            list: ListState::default(),
            selected_at: None,
            threads: HashMap::new(),
            focus: Focus::Chats,
            scroll: 0,
            thread_height: 10,
            thread_overflow: 0,
            current_message: None,
            current_generation: 0,
            current_direction: None,
            current_ensure_visible: false,
            current_viewport: None,
            ledger_area: None,
            thread_area: None,
            search_area: None,
            overlay: None,
            quit_return_overlay: None,
            help_scroll: 0,
            help_max_scroll: 0,
            help_viewport: 1,
            search: None,
            search_generation: 0,
            message_highlight: None,
            message_selection: None,
            selection_generation: 0,
            notice: Notice::new(Tone::Quiet, "Reading your chats…"),
            frame: 0,
            compose: None,
            drafts: HashMap::new(),
            pending_sends: HashMap::new(),
            refreshing: false,
            fetching_chats: false,
            synced_at: None,
            stale: false,
            thread_polled: Instant::now(),
            chats_polled: Instant::now(),
        }
    }

    /// Records the outcome of reading the newest chats or messages for the header.
    fn synced(&mut self, ok: bool) {
        if ok {
            self.synced_at = Some(match self.source {
                Source::Live { .. } => Zoned::now().with_time_zone(TimeZone::system()),
                Source::Demo => self.now.clone(),
            });
            self.stale = false;
        } else {
            self.stale = true;
        }
    }

    fn view(&self) -> View {
        View {
            now: self.now.clone(),
            width: 100,
        }
    }

    fn backend(&self) -> Option<Arc<TeamsBackend>> {
        match &self.source {
            Source::Live { backend, .. } => Some(backend.clone()),
            Source::Demo => None,
        }
    }

    /// Why a chat shows only its latest message, said for where messages come from.
    fn missing_history_note(&self) -> &'static str {
        match self.backend().as_deref() {
            Some(TeamsBackend::Desktop(_)) => {
                "No messages for this chat were found in the Teams cache on this PC. Latest message:"
            }
            _ => "Only the latest message is available.",
        }
    }

    fn can_send(&self) -> bool {
        match &self.source {
            Source::Live { can_send, .. } => *can_send,
            Source::Demo => true,
        }
    }

    fn profile(&self) -> &str {
        match &self.source {
            Source::Live { profile, .. } => profile,
            Source::Demo => "demo",
        }
    }

    /// The second header line as parts, most useful first; whole parts are dropped
    /// from the end when the terminal is narrow.
    fn context(&self) -> Vec<Vec<Span<'static>>> {
        let theme = self.theme;
        let mut parts = Vec::new();
        if matches!(self.chats_load, Load::Ready) {
            let more = if self.chat_cursor.is_some() { "+" } else { "" };
            parts.push(vec![
                Span::styled(format!("{}{more}", self.rows.len()), theme.figure()),
                Span::styled(" chats", theme.muted()),
            ]);
            let unread = self.rows.iter().filter(|row| row.unread).count();
            if unread > 0 {
                parts.push(vec![
                    Span::styled(unread.to_string(), theme.unread()),
                    Span::styled(" unread", theme.unread_label()),
                ]);
            }
        }
        parts.push(vec![Span::styled(
            match &self.source {
                Source::Live { backend, .. } => match backend.as_ref() {
                    #[cfg(any(target_os = "macos", target_os = "linux"))]
                    TeamsBackend::BrowserChats(..) => "On-demand Teams chats",
                    TeamsBackend::Graph(_) => "Microsoft Graph",
                    TeamsBackend::Desktop(_) => "Teams desktop cache",
                },
                Source::Demo => "sample data",
            },
            theme.muted(),
        )]);
        parts
    }

    /// How fresh the chats are, as a status dot: live, syncing, or since when a
    /// refresh keeps failing. Sample data has nothing to be fresh about.
    fn freshness(&self) -> Option<Vec<Span<'static>>> {
        let theme = self.theme;
        let dot = |style: Style, text: String| {
            vec![
                Span::styled("● ", style),
                Span::styled(text, style.remove_modifier(Modifier::BOLD)),
            ]
        };
        if self.busy() {
            return Some(vec![Span::styled(
                format!("{} syncing", self.spinner()),
                theme.accent(),
            )]);
        }
        if let Load::Failed { auth, .. } = self.chats_load {
            let text = if auth {
                "sign-in needed"
            } else {
                "not connected"
            };
            return Some(dot(theme.error(), text.into()));
        }
        if matches!(self.source, Source::Demo) {
            return None;
        }
        let at = self.synced_at.as_ref()?.strftime("%H:%M");
        Some(if self.stale {
            dot(theme.error(), format!("stale since {at}"))
        } else {
            dot(
                theme.success(),
                if self.on_demand() {
                    format!("loaded {at}")
                } else {
                    "live".into()
                },
            )
        })
    }

    fn on_demand(&self) -> bool {
        self.backend().is_some_and(|backend| backend.on_demand())
    }
    fn start(&mut self) {
        if self.on_demand() {
            self.chats_load = Load::Ready;
            self.notice = Notice::new(
                Tone::Quiet,
                "Press r to load chats. Teams may reopen your last chat and mark it read.",
            );
            return;
        }
        if let Some(backend) = self.backend()
            && matches!(backend.as_ref(), TeamsBackend::Graph(_))
        {
            let sender = self.outcomes.0.clone();
            tokio::spawn(async move {
                let _ = sender.send(Outcome::Me(backend.me().await));
            });
        }
        self.load_chats(false);
    }

    fn load_chats(&mut self, more: bool) {
        self.debugging_restart = None;
        self.flag_cleanup = None;
        let initial = !more && !matches!(self.chats_load, Load::Ready);
        let cursor = if more {
            if self.loading_more || self.chat_cursor.is_none() {
                return;
            }
            self.loading_more = true;
            self.chat_cursor.clone()
        } else {
            if !matches!(self.chats_load, Load::Ready) {
                self.chats_load = Load::Loading;
            }
            self.fetching_chats = true;
            None
        };
        match self.backend() {
            Some(backend) => {
                let sender = self.outcomes.0.clone();
                tokio::spawn(async move {
                    if initial
                        && let TeamsBackend::Desktop(client) = backend.as_ref()
                        && client.needs_debugging_restart().await
                    {
                        let _ = sender.send(Outcome::DebuggingRequired);
                        return;
                    }
                    let result = backend.chats(PAGE, cursor.as_deref()).await;
                    if initial
                        && result.is_err()
                        && let TeamsBackend::Desktop(client) = backend.as_ref()
                        && let Some(apps) = client.stray_debugging_flags().await
                    {
                        let _ = sender.send(Outcome::StrayFlags(apps));
                        return;
                    }
                    let _ = sender.send(Outcome::Chats { more, result });
                });
            }
            None => self.apply(Outcome::Chats {
                more,
                result: Ok(demo_chats(&self.now)),
            }),
        }
    }

    fn load_messages(&mut self, chat: String, older: bool) {
        let cursor = match self.threads.get_mut(&chat) {
            Some(thread) if older => {
                if thread.loading_older || thread.cursor.is_none() {
                    return;
                }
                thread.loading_older = true;
                thread.cursor.clone()
            }
            Some(thread) => {
                if !matches!(thread.load, Load::Ready) {
                    thread.load = Load::Loading;
                }
                thread.fetching = true;
                None
            }
            None => {
                self.threads.insert(
                    chat.clone(),
                    Thread {
                        items: Vec::new(),
                        cursor: None,
                        load: Load::Loading,
                        loading_older: false,
                        fetching: true,
                    },
                );
                None
            }
        };
        let selection_generation = if older {
            self.message_selection
                .as_ref()
                .filter(|selection| selection.chat == chat)
                .and_then(|selection| selection.pending_older)
        } else {
            None
        };
        let current_generation = if older {
            self.current_message
                .as_ref()
                .filter(|current| current.chat == chat)
                .and_then(|current| current.pending_older)
        } else {
            None
        };
        match self.backend() {
            Some(backend) => {
                let sender = self.outcomes.0.clone();
                tokio::spawn(async move {
                    let result = backend
                        .messages(Some(&chat), None, None, PAGE, cursor.as_deref())
                        .await;
                    let _ = sender.send(Outcome::Messages {
                        chat,
                        older,
                        selection_generation,
                        current_generation,
                        result,
                    });
                });
            }
            None => {
                let result = Ok(demo_messages(&chat, &self.now));
                self.apply(Outcome::Messages {
                    chat,
                    older,
                    selection_generation,
                    current_generation,
                    result,
                });
            }
        }
    }

    fn apply(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::DebuggingRequired => {
                self.fetching_chats = false;
                self.debugging_restart = Some(DebuggingRestart::Offered);
                self.notice = Notice::new(Tone::Quiet, "Teams needs debugging enabled to connect");
            }
            Outcome::StrayFlags(apps) => {
                self.fetching_chats = false;
                self.flag_cleanup = Some(FlagCleanup {
                    stage: Cleanup::Offered,
                    apps,
                });
                self.notice =
                    Notice::new(Tone::Quiet, "Another app holds the Teams debugging port");
            }
            Outcome::FlagsCleared(result) => match result {
                Ok(()) => {
                    if let Some(cleanup) = &mut self.flag_cleanup {
                        cleanup.stage = Cleanup::Done;
                    }
                    self.notice = Notice::new(Tone::Quiet, "Debugging flags removed");
                }
                Err(error) => {
                    self.flag_cleanup = None;
                    self.chats_load = Load::failed(&error);
                    self.notice =
                        Notice::new(Tone::Error, "Flags were not removed; press r to retry");
                }
            },
            Outcome::Restarted(result) => {
                self.debugging_restart = None;
                match result {
                    Ok(()) => self.load_chats(false),
                    Err(error) => {
                        self.chats_load = Load::failed(&error);
                        self.notice =
                            Notice::new(Tone::Error, "Restart did not connect; press r to retry");
                    }
                }
            }
            Outcome::Chats { more, result } => {
                if more {
                    self.loading_more = false;
                } else {
                    self.fetching_chats = false;
                }
                match result {
                    Ok(page) => {
                        if page.viewer.is_some() {
                            self.viewer = page.viewer;
                        }
                        let keep = self.selected_row().map(|row| row.id.clone());
                        let cursor = page.next_cursor.filter(|_| page.truncated);
                        if more {
                            let known: HashSet<String> =
                                self.rows.iter().map(|row| row.id.clone()).collect();
                            self.chats.extend(page.items.into_iter().filter(|chat| {
                                !chat["id"].as_str().is_some_and(|id| known.contains(id))
                            }));
                            self.chat_cursor = cursor;
                        } else {
                            if !matches!(self.chats_load, Load::Ready) {
                                self.notice = Notice::new(
                                    Tone::Quiet,
                                    "Enter opens a chat  ·  / filters  ·  s searches  ·  ? shows every key",
                                );
                            } else if std::mem::take(&mut self.refreshing) {
                                self.notice = Notice::new(Tone::Success, "Up to date.");
                            }
                            let old = std::mem::take(&mut self.chats);
                            (self.chats, self.chat_cursor) =
                                merge_newest(page.items, cursor, old, self.chat_cursor.take());
                        }
                        self.chats_load = Load::Ready;
                        self.rebuild(keep.as_deref());
                        if !more {
                            self.synced(true);
                        }
                    }
                    Err(error) if more || matches!(self.chats_load, Load::Ready) => {
                        self.refreshing = false;
                        self.notice = Notice::new(Tone::Error, error.to_string());
                        if !more {
                            self.synced(false);
                        }
                    }
                    Err(error) => {
                        self.notice = Notice::new(Tone::Error, "Could not read your chats.");
                        self.chats_load = Load::failed(&error);
                    }
                }
            }
            Outcome::Search {
                generation,
                query,
                append,
                result,
            } => {
                if generation != self.search_generation
                    || self.search.as_ref().is_none_or(|search| {
                        search.executed != query || self.overlay != Some(Overlay::Search)
                    })
                {
                    return;
                }
                if let Some(search) = &mut self.search {
                    search.loading = false;
                }
                match result {
                    Ok(page) => {
                        if page.viewer.is_some() {
                            self.viewer = page.viewer;
                            self.rebuild(None);
                        }
                        if let Some(search) = &mut self.search {
                            search.append_pending = false;
                            if append {
                                search.items.extend(page.items);
                            } else {
                                search.items = page.items;
                                search.list.select((!search.items.is_empty()).then_some(0));
                            }
                            search.next_offset = page.next_offset;
                            search.partial = page.partial.is_some();
                        }
                    }
                    Err(error) => self.search_error(error.to_string()),
                }
            }
            Outcome::SearchChat {
                generation,
                query,
                chat,
                result,
            } => {
                if generation != self.search_generation
                    || self.search.as_ref().is_none_or(|search| {
                        self.overlay != Some(Overlay::Search)
                            || !search.promoting
                            || search.executed != query
                            || search.selected().and_then(|hit| hit["chatId"].as_str())
                                != Some(chat.as_str())
                    })
                {
                    return;
                }
                match result {
                    Ok(metadata) => {
                        let message = self.search.as_ref().and_then(|search| {
                            search
                                .selected()
                                .and_then(|hit| hit["id"].as_str())
                                .map(String::from)
                        });
                        if let Some(message) = message {
                            self.promote_search_result(chat, message, Some(metadata));
                        } else {
                            self.search_error("This search result has no message to open.");
                        }
                    }
                    Err(error) => self.search_error(error.to_string()),
                }
            }
            Outcome::Messages {
                chat,
                older,
                selection_generation,
                current_generation,
                result,
            } => {
                let opened = self.selected_row().is_some_and(|row| row.id == chat);
                let previous_order = self
                    .reply_blocks(&chat)
                    .into_iter()
                    .filter(|block| block.selectable)
                    .filter_map(|block| block.id)
                    .collect::<Vec<_>>();
                let Some(thread) = self.threads.get_mut(&chat) else {
                    return;
                };
                if older {
                    thread.loading_older = false;
                } else {
                    thread.fetching = false;
                }
                let succeeded = result.is_ok();
                match result {
                    Ok(page) => {
                        if older {
                            let known: HashSet<&str> = thread
                                .items
                                .iter()
                                .filter_map(|m| m["id"].as_str())
                                .collect();
                            let fresh: Vec<Value> = page
                                .items
                                .into_iter()
                                .filter(|m| !m["id"].as_str().is_some_and(|id| known.contains(id)))
                                .collect();
                            let added = fresh.len();
                            thread.items.extend(fresh);
                            self.notice = Notice::new(
                                Tone::Success,
                                format!(
                                    "Loaded {added} older message{}.",
                                    if added == 1 { "" } else { "s" }
                                ),
                            );
                            thread.cursor = page.next_cursor.filter(|_| page.truncated);
                        } else {
                            let cursor = page.next_cursor.filter(|_| page.truncated);
                            let old = std::mem::take(&mut thread.items);
                            (thread.items, thread.cursor) =
                                merge_newest(page.items, cursor, old, thread.cursor.take());
                        }
                        thread.load = Load::Ready;
                        if self.viewer.is_none() && page.viewer.is_some() {
                            self.viewer = page.viewer;
                            self.rebuild(None);
                        }
                        if opened && !older {
                            if !self.on_demand() {
                                self.prefetch_neighbours();
                            }
                            self.synced(true);
                        }
                    }
                    Err(error) if older || matches!(thread.load, Load::Ready) => {
                        self.notice = Notice::new(Tone::Error, error.to_string());
                        if opened && !older {
                            self.synced(false);
                        }
                    }
                    Err(error) => thread.load = Load::failed(&error),
                }
                self.reconcile_message_selection(&chat, older, selection_generation);
                self.reconcile_current_message(
                    &chat,
                    older,
                    current_generation,
                    &previous_order,
                    succeeded,
                );
            }
            Outcome::Me(Ok(me)) => {
                self.account = me["displayName"].as_str().map(String::from);
                if let Some(id) = me["id"].as_str() {
                    self.viewer = Some(id.into());
                    self.rebuild(None);
                }
            }
            // The header simply stays without a name; chats still load.
            Outcome::Me(Err(_)) => {}
            Outcome::Delivery { chat, id, result } => {
                if self
                    .pending_sends
                    .get(&chat)
                    .and_then(|pending| pending.id.as_deref())
                    != Some(id.as_str())
                {
                    return;
                }
                match result {
                    Ok(value)
                        if value["found"] == true
                            && matches!(
                                value["delivery_state"].as_str(),
                                Some("delivered" | "queued")
                            )
                            && self.pending_sends.get(&chat).is_none_or(|pending| {
                                pending.reply_target.is_none() || value["quote_matches"] == true
                            }) =>
                    {
                        self.pending_sends.remove(&chat);
                        self.drafts.remove(&chat);
                        if self.compose.as_ref().is_some_and(|c| c.chat == chat) {
                            self.compose = None;
                        }
                        self.notice = Notice::new(
                            Tone::Success,
                            if value["delivery_state"] == "delivered" {
                                "Delivered; matched the original client message ID."
                            } else {
                                "Found queued in Teams; delivery is not confirmed."
                            },
                        );
                    }
                    result => {
                        if let Some(compose) = self.compose.as_mut().filter(|c| c.chat == chat) {
                            compose.stage = Stage::Unconfirmed;
                        }
                        self.notice = Notice::new(Tone::Error, match result {
                            Err(error) => error.to_string(),
                            Ok(value) if value["found"] == true => "Found the original message in Teams' cache; delivery is still unconfirmed.".into(),
                            Ok(_) => "Delivery remains uncertain. Checked the newest 50 cached messages; absence does not prove failure.".into(),
                        });
                    }
                }
            }
            Outcome::Sent { chat, result } => {
                match result {
                    Ok(value) => {
                        let state = crate::delivery::State::from_message(&value);
                        let quote_matches = self.pending_sends.get(&chat).is_none_or(|pending| {
                            pending.reply_target.as_ref().is_none_or(|target| {
                                value["quotedMessageId"].as_str() == Some(target.message.as_str())
                            })
                        });
                        if value["source"] == "desktop"
                            && (matches!(
                                state,
                                crate::delivery::State::Failed | crate::delivery::State::Unknown
                            ) || !quote_matches)
                        {
                            if let Some(compose) = self.compose.as_mut().filter(|c| c.chat == chat)
                            {
                                compose.stage = Stage::Unconfirmed;
                            }
                            let message: String = if quote_matches {
                                state.notice().into()
                            } else {
                                "Teams did not confirm the quoted reply; inspect the conversation before resending.".into()
                            };
                            self.notice = Notice::new(Tone::Error, message);
                        } else {
                            if self.compose.as_ref().is_some_and(|c| c.chat == chat) {
                                self.compose = None;
                            }
                            self.drafts.remove(&chat);
                            self.pending_sends.remove(&chat);
                            self.notice = Notice::new(
                                Tone::Success,
                                if value["source"] == "desktop" {
                                    state.notice()
                                } else {
                                    "Sent."
                                },
                            );
                        }
                    }
                    Err(error) => {
                        let uncertain = matches!(
                            error,
                            AppError::Unconfirmed(_) | AppError::UnconfirmedSend { .. }
                        );
                        if let Some(compose) = self.compose.as_mut().filter(|c| c.chat == chat) {
                            compose.stage = if uncertain {
                                Stage::Unconfirmed
                            } else {
                                Stage::Editing
                            };
                        }
                        if !uncertain {
                            self.pending_sends.remove(&chat);
                        }
                        self.notice = Notice::new(Tone::Error, error.to_string());
                    }
                }
                // Even a failed send may have reached Teams, so show what the chat holds now.
                if self.backend().is_some() && !self.on_demand() {
                    self.load_chats(false);
                    self.load_messages(chat, false);
                }
            }
        }
    }

    /// Recomputes rows and the filtered ledger, keeping the selected chat.
    fn rebuild(&mut self, keep: Option<&str>) {
        let before = self.selected_row().map(|row| row.id.clone());
        let keep = keep.map(String::from).or_else(|| before.clone());
        let view = self.view();
        self.rows = self
            .chats
            .iter()
            .map(|chat| ChatRow::new(chat, &view, self.viewer.as_deref()))
            .collect();
        let needle = self.filter.to_lowercase();
        self.visible = (0..self.rows.len())
            .filter(|&i| {
                let row = &self.rows[i];
                needle.is_empty()
                    || row.title.to_lowercase().contains(&needle)
                    || row
                        .preview
                        .as_deref()
                        .is_some_and(|p| p.to_lowercase().contains(&needle))
            })
            .collect();
        let position = keep
            .and_then(|id| self.visible.iter().position(|&i| self.rows[i].id == id))
            .or_else(|| (!self.visible.is_empty()).then_some(0));
        self.list.select(position);
        // A reload can move the open chat in the ledger; only a different chat starts afresh.
        if self.selected_row().map(|row| row.id.clone()) != before {
            self.selected_at = Some(Instant::now());
            self.scroll = 0;
        }
    }

    fn selected_row(&self) -> Option<&ChatRow> {
        self.list
            .selected()
            .and_then(|i| self.visible.get(i))
            .map(|&i| &self.rows[i])
    }

    fn select(&mut self, index: usize) {
        if self.visible.is_empty() {
            return;
        }
        let index = index.min(self.visible.len() - 1);
        if self.list.selected() != Some(index) {
            self.list.select(Some(index));
            self.selected_at = Some(Instant::now());
            self.scroll = 0;
            self.message_highlight = None;
            self.clear_message_selection();
            self.clear_current_message();
        }
        if index + 3 >= self.visible.len() && self.filter.is_empty() {
            self.load_chats(true);
        }
    }

    fn open_selected(&mut self) {
        self.selected_at = None;
        if let Some(id) = self.selected_row().map(|row| row.id.clone())
            && self
                .current_message
                .as_ref()
                .is_none_or(|current| current.chat != id)
        {
            self.initialize_current_message(&id);
        }
        // A chat that failed while prefetched gets one fresh attempt when opened.
        if let Some(id) = self.selected_row().map(|row| row.id.clone())
            && self
                .threads
                .get(&id)
                .is_none_or(|thread| matches!(thread.load, Load::Failed { .. }))
        {
            self.load_messages(id, false);
        }
    }

    /// Loads the chats either side of the open one, so stepping through the ledger
    /// shows them without waiting.
    fn prefetch_neighbours(&mut self) {
        let Some(index) = self.list.selected() else {
            return;
        };
        let neighbours: Vec<String> = [index.checked_sub(1), index.checked_add(1)]
            .into_iter()
            .flatten()
            .filter_map(|i| self.visible.get(i))
            .map(|&i| self.rows[i].id.clone())
            .filter(|id| !self.threads.contains_key(id))
            .collect();
        for id in neighbours {
            self.load_messages(id, false);
        }
    }

    fn tick(&mut self) {
        self.frame = self.frame.wrapping_add(1);
        while let Ok(outcome) = self.outcomes.1.try_recv() {
            self.apply(outcome);
        }
        if let Some(message) = &self.startup_auth_error {
            self.chats_load = Load::Failed {
                message: message.clone(),
                auth: true,
            };
            self.notice = Notice::new(
                Tone::Error,
                "Sign-in is needed. Reply drafts are kept while you reconnect.",
            );
            return;
        }
        let search_due = self.overlay == Some(Overlay::Search)
            && self.search.as_ref().is_some_and(|search| {
                search
                    .dirty_since
                    .is_some_and(|at| at.elapsed() >= SEARCH_DEBOUNCE)
                    && !search.loading
                    && !search.promoting
            });
        let search_resume_append = self.overlay == Some(Overlay::Search)
            && self.search.as_ref().is_some_and(|search| {
                search.append_pending
                    && search.error.is_none()
                    && search.next_offset.is_some()
                    && !search.loading
                    && !search.promoting
            });
        if search_resume_append {
            self.start_search(true);
        } else if search_due {
            self.start_search(false);
        }
        if self.on_demand() {
            return;
        }
        if self
            .selected_at
            .is_some_and(|at| at.elapsed() >= DWELL || self.focus == Focus::Thread)
        {
            self.open_selected();
        }
        if let Some(backend) = self.backend() {
            let (thread_every, chats_every) = match backend.as_ref() {
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                TeamsBackend::BrowserChats(..) => return,
                TeamsBackend::Desktop(_) => DESKTOP_POLL,
                TeamsBackend::Graph(_) => GRAPH_POLL,
            };
            if self.chats_polled.elapsed() >= chats_every
                && matches!(self.chats_load, Load::Ready)
                && !self.loading_more
                && !self.fetching_chats
            {
                self.chats_polled = Instant::now();
                self.now = Zoned::now().with_time_zone(TimeZone::system());
                self.load_chats(false);
            }
            if self.thread_polled.elapsed() >= thread_every {
                self.thread_polled = Instant::now();
                if let Some(id) = self.selected_row().map(|row| row.id.clone())
                    && self.threads.get(&id).is_some_and(|t| {
                        matches!(t.load, Load::Ready) && !t.fetching && !t.loading_older
                    })
                {
                    self.load_messages(id, false);
                }
            }
        }
    }

    /// Background prefetches stay quiet; only the open chat shows activity.
    fn busy(&self) -> bool {
        matches!(self.chats_load, Load::Loading)
            || self.loading_more
            || self.selected_row().is_some_and(|row| {
                self.threads
                    .get(&row.id)
                    .is_some_and(|t| t.loading_older || matches!(t.load, Load::Loading))
            })
    }

    fn sign_in_needed(&self) -> bool {
        matches!(self.chats_load, Load::Failed { auth: true, .. })
            || self.selected_row().is_some_and(|row| {
                matches!(
                    self.threads.get(&row.id).map(|t| &t.load),
                    Some(Load::Failed { auth: true, .. })
                )
            })
    }

    fn refresh(&mut self) {
        self.notice = Notice::new(Tone::Quiet, "Refreshing…");
        self.refreshing = true;
        self.reload();
    }

    /// Reloads the ledger and the open chat, keeping older pages, selection and scroll.
    fn reload(&mut self) {
        self.thread_polled = Instant::now();
        self.chats_polled = Instant::now();
        if matches!(self.source, Source::Live { .. }) {
            self.now = Zoned::now().with_time_zone(TimeZone::system());
        }
        if self.on_demand() {
            if self.focus == Focus::Thread
                && let Some(id) = self.selected_row().map(|row| row.id.clone())
            {
                self.load_messages(id, false);
            } else {
                self.load_chats(false);
            }
            return;
        }
        self.load_chats(false);
        if let Some(id) = self.selected_row().map(|row| row.id.clone())
            && self.threads.get(&id).is_none_or(|t| !t.loading_older)
        {
            self.load_messages(id, false);
        }
    }

    fn reply_blocks(&self, chat: &str) -> Vec<render::MessageBlock> {
        self.threads
            .get(chat)
            .map(|thread| {
                render::conversation_blocks(&thread.items, &self.view(), self.viewer.as_deref())
            })
            .unwrap_or_default()
    }

    fn clear_current_message(&mut self) {
        self.current_generation = self.current_generation.wrapping_add(1);
        self.current_message = None;
        self.current_direction = None;
        self.current_ensure_visible = false;
        self.current_viewport = None;
    }

    fn initialize_current_message(&mut self, chat: &str) {
        if !self.selected_row().is_some_and(|row| row.id == chat) {
            return;
        }
        let newest = self
            .reply_blocks(chat)
            .into_iter()
            .rev()
            .find(|block| block.selectable)
            .and_then(|block| block.id);
        self.current_generation = self.current_generation.wrapping_add(1);
        self.current_message = newest.map(|message| CurrentMessage {
            chat: chat.to_owned(),
            message,
            pending_older: None,
            search_target: false,
        });
        self.current_direction = None;
        self.current_ensure_visible = false;
        self.scroll = 0;
    }

    fn set_current_message(
        &mut self,
        chat: String,
        message: String,
        direction: NavigationDirection,
    ) {
        self.current_generation = self.current_generation.wrapping_add(1);
        self.current_message = Some(CurrentMessage {
            chat,
            message,
            pending_older: None,
            search_target: false,
        });
        self.current_direction = Some(direction);
        self.current_ensure_visible = true;
    }

    fn set_search_target(&mut self, chat: String, message: String) {
        self.current_generation = self.current_generation.wrapping_add(1);
        self.current_message = Some(CurrentMessage {
            chat,
            message,
            pending_older: None,
            search_target: true,
        });
        self.current_direction = None;
        self.current_ensure_visible = true;
        self.scroll = usize::MAX;
    }

    fn locate_search_target(&mut self, chat: &str) {
        if self
            .current_message
            .as_ref()
            .is_none_or(|current| current.chat != chat || !current.search_target)
        {
            return;
        }
        let found = self.reply_blocks(chat).iter().any(|block| {
            block.selectable
                && block.id.as_deref()
                    == self
                        .current_message
                        .as_ref()
                        .map(|current| current.message.as_str())
        });
        if found {
            if let Some(current) = &mut self.current_message {
                current.pending_older = None;
                current.search_target = false;
            }
            self.current_ensure_visible = true;
            self.notice = Notice::new(Tone::Success, "Opened the matching message.");
            return;
        }
        let Some(thread) = self.threads.get(chat) else {
            return;
        };
        if thread.loading_older || !matches!(thread.load, Load::Ready) {
            return;
        }
        if thread.cursor.is_some() {
            self.current_generation = self.current_generation.wrapping_add(1);
            let generation = self.current_generation;
            if let Some(current) = &mut self.current_message {
                current.pending_older = Some(generation);
            }
            self.notice = Notice::new(
                Tone::Quiet,
                "Finding the search match; loading older messages…",
            );
            self.load_messages(chat.to_owned(), true);
        } else {
            if let Some(current) = &mut self.current_message {
                current.pending_older = None;
            }
            self.notice = Notice::new(
                Tone::Error,
                "The match is not available in this chat's loaded history; G returns to the newest message.",
            );
        }
    }

    fn move_current_message(&mut self, newer: bool) {
        let Some(current) = self.current_message.as_ref() else {
            if let Some(chat) = self.selected_row().map(|row| row.id.clone()) {
                self.initialize_current_message(&chat);
            }
            return;
        };
        if current.pending_older.is_some() {
            return;
        }
        let chat = current.chat.clone();
        let message = current.message.clone();
        let blocks = self.reply_blocks(&chat);
        let Some(position) = blocks
            .iter()
            .position(|block| block.selectable && block.id.as_deref() == Some(message.as_str()))
        else {
            self.initialize_current_message(&chat);
            return;
        };
        let next = if newer {
            ((position + 1)..blocks.len()).find(|&index| blocks[index].selectable)
        } else {
            (0..position).rev().find(|&index| blocks[index].selectable)
        }
        .and_then(|index| blocks[index].id.clone());
        if let Some(next) = next {
            self.set_current_message(
                chat,
                next,
                if newer {
                    NavigationDirection::Newer
                } else {
                    NavigationDirection::Older
                },
            );
            return;
        }
        if newer {
            return;
        }
        match self.threads.get(&chat) {
            Some(thread) if thread.loading_older => {}
            Some(thread) if thread.cursor.is_some() => {
                self.current_generation = self.current_generation.wrapping_add(1);
                let generation = self.current_generation;
                if let Some(current) = self.current_message.as_mut() {
                    current.pending_older = Some(generation);
                }
                self.load_messages(chat, true);
            }
            _ => self.notice = Notice::new(Tone::Quiet, "No older messages to load."),
        }
    }

    fn jump_current_endpoint(&mut self, newest: bool) {
        let Some(chat) = self.selected_row().map(|row| row.id.clone()) else {
            return;
        };
        let blocks = self.reply_blocks(&chat);
        let target = if newest {
            blocks.iter().rev().find(|block| block.selectable)
        } else {
            blocks.iter().find(|block| block.selectable)
        }
        .and_then(|block| block.id.clone());
        if let Some(target) = target {
            self.set_current_message(
                chat,
                target,
                if newest {
                    NavigationDirection::Newer
                } else {
                    NavigationDirection::Older
                },
            );
        }
        self.scroll = if newest { 0 } else { usize::MAX };
    }

    fn reconcile_current_message(
        &mut self,
        chat: &str,
        older: bool,
        generation: Option<u64>,
        previous_order: &[String],
        succeeded: bool,
    ) {
        if self.current_message.is_none() {
            self.initialize_current_message(chat);
            return;
        }
        if self
            .current_message
            .as_ref()
            .is_none_or(|current| current.chat != chat)
        {
            return;
        }
        if self
            .current_message
            .as_ref()
            .is_some_and(|current| current.search_target)
        {
            if succeeded {
                self.locate_search_target(chat);
            } else if let Some(current) = &mut self.current_message {
                current.pending_older = None;
            }
            return;
        }
        let selected = self
            .current_message
            .as_ref()
            .map(|current| current.message.clone())
            .unwrap_or_default();
        let pending = self
            .current_message
            .as_ref()
            .and_then(|current| current.pending_older);
        let transition = older && generation.is_some() && pending == generation;
        let blocks = self.reply_blocks(chat);
        if let Some(position) = blocks
            .iter()
            .position(|block| block.selectable && block.id.as_deref() == Some(selected.as_str()))
        {
            if transition {
                let next = (0..position)
                    .rev()
                    .find(|&index| blocks[index].selectable)
                    .and_then(|index| blocks[index].id.clone());
                if let Some(next) = next {
                    self.set_current_message(chat.to_owned(), next, NavigationDirection::Older);
                } else if let Some(current) = self.current_message.as_mut() {
                    current.pending_older = None;
                }
            }
            return;
        }
        let loaded: HashSet<&str> = blocks
            .iter()
            .filter(|block| block.selectable)
            .filter_map(|block| block.id.as_deref())
            .collect();
        let old_position = previous_order.iter().position(|id| id == &selected);
        let fallback = old_position.and_then(|position| {
            ((position + 1)..previous_order.len())
                .find(|&index| loaded.contains(previous_order[index].as_str()))
                .or_else(|| {
                    (0..position)
                        .rev()
                        .find(|&index| loaded.contains(previous_order[index].as_str()))
                })
                .map(|index| previous_order[index].clone())
        });
        let fallback = fallback.or_else(|| {
            blocks
                .iter()
                .rev()
                .find(|block| block.selectable)
                .and_then(|block| block.id.clone())
        });
        self.current_generation = self.current_generation.wrapping_add(1);
        self.current_message = fallback.map(|message| CurrentMessage {
            chat: chat.to_owned(),
            message,
            pending_older: None,
            search_target: false,
        });
        self.current_direction = None;
        self.current_ensure_visible = true;
    }

    fn clear_message_selection(&mut self) {
        self.selection_generation = self.selection_generation.wrapping_add(1);
        self.message_selection = None;
    }

    fn start_reply_selection(&mut self) {
        if !self.can_send() {
            self.open_compose();
            return;
        }
        let Some(chat) = self.selected_row().map(|row| row.id.clone()) else {
            return;
        };
        let blocks = self.reply_blocks(&chat);
        let ordinary = self.current_message.as_ref().and_then(|current| {
            (current.chat == chat
                && blocks.iter().any(|block| {
                    block.selectable && block.id.as_deref() == Some(current.message.as_str())
                }))
            .then(|| current.message.clone())
        });
        let Some(target) = ordinary.or_else(|| {
            blocks
                .into_iter()
                .rev()
                .find(|block| block.selectable)
                .and_then(|block| block.id)
        }) else {
            self.notice = Notice::new(Tone::Quiet, "No loaded messages can be quoted.");
            return;
        };
        self.focus = Focus::Thread;
        self.selection_generation = self.selection_generation.wrapping_add(1);
        self.message_selection = Some(MessageSelection {
            chat,
            message: target,
            pending_older: None,
        });
    }

    fn move_reply_selection(&mut self, newer: bool) {
        let Some(selection) = self.message_selection.as_ref() else {
            return;
        };
        if selection.pending_older.is_some() {
            return;
        }
        let chat = selection.chat.clone();
        let message = selection.message.clone();
        let blocks = self.reply_blocks(&chat);
        let Some(position) = blocks
            .iter()
            .position(|block| block.id.as_deref() == Some(&message))
        else {
            self.clear_message_selection();
            self.notice = Notice::new(Tone::Quiet, "The selected message is no longer loaded.");
            return;
        };
        let candidates: Vec<usize> = if newer {
            ((position + 1)..blocks.len()).collect()
        } else {
            (0..position).rev().collect()
        };
        if let Some(next) = candidates
            .into_iter()
            .find(|&index| blocks[index].selectable)
            .and_then(|index| blocks[index].id.clone())
        {
            self.selection_generation = self.selection_generation.wrapping_add(1);
            if let Some(selection) = self.message_selection.as_mut() {
                selection.message = next;
            }
            return;
        }
        if newer {
            return;
        }
        match self.threads.get(&chat) {
            Some(thread) if thread.loading_older => {}
            Some(thread) if thread.cursor.is_some() => {
                self.selection_generation = self.selection_generation.wrapping_add(1);
                let generation = self.selection_generation;
                if let Some(selection) = self.message_selection.as_mut() {
                    selection.pending_older = Some(generation);
                }
                self.load_messages(chat, true);
            }
            _ => {
                self.notice = Notice::new(Tone::Quiet, "No older messages to load.");
            }
        }
    }

    fn selected_reply_target(&self) -> Option<ReplyTarget> {
        let selection = self.message_selection.as_ref()?;
        self.reply_blocks(&selection.chat)
            .into_iter()
            .find(|block| {
                block.selectable && block.id.as_deref() == Some(selection.message.as_str())
            })
            .map(|block| ReplyTarget {
                chat: selection.chat.clone(),
                message: selection.message.clone(),
                sender: block.sender,
                preview: block.preview,
            })
    }

    fn open_selected_reply(&mut self) {
        if self
            .message_selection
            .as_ref()
            .is_some_and(|s| s.pending_older.is_some())
        {
            return;
        }
        if let Some(target) = self.selected_reply_target() {
            self.open_compose_with_target(Some(target));
        }
    }

    fn reconcile_message_selection(&mut self, chat: &str, older: bool, generation: Option<u64>) {
        let Some(selection) = self.message_selection.as_ref() else {
            return;
        };
        if selection.chat != chat {
            return;
        }
        let selected = selection.message.clone();
        let transition = older && generation.is_some() && selection.pending_older == generation;
        let blocks = self.reply_blocks(chat);
        let Some(position) = blocks
            .iter()
            .position(|block| block.id.as_deref() == Some(selected.as_str()) && block.selectable)
        else {
            self.clear_message_selection();
            self.notice = Notice::new(Tone::Quiet, "The selected message is no longer available.");
            return;
        };
        if transition {
            let next = (0..position)
                .rev()
                .find(|&index| blocks[index].selectable)
                .and_then(|index| blocks[index].id.clone());
            if let Some(selection) = self.message_selection.as_mut() {
                selection.pending_older = None;
                if let Some(next) = next {
                    selection.message = next;
                }
            }
        }
    }

    fn unsent_chat_count(&self) -> usize {
        let mut chats: HashSet<&str> = self.pending_sends.keys().map(String::as_str).collect();
        chats.extend(
            self.drafts
                .iter()
                .filter(|(_, draft)| !draft.text.trim().is_empty() || draft.reply_target.is_some())
                .map(|(chat, _)| chat.as_str()),
        );
        if let Some(compose) = self
            .compose
            .as_ref()
            .filter(|compose| !compose.text.trim().is_empty() || compose.reply_target.is_some())
        {
            chats.insert(&compose.chat);
        }
        chats.len()
    }

    fn request_quit(&mut self) -> Action {
        let chats = self.unsent_chat_count();
        if chats == 0 {
            Action::Quit
        } else {
            self.quit_return_overlay = self.overlay.replace(Overlay::ConfirmQuit { chats });
            Action::None
        }
    }

    fn close_compose(&mut self) {
        let Some(compose) = self.compose.take() else {
            return;
        };
        let chat = compose.chat.clone();
        let has_draft = !compose.text.trim().is_empty() || compose.reply_target.is_some();
        let pending = self.pending_sends.contains_key(&chat);
        if has_draft {
            self.drafts.insert(chat, compose.into_draft());
        }
        self.notice = Notice::new(
            Tone::Quiet,
            if pending {
                "Possibly-sent draft kept; c reopens delivery checks."
            } else if has_draft {
                "Draft kept; c continues it."
            } else {
                "Composer closed."
            },
        );
    }

    fn open_compose(&mut self) {
        self.open_compose_with_target(None);
    }

    fn open_compose_with_target(&mut self, target: Option<ReplyTarget>) {
        let Some(chat) = self.selected_row().map(|row| row.id.clone()) else {
            return;
        };
        if !self.can_send() {
            self.notice = Notice::new(
                Tone::Error,
                if self.sending_paused {
                    "Sending is paused after a startup check failed. Reopen the inbox to check the connection again; your profile's send permission is unchanged."
                } else {
                    "This profile is read-only; sending needs a profile created with `teams init --backend desktop --allow-send`."
                },
            );
            return;
        }
        let mut draft = self.drafts.remove(&chat).unwrap_or_default();
        let pending = self.pending_sends.contains_key(&chat);
        if draft.reply_target.is_none() {
            draft.reply_target = self
                .pending_sends
                .get(&chat)
                .and_then(|send| send.reply_target.clone());
        }
        if pending && target.is_some() && target != draft.reply_target {
            self.drafts.insert(chat, draft);
            self.notice = Notice::new(
                Tone::Error,
                "Resolve the possibly-sent draft before changing its reply target.",
            );
            return;
        }
        let reply_target = target.or(draft.reply_target);
        self.focus = Focus::Thread;
        self.clear_message_selection();
        self.compose = Some(Compose {
            chat,
            cursor: draft.text.len(),
            text: draft.text,
            stage: if pending {
                Stage::Unconfirmed
            } else {
                Stage::Editing
            },
            reply_target,
        });
    }

    /// Every key but ctrl-c belongs to the composer while it is open.
    fn compose_key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(compose) = self.compose.as_mut() else {
            return;
        };
        match compose.stage {
            Stage::Sending | Stage::Checking => {}
            Stage::ConfirmDiscard => {
                if key.code == KeyCode::Char('y') {
                    let compose = self.compose.take().expect("composer is open");
                    self.drafts.remove(&compose.chat);
                    self.notice = Notice::new(Tone::Quiet, "Draft discarded.");
                } else {
                    compose.stage = Stage::Editing;
                    self.notice = Notice::new(Tone::Quiet, "Discard cancelled; draft kept.");
                }
            }
            Stage::ConfirmResend => {
                if key.code == KeyCode::Char('y') {
                    self.send();
                } else {
                    compose.stage = Stage::Unconfirmed;
                    self.notice = Notice::new(
                        Tone::Quiet,
                        "Resend cancelled; delivery is still uncertain.",
                    );
                }
            }
            Stage::Unconfirmed => match key.code {
                KeyCode::Char('r') => self.check_delivery(),
                KeyCode::Char('s') => {
                    compose.stage = Stage::ConfirmResend;
                    self.notice = Notice::new(
                        Tone::Error,
                        "The original may still arrive. Send a second copy? Press y to resend; any other key cancels.",
                    );
                }
                KeyCode::Esc => {
                    let compose = self.compose.take().expect("composer is open");
                    let chat = compose.chat.clone();
                    self.drafts.insert(chat, compose.into_draft());
                    self.notice = Notice::new(
                        Tone::Quiet,
                        "Possibly-sent draft kept; c reopens delivery checks.",
                    );
                }
                _ => {
                    let has_correlation = self
                        .pending_sends
                        .get(&compose.chat)
                        .is_some_and(|pending| pending.id.is_some());
                    self.notice = Notice::new(
                        Tone::Error,
                        if has_correlation {
                            "Possibly sent: r checks delivery; s explicitly resends; esc keeps the draft."
                        } else {
                            "Possibly sent: inspect the conversation; s explicitly resends; esc keeps the draft."
                        },
                    );
                }
            },
            Stage::Editing => match key.code {
                KeyCode::Esc => {
                    let compose = self.compose.take().expect("composer is open");
                    if !compose.text.trim().is_empty() || compose.reply_target.is_some() {
                        let chat = compose.chat.clone();
                        self.drafts.insert(chat, compose.into_draft());
                        self.notice = Notice::new(Tone::Quiet, "Draft kept; c continues it.");
                    }
                }
                KeyCode::Char('r') if control && compose.reply_target.is_some() => {
                    compose.reply_target = None;
                    self.notice = Notice::new(Tone::Quiet, "Quote removed; draft kept.");
                }
                KeyCode::Char('x') if control => {
                    compose.stage = Stage::ConfirmDiscard;
                    self.notice = Notice::new(
                        Tone::Error,
                        "Discard this draft and its reply target? Press y to discard; any other key cancels.",
                    );
                }
                KeyCode::Char('w') if control => compose.delete_previous_word(),
                KeyCode::Backspace if key.modifiers.contains(KeyModifiers::ALT) => {
                    compose.delete_previous_word();
                }
                KeyCode::Char('u') if control => compose.delete_to_line_start(),
                KeyCode::Char('k') if control => compose.delete_to_line_end(),
                KeyCode::Enter if key.modifiers.contains(KeyModifiers::ALT) => compose.insert('\n'),
                KeyCode::Char('j') if control => compose.insert('\n'),
                KeyCode::Enter => {
                    let length = compose.text.chars().count();
                    if compose.text.trim().is_empty() {
                        self.notice = Notice::new(Tone::Quiet, "Write something first.");
                    } else if length > MAX_BODY {
                        self.notice = Notice::new(
                            Tone::Error,
                            format!("Too long to send: {length} of at most {MAX_BODY} characters."),
                        );
                    } else {
                        self.send();
                    }
                }
                KeyCode::Backspace => compose.backspace(),
                KeyCode::Delete if compose.cursor < compose.text.len() => compose.delete(),
                KeyCode::Left => compose.left(),
                KeyCode::Right => compose.right(),
                KeyCode::Home => compose.cursor = 0,
                KeyCode::End => compose.cursor = compose.text.len(),
                KeyCode::Char(c) if !control && c != '\0' => compose.insert(c),
                _ => {}
            },
        }
    }

    /// Bracketed paste is text, never a sequence of commands or send keystrokes.
    fn paste(&mut self, text: &str) {
        if let Some(compose) = self.compose.as_mut().filter(|c| c.stage == Stage::Editing) {
            let text = text.replace("\r\n", "\n").replace('\r', "\n");
            for c in text
                .chars()
                .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            {
                compose.insert(c);
            }
        } else if self
            .search
            .as_ref()
            .is_some_and(|search| search.mode == SearchMode::Query && !search.promoting)
        {
            for c in text.chars().filter(|c| !c.is_control()) {
                self.push_search(c);
            }
        }
    }

    fn send(&mut self) {
        if !self.can_send() {
            self.notice = Notice::new(
                Tone::Error,
                "Sending is paused; reconnect Teams before sending this draft",
            );
            return;
        }
        let Some(compose) = self.compose.as_mut() else {
            return;
        };
        compose.stage = Stage::Sending;
        let (chat, text, reply_target) = (
            compose.chat.clone(),
            compose.text.clone(),
            compose.reply_target.clone(),
        );
        let graph_reply = reply_target.is_some()
            && matches!(&self.source, Source::Live { backend, .. } if matches!(backend.as_ref(), TeamsBackend::Graph(_)));
        let id = (!graph_reply).then(crate::delivery::client_message_id);
        self.pending_sends.insert(
            chat.clone(),
            PendingSend {
                id: id.clone(),
                reply_target: reply_target.clone(),
            },
        );
        self.notice = Notice::new(Tone::Quiet, "Sending…");
        match &self.source {
            Source::Live {
                backend, profile, ..
            } => {
                let (backend, profile) = (backend.clone(), profile.clone());
                let sender = self.outcomes.0.clone();
                tokio::spawn(async move {
                    let result = async {
                        config::load(Some(&profile))?.1.require_writable()?;
                        if let Some(target) = reply_target {
                            backend
                                .reply_with_quote(&chat, &target.message, &text, id.as_deref())
                                .await
                        } else {
                            backend
                                .send_with_id(
                                    &chat,
                                    &text,
                                    id.as_deref().expect("ordinary sends have a correlation ID"),
                                )
                                .await
                        }
                    }
                    .await;
                    let _ = sender.send(Outcome::Sent { chat, result });
                });
            }
            Source::Demo => {
                let mut message = json!({
                    "id": format!("{chat}/sent{}", self.frame),
                    "messageType": "message",
                    "createdDateTime": self.now.timestamp().to_string(),
                    "from": {"user": demo_person("me")},
                    "body": {"contentType": "text", "content": text},
                });
                if let Some(target) = reply_target {
                    message["quotedMessageId"] = json!(target.message);
                    message["attachments"] = json!([{
                        "contentType": "messageReference",
                        "content": json!({"messageId": target.message}).to_string(),
                    }]);
                }
                if let Some(thread) = self.threads.get_mut(&chat) {
                    thread.items.insert(0, message.clone());
                }
                self.apply(Outcome::Sent {
                    chat,
                    result: Ok(message),
                });
            }
        }
    }

    fn check_delivery(&mut self) {
        let Some(compose) = self.compose.as_mut() else {
            return;
        };
        let chat = compose.chat.clone();
        let Some(id) = self
            .pending_sends
            .get(&chat)
            .and_then(|pending| pending.id.clone())
        else {
            self.notice = Notice::new(
                Tone::Error,
                "No correlation ID is available; inspect the chat before explicitly resending.",
            );
            return;
        };
        compose.stage = Stage::Checking;
        self.notice = Notice::new(Tone::Quiet, "Checking the original client message ID…");
        let reply_to = self
            .pending_sends
            .get(&chat)
            .and_then(|pending| pending.reply_target.as_ref())
            .map(|target| target.message.clone());
        if let Some(backend) = self.backend() {
            let sender = self.outcomes.0.clone();
            tokio::spawn(async move {
                let result = backend.delivery(&chat, &id, reply_to.as_deref()).await;
                let _ = sender.send(Outcome::Delivery { chat, id, result });
            });
        } else {
            let messages = self
                .threads
                .get(&chat)
                .map(|t| t.items.as_slice())
                .unwrap_or_default();
            let mut result = crate::delivery::reconcile(&chat, &id, messages);
            if let Some(reply_to) = reply_to {
                result["quote_matches"] =
                    json!(result["quotedMessageId"].as_str() == Some(reply_to.as_str()));
            }
            self.apply(Outcome::Delivery {
                chat,
                id,
                result: Ok(result),
            });
        }
    }

    fn restart_teams(&mut self) {
        let Some(backend) = self.backend() else {
            return;
        };
        self.debugging_restart = Some(DebuggingRestart::Running);
        self.notice = Notice::new(
            Tone::Quiet,
            "Restarting Teams and waiting for the connection…",
        );
        let sender = self.outcomes.0.clone();
        tokio::spawn(async move {
            if let TeamsBackend::Desktop(client) = backend.as_ref() {
                let _ = sender.send(Outcome::Restarted(client.restart_with_debugging().await));
            }
        });
    }

    fn clear_flags(&mut self) {
        let Some(backend) = self.backend() else {
            return;
        };
        if let Some(cleanup) = &mut self.flag_cleanup {
            cleanup.stage = Cleanup::Running;
        }
        self.notice = Notice::new(Tone::Quiet, "Removing debugging flags…");
        let sender = self.outcomes.0.clone();
        tokio::spawn(async move {
            if let TeamsBackend::Desktop(client) = backend.as_ref() {
                let _ = sender.send(Outcome::FlagsCleared(client.clear_debugging_flags().await));
            }
        });
    }

    fn open_search(&mut self) {
        self.search_generation = self.search_generation.wrapping_add(1);
        self.search.get_or_insert_with(Search::new);
        self.overlay = Some(Overlay::Search);
        self.search_area = None;
    }

    fn close_search(&mut self) {
        self.search_generation = self.search_generation.wrapping_add(1);
        if let Some(search) = &mut self.search {
            if search.loading && !search.append_pending {
                search.dirty_since = Some(Instant::now());
            }
            search.loading = false;
            search.promoting = false;
        }
        self.search_area = None;
        self.overlay = None;
    }

    fn search_error(&mut self, error: impl Into<String>) {
        if let Some(search) = &mut self.search {
            search.loading = false;
            search.promoting = false;
            search.error = Some(error.into());
        }
    }

    fn mark_search_dirty(&mut self) {
        self.search_generation = self.search_generation.wrapping_add(1);
        if let Some(search) = &mut self.search {
            search.loading = false;
            search.append_pending = false;
            search.mode = SearchMode::Query;
            search.items.clear();
            search.list = ListState::default();
            search.error = None;
            search.next_offset = None;
            search.partial = false;
            search.dirty_since = Some(Instant::now());
        }
    }

    fn push_search(&mut self, c: char) {
        if self.search.as_ref().is_some_and(|search| search.promoting) {
            return;
        }
        if let Some(search) = &mut self.search {
            search.query.push(c);
        }
        self.mark_search_dirty();
    }

    fn pop_search(&mut self) {
        if self.search.as_ref().is_some_and(|search| search.promoting) {
            return;
        }
        if let Some(search) = &mut self.search {
            search.query.pop();
        }
        self.mark_search_dirty();
    }

    fn start_search(&mut self, append: bool) {
        let Some(current) = &self.search else {
            return;
        };
        if current.loading || current.promoting || append && current.next_offset.is_none() {
            return;
        }
        let query = current.executed.clone();
        let query = if append {
            query
        } else {
            current.query.trim().to_string()
        };
        let offset = if append {
            current.next_offset.unwrap_or(0)
        } else {
            0
        };
        if let Some(search) = &mut self.search {
            search.dirty_since = None;
        }
        if query.is_empty() {
            if let Some(search) = &mut self.search {
                search.loading = false;
                search.append_pending = false;
                search.error = None;
                search.executed.clear();
                search.items.clear();
                search.list = ListState::default();
                search.next_offset = None;
                search.partial = false;
            }
            return;
        }
        if let Err(error) = crate::graph::validate_message_search(
            &query,
            crate::graph::MESSAGE_SEARCH_LIMIT,
            offset,
        ) {
            self.search_error(error.to_string());
            return;
        }
        let generation = if append {
            self.search_generation
        } else {
            self.search_generation = self.search_generation.wrapping_add(1);
            self.search_generation
        };
        if let Some(search) = &mut self.search {
            search.loading = true;
            search.append_pending = append;
            search.error = None;
            search.executed = query.clone();
            if !append {
                search.items.clear();
                search.list = ListState::default();
                search.next_offset = None;
                search.partial = false;
            }
        }
        match self.backend() {
            Some(backend) => {
                let sender = self.outcomes.0.clone();
                tokio::spawn(async move {
                    let result = backend
                        .search_messages(&query, crate::graph::MESSAGE_SEARCH_LIMIT, offset)
                        .await;
                    let _ = sender.send(Outcome::Search {
                        generation,
                        query,
                        append,
                        result,
                    });
                });
            }
            None => {
                let result = demo_search(
                    &query,
                    offset,
                    crate::graph::MESSAGE_SEARCH_LIMIT,
                    &self.now,
                );
                self.apply(Outcome::Search {
                    generation,
                    query,
                    append,
                    result,
                });
            }
        }
    }

    fn select_search(&mut self, index: usize) {
        let mut more = false;
        if let Some(search) = &mut self.search
            && !search.items.is_empty()
        {
            let index = index.min(search.items.len() - 1);
            search.list.select(Some(index));
            search.mode = SearchMode::Results;
            more = index + 3 >= search.items.len() && search.next_offset.is_some();
        }
        if more {
            self.start_search(true);
        }
    }

    fn open_search_result(&mut self) {
        if self.search.as_ref().is_some_and(|search| search.promoting) {
            return;
        }
        let Some((item, query)) = self.search.as_ref().and_then(|search| {
            search
                .selected()
                .cloned()
                .zip(Some(search.executed.clone()))
        }) else {
            return;
        };
        let Some(message) = item["id"].as_str().filter(|id| !id.is_empty()) else {
            self.search_error("This search result has no message to open.");
            return;
        };
        let message = message.to_string();
        let Some(chat) = item["chatId"].as_str().map(String::from) else {
            self.search_error("This search result has no chat to open.");
            return;
        };
        if crate::desktop::check_chat(&chat).is_err() {
            self.search_error("This search result has an invalid chat ID.");
            return;
        }
        if self.rows.iter().any(|row| row.id == chat) {
            self.promote_search_result(chat, message, None);
            return;
        }
        if item["chat"].is_object() {
            self.promote_search_result(chat, message, Some(item["chat"].clone()));
            return;
        }
        let Some(backend) = self.backend() else {
            self.search_error("This result has no chat metadata.");
            return;
        };
        if !matches!(backend.as_ref(), TeamsBackend::Graph(_)) {
            self.search_error("Teams did not provide enough metadata to open this cached chat.");
            return;
        }
        if let Some(search) = &mut self.search {
            search.promoting = true;
            search.error = None;
        }
        let generation = self.search_generation;
        let sender = self.outcomes.0.clone();
        tokio::spawn(async move {
            let result = backend.chat(&chat).await;
            let _ = sender.send(Outcome::SearchChat {
                generation,
                query,
                chat,
                result,
            });
        });
    }

    fn promote_search_result(&mut self, chat: String, message: String, metadata: Option<Value>) {
        if crate::desktop::check_chat(&chat).is_err()
            || metadata
                .as_ref()
                .is_some_and(|value| value["id"].as_str() != Some(chat.as_str()))
        {
            self.search_error("Teams returned invalid metadata for this chat.");
            return;
        }
        if let Some(metadata) = metadata
            && !self
                .chats
                .iter()
                .any(|value| value["id"].as_str() == Some(chat.as_str()))
        {
            self.chats.push(metadata);
        }
        self.filter.clear();
        self.rebuild(Some(&chat));
        if self.selected_row().map(|row| row.id.as_str()) != Some(chat.as_str()) {
            self.search_error("The chat could not be added to the conversation list.");
            return;
        }
        self.message_highlight = self
            .search
            .as_ref()
            .map(|search| search.executed.clone())
            .filter(|query| !query.is_empty());
        self.close_search();
        self.focus = Focus::Thread;
        self.clear_message_selection();
        self.set_search_target(chat.clone(), message);
        self.open_selected();
        self.locate_search_target(&chat);
    }

    fn search_key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if key.code == KeyCode::Esc {
            self.close_search();
            return;
        }
        let Some(search) = &self.search else {
            return;
        };
        if search.promoting {
            return;
        }
        match search.mode {
            SearchMode::Query => match key.code {
                KeyCode::Enter => self.start_search(false),
                KeyCode::Backspace => self.pop_search(),
                KeyCode::Tab | KeyCode::Down if !search.items.is_empty() => {
                    self.select_search(search.list.selected().unwrap_or(0));
                }
                KeyCode::Char(c) if !control => self.push_search(c),
                _ => {}
            },
            SearchMode::Results => match key.code {
                KeyCode::Char('r') if search.error.is_some() => {
                    self.start_search(search.append_pending);
                }
                KeyCode::Enter if search.items.is_empty() && search.error.is_some() => {
                    self.start_search(false);
                }
                KeyCode::Enter if search.loading && search.items.is_empty() => {}
                KeyCode::Enter => self.open_search_result(),
                KeyCode::Char('o') if search.next_offset.is_some() => self.start_search(true),
                KeyCode::Tab => {
                    if let Some(search) = &mut self.search {
                        search.mode = SearchMode::Query;
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.select_search(search.list.selected().map_or(0, |i| i + 1));
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.select_search(search.list.selected().unwrap_or(0).saturating_sub(1));
                }
                KeyCode::Backspace => self.pop_search(),
                KeyCode::Char(c) if !control => self.push_search(c),
                _ => {}
            },
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> Action {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if matches!(self.overlay, Some(Overlay::ConfirmQuit { .. })) {
            if key.code == KeyCode::Char('y') && key.modifiers.is_empty() {
                return Action::Quit;
            }
            self.overlay = self.quit_return_overlay.take();
            self.notice = Notice::new(Tone::Quiet, "Quit cancelled; drafts kept.");
            return Action::None;
        }
        if control && key.code == KeyCode::Char('c') {
            if self.compose.is_some() {
                self.close_compose();
                return Action::None;
            }
            return self.request_quit();
        }
        if self.startup_auth_error.is_some() {
            return match key.code {
                KeyCode::Enter | KeyCode::Char('a') => Action::Authenticate,
                KeyCode::Char('q') | KeyCode::Esc => self.request_quit(),
                _ => Action::None,
            };
        }
        if let Some(restart) = self.debugging_restart {
            match (restart, key.code) {
                (_, KeyCode::Char('q')) => return self.request_quit(),
                (DebuggingRestart::Offered, KeyCode::Enter) => {
                    self.debugging_restart = Some(DebuggingRestart::Confirming);
                }
                (DebuggingRestart::Confirming, KeyCode::Char('y')) => self.restart_teams(),
                (DebuggingRestart::Confirming, _) => {
                    self.debugging_restart = Some(DebuggingRestart::Offered);
                }
                (DebuggingRestart::Offered, KeyCode::Char('r')) => self.load_chats(false),
                (DebuggingRestart::Offered, KeyCode::Esc) => return self.request_quit(),
                _ => {}
            }
            return Action::None;
        }
        if let Some(stage) = self.flag_cleanup.as_ref().map(|cleanup| cleanup.stage) {
            match (stage, key.code) {
                (_, KeyCode::Char('q')) => return self.request_quit(),
                (Cleanup::Offered, KeyCode::Enter) => {
                    if let Some(cleanup) = &mut self.flag_cleanup {
                        cleanup.stage = Cleanup::Confirming;
                    }
                }
                (Cleanup::Confirming, KeyCode::Char('y')) => self.clear_flags(),
                (Cleanup::Confirming, _) => {
                    if let Some(cleanup) = &mut self.flag_cleanup {
                        cleanup.stage = Cleanup::Offered;
                    }
                }
                (Cleanup::Offered | Cleanup::Done, KeyCode::Char('r')) => self.load_chats(false),
                (Cleanup::Offered | Cleanup::Done, KeyCode::Esc) => return self.request_quit(),
                _ => {}
            }
            return Action::None;
        }
        if self.compose.is_some() {
            self.compose_key(key);
            return Action::None;
        }
        match self.overlay {
            Some(Overlay::Help) => {
                match key.code {
                    KeyCode::Char('?' | 'q') | KeyCode::Esc | KeyCode::Enter => {
                        self.overlay = None;
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        self.help_scroll = self.help_scroll.saturating_sub(1);
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        self.help_scroll =
                            self.help_scroll.saturating_add(1).min(self.help_max_scroll);
                    }
                    KeyCode::PageUp => {
                        self.help_scroll = self.help_scroll.saturating_sub(self.help_viewport);
                    }
                    KeyCode::PageDown => {
                        self.help_scroll = self
                            .help_scroll
                            .saturating_add(self.help_viewport)
                            .min(self.help_max_scroll);
                    }
                    KeyCode::Home | KeyCode::Char('g') => self.help_scroll = 0,
                    KeyCode::End | KeyCode::Char('G') => self.help_scroll = usize::MAX,
                    _ => {}
                }
                return Action::None;
            }
            Some(Overlay::Search) => {
                self.search_key(key);
                return Action::None;
            }
            Some(Overlay::Filter) => {
                match key.code {
                    KeyCode::Esc => {
                        self.filter.clear();
                        self.overlay = None;
                        self.rebuild(None);
                    }
                    KeyCode::Enter => self.overlay = None,
                    KeyCode::Backspace => {
                        self.filter.pop();
                        self.rebuild(None);
                    }
                    KeyCode::Down => self.select(self.list.selected().map_or(0, |i| i + 1)),
                    KeyCode::Up => self.select(self.list.selected().unwrap_or(0).saturating_sub(1)),
                    KeyCode::Char(c) if !control => {
                        self.filter.push(c);
                        self.rebuild(None);
                    }
                    _ => {}
                }
                return Action::None;
            }
            Some(Overlay::ConfirmQuit { .. }) => unreachable!("quit confirmation is handled first"),
            None => {}
        }
        if self.message_selection.is_some() {
            match key.code {
                KeyCode::Esc | KeyCode::Char('R') => {
                    self.clear_message_selection();
                    return Action::None;
                }
                KeyCode::Enter => {
                    self.open_selected_reply();
                    return Action::None;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.move_reply_selection(true);
                    return Action::None;
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.move_reply_selection(false);
                    return Action::None;
                }
                _ => {}
            }
        }
        let half = (self.thread_height / 2).max(1);
        let in_thread = self.focus == Focus::Thread;
        match key.code {
            KeyCode::Char('q') => return self.request_quit(),
            KeyCode::Char('?') => {
                self.overlay = Some(Overlay::Help);
                self.help_scroll = 0;
                self.help_max_scroll = 0;
            }
            KeyCode::Char('/') => {
                self.focus = Focus::Chats;
                self.overlay = Some(Overlay::Filter);
            }
            KeyCode::Char('s') => self.open_search(),
            KeyCode::Char('R') if in_thread => self.start_reply_selection(),
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Char('c') => self.open_compose(),
            KeyCode::Enter | KeyCode::Char('a') if self.sign_in_needed() => {
                return Action::Authenticate;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = if in_thread || self.selected_row().is_none() {
                    Focus::Chats
                } else {
                    Focus::Thread
                };
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                if self.selected_row().is_some() {
                    self.focus = Focus::Thread;
                    self.open_selected();
                }
            }
            KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => {
                if in_thread {
                    self.focus = Focus::Chats;
                } else if !self.filter.is_empty() && key.code == KeyCode::Esc {
                    self.filter.clear();
                    self.rebuild(None);
                }
            }
            KeyCode::Char('d') if control => self.scroll = self.scroll.saturating_sub(half),
            KeyCode::Char('u') if control => self.scroll += half,
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(half),
            KeyCode::PageUp => self.scroll += half,
            KeyCode::Down | KeyCode::Char('j') if in_thread => self.move_current_message(true),
            KeyCode::Up | KeyCode::Char('k') if in_thread => self.move_current_message(false),
            KeyCode::Down | KeyCode::Char('j') => {
                self.select(self.list.selected().map_or(0, |i| i + 1))
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.select(self.list.selected().unwrap_or(0).saturating_sub(1))
            }
            KeyCode::Home | KeyCode::Char('g') if in_thread => self.jump_current_endpoint(false),
            KeyCode::End | KeyCode::Char('G') if in_thread => self.jump_current_endpoint(true),
            KeyCode::Home | KeyCode::Char('g') => self.select(0),
            KeyCode::End | KeyCode::Char('G') => self.select(usize::MAX),
            KeyCode::Char('o') => self.load_older(true),
            _ => {}
        }
        Action::None
    }

    /// Reads the page before the oldest loaded message; `announce` also says when
    /// there is none, which the wheel stays quiet about.
    fn load_older(&mut self, announce: bool) {
        let Some(id) = self.selected_row().map(|row| row.id.clone()) else {
            return;
        };
        match self.threads.get(&id) {
            Some(thread) if thread.loading_older => {}
            Some(thread) if thread.cursor.is_some() => {
                self.notice = Notice::new(Tone::Quiet, "Reading older messages…");
                self.load_messages(id, true);
            }
            _ if announce => {
                self.notice = Notice::new(Tone::Quiet, "No older messages to load.");
            }
            _ => {}
        }
    }

    /// The wheel scrolls whichever pane is under the pointer, and a click picks a
    /// chat or focuses the conversation. The composer keeps its chat, so clicks on
    /// the ledger wait until it is closed.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        let over = |area: Option<Rect>| {
            area.is_some_and(|a| {
                a.contains(ratatui::layout::Position::new(mouse.column, mouse.row))
            })
        };
        if self.overlay == Some(Overlay::Help) {
            if matches!(mouse.kind, MouseEventKind::Down(_)) {
                self.overlay = None;
            }
            return;
        }
        if self.overlay == Some(Overlay::Search) {
            let Some(area) = self.search_area else {
                return;
            };
            let in_results = over(Some(area));
            match mouse.kind {
                MouseEventKind::ScrollUp if in_results => {
                    let selected = self
                        .search
                        .as_ref()
                        .and_then(|search| search.list.selected())
                        .unwrap_or(0);
                    self.select_search(selected.saturating_sub(1));
                }
                MouseEventKind::ScrollDown if in_results => {
                    let selected = self
                        .search
                        .as_ref()
                        .and_then(|search| search.list.selected())
                        .map_or(0, |index| index + 1);
                    self.select_search(selected);
                }
                MouseEventKind::Down(MouseButton::Left) if in_results => {
                    let row = usize::from((mouse.row - area.y) / CHAT_ROW_HEIGHT);
                    let index = self
                        .search
                        .as_ref()
                        .map(|search| search.list.offset() + row)
                        .unwrap_or(usize::MAX);
                    if self
                        .search
                        .as_ref()
                        .is_some_and(|search| index < search.items.len())
                    {
                        self.select_search(index);
                        self.open_search_result();
                    }
                }
                _ => {}
            }
            return;
        }
        let in_thread = over(self.thread_area);
        let in_ledger = over(self.ledger_area);
        match mouse.kind {
            MouseEventKind::ScrollUp if in_thread => {
                if self.scroll >= self.thread_overflow {
                    self.load_older(false);
                } else {
                    self.scroll = (self.scroll + WHEEL_LINES).min(self.thread_overflow);
                }
            }
            MouseEventKind::ScrollDown if in_thread => {
                self.scroll = self.scroll.saturating_sub(WHEEL_LINES);
            }
            MouseEventKind::ScrollUp if in_ledger && self.compose.is_none() => {
                self.select(self.list.selected().unwrap_or(0).saturating_sub(1));
            }
            MouseEventKind::ScrollDown if in_ledger && self.compose.is_none() => {
                self.select(self.list.selected().map_or(0, |i| i + 1));
            }
            MouseEventKind::Down(MouseButton::Left) if in_thread => {
                if self.selected_row().is_some() {
                    self.focus = Focus::Thread;
                }
            }
            MouseEventKind::Down(MouseButton::Left) if in_ledger && self.compose.is_none() => {
                let Some(area) = self.ledger_area else {
                    return;
                };
                let row = usize::from((mouse.row - area.y) / CHAT_ROW_HEIGHT);
                let index = self.list.offset() + row;
                if index < self.visible.len() {
                    self.select(index);
                    self.focus = Focus::Thread;
                    self.open_selected();
                }
            }
            _ => {}
        }
    }

    fn draw(&mut self, frame: &mut ratatui::Frame<'_>) {
        let area = frame.area();
        let theme = self.theme;
        self.ledger_area = None;
        self.thread_area = None;
        self.search_area = None;
        frame.render_widget(Block::default().style(theme.canvas()), area);
        if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
            let message = Paragraph::new(vec![
                Line::styled("NEEDS MORE ROOM", theme.title()),
                Line::styled(
                    format!("Make the terminal at least {MIN_WIDTH}×{MIN_HEIGHT}."),
                    theme.muted(),
                ),
            ])
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true });
            frame.render_widget(message, centered(area, area.width, 2));
            return;
        }
        let [header, body, footer] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(4),
            Constraint::Length(3),
        ])
        .areas(area);
        self.draw_header(frame, header);
        if self.overlay == Some(Overlay::Search) {
            self.draw_search(frame, body);
        } else if let Some(restart) = self.debugging_restart {
            let (title, copy) = match restart {
                DebuggingRestart::Offered => (
                    "CONNECT TEAMS",
                    "Restart Teams with debugging enabled to read your chats.",
                ),
                DebuggingRestart::Confirming => (
                    "RESTART TEAMS?",
                    "This ends any call in progress. Restart now?",
                ),
                DebuggingRestart::Running => (
                    "RESTARTING TEAMS",
                    "Waiting for Teams to open its debugging port…",
                ),
            };
            state_panel(
                frame,
                body,
                theme,
                title,
                vec![
                    Line::styled(copy, theme.body()),
                    Line::styled(
                        "While enabled, programs running as you can read chats and send as you.",
                        theme.muted(),
                    ),
                ],
                theme.active_rule(),
            );
        } else if let Some(cleanup) = &self.flag_cleanup {
            let apps = cleanup.apps();
            let (title, copy) = match cleanup.stage {
                Cleanup::Offered => (
                    "DEBUGGING LEFT ON",
                    format!("{apps} holds the Teams port through a user-wide WebView2 debugging setting. Remove just those flags?"),
                ),
                Cleanup::Confirming => (
                    "REMOVE DEBUGGING FLAGS?",
                    "Edits the user-wide WebView2 arguments and keeps its other arguments. Remove now?".into(),
                ),
                Cleanup::Running => ("REMOVING FLAGS", "Updating the user-wide setting…".into()),
                Cleanup::Done => (
                    "FLAGS REMOVED",
                    format!("Quit {apps} completely and reopen, then press r."),
                ),
            };
            state_panel(
                frame,
                body,
                theme,
                title,
                vec![
                    Line::styled(copy, theme.body()),
                    Line::styled("Apps keep the port until fully quit.", theme.muted()),
                ],
                theme.active_rule(),
            );
        } else {
            match &self.chats_load {
                Load::Ready => {
                    if body.width >= SPLIT_WIDTH {
                        let ledger = (body.width * 38 / 100).clamp(34, 48);
                        let [left, right] =
                            Layout::horizontal([Constraint::Length(ledger), Constraint::Min(30)])
                                .areas(body);
                        self.draw_ledger(frame, left, true);
                        self.draw_thread(frame, right);
                    } else if self.focus == Focus::Thread {
                        self.draw_thread(frame, body);
                    } else {
                        self.draw_ledger(frame, body, false);
                    }
                }
                Load::Loading => state_panel(
                    frame,
                    body,
                    theme,
                    "READING CHATS",
                    vec![Line::styled(
                        format!("{}  Asking Teams for your recent chats", self.spinner()),
                        theme.muted(),
                    )],
                    theme.rule(),
                ),
                Load::Failed { message, auth } => {
                    let (title, lines) = failure_copy(theme, message, *auth);
                    state_panel(frame, body, theme, title, lines, theme.active_rule());
                }
            }
        }
        self.draw_footer(frame, footer);
        if self.overlay == Some(Overlay::Help) {
            self.draw_help(frame);
        }
        self.draw_confirmation(frame);
    }

    fn draw_confirmation(&self, frame: &mut ratatui::Frame<'_>) {
        let theme = self.theme;
        let (title, lines) = if let Some(Overlay::ConfirmQuit { chats }) = self.overlay {
            (
                " QUIT WITH UNSENT WORK? ",
                vec![
                    Line::styled(
                        format!(
                            "Unsent drafts or pending sends affect {chats} {}.",
                            if chats == 1 { "chat" } else { "chats" }
                        ),
                        theme.body(),
                    ),
                    Line::styled(
                        "Memory-only drafts will be lost; pending sends remain uncertain.",
                        theme.error(),
                    ),
                    Line::raw(""),
                    Line::styled("y quits · Esc, n, or any other key cancels", theme.muted()),
                ],
            )
        } else if self
            .compose
            .as_ref()
            .is_some_and(|compose| compose.stage == Stage::ConfirmDiscard)
        {
            (
                " DISCARD DRAFT? ",
                vec![
                    Line::styled("Discard this draft and its reply target?", theme.body()),
                    Line::styled("This cannot be undone.", theme.error()),
                    Line::raw(""),
                    Line::styled(
                        "y discards · Esc, n, or any other key cancels",
                        theme.muted(),
                    ),
                ],
            )
        } else {
            return;
        };
        let area = centered(frame.area(), 64, 10);
        let block = Block::default()
            .title(title)
            .title_style(theme.title())
            .borders(Borders::ALL)
            .border_style(theme.active_rule())
            .padding(Padding::horizontal(1))
            .style(theme.canvas());
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: false })
                .block(block),
            area,
        );
    }

    fn spinner(&self) -> &'static str {
        SPINNER[self.frame % SPINNER.len()]
    }

    fn draw_header(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let theme = self.theme;
        let width = usize::from(area.width);
        let spans_width = |spans: &[Span]| spans.iter().map(Span::width).sum::<usize>();
        let separator = || Span::styled("  ·  ", theme.rule());

        // Right: the send mode always shows, with a one-column margin like the left.
        let mut right = if self.can_send() {
            vec![Span::styled("✎ can send", theme.badge_send())]
        } else if self.sending_paused {
            vec![Span::styled("sending paused", theme.error())]
        } else {
            vec![Span::styled("read-only", theme.muted())]
        };
        right.push(Span::raw(" "));
        let brand = Span::styled(" TEAMS ", theme.brand());
        let fixed = brand.width() + 2 + spans_width(&right) + 2;
        let profile_width = self.profile().width();
        // Then freshness, as long as some of the profile name still fits beside it.
        if let Some(mut freshness) = self.freshness() {
            let needed = spans_width(&freshness) + 3;
            if fixed + needed + profile_width.min(10) <= width {
                freshness.push(Span::raw("   "));
                freshness.extend(right);
                right = freshness;
            }
        }
        let used = brand.width() + 2 + spans_width(&right) + 2;
        let mut left = vec![
            brand,
            Span::raw("  "),
            Span::styled(
                render::truncate(self.profile(), width.saturating_sub(used)),
                theme.title(),
            ),
        ];
        // Last, the signed-in account next to the profile when there is room.
        if let Some(account) = &self.account
            && used + profile_width + 5 + account.width() <= width
        {
            left.push(separator());
            left.push(Span::styled(account.clone(), theme.muted()));
        }
        let gap = width.saturating_sub(spans_width(&left) + spans_width(&right));
        let mut title = left;
        title.push(Span::raw(" ".repeat(gap)));
        title.extend(right);

        let mut context = vec![Span::raw(" ")];
        for (index, part) in self.context().into_iter().enumerate() {
            let extra = if index == 0 { 0 } else { 5 };
            if spans_width(&context) + extra + spans_width(&part) + 1 > width {
                break;
            }
            if index > 0 {
                context.push(separator());
            }
            context.extend(part);
        }
        let header = Paragraph::new(vec![Line::from(title), Line::from(context)]).block(
            Block::default()
                .borders(Borders::BOTTOM)
                .border_style(theme.rule()),
        );
        frame.render_widget(header, area);
    }

    fn draw_search(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let theme = self.theme;
        let Some(search) = &self.search else {
            return;
        };
        let source = match self.backend().as_deref() {
            Some(TeamsBackend::Desktop(_)) => {
                "synchronized Teams cache on this computer; uncached history may be omitted"
            }
            #[cfg(any(target_os = "macos", target_os = "linux"))]
            Some(TeamsBackend::BrowserChats(..)) => "rendered browser messages",
            Some(TeamsBackend::Graph(_)) => "Microsoft Graph",
            None => "sample data",
        };
        let [heading, body] =
            Layout::vertical([Constraint::Length(2), Constraint::Min(1)]).areas(area);
        let focus = match search.mode {
            SearchMode::Query => "QUERY",
            SearchMode::Results => "RESULTS",
        };
        let mut title = vec![
            Span::styled(" SEARCH CHAT MESSAGES ", theme.column_header()),
            Span::styled(format!("· {focus}  "), theme.muted()),
            Span::styled(
                format!(
                    "{} loaded{}",
                    search.items.len(),
                    if search.next_offset.is_some() {
                        " · more available"
                    } else {
                        ""
                    }
                ),
                theme.muted(),
            ),
        ];
        if search.partial {
            title.push(Span::styled("  ·  partial cache scan", theme.error()));
        }
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(title),
                Line::styled(format!(" {source}"), theme.muted()),
            ])
            .block(
                Block::default()
                    .borders(Borders::BOTTOM)
                    .border_style(theme.active_rule()),
            ),
            heading,
        );
        if search.promoting {
            state_panel(
                frame,
                body,
                theme,
                "OPENING CHAT",
                vec![Line::styled(
                    "Reading the selected conversation…",
                    theme.muted(),
                )],
                theme.active_rule(),
            );
            return;
        }
        if search.loading && search.items.is_empty() {
            state_panel(
                frame,
                body,
                theme,
                "SEARCHING",
                vec![Line::styled(
                    format!("{}  Finding “{}”", self.spinner(), search.executed),
                    theme.muted(),
                )],
                theme.active_rule(),
            );
            return;
        }
        if let Some(error) = &search.error
            && search.items.is_empty()
        {
            state_panel(
                frame,
                body,
                theme,
                "SEARCH FAILED",
                vec![
                    Line::styled(error.clone(), theme.error()),
                    Line::styled(
                        if search.mode == SearchMode::Query {
                            "enter retries · edit the query · esc closes"
                        } else {
                            "r retries · tab edits the query · esc closes"
                        },
                        theme.muted(),
                    ),
                ],
                theme.active_rule(),
            );
            return;
        }
        if search.items.is_empty() {
            let (title, copy) = if search.dirty_since.is_some() {
                (
                    "EDITING SEARCH",
                    "Keep typing; results update shortly. Enter searches now.",
                )
            } else if search.executed.is_empty() {
                (
                    "SEARCH ALL CHATS",
                    "Type a message search below; results update as you type.",
                )
            } else {
                (
                    "NO MATCHES",
                    "Try different text. Only chat messages are searched.",
                )
            };
            state_panel(
                frame,
                body,
                theme,
                title,
                vec![Line::styled(copy, theme.muted())],
                theme.active_rule(),
            );
            return;
        }
        let width = usize::from(body.width);
        let selected = search.list.selected();
        let view = self.view();
        let mut items: Vec<ListItem> = search
            .items
            .iter()
            .enumerate()
            .map(|(index, hit)| {
                let chat_id = hit["chatId"].as_str().unwrap_or_default();
                let title = if hit["chat"].is_object() {
                    ChatRow::new(&hit["chat"], &view, self.viewer.as_deref()).title
                } else {
                    self.rows
                        .iter()
                        .find(|row| row.id == chat_id)
                        .map(|row| row.title.clone())
                        .unwrap_or_else(|| "Teams chat".into())
                };
                let own = self
                    .viewer
                    .as_deref()
                    .is_some_and(|viewer| hit["senderId"].as_str() == Some(viewer));
                let sender = if own {
                    "You"
                } else {
                    hit["sender"].as_str().unwrap_or("Unknown sender")
                };
                let one_to_one = hit["chat"]["chatType"].as_str() == Some("oneOnOne")
                    || self.chats.iter().any(|chat| {
                        chat["id"].as_str() == Some(chat_id)
                            && chat["chatType"].as_str() == Some("oneOnOne")
                    });
                let heading = if one_to_one && !own {
                    title
                } else {
                    format!("{title} · {sender}")
                };
                let time = view
                    .local(&hit["createdDateTime"])
                    .map(|at| view.short(&at))
                    .unwrap_or_default();
                let snippet = centered_search_snippet(
                    hit["snippet"].as_str().unwrap_or("(no snippet)"),
                    &search.executed,
                    width.saturating_sub(2),
                );
                let mut snippet_line = vec![Span::styled("  ", theme.body())];
                snippet_line.extend(search_spans(&snippet, &search.executed, theme));
                let marker = if selected == Some(index) { "▌" } else { " " };
                ListItem::new(vec![
                    Line::from(vec![
                        Span::styled(marker, theme.active_rule()),
                        Span::styled(
                            render::truncate(&heading, width.saturating_sub(time.width() + 3)),
                            theme.title(),
                        ),
                        Span::styled(format!(" {time}"), theme.muted()),
                    ]),
                    Line::from(snippet_line),
                    Line::raw(""),
                ])
            })
            .collect();
        if search.next_offset.is_some() {
            items.push(ListItem::new(Line::styled(
                if search.loading {
                    format!("  {} reading more results", self.spinner())
                } else {
                    "  o load more · automatic near the end".into()
                },
                theme.muted(),
            )));
        }
        frame.render_stateful_widget(
            List::new(items),
            body,
            &mut self.search.as_mut().expect("search remains open").list,
        );
        self.search_area = Some(body);
    }

    fn draw_ledger(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect, split: bool) {
        let theme = self.theme;
        let active = self.focus == Focus::Chats || !split;
        let block = Block::default()
            .borders(if split { Borders::RIGHT } else { Borders::NONE })
            .border_style(if active {
                theme.active_rule()
            } else {
                theme.rule()
            });
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let [heading, list_area] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(inner);
        let marker = if active { "▶" } else { " " };
        let label = if self.filter.is_empty() {
            format!("{marker} RECENT")
        } else {
            format!("{marker} MATCHING “{}”", self.filter)
        };
        let count = format!("{} ", self.visible.len());
        let gap = usize::from(heading.width).saturating_sub(label.width() + count.width());
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(label, theme.column_header()),
                Span::styled(" ".repeat(gap), theme.column_header()),
                Span::styled(count, theme.column_header()),
            ])),
            heading,
        );
        if self.visible.is_empty() {
            let text = if self.filter.is_empty() {
                vec![
                    Line::styled("No chats yet", theme.title()),
                    Line::styled("Teams has nothing cached for this profile.", theme.muted()),
                ]
            } else {
                vec![
                    Line::styled("Nothing matches", theme.title()),
                    Line::styled("esc clears the filter", theme.muted()),
                ]
            };
            frame.render_widget(
                Paragraph::new(text)
                    .alignment(Alignment::Center)
                    .wrap(Wrap { trim: true }),
                centered(list_area, list_area.width, 2),
            );
            return;
        }
        let width = usize::from(list_area.width);
        let selected = self.list.selected();
        let mut items: Vec<ListItem> = self
            .visible
            .iter()
            .enumerate()
            .map(|(position, &i)| {
                chat_item(
                    &self.rows[i],
                    width,
                    selected == Some(position),
                    active,
                    theme,
                )
            })
            .collect();
        if self.chat_cursor.is_some() {
            items.push(ListItem::new(Line::styled(
                if self.loading_more {
                    format!("   {} reading more chats", self.spinner())
                } else {
                    "   more chats load as you reach the end".into()
                },
                theme.muted(),
            )));
        }
        frame.render_stateful_widget(List::new(items), list_area, &mut self.list);
        self.ledger_area = Some(list_area);
    }

    fn draw_thread(&mut self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let theme = self.theme;
        self.thread_area = Some(area);
        self.thread_overflow = 0;
        let area = Rect {
            x: area.x + 2,
            width: area.width.saturating_sub(3),
            ..area
        };
        let Some(row) = self.selected_row() else {
            frame.render_widget(
                Paragraph::new(vec![
                    Line::styled("No chat selected", theme.title()),
                    Line::styled("Pick a chat on the left to read it here.", theme.muted()),
                ])
                .alignment(Alignment::Center),
                centered(area, area.width, 2),
            );
            return;
        };
        let [heading, body] =
            Layout::vertical([Constraint::Length(3), Constraint::Min(1)]).areas(area);
        let width = usize::from(heading.width);
        let kind = match (row.kind, row.members) {
            (Some(kind), n) if n > 0 => format!("{kind} chat  ·  {n} people"),
            (Some(kind), _) => format!("{kind} chat"),
            (None, _) => "one-to-one chat".into(),
        };
        let mut meta = vec![Span::styled(kind, theme.muted())];
        if self.scroll > 0 {
            meta.push(Span::styled("  ·  ", theme.muted()));
            meta.push(Span::styled("G", theme.key()));
            meta.push(Span::styled(" newest", theme.muted()));
        }
        let marker = if self.focus == Focus::Thread {
            "▶"
        } else {
            " "
        };
        let title = render::truncate(&format!("{marker} {}", row.title), width);
        frame.render_widget(
            Paragraph::new(vec![
                Line::styled(title, theme.detail_title()),
                Line::from(meta),
            ])
            .block(Block::default().borders(Borders::BOTTOM).border_style(
                if self.focus == Focus::Thread {
                    theme.active_rule()
                } else {
                    theme.rule()
                },
            )),
            heading,
        );
        let mut body = Rect {
            y: body.y + 1,
            height: body.height.saturating_sub(1),
            ..body
        };
        if let Some(compose) = self.compose.as_ref().filter(|c| c.chat == row.id) {
            let (rows, (line, column)) =
                layout_draft(&compose.text, compose.cursor, usize::from(body.width));
            let shown = rows.len().min(COMPOSE_ROWS);
            let start = (line + 1).saturating_sub(COMPOSE_ROWS);
            let above = start;
            let below = rows.len().saturating_sub(start + shown);
            let overflow_rows = u16::from(above > 0 || below > 0);
            let reply_rows = u16::from(compose.reply_target.is_some());
            let [conversation, editor] = Layout::vertical([
                Constraint::Min(1),
                Constraint::Length(shown as u16 + 1 + reply_rows + overflow_rows),
            ])
            .areas(body);
            body = conversation;
            let title = match compose.stage {
                Stage::Editing if compose.reply_target.is_some() => " REPLY ",
                Stage::Editing => " MESSAGE ",
                Stage::Sending => " SENDING ",
                Stage::Unconfirmed => " POSSIBLY SENT ",
                Stage::Checking => " CHECKING DELIVERY ",
                Stage::ConfirmResend => " RESEND? ",
                Stage::ConfirmDiscard => " DISCARD DRAFT? ",
            };
            let block = Block::default()
                .borders(Borders::TOP)
                .border_style(theme.active_rule())
                .title(Span::styled(title, theme.column_header()));
            let inner = block.inner(editor);
            frame.render_widget(block, editor);
            let inner = if let Some(target) = &compose.reply_target {
                let [target_area, text_area] =
                    Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(inner);
                let preview = format!("↪ {}: {}", target.sender, target.preview);
                frame.render_widget(
                    Paragraph::new(Line::styled(
                        render::truncate(&preview, usize::from(target_area.width)),
                        theme.muted(),
                    )),
                    target_area,
                );
                text_area
            } else {
                inner
            };
            let inner = if overflow_rows > 0 {
                let [overflow_area, text_area] =
                    Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).areas(inner);
                let overflow = match (above > 0, below > 0) {
                    (true, true) => format!("↑ {above} more  ↓ {below} more"),
                    (true, false) => format!("↑ {above} more"),
                    (false, true) => format!("↓ {below} more"),
                    (false, false) => unreachable!(),
                };
                frame.render_widget(
                    Paragraph::new(Line::styled(overflow, theme.muted())),
                    overflow_area,
                );
                text_area
            } else {
                inner
            };
            let lines: Vec<Line> = if compose.text.is_empty() {
                vec![Line::styled("Write a message…", theme.muted())]
            } else {
                rows.into_iter()
                    .skip(start)
                    .take(COMPOSE_ROWS)
                    .map(|row| Line::styled(row, theme.body()))
                    .collect()
            };
            frame.render_widget(Paragraph::new(lines), inner);
            if compose.stage == Stage::Editing {
                let x = inner.x + (column as u16).min(inner.width.saturating_sub(1));
                frame.set_cursor_position((x, inner.y + (line - start) as u16));
            }
        }
        let id = row.id.clone();
        self.thread_height = usize::from(body.height);
        let Some(thread) = self.threads.get(&id) else {
            frame.render_widget(
                Paragraph::new(Line::styled("…", theme.muted())).alignment(Alignment::Center),
                centered(body, body.width, 1),
            );
            return;
        };
        match &thread.load {
            Load::Loading => {
                frame.render_widget(
                    Paragraph::new(Line::styled(
                        format!("{}  Reading messages", self.spinner()),
                        theme.muted(),
                    ))
                    .alignment(Alignment::Center),
                    centered(body, body.width, 1),
                );
                return;
            }
            Load::Failed { message, auth } => {
                let (title, lines) = failure_copy(theme, message, *auth);
                let mut text = vec![Line::styled(title, theme.error()), Line::raw("")];
                text.extend(lines);
                frame.render_widget(
                    Paragraph::new(text)
                        .alignment(Alignment::Center)
                        .wrap(Wrap { trim: true }),
                    centered(body, body.width, 6),
                );
                return;
            }
            Load::Ready => {}
        }
        let mut blocks =
            render::conversation_blocks(&thread.items, &self.view(), self.viewer.as_deref());
        // The chat list can carry a latest message whose history was never read.
        let mut missing = false;
        if blocks.is_empty()
            && thread.cursor.is_none()
            && let Some(chat) = self.chats.iter().find(|chat| chat["id"] == id.as_str())
            && chat["lastMessagePreview"].is_object()
        {
            blocks = render::conversation_blocks(
                std::slice::from_ref(&chat["lastMessagePreview"]),
                &self.view(),
                self.viewer.as_deref(),
            );
            missing = !blocks.is_empty();
        }
        let mut lines = Vec::new();
        if thread.loading_older {
            lines.push(
                Line::styled(
                    format!("{}  reading older messages", self.spinner()),
                    theme.muted(),
                )
                .alignment(Alignment::Center),
            );
        } else if thread.cursor.is_some() {
            lines.push(
                Line::from(vec![
                    Span::styled("older messages  ·  ", theme.muted()),
                    Span::styled("o", theme.key()),
                    Span::styled(" load", theme.muted()),
                ])
                .alignment(Alignment::Center),
            );
        }
        if missing {
            lines.push(Line::raw(""));
            for note in render::wrap(self.missing_history_note(), usize::from(body.width)) {
                lines.push(Line::styled(note, theme.muted()).centered());
            }
        } else if blocks.is_empty() {
            lines.push(Line::raw(""));
            lines.push(Line::styled("No messages in this chat yet.", theme.muted()).centered());
        }
        let reply_selected = self
            .message_selection
            .as_ref()
            .filter(|selection| selection.chat == id)
            .map(|selection| selection.message.clone());
        let current_selected = self
            .current_message
            .as_ref()
            .filter(|current| current.chat == id)
            .map(|current| current.message.clone());
        let selected = reply_selected.clone().or(current_selected.clone());
        let mut layout = conversation_block_lines(
            &blocks,
            usize::from(body.width),
            theme,
            self.message_highlight.as_deref(),
            selected.as_deref(),
        );
        let offset = lines.len();
        for range in layout.ranges.values_mut() {
            range.start += offset;
            range.end += offset;
        }
        lines.extend(layout.lines);
        let height = usize::from(body.height);
        let overflow = lines.len().saturating_sub(height);
        self.thread_overflow = overflow;
        self.scroll = self.scroll.min(overflow);
        let viewport = (body.width, body.height);
        if reply_selected.is_none() && self.current_viewport != Some(viewport) {
            if current_selected.is_some() {
                self.current_ensure_visible = true;
            }
            self.current_viewport = Some(viewport);
        }
        if let Some(range) = selected.as_deref().and_then(|id| layout.ranges.get(id)) {
            let shown_start = overflow - self.scroll;
            let shown_end = shown_start + height;
            let visible = range.start >= shown_start && range.end <= shown_end;
            let reveal = reply_selected.is_some() || (self.current_ensure_visible && !visible);
            if reveal && !visible {
                let desired_start = if reply_selected.is_some() {
                    if range.start < shown_start || range.len() > height {
                        range.start
                    } else {
                        range.end - height
                    }
                } else {
                    match self.current_direction {
                        Some(NavigationDirection::Older) => range.start,
                        Some(NavigationDirection::Newer) => range.end.saturating_sub(height),
                        None if range.start < shown_start || range.len() > height => range.start,
                        None => range.end.saturating_sub(height),
                    }
                };
                self.scroll = overflow - desired_start.min(overflow);
            }
            if reply_selected.is_none() {
                self.current_ensure_visible = false;
            }
        }
        let start = overflow - self.scroll;
        let mut shown: Vec<Line> = lines.into_iter().skip(start).take(height).collect();
        // Short conversations sit at the bottom, next to where new messages arrive.
        let pad = height.saturating_sub(shown.len());
        shown.splice(0..0, std::iter::repeat_n(Line::raw(""), pad));
        frame.render_widget(Paragraph::new(shown), body);
    }

    fn draw_footer(&self, frame: &mut ratatui::Frame<'_>, area: Rect) {
        let theme = self.theme;
        let block = Block::default()
            .borders(Borders::TOP)
            .border_style(theme.rule());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let [status, keys] =
            Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(inner);
        if self.overlay == Some(Overlay::Search)
            && let Some(search) = &self.search
        {
            if search.mode == SearchMode::Query {
                let prompt = Line::from(vec![
                    Span::styled("› search ", theme.key()),
                    Span::styled(search.query.clone(), theme.body()),
                ]);
                frame.render_widget(Paragraph::new(prompt), status);
                let x = status.x + 9 + search.query.width() as u16;
                frame.set_cursor_position((x.min(status.right().saturating_sub(1)), status.y));
            } else {
                let text = if let Some(error) = &search.error {
                    error.clone()
                } else if search.promoting {
                    "Opening the selected chat…".into()
                } else if search.loading {
                    format!("Searching for “{}”…", search.executed)
                } else if search.partial {
                    "Partial cache search; no further page is available after an incomplete scan."
                        .into()
                } else {
                    format!(
                        "{} result{} loaded for “{}”{}",
                        search.items.len(),
                        if search.items.len() == 1 { "" } else { "s" },
                        search.executed,
                        if search.next_offset.is_some() {
                            "; more available"
                        } else {
                            ""
                        }
                    )
                };
                frame.render_widget(
                    Paragraph::new(Line::styled(
                        render::truncate(&text, usize::from(status.width)),
                        if search.error.is_some() {
                            theme.error()
                        } else {
                            theme.muted()
                        },
                    )),
                    status,
                );
            }
        } else if self.overlay == Some(Overlay::Filter) {
            let prompt = Line::from(vec![
                Span::styled("› filter ", theme.key()),
                Span::styled(self.filter.clone(), theme.body()),
            ]);
            frame.render_widget(Paragraph::new(prompt), status);
            let x = status.x + 9 + self.filter.width() as u16;
            frame.set_cursor_position((x.min(status.right().saturating_sub(1)), status.y));
        } else if let Some(target) = self.selected_reply_target() {
            let text = format!("Reply to {}: {}", target.sender, target.preview);
            frame.render_widget(
                Paragraph::new(Line::styled(
                    render::truncate(&text, usize::from(status.width)),
                    theme.muted(),
                )),
                status,
            );
        } else {
            let style = match self.notice.tone {
                Tone::Quiet => theme.muted(),
                Tone::Success => theme.success(),
                Tone::Error => theme.error(),
            };
            frame.render_widget(
                Paragraph::new(Line::styled(
                    render::truncate(&self.notice.text, usize::from(status.width)),
                    style,
                )),
                status,
            );
        }
        frame.render_widget(Paragraph::new(self.hints(usize::from(keys.width))), keys);
    }

    /// Key hints for the current context, dropping the least important ones
    /// first when the terminal is narrow. Lower rank means more important.
    fn hints(&self, width: usize) -> Line<'static> {
        let mut all: Vec<(&str, &str, u8)> = if let Some(restart) = self.debugging_restart {
            match restart {
                DebuggingRestart::Offered => vec![
                    ("enter", "restart Teams", 0),
                    ("r", "retry", 1),
                    ("q", "quit", 0),
                ],
                DebuggingRestart::Confirming => vec![
                    ("y", "restart Teams", 0),
                    ("esc", "cancel", 0),
                    ("q", "quit", 1),
                ],
                DebuggingRestart::Running => vec![("q", "quit", 0)],
            }
        } else if let Some(cleanup) = &self.flag_cleanup {
            match cleanup.stage {
                Cleanup::Offered => vec![
                    ("enter", "remove flags", 0),
                    ("r", "retry", 1),
                    ("q", "quit", 0),
                ],
                Cleanup::Confirming => vec![
                    ("y", "remove flags", 0),
                    ("esc", "cancel", 0),
                    ("q", "quit", 1),
                ],
                Cleanup::Running => vec![("q", "quit", 0)],
                Cleanup::Done => vec![("r", "retry", 0), ("q", "quit", 0)],
            }
        } else if matches!(self.overlay, Some(Overlay::ConfirmQuit { .. })) {
            vec![("y", "quit", 0), ("esc/n/other", "cancel", 0)]
        } else if let Some(compose) = &self.compose {
            match compose.stage {
                Stage::Editing => {
                    let mut hints = vec![
                        ("enter", "send", 0),
                        ("ctrl-j", "new line", 1),
                        ("ctrl-x", "discard…", 1),
                        ("esc", "close, keep draft", 0),
                    ];
                    if compose.reply_target.is_some() {
                        hints.insert(1, ("ctrl-r", "remove quote", 1));
                    }
                    hints
                }
                Stage::Sending | Stage::Checking => vec![("ctrl-c", "close, keep draft", 1)],
                Stage::Unconfirmed => {
                    let mut hints = Vec::new();
                    if self
                        .pending_sends
                        .get(&compose.chat)
                        .is_some_and(|pending| pending.id.is_some())
                    {
                        hints.push(("r", "check", 0));
                    }
                    hints.extend([("s", "resend…", 0), ("esc", "keep draft", 1)]);
                    hints
                }
                Stage::ConfirmResend => vec![("y", "send second copy", 0), ("esc", "cancel", 0)],
                Stage::ConfirmDiscard => {
                    vec![("y", "discard draft", 0), ("esc/n/other", "cancel", 0)]
                }
            }
        } else if self.overlay == Some(Overlay::Help) {
            vec![
                ("j/k", "scroll", 0),
                ("pgup/pgdn", "page", 1),
                ("g/G", "top/bottom", 2),
                ("esc/?/q/enter", "close", 0),
            ]
        } else if self.overlay == Some(Overlay::Search) {
            match self.search.as_ref().map(|search| search.mode) {
                Some(SearchMode::Query) => {
                    let mut hints = vec![("enter", "search now", 0), ("esc", "close", 0)];
                    if self
                        .search
                        .as_ref()
                        .is_some_and(|search| !search.items.is_empty())
                    {
                        hints.insert(1, ("tab", "results", 0));
                    }
                    hints
                }
                Some(SearchMode::Results) => {
                    let mut hints = vec![
                        ("enter", "open match", 0),
                        ("tab", "edit query", 0),
                        ("j/k", "move", 1),
                        ("type", "edit query", 2),
                        ("esc", "close", 0),
                    ];
                    if self
                        .search
                        .as_ref()
                        .is_some_and(|search| search.next_offset.is_some() && !search.loading)
                    {
                        hints.insert(3, ("o", "more results", 0));
                    }
                    if self
                        .search
                        .as_ref()
                        .is_some_and(|search| search.error.is_some())
                    {
                        hints.insert(0, ("r", "retry", 0));
                    }
                    hints
                }
                None => vec![("esc", "close", 0)],
            }
        } else if self.overlay == Some(Overlay::Filter) {
            vec![("enter", "keep", 0), ("esc", "clear", 0), ("↑↓", "move", 1)]
        } else if self.sign_in_needed() {
            vec![
                ("enter / a", "sign in", 0),
                ("r", "retry", 1),
                ("q", "quit", 0),
            ]
        } else if self.message_selection.is_some() {
            vec![
                ("enter", "reply", 0),
                ("j/k", "choose message", 0),
                ("o", "older", 2),
                ("esc", "cancel", 0),
            ]
        } else if self.focus == Focus::Thread {
            vec![
                ("↑↓", "messages", 1),
                ("pgup/pgdn", "page", 2),
                ("o", "older", 1),
                ("s", "search", 1),
                ("esc", "chats", 0),
                ("r", "refresh", 2),
                ("?", "help", 1),
                ("q", "quit", 0),
            ]
        } else {
            vec![
                ("↑↓", "move", 1),
                ("enter", "read", 0),
                ("/", "filter", 1),
                ("s", "search", 1),
                ("tab", "switch pane", 3),
                ("r", "refresh", 2),
                ("?", "help", 1),
                ("q", "quit", 0),
            ]
        };
        if self.debugging_restart.is_none()
            && self.flag_cleanup.is_none()
            && self.compose.is_none()
            && self.overlay.is_none()
            && !self.sign_in_needed()
            && self.can_send()
        {
            let rank = if self.focus == Focus::Thread { 0 } else { 2 };
            all.insert(all.len() - 3, ("c", "reply", rank));
            if self.focus == Focus::Thread && self.message_selection.is_none() {
                all.insert(all.len() - 3, ("R", "reply to…", 0));
            }
        }
        let mut chosen = vec![false; all.len()];
        let mut used = 0;
        for rank in 0..=3 {
            for (i, (key, description, r)) in all.iter().enumerate() {
                let need = key.width() + 1 + description.width() + 3;
                if *r == rank && used + need <= width {
                    chosen[i] = true;
                    used += need;
                }
            }
        }
        let mut spans = Vec::new();
        for (i, (key, description, _)) in all.into_iter().enumerate() {
            if chosen[i] {
                if !spans.is_empty() {
                    spans.push(Span::raw("   "));
                }
                spans.push(Span::styled(key.to_string(), self.theme.key()));
                spans.push(Span::styled(format!(" {description}"), self.theme.muted()));
            }
        }
        Line::from(spans)
    }

    fn draw_help(&mut self, frame: &mut ratatui::Frame<'_>) {
        let theme = self.theme;
        let rows = [
            (
                "↑ / k, ↓ / j",
                "Move through chats or search results, or select whole conversation entries",
            ),
            ("enter / → / l", "Read the selected chat"),
            ("esc / ← / h", "Back to the chat list"),
            ("tab", "Switch between the list and the conversation"),
            ("pgup / pgdn", "Scroll the conversation by half a screen"),
            ("g / G", "First / last chat, or oldest / newest message"),
            ("o", "Load older messages in this chat"),
            (
                "wheel",
                "Scroll the pane under the pointer; older messages load at the top",
            ),
            ("click", "Open a chat, or focus the conversation"),
            (
                "shift-drag",
                "Select text to copy, while the mouse is in use here",
            ),
            ("/", "Filter chats by name or last message"),
            (
                "s",
                "Search messages live; Tab enters results, Enter opens the exact match, Esc keeps state",
            ),
            ("c", "Write a message in the open chat"),
            (
                "R",
                "Choose a message to quote; j/k move and Enter opens the reply composer",
            ),
            (
                "ctrl-r",
                "Remove the quote target while editing, keeping the draft",
            ),
            (
                "ctrl-w / alt-bs",
                "Delete the previous word and adjacent whitespace on this line",
            ),
            (
                "ctrl-u / ctrl-k",
                "Delete to the start / end of the current composer line",
            ),
            (
                "ctrl-x",
                "Discard the draft and quote target after confirmation",
            ),
            (
                "ctrl-c",
                "Close the composer and keep its draft; outside, request quit",
            ),
            ("r", "Refresh now; chats also refresh on their own"),
            ("enter / a", "Sign in when the session needs attention"),
            (
                "q / ctrl-c",
                "Quit, with confirmation when unsent work exists",
            ),
        ];
        let mut lines = vec![
            Line::styled(
                "Read your Teams chats without leaving the terminal",
                theme.muted(),
            ),
            Line::raw(""),
        ];
        for (key, description) in rows {
            lines.push(Line::from(vec![
                Span::styled(format!("{key:<16}"), theme.key()),
                Span::styled(description, theme.body()),
            ]));
        }
        lines.push(Line::raw(""));
        lines.push(Line::styled(
            if self.can_send() {
                "Enter sends · Ctrl-J adds a line · Esc or Ctrl-C keeps your draft · Ctrl-X discards after confirmation."
            } else {
                "Read-only: nothing here sends, edits or marks messages as read."
            },
            theme.success(),
        ));
        let content_width = frame.area().width.min(70).saturating_sub(4);
        let content_lines = wrapped_line_count(&lines, content_width);
        let text = Paragraph::new(lines).wrap(Wrap { trim: false });
        let height = u16::try_from(content_lines)
            .unwrap_or(u16::MAX)
            .saturating_add(2);
        let area = centered(frame.area(), 70, height);
        let block = Block::default()
            .title_style(theme.title())
            .borders(Borders::ALL)
            .border_style(theme.active_rule())
            .padding(Padding::horizontal(1))
            .style(theme.canvas());
        let inner = block.inner(area);
        self.help_max_scroll = content_lines.saturating_sub(usize::from(inner.height));
        self.help_viewport = usize::from(inner.height).max(1);
        self.help_scroll = self.help_scroll.min(self.help_max_scroll);
        let first = if content_lines == 0 {
            0
        } else {
            self.help_scroll + 1
        };
        let last = (self.help_scroll + usize::from(inner.height)).min(content_lines);
        let block = block
            .title(format!(" KEYBOARD MAP · {first}–{last}/{content_lines} "))
            .title_bottom(" J/K SCROLL · ESC/?/Q/ENTER CLOSE ");
        frame.render_widget(Clear, area);
        frame.render_widget(text.scroll((self.help_scroll as u16, 0)).block(block), area);
    }
}

fn search_spans(text: &str, query: &str, theme: Theme) -> Vec<Span<'static>> {
    styled_search_spans(text, query, theme.body(), theme.search_match())
}

fn centered_search_snippet(text: &str, query: &str, width: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.width() <= width {
        return text;
    }
    if width < 3 {
        return render::truncate(&text, width);
    }
    let room = width - 2;
    let target = search_match_ranges(&text, query)
        .first()
        .map(|&(start, end)| text[..start].width() + text[start..end].width() / 2)
        .unwrap_or(0)
        .saturating_sub(room / 2);
    let mut start = 0;
    let mut column = 0;
    for (index, grapheme) in text.grapheme_indices(true) {
        if column >= target {
            break;
        }
        column += grapheme.width();
        start = index + grapheme.len();
    }
    let mut end = start;
    let mut used = 0;
    for (index, grapheme) in text[start..].grapheme_indices(true) {
        if used + grapheme.width() > room {
            break;
        }
        used += grapheme.width();
        end = start + index + grapheme.len();
    }
    format!(
        "{}{}{}",
        if start > 0 { "…" } else { "" },
        &text[start..end],
        if end < text.len() { "…" } else { "" }
    )
}

fn search_match_ranges(text: &str, query: &str) -> Vec<(usize, usize)> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let mut folded = String::new();
    let mut positions = Vec::new();
    for (start, c) in text.char_indices() {
        let lowered = c.to_lowercase().to_string();
        positions.extend(std::iter::repeat_n(
            (start, start + c.len_utf8()),
            lowered.len(),
        ));
        folded.push_str(&lowered);
    }
    folded
        .match_indices(&query)
        .filter_map(|(start, _)| {
            let end = start + query.len();
            let &(original_start, _) = positions.get(start)?;
            let &(_, original_end) = positions.get(end - 1)?;
            Some((original_start, original_end))
        })
        .collect()
}

fn styled_search_spans(
    text: &str,
    query: &str,
    normal: Style,
    highlight: Style,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut cursor = 0;
    for (original_start, original_end) in search_match_ranges(text, query) {
        if original_start < cursor {
            continue;
        }
        if cursor < original_start {
            spans.push(Span::styled(
                text[cursor..original_start].to_string(),
                normal,
            ));
        }
        spans.push(Span::styled(
            text[original_start..original_end].to_string(),
            highlight,
        ));
        cursor = original_end;
    }
    if cursor < text.len() {
        spans.push(Span::styled(text[cursor..].to_string(), normal));
    }
    if spans.is_empty() {
        spans.push(Span::styled(text.to_string(), normal));
    }
    spans
}

fn chat_item(
    row: &ChatRow,
    width: usize,
    selected: bool,
    active: bool,
    theme: Theme,
) -> ListItem<'static> {
    let marker = if selected {
        Span::styled(
            "▌",
            if active {
                theme.active_rule()
            } else {
                theme.muted()
            },
        )
    } else {
        Span::raw(" ")
    };
    let dot = if row.unread {
        Span::styled("● ", theme.unread())
    } else {
        Span::raw("  ")
    };
    let kind = row
        .kind
        .map(|kind| format!(" · {kind}"))
        .unwrap_or_default();
    let time = format!("{} ", row.time);
    let room = width.saturating_sub(4 + time.width() + 1);
    // The kind is a hint; when space is short the name wins.
    let kind = if row.title.width() + kind.width() <= room {
        kind
    } else {
        String::new()
    };
    let title = render::truncate(&row.title, room);
    let gap = width.saturating_sub(4 + title.width() + kind.width() + time.width());
    let title_style = if selected && active {
        theme.accent()
    } else if row.unread {
        theme.title()
    } else {
        theme.body()
    };
    let first = Line::from(vec![
        marker.clone(),
        Span::raw(" "),
        dot,
        Span::styled(title, title_style),
        Span::styled(kind, theme.muted()),
        Span::raw(" ".repeat(gap)),
        Span::styled(
            time,
            if row.unread {
                theme.unread()
            } else {
                theme.muted()
            },
        ),
    ]);
    let preview = row.preview.as_deref().unwrap_or("");
    let second = Line::from(vec![
        marker,
        Span::raw("   "),
        Span::styled(
            render::truncate(preview, width.saturating_sub(5)),
            if row.unread {
                theme.body()
            } else {
                theme.muted()
            },
        ),
    ]);
    let item = ListItem::new(vec![first, second, Line::raw("")]);
    if selected {
        item.style(theme.selection())
    } else {
        item
    }
}

/// Wraps a draft to `width` columns, honouring line breaks, and finds the row and
/// column of the byte offset `cursor`.
fn layout_draft(text: &str, cursor: usize, width: usize) -> (Vec<String>, (usize, usize)) {
    let width = width.max(1);
    let mut rows = vec![String::new()];
    let mut column = 0;
    let mut at = None;
    for (i, grapheme) in text.grapheme_indices(true) {
        if grapheme == "\n" {
            if i == cursor {
                at = Some((rows.len() - 1, column));
            }
            rows.push(String::new());
            column = 0;
            continue;
        }
        let w = grapheme.width();
        if column > 0 && column + w > width {
            rows.push(String::new());
            column = 0;
        }
        if i == cursor {
            at = Some((rows.len() - 1, column));
        }
        rows.last_mut().expect("never empty").push_str(grapheme);
        column += w;
    }
    let at = at.unwrap_or((rows.len() - 1, column));
    (rows, at)
}

/// Puts a fresh first page ahead of what was loaded before. Older pages are kept, with
/// their cursor, only when the fresh page overlaps them, so a burst of new items never
/// leaves a silent gap.
fn merge_newest(
    fresh: Vec<Value>,
    cursor: Option<String>,
    old: Vec<Value>,
    old_cursor: Option<String>,
) -> (Vec<Value>, Option<String>) {
    let ids: HashSet<&str> = fresh.iter().filter_map(|v| v["id"].as_str()).collect();
    let overlaps = old
        .iter()
        .any(|v| v["id"].as_str().is_some_and(|id| ids.contains(id)));
    if cursor.is_none() || !overlaps {
        return (fresh, cursor);
    }
    let rest: Vec<Value> = old
        .into_iter()
        .filter(|v| !v["id"].as_str().is_some_and(|id| ids.contains(id)))
        .collect();
    let cursor = if rest.is_empty() { cursor } else { old_cursor };
    let mut items = fresh;
    items.extend(rest);
    (items, cursor)
}

struct ConversationLayout {
    lines: Vec<Line<'static>>,
    ranges: HashMap<String, std::ops::Range<usize>>,
}

fn conversation_block_lines(
    blocks: &[render::MessageBlock],
    width: usize,
    theme: Theme,
    highlight: Option<&str>,
    selected: Option<&str>,
) -> ConversationLayout {
    let mut lines = Vec::new();
    let mut ranges = HashMap::new();
    for block in blocks {
        let start = lines.len();
        let is_selected = block.id.as_deref() == selected && block.selectable;
        append_conversation_entries(
            &block.entries,
            width,
            theme,
            highlight,
            is_selected,
            &mut lines,
        );
        if block.selectable
            && let Some(id) = &block.id
        {
            ranges.insert(id.clone(), start..lines.len());
        }
    }
    ConversationLayout { lines, ranges }
}

/// Lays a conversation out for a pane: centred day rules, coloured senders,
/// indented and wrapped bodies, quotes dimmed.
#[cfg(test)]
fn conversation_lines(
    entries: &[Entry],
    width: usize,
    theme: Theme,
    highlight: Option<&str>,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    append_conversation_entries(entries, width, theme, highlight, false, &mut lines);
    lines
}

fn append_conversation_entries(
    entries: &[Entry],
    width: usize,
    theme: Theme,
    highlight: Option<&str>,
    selected: bool,
    lines: &mut Vec<Line<'static>>,
) {
    let mut after_day = false;
    for entry in entries {
        match entry {
            Entry::Day(day) => {
                if !lines.is_empty() {
                    lines.push(Line::raw(""));
                }
                let label = format!(" {day} ");
                let side = width.saturating_sub(label.width()) / 2;
                let rest = width.saturating_sub(label.width() + side);
                lines.push(
                    Line::from(vec![
                        Span::styled("─".repeat(side.min(24)), theme.rule()),
                        Span::styled(label, theme.muted()),
                        Span::styled("─".repeat(rest.min(24)), theme.rule()),
                    ])
                    .centered(),
                );
                after_day = true;
            }
            Entry::Sender { name, time, own } => {
                if !after_day {
                    lines.push(Line::raw(""));
                }
                after_day = false;
                let mut spans = Vec::new();
                if selected {
                    spans.push(Span::styled("▌ ", theme.accent()));
                }
                spans.push(Span::styled(
                    render::truncate(name, width.saturating_sub(8)),
                    theme.sender(name, *own),
                ));
                if let Some(time) = time {
                    spans.push(Span::styled(format!("  {time}"), theme.muted()));
                }
                let line = Line::from(spans);
                lines.push(if selected {
                    line.style(theme.message_selection())
                } else {
                    line
                });
            }
            Entry::Text(text) if text.is_empty() => {
                lines.push(if selected {
                    Line::styled("▌ ", theme.message_selection())
                } else {
                    Line::raw("")
                });
            }
            Entry::Text(text) => {
                let style = if text.starts_with('>') {
                    theme.quote()
                } else {
                    theme.body()
                };
                lines.extend(
                    render::wrap(text, width.saturating_sub(2))
                        .into_iter()
                        .map(|line| {
                            let mut spans = vec![Span::styled(
                                if selected { "▌ " } else { "  " },
                                if selected { theme.accent() } else { style },
                            )];
                            spans.extend(styled_search_spans(
                                &line,
                                highlight.unwrap_or_default(),
                                style,
                                theme.search_match(),
                            ));
                            let line = Line::from(spans);
                            if selected {
                                line.style(theme.message_selection())
                            } else {
                                line
                            }
                        }),
                );
            }
        }
    }
}

fn failure_copy(theme: Theme, message: &str, auth: bool) -> (&'static str, Vec<Line<'static>>) {
    if auth {
        (
            "SIGN-IN REQUIRED",
            vec![
                Line::styled("Your Teams session needs attention.", theme.body()),
                Line::styled(message.to_string(), theme.muted()),
                Line::raw(""),
                Line::from(vec![
                    Span::styled("enter / a", theme.key()),
                    Span::styled("  sign in   ", theme.muted()),
                    Span::styled("q", theme.key()),
                    Span::styled("  quit", theme.muted()),
                ]),
            ],
        )
    } else {
        (
            "COULD NOT READ TEAMS",
            vec![
                Line::styled(message.to_string(), theme.body()),
                Line::raw(""),
                Line::from(vec![
                    Span::styled("r", theme.key()),
                    Span::styled("  try again   ", theme.muted()),
                    Span::styled("q", theme.key()),
                    Span::styled("  quit", theme.muted()),
                ]),
            ],
        )
    }
}

fn state_panel(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    theme: Theme,
    title: &str,
    lines: Vec<Line<'static>>,
    border: Style,
) {
    let width = area.width.saturating_sub(4).min(72);
    let room = usize::from(width.saturating_sub(4)).max(1);
    let rows: usize = lines
        .iter()
        .map(|line| line.width().div_ceil(room).max(1))
        .sum();
    let panel = centered(area, width, rows as u16 + 4);
    frame.render_widget(
        Paragraph::new(lines)
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true })
            .block(
                Block::default()
                    .title(format!(" {title} "))
                    .title_style(theme.title())
                    .borders(Borders::ALL)
                    .border_style(border)
                    .padding(Padding::uniform(1)),
            ),
        panel,
    );
}

fn wrapped_line_count(lines: &[Line], width: u16) -> usize {
    if width == 0 {
        return 0;
    }
    let limit = usize::from(width);
    lines
        .iter()
        .map(|line| {
            let mut wrapped = 0;
            let mut line_width = 0;
            let mut line_empty = true;
            let mut word_width = 0;
            let mut word_empty = true;
            let mut whitespace_width = 0;
            let mut whitespace = VecDeque::new();
            let mut non_whitespace_previous = false;
            for grapheme in line
                .spans
                .iter()
                .flat_map(|span| span.content.graphemes(true))
            {
                let is_whitespace = grapheme.chars().all(char::is_whitespace);
                let symbol_width = grapheme.width();
                if symbol_width > limit {
                    continue;
                }
                let word_found = non_whitespace_previous && is_whitespace;
                let untrimmed_overflow =
                    line_empty && word_width + whitespace_width + symbol_width > limit;
                if word_found || untrimmed_overflow {
                    line_empty &= word_empty && whitespace.is_empty();
                    line_width += whitespace_width + word_width;
                    whitespace.clear();
                    whitespace_width = 0;
                    word_width = 0;
                    word_empty = true;
                }
                let line_full = line_width >= limit;
                let pending_word_overflow =
                    symbol_width > 0 && line_width + whitespace_width + word_width >= limit;
                if line_full || pending_word_overflow {
                    let mut remaining = limit.saturating_sub(line_width);
                    wrapped += 1;
                    line_width = 0;
                    line_empty = true;
                    while whitespace.front().is_some_and(|width| *width <= remaining) {
                        let width = whitespace.pop_front().unwrap();
                        whitespace_width -= width;
                        remaining -= width;
                    }
                    if is_whitespace && whitespace.is_empty() {
                        continue;
                    }
                }
                if is_whitespace {
                    whitespace_width += symbol_width;
                    whitespace.push_back(symbol_width);
                } else {
                    word_width += symbol_width;
                    word_empty = false;
                }
                non_whitespace_previous = !is_whitespace;
            }
            if !line_empty || !word_empty || !whitespace.is_empty() {
                wrapped += 1;
            }
            wrapped.max(1)
        })
        .sum()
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

/// A Teams-like indigo palette. Every style collapses to the terminal
/// default when colour is off, so structure carries the meaning.
#[derive(Clone, Copy)]
struct Theme {
    color: bool,
}

impl Theme {
    fn style(self, foreground: Color, background: Color) -> Style {
        if self.color {
            Style::default().fg(foreground).bg(background)
        } else {
            Style::default()
        }
    }

    /// Text colour only: the cell keeps the canvas, selection or header behind it. A
    /// `Color::Reset` background here would show the terminal's own colour through the text.
    fn fg(self, foreground: Color) -> Style {
        if self.color {
            Style::default().fg(foreground)
        } else {
            Style::default()
        }
    }

    fn canvas(self) -> Style {
        self.style(Color::Rgb(222, 225, 240), Color::Rgb(15, 16, 28))
    }

    fn body(self) -> Style {
        self.fg(Color::Rgb(222, 225, 240))
    }

    fn muted(self) -> Style {
        self.fg(Color::Rgb(128, 134, 168))
    }

    fn quote(self) -> Style {
        self.muted().add_modifier(Modifier::ITALIC)
    }

    fn brand(self) -> Style {
        self.style(Color::Rgb(15, 16, 28), Color::Rgb(123, 131, 235))
            .add_modifier(Modifier::BOLD)
    }

    fn title(self) -> Style {
        self.fg(Color::Rgb(242, 243, 252))
            .add_modifier(Modifier::BOLD)
    }

    fn detail_title(self) -> Style {
        self.fg(Color::Rgb(170, 177, 255))
            .add_modifier(Modifier::BOLD)
    }

    fn accent(self) -> Style {
        self.fg(Color::Rgb(155, 162, 255))
            .add_modifier(Modifier::BOLD)
    }

    fn column_header(self) -> Style {
        self.style(Color::Rgb(150, 156, 190), Color::Rgb(24, 26, 44))
            .add_modifier(Modifier::BOLD)
    }

    fn key(self) -> Style {
        self.fg(Color::Rgb(246, 183, 82))
            .add_modifier(Modifier::BOLD)
    }

    fn rule(self) -> Style {
        self.fg(Color::Rgb(50, 54, 86))
    }

    fn active_rule(self) -> Style {
        self.fg(Color::Rgb(123, 131, 235))
    }

    fn selection(self) -> Style {
        if self.color {
            Style::default().bg(Color::Rgb(30, 33, 60))
        } else {
            Style::default().add_modifier(Modifier::BOLD)
        }
    }

    fn message_selection(self) -> Style {
        if self.color {
            self.selection()
        } else {
            Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
        }
    }

    fn unread(self) -> Style {
        self.fg(Color::Rgb(255, 128, 112))
            .add_modifier(Modifier::BOLD)
    }

    fn success(self) -> Style {
        self.fg(Color::Rgb(110, 220, 170))
    }

    /// Writing is possible on this profile: warm, so it is noticed without alarm.
    fn badge_send(self) -> Style {
        self.fg(Color::Rgb(246, 183, 82))
            .add_modifier(Modifier::BOLD)
    }

    /// A number worth scanning for in otherwise quiet text.
    fn figure(self) -> Style {
        self.body().add_modifier(Modifier::BOLD)
    }

    fn unread_label(self) -> Style {
        self.fg(Color::Rgb(255, 128, 112))
    }

    fn error(self) -> Style {
        self.fg(Color::Rgb(255, 126, 119))
            .add_modifier(Modifier::BOLD)
    }

    fn search_match(self) -> Style {
        let style = if self.color {
            Style::default()
                .fg(Color::Rgb(15, 16, 28))
                .bg(Color::Rgb(246, 183, 82))
        } else {
            Style::default().add_modifier(Modifier::REVERSED)
        };
        style.add_modifier(Modifier::BOLD)
    }

    /// The same person always gets the same colour; you get the accent.
    fn sender(self, name: &str, own: bool) -> Style {
        const PALETTE: [Color; 6] = [
            Color::Rgb(122, 200, 255),
            Color::Rgb(240, 160, 220),
            Color::Rgb(130, 220, 160),
            Color::Rgb(250, 200, 110),
            Color::Rgb(190, 160, 255),
            Color::Rgb(110, 215, 210),
        ];
        let color = if own {
            Color::Rgb(155, 162, 255)
        } else {
            let hash = name.bytes().fold(0usize, |h, b| {
                h.wrapping_mul(31).wrapping_add(usize::from(b))
            });
            PALETTE[hash % PALETTE.len()]
        };
        self.fg(color).add_modifier(Modifier::BOLD)
    }
}

fn demo_time(now: &Zoned, minutes_ago: i64) -> String {
    now.checked_sub(minutes_ago.minutes())
        .unwrap_or_else(|_| now.clone())
        .timestamp()
        .to_string()
}

const DEMO_PEOPLE: [(&str, &str); 7] = [
    ("me", "Alex Morgan"),
    ("mina", "Mina Okafor"),
    ("jon", "Jon Bakker"),
    ("ari", "Ari Chen"),
    ("priya", "Priya Raman"),
    ("sam", "Sam Rivera"),
    ("lee", "Lee Novak"),
];

fn demo_person(id: &str) -> Value {
    let name = DEMO_PEOPLE
        .iter()
        .find(|(person, _)| *person == id)
        .map_or(id, |(_, name)| name);
    json!({"id": id, "displayName": name})
}

/// (id, topic, type, members, unread) for each sample chat.
type DemoChat = (
    &'static str,
    Option<&'static str>,
    &'static str,
    &'static [&'static str],
    bool,
);

const DEMO_CHATS: [DemoChat; 6] = [
    (
        "19:launch@thread.v2",
        Some("Launch room"),
        "group",
        &["me", "mina", "jon", "priya"],
        true,
    ),
    (
        "19:ari@unq.gbl.spaces",
        None,
        "oneOnOne",
        &["me", "ari"],
        true,
    ),
    (
        "19:design@thread.v2",
        Some("Design crit"),
        "group",
        &["me", "lee", "ari"],
        false,
    ),
    (
        "19:oncall@thread.v2",
        Some("Platform on-call"),
        "group",
        &["me", "priya", "jon", "sam", "lee"],
        false,
    ),
    (
        "19:weekly@thread.v2",
        Some("Weekly sync"),
        "meeting",
        &["me", "mina", "jon", "ari"],
        false,
    ),
    (
        "19:sam@unq.gbl.spaces",
        None,
        "oneOnOne",
        &["me", "sam"],
        false,
    ),
];

/// (minutes ago, sender, html) per sample chat, newest last.
fn demo_script(chat: &str) -> &'static [(i64, &'static str, &'static str)] {
    match chat {
        "19:launch@thread.v2" => &[
            (
                1460,
                "priya",
                "<p>Staging is frozen for the launch. Ping me before any deploy.</p>",
            ),
            (1452, "me", "<p>Noted, thanks <at>Priya</at>.</p>"),
            (
                43,
                "jon",
                "<p>Docs are ready. One broken link remains in the migration guide.</p>",
            ),
            (
                41,
                "me",
                "<p>I’ll take it. Hold the announcement until I clear the link check.</p>",
            ),
            (
                40,
                "me",
                "<p>Fixed in <code>docs#412</code>, the checker is green.</p>",
            ),
            (
                23,
                "mina",
                "<ul><li>notes reviewed</li><li>rollback tested</li><li>status page drafted</li></ul>",
            ),
            (
                22,
                "mina",
                "<p>The release candidate is green. I pinned the final checklist.</p>",
            ),
        ],
        "19:ari@unq.gbl.spaces" => &[
            (180, "me", "<p>Thanks for the review yesterday!</p>"),
            (
                31,
                "ari",
                "<p>Can you look at the migration guide before lunch? Two screenshots are outdated.</p>",
            ),
        ],
        "19:design@thread.v2" => &[
            (300, "lee", "<p>New onboarding flow is in Figma 🎨</p>"),
            (95, "me", "<p>Love the empty states. Uploaded my notes.</p>"),
        ],
        "19:oncall@thread.v2" => &[
            (
                1600,
                "sam",
                "<blockquote><p>Is the queue backlog back to normal?</p></blockquote><p>Yes, drained overnight.</p>",
            ),
            (
                1500,
                "priya",
                "<p>Paging is quiet. Handing over at 18:00.</p>",
            ),
        ],
        "19:weekly@thread.v2" => &[(
            4400,
            "mina",
            "<p>Agenda for Monday is in the meeting notes.</p>",
        )],
        _ => &[(16000, "sam", "<p>Here are the slides from the offsite.</p>")],
    }
}

fn demo_message(
    chat: &str,
    index: usize,
    now: &Zoned,
    (ago, from, html): (i64, &str, &str),
) -> Value {
    json!({
        "id": format!("{chat}/{index}"),
        "messageType": "message",
        "createdDateTime": demo_time(now, ago),
        "from": {"user": demo_person(from)},
        "body": {"contentType": "html", "content": html},
    })
}

fn demo_chats(now: &Zoned) -> Page {
    let items = DEMO_CHATS
        .iter()
        .map(|(id, topic, kind, members, unread)| {
            let script = demo_script(id);
            let last = script[script.len() - 1];
            let mut preview = demo_message(id, script.len() - 1, now, last);
            preview.as_object_mut().map(|p| p.remove("id"));
            let read = if *unread { last.0 + 5 } else { 0 };
            json!({
                "id": id,
                "topic": topic,
                "chatType": kind,
                "lastUpdatedDateTime": demo_time(now, last.0),
                "viewpoint": {"lastMessageReadDateTime": demo_time(now, read)},
                "members": members.iter().map(|m| {
                    let person = demo_person(m);
                    json!({"userId": person["id"], "displayName": person["displayName"]})
                }).collect::<Vec<_>>(),
                "lastMessagePreview": preview,
            })
        })
        .collect();
    demo_page(items)
}

fn demo_messages(chat: &str, now: &Zoned) -> Page {
    demo_page(
        demo_script(chat)
            .iter()
            .enumerate()
            .rev()
            .map(|(index, line)| demo_message(chat, index, now, *line))
            .collect(),
    )
}

fn demo_search(query: &str, offset: usize, limit: u16, now: &Zoned) -> Result<Page, AppError> {
    crate::graph::validate_message_search(query, limit, offset)?;
    let needle = query.trim().to_lowercase();
    let chats = demo_chats(now).items;
    let mut items = Vec::new();
    for chat in &chats {
        let chat_id = chat["id"].as_str().unwrap_or_default();
        for (index, line) in demo_script(chat_id).iter().enumerate() {
            let message = demo_message(chat_id, index, now, *line);
            let text =
                render::html_to_text(message["body"]["content"].as_str().unwrap_or_default());
            if !text.to_lowercase().contains(&needle) {
                continue;
            }
            items.push(json!({
                "id": message["id"],
                "chatId": chat_id,
                "createdDateTime": message["createdDateTime"],
                "sender": message["from"]["user"]["displayName"],
                "senderId": message["from"]["user"]["id"],
                "snippet": text.chars().take(500).collect::<String>(),
                "chat": chat,
            }));
        }
    }
    items.sort_by(|a, b| {
        b["createdDateTime"]
            .as_str()
            .cmp(&a["createdDateTime"].as_str())
            .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
    });
    let next_offset =
        (items.len() > offset + usize::from(limit)).then_some(offset + usize::from(limit));
    items = items
        .into_iter()
        .skip(offset)
        .take(usize::from(limit))
        .collect();
    Ok(Page {
        items,
        next_cursor: None,
        next_offset,
        truncated: next_offset.is_some(),
        source: None,
        partial: None,
        viewer: Some("me".into()),
    })
}

fn demo_page(items: Vec<Value>) -> Page {
    Page {
        items,
        next_cursor: None,
        next_offset: None,
        truncated: false,
        source: None,
        partial: None,
        viewer: Some("me".into()),
    }
}

/// Present an actionable connection state inside the same terminal experience.
/// Returning first restores the alternate screen before the caller opens a
/// browser or prints device-code instructions.
pub fn request_authentication(
    profile: &str,
    configured: bool,
    reason: &str,
) -> Result<TuiExit, AppError> {
    require_terminal("run `teams auth login --device-code` for headless sign-in")?;
    let theme = Theme {
        color: std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty()),
    };
    let _guard = TerminalGuard::enter(false)?;
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    loop {
        terminal.draw(|frame| draw_connection(frame, theme, profile, configured, reason))?;
        if event::poll(Duration::from_millis(150))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            match key.code {
                KeyCode::Enter | KeyCode::Char('a') => return Ok(TuiExit::Authenticate),
                KeyCode::Char('q') | KeyCode::Esc => return Ok(TuiExit::Quit),
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(TuiExit::Quit);
                }
                _ => {}
            }
        }
    }
}

pub fn connection_snapshot(
    width: u16,
    height: u16,
    profile: &str,
    configured: bool,
    reason: &str,
) -> Result<String, AppError> {
    let mut terminal = Terminal::new(TestBackend::new(
        width.max(MIN_WIDTH),
        height.max(MIN_HEIGHT),
    ))
    .expect("test backend is infallible");
    terminal
        .draw(|frame| draw_connection(frame, Theme { color: false }, profile, configured, reason))
        .expect("test backend is infallible");
    Ok(buffer_text(terminal.backend().buffer()))
}

fn draw_connection(
    frame: &mut ratatui::Frame<'_>,
    theme: Theme,
    profile: &str,
    configured: bool,
    reason: &str,
) {
    let area = frame.area();
    frame.render_widget(Block::default().style(theme.canvas()), area);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" TEAMS ", theme.brand()),
            Span::styled("  CONNECTION", theme.title()),
        ])),
        Rect { height: 1, ..area },
    );
    let (title, heading, action) = if configured {
        (
            "SIGN-IN REQUIRED",
            "Your Teams session needs attention",
            "Continue with Microsoft sign-in. Your password is never shared with teams-cli.",
        )
    } else {
        (
            "CONNECT MICROSOFT TEAMS",
            "Bring your Teams chats into the terminal",
            "Set up this profile and continue with secure Microsoft sign-in.",
        )
    };
    let lines = vec![
        Line::styled(heading, theme.title()),
        Line::styled(format!("Profile: {profile}"), theme.muted()),
        Line::raw(""),
        Line::styled(reason.to_string(), theme.body()),
        Line::styled(action, theme.muted()),
        Line::raw(""),
        Line::from(vec![
            Span::styled("enter / a", theme.key()),
            Span::styled(
                if configured {
                    "  sign in   "
                } else {
                    "  set up   "
                },
                theme.muted(),
            ),
            Span::styled("q", theme.key()),
            Span::styled(" quit", theme.muted()),
        ]),
    ];
    state_panel(frame, area, theme, title, lines, theme.active_rule());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debugging_restart_requires_confirmation_and_can_be_cancelled() {
        let mut app = demo_app();
        app.apply(Outcome::DebuggingRequired);
        press(&mut app, KeyCode::Char('y'));
        assert!(app.debugging_restart == Some(DebuggingRestart::Offered));
        press(&mut app, KeyCode::Enter);
        assert!(app.debugging_restart == Some(DebuggingRestart::Confirming));
        press(&mut app, KeyCode::Esc);
        assert!(app.debugging_restart == Some(DebuggingRestart::Offered));
        assert!(matches!(press(&mut app, KeyCode::Char('q')), Action::Quit));
        press(&mut app, KeyCode::Char('r'));
        assert!(app.debugging_restart.is_none());
        assert!(matches!(app.chats_load, Load::Ready));
    }

    #[test]
    fn debugging_restart_completion_recovers_or_shows_retry() {
        let mut app = demo_app();
        app.debugging_restart = Some(DebuggingRestart::Running);
        app.apply(Outcome::Restarted(Err(AppError::Desktop(
            "Restart failed".into(),
        ))));
        assert!(app.debugging_restart.is_none());
        assert!(matches!(app.chats_load, Load::Failed { auth: false, .. }));
        app.apply(Outcome::Restarted(Ok(())));
        assert!(matches!(app.chats_load, Load::Ready));
    }

    #[test]
    fn debugging_restart_panels_show_actions_and_consequences() {
        for (width, height) in [(50, 14), (80, 24), (120, 30)] {
            for state in [
                DebuggingRestart::Offered,
                DebuggingRestart::Confirming,
                DebuggingRestart::Running,
            ] {
                let mut app = demo_app();
                app.chats_load = Load::Loading;
                app.debugging_restart = Some(state);
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                terminal.draw(|frame| app.draw(frame)).unwrap();
                let text = buffer_text(terminal.backend().buffer());
                assert!(!text.contains("teams doctor"));
                let words = text
                    .replace('│', " ")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(words.contains("send as you"), "{text}");
                assert!(text.contains("quit"), "{text}");
                if state == DebuggingRestart::Confirming {
                    assert!(text.contains("ends any call"), "{text}");
                    assert!(text.contains("cancel"), "{text}");
                }
            }
        }
    }

    #[test]
    fn flag_cleanup_requires_confirmation_and_ends_with_a_retry() {
        let mut app = demo_app();
        app.apply(Outcome::StrayFlags(vec!["OUTLOOK.EXE".into()]));
        let stage = |app: &App| app.flag_cleanup.as_ref().map(|cleanup| cleanup.stage);
        press(&mut app, KeyCode::Char('y'));
        assert!(stage(&app) == Some(Cleanup::Offered));
        press(&mut app, KeyCode::Enter);
        assert!(stage(&app) == Some(Cleanup::Confirming));
        press(&mut app, KeyCode::Esc);
        assert!(stage(&app) == Some(Cleanup::Offered));
        press(&mut app, KeyCode::Enter);
        // The demo app has no desktop client, so nothing is changed.
        press(&mut app, KeyCode::Char('y'));
        assert!(stage(&app) == Some(Cleanup::Confirming));
        app.apply(Outcome::FlagsCleared(Ok(())));
        assert!(stage(&app) == Some(Cleanup::Done));
        assert!(matches!(press(&mut app, KeyCode::Char('q')), Action::Quit));
        press(&mut app, KeyCode::Char('r'));
        assert!(app.flag_cleanup.is_none());
        assert!(matches!(app.chats_load, Load::Ready));

        app.apply(Outcome::StrayFlags(vec![]));
        app.apply(Outcome::FlagsCleared(Err(AppError::Desktop(
            "Clearing failed".into(),
        ))));
        assert!(app.flag_cleanup.is_none());
        assert!(matches!(app.chats_load, Load::Failed { auth: false, .. }));
    }

    #[test]
    fn flag_cleanup_panels_name_the_apps_and_the_consequences() {
        for (width, height) in [(50, 14), (80, 24), (120, 30)] {
            for stage in [
                Cleanup::Offered,
                Cleanup::Confirming,
                Cleanup::Running,
                Cleanup::Done,
            ] {
                let mut app = demo_app();
                app.chats_load = Load::Loading;
                app.flag_cleanup = Some(FlagCleanup {
                    stage,
                    apps: vec!["OUTLOOK.EXE".into()],
                });
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                terminal.draw(|frame| app.draw(frame)).unwrap();
                let text = buffer_text(terminal.backend().buffer());
                let words = text
                    .replace('│', " ")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(words.contains("until fully quit"), "{text}");
                assert!(text.contains("quit"), "{text}");
                match stage {
                    Cleanup::Offered | Cleanup::Done => {
                        assert!(words.contains("OUTLOOK.EXE"), "{text}")
                    }
                    Cleanup::Confirming => {
                        assert!(words.contains("keeps its other"), "{text}");
                        assert!(text.contains("cancel"), "{text}");
                    }
                    Cleanup::Running => {}
                }
            }
        }
    }

    fn demo_app() -> App {
        let now: Zoned = "2026-10-13T10:15:00+02:00[Europe/Amsterdam]"
            .parse()
            .unwrap();
        let mut app = App::new(Source::Demo, Theme { color: false }, now);
        app.start();
        app
    }

    fn press(app: &mut App, code: KeyCode) -> Action {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn snapshot_shows_the_ledger_and_the_open_conversation() {
        let frame = snapshot(90, 26).unwrap();
        assert!(frame.contains("TEAMS"));
        assert!(frame.contains("Launch room · group"));
        assert!(frame.contains("Ari Chen"));
        assert!(frame.contains("release candidate is green"));
        assert!(frame.contains("── Today ──"));
        assert!(frame.contains("You  09:34"));
        assert!(frame.contains("q quit"));
    }

    #[test]
    fn colour_paints_every_cell_so_the_terminal_background_never_shows() {
        let now: Zoned = "2026-10-13T10:15:00+02:00[Europe/Amsterdam]"
            .parse()
            .unwrap();
        let mut app = App::new(Source::Demo, Theme { color: true }, now);
        app.start();
        let unpainted = |buffer: &ratatui::buffer::Buffer| {
            buffer
                .content()
                .iter()
                .filter(|cell| cell.bg == Color::Reset)
                .count()
        };
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert_eq!(unpainted(terminal.backend().buffer()), 0);
        press(&mut app, KeyCode::Enter);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert_eq!(unpainted(terminal.backend().buffer()), 0);
        terminal
            .draw(|frame| draw_connection(frame, Theme { color: true }, "default", true, "x"))
            .unwrap();
        assert_eq!(unpainted(terminal.backend().buffer()), 0);
    }

    #[test]
    fn narrow_terminals_take_turns_and_tiny_ones_ask_for_room() {
        let frame = snapshot(60, 24).unwrap();
        assert!(frame.contains("Launch room"));
        assert!(!frame.contains("rollback tested"));
        let mut app = demo_app();
        press(&mut app, KeyCode::Enter);
        let mut terminal = Terminal::new(TestBackend::new(60, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("rollback tested"));
        assert!(text.contains("esc chats"));
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(buffer_text(terminal.backend().buffer()).contains("NEEDS MORE ROOM"));
    }

    #[test]
    fn filtering_narrows_the_ledger_and_esc_restores_it() {
        let mut app = demo_app();
        assert_eq!(app.visible.len(), DEMO_CHATS.len());
        press(&mut app, KeyCode::Char('/'));
        for c in "on-call".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert_eq!(app.visible.len(), 1);
        assert_eq!(app.selected_row().unwrap().title, "Platform on-call");
        press(&mut app, KeyCode::Enter);
        assert!(app.overlay.is_none());
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.visible.len(), DEMO_CHATS.len());
        assert_eq!(app.selected_row().unwrap().title, "Platform on-call");
    }

    #[test]
    fn search_results_highlight_every_case_insensitive_match_without_changing_unicode() {
        let spans = search_spans("Janina, janina; İJanina", "janina", Theme { color: true });
        let marked: Vec<&str> = spans
            .iter()
            .filter(|span| span.style.bg == Some(Color::Rgb(246, 183, 82)))
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(marked, ["Janina", "janina", "Janina"]);
        assert_eq!(
            spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>(),
            "Janina, janina; İJanina"
        );

        let plain = search_spans("Janina", "janina", Theme { color: false });
        assert_eq!(plain[0].style.bg, None);
        assert!(plain[0].style.add_modifier.contains(Modifier::BOLD));
        assert!(plain[0].style.add_modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn opened_conversations_highlight_the_search_phrase_in_message_text() {
        let theme = Theme { color: true };
        let lines = conversation_lines(
            &[Entry::Text("Janina replied; janina agreed".into())],
            80,
            theme,
            Some("Janina"),
        );
        let marked: Vec<&str> = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .filter(|span| span.style.bg == Some(Color::Rgb(246, 183, 82)))
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(marked, ["Janina", "janina"]);

        let lines = conversation_lines(
            &[Entry::Text("> Janina quoted this".into())],
            80,
            theme,
            Some("Janina"),
        );
        assert!(
            lines[0]
                .spans
                .iter()
                .any(|span| { span.content == "> " && span.style == theme.quote() })
        );
    }

    #[test]
    fn search_refreshes_live_and_jk_navigate_without_reopening() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Char('s'));
        type_text(&mut app, "the");
        assert!(app.search.as_ref().unwrap().items.is_empty());
        app.search.as_mut().unwrap().dirty_since = Some(Instant::now() - SEARCH_DEBOUNCE);
        app.tick();
        assert_eq!(app.search.as_ref().unwrap().executed, "the");
        assert!(app.search.as_ref().unwrap().items.len() > 1);
        assert_eq!(app.search.as_ref().unwrap().mode, SearchMode::Query);

        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.search.as_ref().unwrap().list.selected(), Some(1));
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.search.as_ref().unwrap().list.selected(), Some(0));

        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.search.as_ref().unwrap().query, "th");
        assert_eq!(app.search.as_ref().unwrap().mode, SearchMode::Query);
        app.search.as_mut().unwrap().dirty_since = Some(Instant::now() - SEARCH_DEBOUNCE);
        app.tick();
        assert!(app.overlay == Some(Overlay::Search));
        assert_eq!(app.search.as_ref().unwrap().executed, "th");
        assert!(!app.search.as_ref().unwrap().items.is_empty());

        press(&mut app, KeyCode::Char('e'));
        app.search.as_mut().unwrap().dirty_since = Some(Instant::now() - SEARCH_DEBOUNCE);
        app.tick();
        assert_eq!(app.search.as_ref().unwrap().executed, "the");
        assert_eq!(app.search.as_ref().unwrap().mode, SearchMode::Query);
    }

    #[test]
    fn search_focus_switches_without_stealing_jk_from_the_query() {
        let mut app = demo_app();
        let draw = |app: &mut App| {
            let mut terminal = Terminal::new(TestBackend::new(MIN_WIDTH, 24)).unwrap();
            terminal.draw(|frame| app.draw(frame)).unwrap();
            buffer_text(terminal.backend().buffer())
        };

        press(&mut app, KeyCode::Char('s'));
        assert!(!draw(&mut app).contains("tab results"));
        type_text(&mut app, "the");
        press(&mut app, KeyCode::Enter);
        assert!(app.search.as_ref().unwrap().items.len() > 1);
        assert_eq!(app.search.as_ref().unwrap().mode, SearchMode::Query);
        let query = draw(&mut app);
        assert!(query.contains("· QUERY"), "{query}");
        assert!(query.contains("tab results"), "{query}");

        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.search.as_ref().unwrap().query, "thej");
        assert_eq!(app.search.as_ref().unwrap().list.selected(), None);
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Tab);
        assert_eq!(app.search.as_ref().unwrap().mode, SearchMode::Results);
        let results = draw(&mut app);
        assert!(results.contains("· RESULTS"), "{results}");
        assert!(results.contains("tab edit query"), "{results}");

        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.search.as_ref().unwrap().list.selected(), Some(1));
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.search.as_ref().unwrap().list.selected(), Some(0));
        press(&mut app, KeyCode::Down);
        assert_eq!(app.search.as_ref().unwrap().list.selected(), Some(1));
        press(&mut app, KeyCode::Up);
        assert_eq!(app.search.as_ref().unwrap().list.selected(), Some(0));

        press(&mut app, KeyCode::Char('x'));
        assert_eq!(app.search.as_ref().unwrap().query, "thex");
        assert_eq!(app.search.as_ref().unwrap().mode, SearchMode::Query);
        assert_eq!(app.search.as_ref().unwrap().list.selected(), None);
        type_text(&mut app, "jk");
        assert_eq!(app.search.as_ref().unwrap().query, "thexjk");
        assert_eq!(app.search.as_ref().unwrap().list.selected(), None);

        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.search.as_ref().unwrap().query, "thexj");
        assert_eq!(app.search.as_ref().unwrap().mode, SearchMode::Query);
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.search.as_ref().unwrap().query, "thexjk");
        assert_eq!(app.search.as_ref().unwrap().mode, SearchMode::Query);
    }

    #[test]
    fn closing_and_reopening_search_preserves_results_selection_and_scroll() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Char('s'));
        type_text(&mut app, "the");
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('j'));
        let mut terminal = Terminal::new(TestBackend::new(70, MIN_HEIGHT)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let before = app.search.as_ref().unwrap();
        let query = before.query.clone();
        let items = before.items.clone();
        let selected = before.list.selected();
        let offset = before.list.offset();
        assert_eq!(selected, Some(2));

        press(&mut app, KeyCode::Esc);
        assert!(app.overlay.is_none());
        app.tick();
        assert!(app.search.as_ref().unwrap().dirty_since.is_none());
        press(&mut app, KeyCode::Char('s'));
        let after = app.search.as_ref().unwrap();
        assert_eq!(after.query, query);
        assert_eq!(after.items, items);
        assert_eq!(after.mode, SearchMode::Results);
        assert_eq!(after.list.selected(), selected);
        assert_eq!(after.list.offset(), offset);
    }

    #[test]
    fn search_loads_older_history_until_the_exact_match_is_loaded() {
        let mut app = demo_app();
        let chat = "19:launch@thread.v2";
        let target = format!("{chat}/0");
        let items = demo_messages(chat, &app.now)
            .items
            .into_iter()
            .filter(|message| message["id"] != target)
            .collect();
        app.threads.insert(
            chat.into(),
            Thread {
                items,
                cursor: Some("older".into()),
                load: Load::Ready,
                loading_older: false,
                fetching: false,
            },
        );

        press(&mut app, KeyCode::Char('s'));
        type_text(&mut app, "frozen");
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Enter);
        assert!(app.overlay.is_none());
        assert_eq!(app.current_message.as_ref().unwrap().message, target);
        assert!(!app.current_message.as_ref().unwrap().search_target);
        assert!(
            app.threads[chat]
                .items
                .iter()
                .any(|message| message["id"] == target)
        );
        assert_eq!(app.message_highlight.as_deref(), Some("frozen"));

        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            app.current_message.as_ref().unwrap().message,
            format!("{chat}/1")
        );
    }

    #[test]
    fn whitespace_searches_are_idle_and_failures_can_be_retried() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Char('s'));
        type_text(&mut app, "   ");
        press(&mut app, KeyCode::Enter);
        let search = app.search.as_ref().unwrap();
        assert!(search.executed.is_empty());
        assert!(search.items.is_empty());
        assert!(search.error.is_none());
        assert!(search.dirty_since.is_none());

        for _ in 0..3 {
            press(&mut app, KeyCode::Backspace);
        }
        type_text(&mut app, "the");
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Tab);
        let generation = app.search_generation;
        app.apply(Outcome::Search {
            generation,
            query: "the".into(),
            append: false,
            result: Err(AppError::Api("temporary failure".into())),
        });
        assert_eq!(
            app.search.as_ref().unwrap().error.as_deref(),
            Some("temporary failure")
        );
        press(&mut app, KeyCode::Char('r'));
        assert!(app.search.as_ref().unwrap().error.is_none());
        assert!(!app.search.as_ref().unwrap().items.is_empty());
        assert_eq!(app.search.as_ref().unwrap().mode, SearchMode::Results);

        app.search.as_mut().unwrap().next_offset = Some(1);
        let loaded = app.search.as_ref().unwrap().items.len();
        press(&mut app, KeyCode::Char('o'));
        assert!(app.search.as_ref().unwrap().items.len() > loaded);

        press(&mut app, KeyCode::Char('x'));
        assert_eq!(app.search.as_ref().unwrap().mode, SearchMode::Query);
        assert!(app.search.as_ref().unwrap().items.is_empty());
        assert_eq!(app.search.as_ref().unwrap().list.selected(), None);
    }

    #[test]
    fn reopening_after_an_interrupted_append_resumes_without_losing_results() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Char('s'));
        type_text(&mut app, "the");
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('j'));
        let generation = app.search_generation;
        let items = app.search.as_ref().unwrap().items.clone();
        let selected = app.search.as_ref().unwrap().list.selected();
        {
            let search = app.search.as_mut().unwrap();
            search.next_offset = Some(1);
            search.loading = true;
            search.append_pending = true;
        }

        press(&mut app, KeyCode::Esc);
        let search = app.search.as_ref().unwrap();
        assert!(!search.loading);
        assert!(search.append_pending);
        assert!(search.dirty_since.is_none());
        assert_eq!(search.items, items);
        assert_eq!(search.list.selected(), selected);

        press(&mut app, KeyCode::Char('s'));
        app.apply(Outcome::Search {
            generation,
            query: "the".into(),
            append: true,
            result: demo_search("the", 1, crate::graph::MESSAGE_SEARCH_LIMIT, &app.now),
        });
        assert_eq!(app.search.as_ref().unwrap().items, items);
        assert!(app.search.as_ref().unwrap().append_pending);

        app.tick();
        let search = app.search.as_ref().unwrap();
        assert!(search.items.len() > items.len());
        assert_eq!(search.query, "the");
        assert_eq!(search.executed, "the");
        assert_eq!(search.mode, SearchMode::Results);
        assert_eq!(search.list.selected(), selected);
        assert!(!search.append_pending);
        assert!(search.error.is_none());
    }

    #[test]
    fn retrying_a_failed_append_fetches_only_the_next_page() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Char('s'));
        type_text(&mut app, "the");
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Char('j'));
        let items = app.search.as_ref().unwrap().items.clone();
        let selected = app.search.as_ref().unwrap().list.selected();
        let generation = app.search_generation;
        {
            let search = app.search.as_mut().unwrap();
            search.next_offset = Some(1);
            search.loading = true;
            search.append_pending = true;
        }
        app.apply(Outcome::Search {
            generation,
            query: "the".into(),
            append: true,
            result: Err(AppError::Api("page failed".into())),
        });
        assert_eq!(app.search.as_ref().unwrap().items, items);
        assert!(app.search.as_ref().unwrap().append_pending);

        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('s'));
        app.tick();
        assert_eq!(
            app.search.as_ref().unwrap().error.as_deref(),
            Some("page failed")
        );
        assert_eq!(app.search.as_ref().unwrap().items, items);

        press(&mut app, KeyCode::Char('r'));
        let search = app.search.as_ref().unwrap();
        assert!(search.items.len() > items.len());
        assert_eq!(search.items[..items.len()], items);
        assert_eq!(search.query, "the");
        assert_eq!(search.executed, "the");
        assert_eq!(search.mode, SearchMode::Results);
        assert_eq!(search.list.selected(), selected);
        assert!(!search.append_pending);
        assert!(search.error.is_none());
    }

    #[test]
    fn snippets_are_single_line_and_centered_around_the_match() {
        let text = format!(
            "first line\n{} Needle in the middle {}",
            "before ".repeat(30),
            "after ".repeat(30)
        );
        let snippet = centered_search_snippet(&text, "needle", 36);
        assert!(!snippet.contains('\n'));
        assert!(snippet.width() <= 36, "{snippet}");
        assert!(snippet.contains("Needle"), "{snippet}");
        assert!(snippet.starts_with('…'), "{snippet}");
        assert!(snippet.ends_with('…'), "{snippet}");
        assert_eq!(centered_search_snippet("a  b\nc", "b", 20), "a b c");
    }

    #[test]
    fn search_rows_use_conversation_sender_and_time_conventions() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Char('s'));
        type_text(&mut app, "Thanks for the review");
        press(&mut app, KeyCode::Enter);
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("Ari Chen · You"), "{text}");
        assert!(text.contains("07:15"), "{text}");
        assert!(text.contains("1 loaded"), "{text}");
        assert!(!text.contains("1 matches"), "{text}");
    }

    #[test]
    fn global_search_opens_an_unloaded_chat_and_clears_the_ledger_filter() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "Launch");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.visible.len(), 1);
        app.chats
            .retain(|chat| chat["id"] != "19:sam@unq.gbl.spaces");
        app.rebuild(None);

        press(&mut app, KeyCode::Char('s'));
        type_text(&mut app, "offsite");
        press(&mut app, KeyCode::Enter);
        let search = app.search.as_ref().unwrap();
        assert_eq!(search.items.len(), 1);
        assert_eq!(search.items[0]["chatId"], "19:sam@unq.gbl.spaces");
        let message = search.items[0]["id"].as_str().unwrap().to_string();
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(buffer_text(terminal.backend().buffer()).contains("Here are the slides"));

        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Enter);
        assert!(app.overlay.is_none());
        assert_eq!(app.search.as_ref().unwrap().executed, "offsite");
        assert!(app.filter.is_empty());
        assert_eq!(app.message_highlight.as_deref(), Some("offsite"));
        assert_eq!(app.selected_row().unwrap().id, "19:sam@unq.gbl.spaces");
        assert_eq!(app.current_message.as_ref().unwrap().message, message);
        assert!(!app.current_message.as_ref().unwrap().search_target);
        assert!(app.threads.contains_key("19:sam@unq.gbl.spaces"));
    }

    #[test]
    fn stale_search_and_chat_promotion_outcomes_are_ignored() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Char('s'));
        type_text(&mut app, "offsite");
        press(&mut app, KeyCode::Enter);
        let generation = app.search_generation;
        let items = app.search.as_ref().unwrap().items.clone();
        app.close_search();
        app.open_search();
        app.apply(Outcome::Search {
            generation,
            query: "offsite".into(),
            append: false,
            result: demo_search("offsite", 0, crate::graph::MESSAGE_SEARCH_LIMIT, &app.now),
        });
        assert_eq!(app.search.as_ref().unwrap().items, items);

        let chat = "19:sam@unq.gbl.spaces";
        app.chats.retain(|value| value["id"] != chat);
        app.rebuild(None);
        app.search.as_mut().unwrap().executed = "offsite".into();
        app.apply(Outcome::SearchChat {
            generation,
            query: "offsite".into(),
            chat: chat.into(),
            result: Ok(json!({"id":chat,"chatType":"oneOnOne","members":[]})),
        });
        assert!(!app.chats.iter().any(|value| value["id"] == chat));
    }

    #[test]
    fn search_blocks_underlying_mouse_actions_and_shows_the_global_shortcut() {
        let mut app = demo_app();
        assert!(snapshot(100, 24).unwrap().contains("s search"));
        press(&mut app, KeyCode::Char('s'));
        type_text(&mut app, "offsite");
        press(&mut app, KeyCode::Enter);
        let selected = app.selected_row().unwrap().id.clone();
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        mouse(&mut app, MouseEventKind::ScrollDown, 0, 0);
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 0, 0);
        assert_eq!(app.selected_row().unwrap().id, selected);
        assert_eq!(app.search.as_ref().unwrap().items.len(), 1);
        let area = app.search_area.unwrap();
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            area.x + 2,
            area.y + 1,
        );
        assert!(app.overlay.is_none());
        assert!(app.search.is_some());
        assert_eq!(app.selected_row().unwrap().id, "19:sam@unq.gbl.spaces");
    }

    #[test]
    fn opening_a_chat_loads_it_once_and_scroll_is_bounded() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Enter);
        assert!(app.focus == Focus::Thread);
        assert!(app.threads.contains_key("19:ari@unq.gbl.spaces"));
        for _ in 0..50 {
            press(&mut app, KeyCode::Char('k'));
        }
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert_eq!(app.scroll, 0, "a short chat cannot scroll");
        press(&mut app, KeyCode::Esc);
        assert!(app.focus == Focus::Chats);
        press(&mut app, KeyCode::Char('?'));
        terminal.draw(|frame| app.draw(frame)).unwrap();
        assert!(buffer_text(terminal.backend().buffer()).contains("KEYBOARD MAP"));
        assert!(matches!(press(&mut app, KeyCode::Char('q')), Action::None));
        assert!(matches!(press(&mut app, KeyCode::Char('q')), Action::Quit));
    }

    #[test]
    fn help_scrolls_wrapped_content_and_clamps_at_both_ends() {
        let mut app = demo_app();
        let draw = |app: &mut App| {
            let mut terminal = Terminal::new(TestBackend::new(50, 26)).unwrap();
            terminal.draw(|frame| app.draw(frame)).unwrap();
            buffer_text(terminal.backend().buffer())
        };
        press(&mut app, KeyCode::Char('?'));
        let initial = draw(&mut app);
        assert!(app.help_max_scroll > 0, "wrapped rows must scroll");
        assert!(!initial.contains("Quit, with confirmation"), "{initial}");
        assert!(initial.contains("J/K SCROLL"), "{initial}");
        assert!(initial.contains("1–"), "{initial}");

        let max = app.help_max_scroll;
        for _ in 0..max * 2 {
            press(&mut app, KeyCode::Char('j'));
        }
        let bottom = draw(&mut app);
        assert_eq!(app.help_scroll, max);
        assert!(bottom.contains("Quit, with confirmation"), "{bottom}");
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.help_scroll, max, "scrolling stops at the bottom");
        press(&mut app, KeyCode::End);
        draw(&mut app);
        assert_eq!(app.help_scroll, max, "End stays clamped after drawing");
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.help_scroll, max - 1);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.help_scroll, max - 2);
        press(&mut app, KeyCode::Home);
        assert_eq!(app.help_scroll, 0);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.help_scroll, 0, "scrolling stops at the top");

        press(&mut app, KeyCode::PageDown);
        assert_eq!(app.help_scroll, app.help_viewport.min(max));
        press(&mut app, KeyCode::PageUp);
        assert_eq!(app.help_scroll, 0);
        press(&mut app, KeyCode::Char('G'));
        assert!(draw(&mut app).contains("Quit, with confirmation"));
        assert_eq!(app.help_scroll, max);
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.help_scroll, 0);

        press(&mut app, KeyCode::End);
        draw(&mut app);
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('?'));
        draw(&mut app);
        assert_eq!(app.help_scroll, 0, "reopening help resets its position");
    }

    #[test]
    fn no_color_focus_markers_follow_enter_tab_and_esc() {
        let mut app = demo_app();
        let draw = |app: &mut App| {
            let mut terminal = Terminal::new(TestBackend::new(100, 26)).unwrap();
            terminal.draw(|frame| app.draw(frame)).unwrap();
            buffer_text(terminal.backend().buffer())
        };
        let chats_focused = draw(&mut app);
        assert!(chats_focused.contains("▶ RECENT"), "{chats_focused}");
        assert!(chats_focused.contains("  Launch room"), "{chats_focused}");
        assert!(!chats_focused.contains("▶ Launch room"));

        press(&mut app, KeyCode::Enter);
        let thread_focused = draw(&mut app);
        assert!(thread_focused.contains("  RECENT"), "{thread_focused}");
        assert!(thread_focused.contains("▶ Launch room"), "{thread_focused}");

        press(&mut app, KeyCode::Tab);
        assert!(draw(&mut app).contains("▶ RECENT"));
        press(&mut app, KeyCode::Enter);
        assert!(draw(&mut app).contains("▶ Launch room"));
        press(&mut app, KeyCode::Esc);
        let chats_focused = draw(&mut app);
        assert!(chats_focused.contains("▶ RECENT"), "{chats_focused}");
        assert!(chats_focused.contains("  Launch room"), "{chats_focused}");
    }

    #[test]
    fn channel_list_keeps_its_original_selection_marker_and_style() {
        let mut app = demo_app();
        let draw = |app: &mut App| {
            let mut terminal = Terminal::new(TestBackend::new(100, 26)).unwrap();
            terminal.draw(|frame| app.draw(frame)).unwrap();
            let buffer = terminal.backend().buffer();
            let mut reversed_marker = false;
            for y in 0..buffer.area.height {
                for x in 0..buffer.area.width {
                    let cell = &buffer[(x, y)];
                    if cell.symbol() == "▌" {
                        reversed_marker |= cell.modifier.contains(Modifier::REVERSED);
                    }
                }
            }
            (buffer_text(buffer), reversed_marker)
        };
        let (text, reversed) = draw(&mut app);
        assert!(
            text.lines()
                .any(|line| line.contains('▌') && line.contains("Launch room")),
            "{text}"
        );
        assert!(!text.contains('➤'), "{text}");
        assert!(
            !reversed,
            "channel selection keeps its original NO_COLOR style"
        );
        press(&mut app, KeyCode::Down);
        let (text, _) = draw(&mut app);
        assert!(
            text.lines()
                .any(|line| line.contains('▌') && line.contains("Ari Chen")),
            "{text}"
        );
    }

    #[test]
    fn conversation_jk_moves_whole_entries_and_free_scroll_preserves_identity() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Enter);
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/6")
        );
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/5")
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 16)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let marked = buffer_text(terminal.backend().buffer())
            .lines()
            .filter(|line| line.contains('▌'))
            .map(str::to_owned)
            .collect::<Vec<_>>()
            .join("\n");
        for text in ["notes reviewed", "rollback tested", "status page drafted"] {
            assert!(
                marked.contains(text),
                "whole multiline entry not revealed: {marked}"
            );
        }
        let before = app.scroll;
        press(&mut app, KeyCode::PageUp);
        assert_ne!(app.scroll, before);
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/5")
        );
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/4")
        );
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/5")
        );
        press(&mut app, KeyCode::Char('R'));
        assert_eq!(
            app.message_selection
                .as_ref()
                .map(|selection| selection.message.as_str()),
            Some("19:launch@thread.v2/5")
        );
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            app.message_selection
                .as_ref()
                .map(|selection| selection.message.as_str()),
            Some("19:launch@thread.v2/6")
        );
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/5")
        );
    }

    #[test]
    fn conversation_jk_reaches_every_message_entry_in_both_directions() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Enter);
        let mut older = Vec::new();
        for _ in 0..7 {
            older.push(app.current_message.as_ref().unwrap().message.clone());
            press(&mut app, KeyCode::Char('k'));
        }
        assert_eq!(
            older,
            (0..7)
                .rev()
                .map(|index| format!("19:launch@thread.v2/{index}"))
                .collect::<Vec<_>>()
        );
        let mut newer = Vec::new();
        for _ in 0..7 {
            newer.push(app.current_message.as_ref().unwrap().message.clone());
            press(&mut app, KeyCode::Char('j'));
        }
        assert_eq!(
            newer,
            (0..7)
                .map(|index| format!("19:launch@thread.v2/{index}"))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/6")
        );
    }

    #[test]
    fn endpoint_jumps_select_the_visible_endpoint_before_next_navigation() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/4")
        );
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.scroll, 0);
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/6")
        );
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/6"),
            "j at the explicit newest endpoint is a no-op"
        );
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/0")
        );
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/1")
        );
        press(&mut app, KeyCode::Char('G'));
        press(&mut app, KeyCode::Char('R'));
        assert_eq!(
            app.message_selection
                .as_ref()
                .map(|selection| selection.message.as_str()),
            Some("19:launch@thread.v2/6")
        );
    }

    #[test]
    fn tall_message_is_one_entry_and_free_scroll_reads_inside_it() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Enter);
        let chat = "19:launch@thread.v2";
        let message = app
            .threads
            .get_mut(chat)
            .unwrap()
            .items
            .iter_mut()
            .find(|message| message["id"] == "19:launch@thread.v2/6")
            .unwrap();
        let content = (0..30)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("<br>");
        message["body"]["content"] = json!(format!("<p>{content}</p>"));
        let mut terminal = Terminal::new(TestBackend::new(100, 16)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        press(&mut app, KeyCode::PageUp);
        assert!(app.scroll > 0);
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/6")
        );
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/6")
        );
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/5")
        );
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/6")
        );
    }

    #[test]
    fn current_message_survives_refresh_and_advances_after_older_page() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('k'));
        let selected = app.current_message.as_ref().unwrap().message.clone();
        app.apply(Outcome::Messages {
            chat: "19:launch@thread.v2".into(),
            older: false,
            selection_generation: None,
            current_generation: None,
            result: Ok(demo_messages("19:launch@thread.v2", &app.now)),
        });
        assert_eq!(app.current_message.as_ref().unwrap().message, selected);
        for _ in 0..5 {
            press(&mut app, KeyCode::Char('k'));
        }
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/0")
        );
        let generation = app.current_generation;
        app.current_message.as_mut().unwrap().pending_older = Some(generation);
        let older = demo_message(
            "19:launch@thread.v2",
            99,
            &app.now,
            (10_000, "jon", "<p>Older context</p>"),
        );
        app.apply(Outcome::Messages {
            chat: "19:launch@thread.v2".into(),
            older: true,
            selection_generation: None,
            current_generation: Some(generation),
            result: Ok(demo_page(vec![older])),
        });
        assert_eq!(
            app.current_message
                .as_ref()
                .map(|current| current.message.as_str()),
            Some("19:launch@thread.v2/99")
        );
    }

    fn mouse(app: &mut App, kind: MouseEventKind, column: u16, row: u16) {
        app.handle_mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        });
    }

    #[test]
    fn the_wheel_scrolls_the_pane_under_the_pointer_and_clicks_open_chats() {
        let mut app = demo_app();
        app.open_selected();
        let mut terminal = Terminal::new(TestBackend::new(100, 16)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let ledger = app.ledger_area.expect("ledger drawn");
        let thread = app.thread_area.expect("conversation drawn");
        assert!(
            app.thread_overflow > WHEEL_LINES,
            "the demo chat overflows 16 rows"
        );

        // The wheel over the conversation scrolls it even while the ledger has focus.
        assert!(app.focus == Focus::Chats);
        mouse(
            &mut app,
            MouseEventKind::ScrollUp,
            thread.x + 5,
            thread.y + 5,
        );
        assert_eq!(app.scroll, WHEEL_LINES);
        assert_eq!(app.list.selected(), Some(0), "the ledger did not move");
        for _ in 0..50 {
            mouse(
                &mut app,
                MouseEventKind::ScrollUp,
                thread.x + 5,
                thread.y + 5,
            );
        }
        assert_eq!(
            app.scroll, app.thread_overflow,
            "scrolling stops at the oldest line"
        );
        mouse(
            &mut app,
            MouseEventKind::ScrollDown,
            thread.x + 5,
            thread.y + 5,
        );
        assert_eq!(app.scroll, app.thread_overflow - WHEEL_LINES);

        // The wheel over the ledger moves the selection, which resets the conversation.
        mouse(&mut app, MouseEventKind::ScrollDown, ledger.x + 2, ledger.y);
        assert_eq!(app.list.selected(), Some(1));
        assert_eq!(app.scroll, 0);
        mouse(&mut app, MouseEventKind::ScrollUp, ledger.x + 2, ledger.y);
        assert_eq!(app.list.selected(), Some(0));

        // A click on the second entry opens it; a click in the conversation focuses it.
        let left = MouseEventKind::Down(MouseButton::Left);
        mouse(&mut app, left, ledger.x + 2, ledger.y + CHAT_ROW_HEIGHT + 1);
        assert_eq!(app.list.selected(), Some(1));
        assert!(app.focus == Focus::Thread);
        let id = app.selected_row().unwrap().id.clone();
        assert!(app.threads.contains_key(&id));
        press(&mut app, KeyCode::Tab);
        assert!(app.focus == Focus::Chats);
        mouse(&mut app, left, thread.x + 5, thread.y + 5);
        assert!(app.focus == Focus::Thread);

        // Outside both panes, and while the help is open, the mouse does nothing else.
        mouse(&mut app, MouseEventKind::ScrollDown, 0, 0);
        assert_eq!(app.list.selected(), Some(1));
        press(&mut app, KeyCode::Char('?'));
        mouse(&mut app, MouseEventKind::ScrollDown, ledger.x + 2, ledger.y);
        assert_eq!(app.list.selected(), Some(1));
        mouse(&mut app, left, 0, 0);
        assert!(app.overlay.is_none(), "a click closes the help");
    }

    #[test]
    fn the_composer_keeps_its_chat_when_the_ledger_is_clicked() {
        let mut app = demo_app();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('c'));
        assert!(app.compose.is_some());
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let ledger = app.ledger_area.expect("ledger drawn");
        let left = MouseEventKind::Down(MouseButton::Left);
        mouse(&mut app, left, ledger.x + 2, ledger.y + CHAT_ROW_HEIGHT + 1);
        mouse(&mut app, MouseEventKind::ScrollDown, ledger.x + 2, ledger.y);
        assert_eq!(app.list.selected(), Some(0));
    }

    #[test]
    fn opening_a_chat_prefetches_its_neighbours_and_retries_failures() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Enter);
        let ids: Vec<String> = app
            .visible
            .iter()
            .map(|&i| app.rows[i].id.clone())
            .collect();
        let below = ids[2].clone();
        assert!(app.threads.contains_key(&ids[0]) && app.threads.contains_key(&below));
        assert!(!app.threads.contains_key(&ids[3]));
        app.threads.get_mut(&below).unwrap().load =
            Load::failed(&AppError::Desktop("read failed".into()));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('j'));
        app.open_selected();
        assert!(matches!(app.threads[&below].load, Load::Ready));
        assert!(app.threads.contains_key(&ids[3]));
    }

    #[test]
    fn auth_failures_offer_sign_in_from_inside_the_tui() {
        let mut app = demo_app();
        app.chats_load = Load::failed(&AppError::Auth("session expired".into()));
        let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("SIGN-IN REQUIRED"));
        assert!(text.contains("enter / a"));
        assert!(matches!(
            press(&mut app, KeyCode::Enter),
            Action::Authenticate
        ));
    }

    #[test]
    fn background_sign_in_loss_preserves_the_draft_and_disables_sending() {
        let mut app = live_app(true, "synthetic-work");
        app.compose = Some(Compose {
            chat: "synthetic-chat".into(),
            text: "Keep this draft".into(),
            cursor: 15,
            stage: Stage::Editing,
            reply_target: None,
        });
        app.startup_failed(&AppError::Auth("Teams needs its browser window".into()));
        assert!(!app.can_send());
        assert!(app.sign_in_needed());
        assert!(app.compose.is_none());
        assert_eq!(app.drafts["synthetic-chat"].text, "Keep this draft");
        assert!(matches!(
            press(&mut app, KeyCode::Char('a')),
            Action::Authenticate
        ));
        assert!(matches!(press(&mut app, KeyCode::Char('q')), Action::None));
        assert!(matches!(
            app.overlay,
            Some(Overlay::ConfirmQuit { chats: 1 })
        ));
        assert!(matches!(press(&mut app, KeyCode::Char('y')), Action::Quit));
        app.send();
        assert!(app.pending_sends.is_empty());
        assert_eq!(app.drafts["synthetic-chat"].text, "Keep this draft");
        app.apply(Outcome::Chats {
            more: false,
            result: Ok(demo_chats(&app.now)),
        });
        app.tick();
        assert!(app.sign_in_needed());
        assert!(!app.notice.text.contains("Enter opens a chat"));
        let mut saved = InboxState::default();
        app.preserve_drafts(&mut saved);
        assert_eq!(saved.drafts["synthetic-chat"].text, "Keep this draft");
    }

    #[test]
    fn a_non_auth_startup_failure_keeps_chats_readable_and_refresh_can_succeed() {
        let mut app = live_app(true, "synthetic-work");
        app.apply(Outcome::Chats {
            more: false,
            result: Ok(demo_chats(&app.now)),
        });
        app.startup_failed(&AppError::Desktop("Temporary verification failure".into()));
        assert!(matches!(app.chats_load, Load::Ready));
        assert!(!app.can_send());
        assert!(app.notice.text.contains("Sending is paused"));
        app.chats_load = Load::Loading;
        app.apply(Outcome::Chats {
            more: false,
            result: Ok(demo_chats(&app.now)),
        });
        app.tick();
        assert!(matches!(app.chats_load, Load::Ready));
        assert!(!app.sign_in_needed());
        assert!(!app.can_send());
        press(&mut app, KeyCode::Char('c'));
        assert!(app.notice.text.contains("Sending is paused"));
        assert!(!app.notice.text.contains("profile is read-only"));
        assert!(frame_text(&mut app).contains("sending paused"));
    }

    #[test]
    fn a_read_only_profile_does_not_claim_sending_was_paused() {
        let mut app = live_app(false, "synthetic-profile");
        app.apply(Outcome::Chats {
            more: false,
            result: Ok(demo_chats(&app.now)),
        });
        app.startup_failed(&AppError::Desktop("Temporary verification failure".into()));
        assert_eq!(app.notice.text, "Temporary verification failure");
        press(&mut app, KeyCode::Char('c'));
        assert!(app.notice.text.contains("profile is read-only"));
        assert!(!app.notice.text.contains("Sending is paused"));
        let text = frame_text(&mut app);
        assert!(text.lines().next().unwrap().contains("read-only"));
        assert!(!text.contains("sending paused"));
    }

    fn frame_text(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(100, 28)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        buffer_text(terminal.backend().buffer())
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    #[test]
    fn reply_selection_targets_an_older_message_and_survives_draft_reopening() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Enter);
        app.handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT));
        assert_eq!(
            app.message_selection.as_ref().map(|s| s.message.as_str()),
            Some("19:launch@thread.v2/6")
        );
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(
            app.message_selection.as_ref().map(|s| s.message.as_str()),
            Some("19:launch@thread.v2/5")
        );
        assert!(frame_text(&mut app).contains("Reply to Mina"));
        press(&mut app, KeyCode::Enter);
        let compose = app.compose.as_ref().unwrap();
        assert_eq!(
            compose.reply_target.as_ref().unwrap().message,
            "19:launch@thread.v2/5"
        );
        assert!(app.message_selection.is_none());
        type_text(&mut app, "Ship it 🙂");
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('c'));
        assert_eq!(
            app.compose
                .as_ref()
                .unwrap()
                .reply_target
                .as_ref()
                .unwrap()
                .message,
            "19:launch@thread.v2/5"
        );
        assert_eq!(app.compose.as_ref().unwrap().text, "Ship it 🙂");
        assert!(frame_text(&mut app).contains("REPLY"));
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(app.compose.as_ref().unwrap().reply_target, None);
        assert_eq!(app.compose.as_ref().unwrap().text, "Ship it 🙂");
    }

    #[test]
    fn uncertain_send_and_reauthentication_keep_the_reply_target() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('R'));
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Enter);
        type_text(&mut app, "one copy");
        app.apply(Outcome::Sent {
            chat: "19:launch@thread.v2".into(),
            result: Err(AppError::Unconfirmed("may arrive".into())),
        });
        assert!(matches!(
            app.compose.as_ref().unwrap().stage,
            Stage::Unconfirmed
        ));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('c'));
        assert_eq!(
            app.compose
                .as_ref()
                .unwrap()
                .reply_target
                .as_ref()
                .unwrap()
                .message,
            "19:launch@thread.v2/5"
        );
        app.startup_failed(&AppError::Auth("sign in again".into()));
        assert_eq!(
            app.drafts["19:launch@thread.v2"]
                .reply_target
                .as_ref()
                .unwrap()
                .message,
            "19:launch@thread.v2/5"
        );
        let mut saved = InboxState::default();
        app.preserve_drafts(&mut saved);
        assert_eq!(
            saved.drafts["19:launch@thread.v2"]
                .reply_target
                .as_ref()
                .unwrap()
                .message,
            "19:launch@thread.v2/5"
        );
    }

    #[test]
    fn older_page_transitions_are_id_based_and_cancellation_ignores_stale_outcomes() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('R'));
        for _ in 0..6 {
            press(&mut app, KeyCode::Char('k'));
        }
        let generation = app.selection_generation;
        app.message_selection.as_mut().unwrap().pending_older = Some(generation);
        let older = demo_message(
            "19:launch@thread.v2",
            99,
            &app.now,
            (10_000, "jon", "<p>Older context</p>"),
        );
        app.apply(Outcome::Messages {
            chat: "19:launch@thread.v2".into(),
            older: true,
            selection_generation: Some(generation),
            current_generation: None,
            result: Ok(demo_page(vec![older])),
        });
        assert_eq!(
            app.message_selection.as_ref().map(|s| s.message.as_str()),
            Some("19:launch@thread.v2/99")
        );
        assert_eq!(app.message_selection.as_ref().unwrap().pending_older, None);

        let generation = app.selection_generation;
        app.message_selection.as_mut().unwrap().pending_older = Some(generation);
        app.clear_message_selection();
        let stale = demo_message(
            "19:launch@thread.v2",
            100,
            &app.now,
            (20_000, "jon", "<p>Stale page</p>"),
        );
        app.apply(Outcome::Messages {
            chat: "19:launch@thread.v2".into(),
            older: true,
            selection_generation: Some(generation),
            current_generation: None,
            result: Ok(demo_page(vec![stale])),
        });
        assert!(app.message_selection.is_none());
    }

    #[test]
    fn refresh_does_not_substitute_a_missing_reply_selection() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('R'));
        let replacement = demo_message(
            "19:launch@thread.v2",
            99,
            &app.now,
            (0, "jon", "<p>Replacement</p>"),
        );
        app.apply(Outcome::Messages {
            chat: "19:launch@thread.v2".into(),
            older: false,
            selection_generation: None,
            current_generation: None,
            result: Ok(demo_page(vec![replacement])),
        });
        assert!(app.message_selection.is_none());
        assert!(app.notice.text.contains("no longer available"));
    }

    #[test]
    fn demo_reply_sends_a_reference_to_the_selected_older_message() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('R'));
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Enter);
        type_text(&mut app, "On it 🙂 <3");
        press(&mut app, KeyCode::Enter);
        let sent = &app.threads["19:launch@thread.v2"].items[0];
        assert_eq!(sent["body"]["content"], "On it 🙂 <3");
        let reference: Value =
            serde_json::from_str(sent["attachments"][0]["content"].as_str().unwrap()).unwrap();
        assert_eq!(reference["messageId"], "19:launch@thread.v2/5");
        assert!(app.pending_sends.is_empty());
    }

    #[test]
    fn delivery_acceptance_requires_the_original_quote_as_well_as_client_id() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('R'));
        press(&mut app, KeyCode::Enter);
        let target = app.compose.as_ref().unwrap().reply_target.clone();
        let chat = app.compose.as_ref().unwrap().chat.clone();
        let id = "100000000000000001".to_string();
        app.pending_sends.insert(
            chat.clone(),
            PendingSend {
                id: Some(id.clone()),
                reply_target: target,
            },
        );
        app.compose.as_mut().unwrap().stage = Stage::Unconfirmed;
        app.apply(Outcome::Delivery {
            chat: chat.clone(),
            id: id.clone(),
            result: Ok(json!({"found":true,"delivery_state":"delivered","quote_matches":false})),
        });
        assert!(app.compose.is_some());
        app.apply(Outcome::Delivery {
            chat,
            id,
            result: Ok(json!({"found":true,"delivery_state":"delivered","quote_matches":true})),
        });
        assert!(app.compose.is_none());
        assert!(app.pending_sends.is_empty());
    }

    #[test]
    fn ordinary_compose_has_no_reply_target() {
        let mut app = demo_app();
        app.open_selected();
        press(&mut app, KeyCode::Char('c'));
        assert_eq!(app.compose.as_ref().unwrap().reply_target, None);
    }

    #[test]
    fn quit_confirms_drafts_and_every_cancel_key_keeps_them() {
        let mut app = demo_app();
        assert!(matches!(press(&mut app, KeyCode::Char('q')), Action::Quit));

        press(&mut app, KeyCode::Char('c'));
        type_text(&mut app, "memory only");
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(app.drafts["19:launch@thread.v2"].text, "memory only");
        for cancel in [KeyCode::Char('n'), KeyCode::Esc, KeyCode::Char('x')] {
            assert!(matches!(press(&mut app, KeyCode::Char('q')), Action::None));
            assert!(matches!(
                app.overlay,
                Some(Overlay::ConfirmQuit { chats: 1 })
            ));
            let text = frame_text(&mut app);
            assert!(text.contains("QUIT WITH UNSENT WORK?"), "{text}");
            assert!(text.contains("affect 1 chat"), "{text}");
            assert!(text.contains("Memory-only drafts will be lost"), "{text}");
            assert!(matches!(press(&mut app, cancel), Action::None));
            assert!(app.overlay.is_none());
            assert_eq!(app.drafts["19:launch@thread.v2"].text, "memory only");
        }
        press(&mut app, KeyCode::Char('q'));
        assert!(matches!(press(&mut app, KeyCode::Char('y')), Action::Quit));
        assert_eq!(app.drafts["19:launch@thread.v2"].text, "memory only");
    }

    #[test]
    fn quit_confirmation_counts_unique_chats_and_never_clears_pending_sends() {
        let mut app = demo_app();
        app.drafts.insert(
            "blank".into(),
            Draft {
                text: " \n\t".into(),
                reply_target: None,
            },
        );
        app.drafts.insert(
            "written".into(),
            Draft {
                text: "keep".into(),
                reply_target: None,
            },
        );
        app.drafts.insert(
            "quoted".into(),
            Draft {
                text: String::new(),
                reply_target: Some(ReplyTarget {
                    chat: "quoted".into(),
                    message: "message".into(),
                    sender: "Mina".into(),
                    preview: "launch".into(),
                }),
            },
        );
        for chat in ["written", "pending-only"] {
            app.pending_sends.insert(
                chat.into(),
                PendingSend {
                    id: Some("100000000000000001".into()),
                    reply_target: None,
                },
            );
        }

        press(&mut app, KeyCode::Char('q'));
        assert!(matches!(
            app.overlay,
            Some(Overlay::ConfirmQuit { chats: 3 })
        ));
        let text = frame_text(&mut app);
        assert!(text.contains("affect 3 chats"), "{text}");
        assert!(text.contains("pending sends remain"), "{text}");
        assert!(text.contains("uncertain"), "{text}");
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(app.pending_sends.len(), 2);
        assert!(!app.drafts.contains_key("blank") || app.drafts["blank"].text.trim().is_empty());
        press(&mut app, KeyCode::Char('q'));
        assert!(matches!(press(&mut app, KeyCode::Char('y')), Action::Quit));
        assert_eq!(app.pending_sends.len(), 2);
        assert!(app.drafts.contains_key("written"));
        assert!(app.drafts.contains_key("quoted"));
    }

    #[test]
    fn ctrl_c_closes_any_composer_with_its_draft_and_quote() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('R'));
        press(&mut app, KeyCode::Enter);
        app.paste("Keep 🙂");
        let target = app.compose.as_ref().unwrap().reply_target.clone();
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.compose.is_none());
        let draft = &app.drafts["19:launch@thread.v2"];
        assert_eq!(draft.text, "Keep 🙂");
        assert_eq!(draft.reply_target, target);

        press(&mut app, KeyCode::Char('/'));
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(matches!(
            app.overlay,
            Some(Overlay::ConfirmQuit { chats: 1 })
        ));
        press(&mut app, KeyCode::Esc);
        assert!(app.overlay == Some(Overlay::Filter));
        press(&mut app, KeyCode::Esc);

        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(matches!(
            app.overlay,
            Some(Overlay::ConfirmQuit { chats: 1 })
        ));
        press(&mut app, KeyCode::Esc);
        assert!(app.overlay.is_none());
        press(&mut app, KeyCode::Char('c'));
        app.compose.as_mut().unwrap().stage = Stage::Unconfirmed;
        app.pending_sends.insert(
            "19:launch@thread.v2".into(),
            PendingSend {
                id: Some("100000000000000001".into()),
                reply_target: target.clone(),
            },
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.compose.is_none());
        assert_eq!(app.drafts["19:launch@thread.v2"].reply_target, target);
        assert!(app.pending_sends.contains_key("19:launch@thread.v2"));

        let mut blank = demo_app();
        press(&mut blank, KeyCode::Char('c'));
        blank.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(blank.compose.is_none() && blank.drafts.is_empty());
        let action = blank.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(matches!(action, Action::Quit));
        assert!(blank.overlay.is_none());
    }

    #[test]
    fn enter_sends_the_draft_and_the_message_appears() {
        let mut app = demo_app();
        app.open_selected();
        press(&mut app, KeyCode::Char('c'));
        assert!(app.focus == Focus::Thread);
        // List keys are text while composing.
        type_text(&mut app, "on it q r /");
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        type_text(&mut app, "shipping");
        assert!(app.overlay.is_none());
        let compose = app.compose.as_ref().unwrap();
        assert_eq!(compose.text, "on it q r /\nshipping");
        assert!(frame_text(&mut app).contains("MESSAGE"));

        press(&mut app, KeyCode::Enter);
        assert!(app.compose.is_none());
        assert_eq!(app.notice.text, "Sent.");
        let thread = &app.threads["19:launch@thread.v2"];
        assert_eq!(thread.items.len(), 8);
        assert_eq!(thread.items[0]["body"]["content"], "on it q r /\nshipping");
        assert!(frame_text(&mut app).contains("shipping"));
    }

    #[test]
    fn paste_keeps_multiline_text_in_the_draft_until_enter() {
        let mut app = demo_app();
        app.open_selected();
        app.paste("c accidental commands\n");
        assert!(app.compose.is_none());
        press(&mut app, KeyCode::Char('c'));
        type_text(&mut app, "ab");
        press(&mut app, KeyCode::Left);
        app.paste("é\r\nsecond\rthird\n");
        let compose = app.compose.as_ref().unwrap();
        assert_eq!(compose.text, "aé\nsecond\nthird\nb");
        assert_eq!(&compose.text[..compose.cursor], "aé\nsecond\nthird\n");
        assert_eq!(app.threads["19:launch@thread.v2"].items.len(), 7);
        press(&mut app, KeyCode::Enter);
        assert!(app.compose.is_none());
        assert_eq!(app.threads["19:launch@thread.v2"].items.len(), 8);
    }

    #[test]
    fn composer_moves_and_deletes_whole_graphemes() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Char('c'));
        app.paste("A👍🏽🇵🇱e\u{301}👨‍👩‍👧‍👦<3");
        for expected in [
            "A👍🏽🇵🇱e\u{301}👨‍👩‍👧‍👦<",
            "A👍🏽🇵🇱e\u{301}👨‍👩‍👧‍👦",
            "A👍🏽🇵🇱e\u{301}",
            "A👍🏽🇵🇱",
            "A👍🏽",
            "A",
            "",
        ] {
            press(&mut app, KeyCode::Backspace);
            assert_eq!(app.compose.as_ref().unwrap().text, expected);
        }
        app.paste("🙂👍🏽B");
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Delete);
        assert_eq!(app.compose.as_ref().unwrap().text, "🙂B");
        press(&mut app, KeyCode::Left);
        assert_eq!(app.compose.as_ref().unwrap().cursor, 0);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.compose.as_ref().unwrap().cursor, "🙂".len());
        let (rows, _) = layout_draft("x👨‍👩‍👧‍👦y", 0, 2);
        assert_eq!(rows, ["x", "👨‍👩‍👧‍👦", "y"]);
    }

    #[test]
    fn composer_word_deletion_is_grapheme_safe_and_stays_on_the_line() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Char('c'));
        app.paste("previous\none 👨‍👩‍👧‍👦👍🏽  ");
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(app.compose.as_ref().unwrap().text, "previous\none ");
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        let compose = app.compose.as_ref().unwrap();
        assert_eq!(compose.text, "previous\n");
        assert_eq!(compose.cursor, compose.text.len());
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(app.compose.as_ref().unwrap().text, "previous\n");

        let mut alt = demo_app();
        press(&mut alt, KeyCode::Char('c'));
        alt.paste("A e\u{301}🇵🇱 \t");
        alt.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
        let compose = alt.compose.as_ref().unwrap();
        assert_eq!(compose.text, "A ");
        assert_eq!(compose.cursor, "A ".len());
    }

    #[test]
    fn composer_line_deletion_preserves_unicode_and_newlines() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Char('c'));
        let prefix = "first\nα👨‍👩‍👧‍👦e\u{301} keep ";
        app.paste(&format!("{prefix}🇵🇱 tail\nlast"));
        app.compose.as_mut().unwrap().cursor = prefix.len();

        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        let compose = app.compose.as_ref().unwrap();
        assert_eq!(compose.text, format!("{prefix}\nlast"));
        assert_eq!(compose.cursor, prefix.len());
        assert!(compose.text.is_char_boundary(compose.cursor));

        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        let compose = app.compose.as_ref().unwrap();
        assert_eq!(compose.text, "first\n\nlast");
        assert_eq!(compose.cursor, "first\n".len());
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(app.compose.as_ref().unwrap().text, "first\n\nlast");
    }

    #[test]
    fn discard_requires_confirmation_and_clears_text_and_quote_only_on_yes() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('R'));
        press(&mut app, KeyCode::Enter);
        app.paste("Discard 👨‍👩‍👧‍👦");
        let target = app.compose.as_ref().unwrap().reply_target.clone();
        for cancel in [KeyCode::Char('n'), KeyCode::Esc, KeyCode::Char('q')] {
            app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
            assert!(app.compose.as_ref().unwrap().stage == Stage::ConfirmDiscard);
            let text = frame_text(&mut app);
            assert!(text.contains("DISCARD DRAFT?"), "{text}");
            assert!(text.contains("reply target"), "{text}");
            press(&mut app, cancel);
            let compose = app.compose.as_ref().unwrap();
            assert!(compose.stage == Stage::Editing);
            assert_eq!(compose.text, "Discard 👨‍👩‍👧‍👦");
            assert_eq!(compose.reply_target, target);
        }
        let text = frame_text(&mut app);
        assert!(text.contains("ctrl-x discard…"), "{text}");
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        press(&mut app, KeyCode::Char('y'));
        assert!(app.compose.is_none());
        assert!(!app.drafts.contains_key("19:launch@thread.v2"));
        assert!(app.pending_sends.is_empty());
    }

    #[test]
    fn composer_overflow_indicators_follow_the_cursor_and_keep_reply_send_intact() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('R'));
        press(&mut app, KeyCode::Enter);
        let draft = "r1\nr2\nr3\nr4\nr5\nr6\nr7\nr8";
        app.paste(draft);
        app.compose.as_mut().unwrap().cursor = "r1\nr2\nr3\nr4\nr5\n".len();
        let mut terminal = Terminal::new(TestBackend::new(60, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("↑ 1 more"), "{text}");
        assert!(text.contains("↓ 2 more"), "{text}");
        assert!(text.contains("↪ Mina"), "{text}");
        assert_eq!(app.compose.as_ref().unwrap().text, draft);

        press(&mut app, KeyCode::Home);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(!text.contains("↑ 1 more"), "{text}");
        assert!(text.contains("↓ 3 more"), "{text}");

        press(&mut app, KeyCode::End);
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let text = buffer_text(terminal.backend().buffer());
        assert!(text.contains("↑ 3 more"), "{text}");
        assert!(!text.contains("↓ 3 more"), "{text}");
        press(&mut app, KeyCode::Enter);
        assert!(app.compose.is_none());
        assert_eq!(
            app.threads["19:launch@thread.v2"].items[0]["body"]["content"],
            draft
        );
    }

    #[test]
    fn sending_ignores_extra_keys_and_paste_and_failure_keeps_the_draft() {
        let mut app = demo_app();
        app.open_selected();
        press(&mut app, KeyCode::Char('c'));
        type_text(&mut app, "keep this");
        app.compose.as_mut().unwrap().stage = Stage::Sending;
        for key in [KeyCode::Enter, KeyCode::Char('y'), KeyCode::Esc] {
            press(&mut app, key);
        }
        app.paste("more\n");
        assert_eq!(app.compose.as_ref().unwrap().text, "keep this");
        assert_eq!(app.threads["19:launch@thread.v2"].items.len(), 7);
        app.apply(Outcome::Sent {
            chat: "19:launch@thread.v2".into(),
            result: Err(AppError::Unconfirmed(
                "Check the conversation before sending again".into(),
            )),
        });
        assert!(app.compose.as_ref().unwrap().stage == Stage::Unconfirmed);
        assert_eq!(app.compose.as_ref().unwrap().text, "keep this");
        assert!(app.notice.text.contains("Check the conversation"));
        assert_eq!(app.threads["19:launch@thread.v2"].items.len(), 7);
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('c'));
        assert_eq!(app.compose.as_ref().unwrap().text, "keep this");
    }

    #[test]
    fn uncertain_send_blocks_enter_paste_and_reopening_until_explicit_resend() {
        let mut app = demo_app();
        app.open_selected();
        press(&mut app, KeyCode::Char('c'));
        type_text(&mut app, "one copy");
        let chat = app.compose.as_ref().unwrap().chat.clone();
        let before = app.threads[&chat].items.len();
        app.pending_sends.insert(
            chat.clone(),
            PendingSend {
                id: Some("100000000000000001".into()),
                reply_target: None,
            },
        );
        app.apply(Outcome::Sent {
            chat: chat.clone(),
            result: Err(AppError::Unconfirmed("may arrive".into())),
        });
        for _ in 0..3 {
            press(&mut app, KeyCode::Enter);
        }
        app.paste("another copy\n");
        assert_eq!(app.compose.as_ref().unwrap().text, "one copy");
        assert_eq!(app.threads[&chat].items.len(), before);
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Char('c'));
        assert!(app.compose.as_ref().unwrap().stage == Stage::Unconfirmed);
        press(&mut app, KeyCode::Char('r'));
        assert!(app.compose.as_ref().unwrap().stage == Stage::Unconfirmed);
        assert!(app.notice.text.contains("absence does not prove failure"));
        press(&mut app, KeyCode::Char('s'));
        press(&mut app, KeyCode::Enter); // Enter is not confirmation.
        assert_eq!(app.threads[&chat].items.len(), before);
        press(&mut app, KeyCode::Char('s'));
        press(&mut app, KeyCode::Char('y'));
        assert_eq!(app.threads[&chat].items.len(), before + 1);
        assert!(app.compose.is_none());
        assert!(!app.pending_sends.contains_key(&chat));
    }

    #[test]
    fn delivery_check_uses_original_id_and_queued_success_is_not_labelled_sent() {
        let mut app = demo_app();
        app.open_selected();
        press(&mut app, KeyCode::Char('c'));
        type_text(&mut app, "once");
        let chat = app.compose.as_ref().unwrap().chat.clone();
        let id = "100000000000000001".to_string();
        app.pending_sends.insert(
            chat.clone(),
            PendingSend {
                id: Some(id.clone()),
                reply_target: None,
            },
        );
        app.apply(Outcome::Sent {
            chat: chat.clone(),
            result: Err(AppError::Unconfirmed("uncertain".into())),
        });
        app.apply(Outcome::Delivery {
            chat: chat.clone(),
            id: "100000000000000002".into(),
            result: Ok(json!({"found":true,"delivery_state":"delivered"})),
        });
        assert!(app.compose.is_some());
        app.apply(Outcome::Delivery {
            chat: chat.clone(),
            id: id.clone(),
            result: Ok(json!({"found":true,"delivery_state":"unknown"})),
        });
        assert!(app.compose.as_ref().unwrap().stage == Stage::Unconfirmed);
        assert!(app.notice.text.contains("Found the original message"));
        app.apply(Outcome::Delivery {
            chat: chat.clone(),
            id,
            result: Ok(json!({"found":true,"delivery_state":"delivered"})),
        });
        assert!(app.compose.is_none());
        assert!(app.notice.text.contains("original client message ID"));
        press(&mut app, KeyCode::Char('c'));
        app.apply(Outcome::Sent {
            chat,
            result: Ok(json!({"id":"queued","source":"desktop","status":"Queued"})),
        });
        assert!(app.notice.text.starts_with("Queued in Teams"));
        assert!(!app.notice.text.starts_with("Sent"));
    }

    #[test]
    fn composer_rejects_oversized_drafts_and_alt_enter_inserts_a_line() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Char('c'));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(app.compose.as_ref().unwrap().text, "\n");
        app.paste(&"é".repeat(MAX_BODY));
        press(&mut app, KeyCode::Enter);
        assert!(app.compose.as_ref().unwrap().stage == Stage::Editing);
        assert!(app.notice.text.contains("Too long to send"));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn on_demand_inbox_stays_asleep_on_startup_and_selection_dwell() {
        let mut app = demo_app();
        app.open_selected();
        let selected = app.selected_row().unwrap().id.clone();
        app.threads.retain(|chat, _| chat == &selected);
        let profile = toml::from_str(
            "backend = 'desktop'\ndesktop_client = 'on_demand'\ndesktop_account = 'personal'",
        )
        .unwrap();
        app.source = Source::Live {
            backend: Arc::new(TeamsBackend::BrowserChats(
                "fixture".into(),
                Box::new(profile),
            )),
            profile: "fixture".into(),
            can_send: false,
        };
        app.start();
        assert!(app.notice.text.contains("Press r"));
        app.selected_at = Some(Instant::now() - DWELL);
        app.chats_polled = Instant::now() - DESKTOP_POLL.1;
        app.tick();
        assert!(!app.fetching_chats && app.selected_at.is_some());
        app.apply(Outcome::Messages {
            result: Ok(demo_messages(&selected, &app.now)),
            chat: selected,
            older: false,
            selection_generation: None,
            current_generation: None,
        });
        assert_eq!(
            app.threads.len(),
            1,
            "reading one chat must not prefetch adjacent conversations"
        );
    }

    #[test]
    fn composer_hints_fit_narrow_and_wide_terminals() {
        for width in [50, 100] {
            let mut app = demo_app();
            app.open_selected();
            press(&mut app, KeyCode::Char('c'));
            let mut terminal = Terminal::new(TestBackend::new(width, 28)).unwrap();
            terminal.draw(|frame| app.draw(frame)).unwrap();
            let text = buffer_text(terminal.backend().buffer());
            assert!(text.contains("enter send"), "{text}");
            assert!(text.contains("esc close, keep draft"), "{text}");
            assert!(!text.contains("SEND THIS?"));
        }
    }

    #[test]
    fn drafts_survive_closing_and_blank_ones_are_not_offered() {
        let mut app = demo_app();
        press(&mut app, KeyCode::Char('c'));
        press(&mut app, KeyCode::Char(' '));
        press(&mut app, KeyCode::Enter);
        assert!(app.compose.as_ref().unwrap().stage == Stage::Editing);
        type_text(&mut app, "draft");
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Esc);
        assert!(app.compose.is_none());
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('k'));
        press(&mut app, KeyCode::Char('c'));
        let compose = app.compose.as_ref().unwrap();
        assert_eq!(compose.text, " drat");
        assert_eq!(compose.cursor, compose.text.len());
    }

    #[test]
    fn read_only_profiles_only_explain_how_to_send() {
        let now: Zoned = "2026-10-13T10:15:00+02:00[Europe/Amsterdam]"
            .parse()
            .unwrap();
        let source = Source::Live {
            backend: Arc::new(TeamsBackend::Graph(crate::graph::GraphClient::new(
                "fixture".into(),
            ))),
            profile: "fixture".into(),
            can_send: false,
        };
        let mut app = App::new(source, Theme { color: false }, now.clone());
        app.apply(Outcome::Chats {
            more: false,
            result: Ok(demo_chats(&now)),
        });
        press(&mut app, KeyCode::Char('c'));
        assert!(app.compose.is_none());
        assert!(app.notice.text.contains("read-only"));
        assert!(!frame_text(&mut app).contains("c reply"));
    }

    fn header(app: &mut App, width: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        buffer_text(terminal.backend().buffer())
            .lines()
            .take(2)
            .map(String::from)
            .collect()
    }

    fn live_app(can_send: bool, profile: &str) -> App {
        let now: Zoned = "2026-10-13T10:15:00+02:00[Europe/Amsterdam]"
            .parse()
            .unwrap();
        let source = Source::Live {
            backend: Arc::new(TeamsBackend::Graph(crate::graph::GraphClient::new(
                "fixture".into(),
            ))),
            profile: profile.into(),
            can_send,
        };
        App::new(source, Theme { color: false }, now)
    }

    #[test]
    fn a_chat_without_history_shows_its_latest_message_and_why() {
        let empty = |app: &mut App| {
            let id = app.selected_row().unwrap().id.clone();
            app.threads.insert(
                id,
                Thread {
                    items: Vec::new(),
                    cursor: None,
                    load: Load::Ready,
                    loading_older: false,
                    fetching: false,
                },
            );
            frame_text(app)
        };
        let mut app = demo_app();
        let text = empty(&mut app);
        assert!(
            text.contains("Only the latest message is available."),
            "{text}"
        );
        assert!(text.contains("release candidate is green"), "{text}");
        assert!(!text.contains("No messages in this chat yet."), "{text}");

        let now = app.now.clone();
        let mut app = live_app(false, "work");
        app.source = Source::Live {
            backend: Arc::new(TeamsBackend::Desktop(Box::new(
                crate::desktop::DesktopClient::new(19224).unwrap(),
            ))),
            profile: "work".into(),
            can_send: false,
        };
        app.apply(Outcome::Chats {
            more: false,
            result: Ok(demo_chats(&now)),
        });
        let text = empty(&mut app);
        assert!(text.contains("were found in the Teams cache"), "{text}");
        // The note wraps with the pane rather than being cut off.
        let mut terminal = Terminal::new(TestBackend::new(60, 24)).unwrap();
        app.focus = Focus::Thread;
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let narrow = buffer_text(terminal.backend().buffer());
        assert!(narrow.contains("Latest message:"), "{narrow}");
        assert!(text.contains("release candidate is green"), "{text}");

        // Older pages may still hold messages, so nothing is claimed missing.
        let id = app.selected_row().unwrap().id.clone();
        app.threads.get_mut(&id).unwrap().cursor = Some("older".into());
        let text = frame_text(&mut app);
        assert!(text.contains("No messages in this chat yet."), "{text}");

        // Without a preview there is nothing to show.
        app.chats[0]["lastMessagePreview"] = Value::Null;
        let text = empty(&mut app);
        assert!(text.contains("No messages in this chat yet."), "{text}");
    }

    #[test]
    fn the_header_shows_the_profile_send_mode_freshness_and_counts() {
        let mut app = demo_app();
        let [title, context] = header(&mut app, 100).try_into().unwrap();
        assert!(title.starts_with(" TEAMS   demo "));
        assert!(
            title.ends_with("  ✎ can send"),
            "sample data has no freshness: {title}"
        );
        assert_eq!(context, " 6 chats  ·  2 unread  ·  sample data");

        let mut app = live_app(false, "work");
        let [title, context] = header(&mut app, 100).try_into().unwrap();
        assert!(title.ends_with(" syncing   read-only"), "{title}");
        assert_eq!(context.trim(), "Microsoft Graph");
        app.apply(Outcome::Chats {
            more: false,
            result: Ok(demo_chats(&app.now.clone())),
        });
        app.account = Some("Ari Chen".into());
        let [title, _] = header(&mut app, 100).try_into().unwrap();
        assert!(title.starts_with(" TEAMS   work  ·  Ari Chen "), "{title}");
        assert!(title.ends_with(" ● live   read-only"), "{title}");
    }

    #[test]
    fn narrow_headers_keep_the_send_mode_and_drop_the_rest_in_order() {
        let mut app = live_app(true, "a-rather-long-profile-name-for-work");
        app.apply(Outcome::Chats {
            more: false,
            result: Ok(demo_chats(&app.now.clone())),
        });
        app.account = Some("Someone With A Long Display Name".into());
        let [title, _] = header(&mut app, 110).try_into().unwrap();
        assert!(title.contains("for-work  ·  Someone With"), "{title}");
        let [title, _] = header(&mut app, 100).try_into().unwrap();
        assert!(
            !title.contains("Someone"),
            "the account goes first: {title}"
        );
        assert!(title.contains("for-work "), "{title}");
        let [title, context] = header(&mut app, 50).try_into().unwrap();
        // The one-column right margin is trimmed from the frame text.
        assert_eq!(title.chars().count(), 49, "{title}");
        assert!(title.ends_with("● live   ✎ can send"), "{title}");
        assert!(title.contains("a-rather-long-pro"), "{title}");
        assert!(title.contains('…'), "the profile is shortened: {title}");
        assert_eq!(context, " 6 chats  ·  2 unread  ·  Microsoft Graph");
    }

    #[test]
    fn failed_refreshes_mark_the_chats_stale_until_one_succeeds() {
        let mut app = live_app(false, "work");
        let chats = || Outcome::Chats {
            more: false,
            result: Ok(demo_chats(
                &"2026-10-13T10:15:00+02:00[Europe/Amsterdam]"
                    .parse()
                    .unwrap(),
            )),
        };
        app.apply(chats());
        let at = app
            .synced_at
            .clone()
            .expect("a successful read is recorded");
        assert!(!app.stale);
        app.fetching_chats = true;
        app.apply(Outcome::Chats {
            more: false,
            result: Err(AppError::Api("unavailable".into())),
        });
        assert!(app.stale);
        let [title, _] = header(&mut app, 100).try_into().unwrap();
        assert!(
            title.contains(&format!("stale since {}", at.strftime("%H:%M"))),
            "{title}"
        );
        app.apply(chats());
        assert!(!app.stale);
        let [title, _] = header(&mut app, 100).try_into().unwrap();
        assert!(title.contains("● live"), "{title}");
    }

    #[test]
    fn reloads_keep_older_pages_only_when_the_fresh_page_overlaps() {
        let ids = |items: &[Value]| -> Vec<String> {
            items
                .iter()
                .map(|v| v["id"].as_str().unwrap().to_string())
                .collect()
        };
        let page =
            |names: &[&str]| -> Vec<Value> { names.iter().map(|id| json!({"id": id})).collect() };
        let old = page(&["c", "b", "a"]);
        let (items, cursor) = merge_newest(
            page(&["d", "c"]),
            Some("new".into()),
            old.clone(),
            Some("old".into()),
        );
        assert_eq!(ids(&items), ["d", "c", "b", "a"]);
        assert_eq!(cursor.as_deref(), Some("old"));
        let (items, cursor) =
            merge_newest(page(&["f", "e"]), Some("new".into()), old.clone(), None);
        assert_eq!(ids(&items), ["f", "e"], "no overlap means a possible gap");
        assert_eq!(cursor.as_deref(), Some("new"));
        let (items, cursor) = merge_newest(page(&["d", "c"]), None, old, Some("old".into()));
        assert_eq!(
            ids(&items),
            ["d", "c"],
            "a complete page replaces everything"
        );
        assert!(cursor.is_none());
    }

    #[test]
    fn drafts_wrap_and_track_the_cursor() {
        assert_eq!(layout_draft("", 0, 10), (vec![String::new()], (0, 0)));
        let (rows, at) = layout_draft("abcdef\ngh", 8, 4);
        assert_eq!(rows, ["abcd", "ef", "gh"]);
        assert_eq!(at, (2, 1));
        assert_eq!(layout_draft("abcd", 4, 4).1, (0, 4));
        assert_eq!(layout_draft("ab\n", 3, 4).1, (1, 0));
        let (rows, at) = layout_draft("你好你", "你好".len(), 4);
        assert_eq!(rows, ["你好", "你"]);
        assert_eq!(at, (1, 0));
    }

    #[test]
    fn connection_snapshot_has_a_clear_recovery_action() {
        let frame =
            connection_snapshot(80, 22, "work", true, "Your saved session has expired.").unwrap();
        assert!(frame.contains("SIGN-IN REQUIRED"));
        assert!(frame.contains("Profile: work"));
        assert!(frame.contains("enter / a"));
        assert!(frame.contains("sign in"));
        assert!(frame.contains("q quit"));
    }
}
