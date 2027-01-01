//! App state machine and main run loop.
//!
//! Background work (connect, list, …) is dispatched via tokio tasks that send
//! [`AppEvent`]s back through a channel. The run loop selects over keyboard
//! input, ticks, and these app events.

use std::sync::Arc;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::Frame;
use tokio::sync::{Mutex, mpsc};
use zeroize::Zeroize;

use crate::checkpoint::{Checkpoint, CheckpointKind};
use crate::config::Config;
use crate::error::Result;
use crate::preview;
use crate::session::Session;
use crate::theme::Theme;
use crate::transfer::{Dispatcher, TransferJob, TransferManager};
use crate::transport::{self, RemoteEntry, Transport};
use crate::tui::event::{AppEvent, Event, EventStream};
use crate::tui::state::{
    EditSessionForm, HostKeyChangedInfo, OverwritePending, PaneEntry, PaneState, PendingCancel,
    PendingDelete, PendingHostKey, PostConnectOffer, Viewer,
};
use crate::tui::{TICK_INTERVAL, TuiTerminal};

use crate::transport::CONNECT_TIMEOUT;

/// How long a prompt that opened on its own ignores the keys that answer
/// it: a key already on its way was meant for whatever was there before.
const PROMPT_ARMING_DELAY: std::time::Duration = std::time::Duration::from_millis(750);

/// Which screen is the user currently looking at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Screen {
    SessionSelect,
    /// Modal over SessionSelect: user enters a URL for an ad-hoc session.
    NewSession,
    /// Modal over SessionSelect: edit an existing saved session.
    EditSession,
    /// Modal over SessionSelect: confirm deletion of a saved session.
    ConfirmDeleteSession,
    /// Modal over SessionSelect: user types the password before we connect.
    PasswordPrompt,
    /// Modal over SessionSelect: user types the SSH key passphrase. Reached
    /// when an initial key-auth connect fails with
    /// [`BlinkError::KeyNeedsPassphrase`](crate::error::BlinkError::KeyNeedsPassphrase).
    KeyPassphrasePrompt,
    /// Modal over Main: connect task is in flight.
    Connection,
    Main,
    /// Modal-ish over Main: incremental substring filter on the active pane.
    Search,
    /// Modal over Main: save current state as a session.
    SaveSession,
    /// Modal over Main: a connection that isn't backed by a saved session
    /// just came up — offer to persist it.
    ///
    /// `n` (and `blink connect`) deliberately connect ad-hoc, so nothing is
    /// written to disk. That is easy to mistake for a failed save when the
    /// selector you came from is titled "SAVED SESSIONS", so the offer is
    /// made once, at the point the connection has proven it works.
    OfferSaveSession,
    /// Modal over Main: a previous batch to this session left work
    /// unfinished — offer to resume it.
    OfferResumeCheckpoint,
    /// Modal over Main: rename a remote file or folder.
    Rename,
    /// Modal over Main: create a new remote directory.
    Mkdir,
    /// Modal over Main: confirm deletion of a remote file or folder.
    ConfirmDelete,
    /// Modal over Main: confirm overwriting an existing file (rename / upload).
    ConfirmOverwrite,
    /// Modal over Main: text or image viewer.
    Viewer,
    /// Overlay over [`App::help_return`], which is what it draws behind it
    /// and returns to.
    Help,
    /// Overlay over [`App::quit_return`], likewise.
    ConfirmQuit,
    /// Overlay over Main: confirm cancellation of an in-flight transfer.
    ConfirmCancel,
    /// Overlay over Main: confirm disconnect (aborts in-flight transfers,
    /// closes the transport, returns to the session selector).
    ConfirmDisconnect,
    /// Modal over Connection: server presented an unknown host key.
    /// The user must accept (and optionally save) or reject before the
    /// connection can proceed.
    ConfirmHostKey,
    /// Modal: server's host key does not match the stored one (hard error).
    HostKeyChanged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Local,
    Remote,
    Transfers,
    Log,
}

/// Which page the bottom panel is showing. Updated whenever the user Tabs
/// into one of the bottom panes; sticky while focus is on Local / Remote so
/// the user can keep an eye on whichever they last looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BottomPane {
    Transfers,
    Log,
}

#[derive(Debug, Clone)]
pub struct LogLine {
    pub time: jiff::ZonedDateTime,
    pub level: LogLevel,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Success,
    Warn,
    Error,
}

/// Shared transport: behind a `tokio::Mutex` so background tasks (list, rename,
/// preview, …) can borrow it without contending with the UI loop.
///
/// Long-running work must take this per operation rather than holding it for
/// its whole duration — see [`crate::tui::plan::walk_remote`].
pub(crate) type SharedTransport = Arc<Mutex<Box<dyn Transport>>>;

/// Capacity reserved for a credential typed into a prompt.
///
/// Comfortably longer than any realistic password or key passphrase, so the
/// buffer never has to grow. Growth is the problem: `String::push`
/// reallocating copies the partial secret into a new allocation and frees the
/// old one without wiping it, so fragments outlive every later zeroize.
const CREDENTIAL_CAPACITY: usize = 256;

/// A zeroize-on-drop string buffer, pre-sized so typing into it never
/// reallocates. See [`CREDENTIAL_CAPACITY`].
fn credential_buffer() -> zeroize::Zeroizing<String> {
    zeroize::Zeroizing::new(String::with_capacity(CREDENTIAL_CAPACITY))
}

/// Whether `c` still fits a credential buffer holding `buf` without it
/// growing. Past that, keys are refused rather than let the buffer
/// reallocate: see [`CREDENTIAL_CAPACITY`].
fn fits_credential(buf: &str, c: char) -> bool {
    buf.len() + c.len_utf8() <= CREDENTIAL_CAPACITY
}

/// A checkpoint entry that met a full transfer queue and is waiting for
/// room. See `App::queue_waiting_jobs`.
struct WaitingJob {
    /// Index into the direction's active checkpoint.
    cp_idx: usize,
    /// The batch it belongs to, so `C` can cancel it with the rest.
    batch_id: Option<u64>,
}

/// How a batch's jobs have ended so far. The batch is over when every one
/// of its `total` jobs is counted.
struct BatchTally {
    kind: CheckpointKind,
    total: usize,
    done: usize,
    failed: usize,
    cancelled: usize,
}

/// How one job of a batch ended.
#[derive(Clone, Copy)]
enum BatchOutcome {
    Done,
    Failed,
    Cancelled,
}

/// A remote listing that has been started and not yet reported back.
///
/// Requests to list the same directory while it is in flight set `again`
/// instead of starting another: a batch of uploads completing one after
/// another otherwise queued one listing each behind the browsing
/// connection's lock. See `App::refresh_remote_pane`.
struct RemoteListing {
    path: String,
    /// A refresh was asked for after this listing started, so its result may
    /// already be stale: list once more when it reports back.
    again: bool,
}

pub struct App {
    pub config: Config,
    pub theme: Theme,
    pub screen: Screen,
    pub previous_screen: Screen,
    /// The screen help was opened over. Its own field, not
    /// `previous_screen`: help opens over prompts that return to
    /// `previous_screen`, and overwriting it made them return to themselves.
    pub help_return: Screen,
    /// The screen the quit prompt was opened over, kept apart for the same
    /// reason. Ctrl+C opens the prompt from anywhere.
    pub quit_return: Screen,
    pub active_pane: Pane,

    // Session selector
    pub sessions: Vec<Session>,
    pub session_cursor: usize,
    /// The first session the list showed when last drawn, as
    /// [`crate::tui::state::PaneState::view_offset`] is for a pane: a click
    /// on row `r` means session `session_view_offset + r`.
    pub session_view_offset: std::cell::Cell<usize>,

    // Pending connect — set when transitioning to PasswordPrompt or Connection,
    // cleared when the connect resolves or the user cancels.
    pub pending_session: Option<Session>,
    /// Whether `pending_session` came from a URL rather than a file on disk,
    /// i.e. connecting will not leave anything saved. Set alongside
    /// `pending_session` at every site that populates it, and consumed by the
    /// `Connected` handler to decide whether to offer persistence.
    pending_session_unsaved: bool,
    /// The FTPS certificate fingerprint the user trusted for this
    /// connection only. The connected session holds it, so the connection
    /// and its workers keep requiring that certificate, but saving the
    /// session must leave it out: the user chose not to keep it.
    trust_once_pin: Option<String>,
    /// Questions to ask once the connection is up, in order. Checkpoints
    /// first, then the save offer — see `show_next_offer`.
    pending_offers: std::collections::VecDeque<PostConnectOffer>,
    /// Password as it is being typed.
    ///
    /// `Zeroizing` so the buffer is wiped on drop, and pre-sized via
    /// [`credential_buffer`] so the per-keystroke `push` doesn't reallocate:
    /// a realloc copies the partial password into a fresh allocation and
    /// frees the old one *without* clearing it, leaving fragments on the
    /// heap that no later wipe can reach. Abandon paths call `.zeroize()`
    /// rather than `.clear()`, which would only reset the length.
    pub password_input: zeroize::Zeroizing<String>,

    // SSH key passphrase prompt
    /// Key passphrase as it is being typed. Same handling as
    /// [`Self::password_input`].
    pub passphrase_input: zeroize::Zeroizing<String>,
    pub passphrase_error: Option<String>,
    /// Whether the user has already submitted at least one passphrase for the
    /// current `pending_session`. If true on a re-entry to the prompt, the UI
    /// surfaces "passphrase incorrect, try again" instead of the first-time
    /// message.
    passphrase_attempted: bool,

    // New-session form (URL-style ad-hoc input)
    pub new_session_input: String,
    pub new_session_error: Option<String>,

    // Edit-session form
    pub edit_session_form: Option<EditSessionForm>,
    /// Name of the saved session awaiting delete confirmation.
    pub pending_session_delete: Option<Session>,

    // Save-session form
    pub save_session_input: String,
    pub save_session_error: Option<String>,

    // Search (substring filter on Local or Remote)
    pub search_input: String,
    /// Which pane the active search is filtering. Snapshotted when search
    /// opens so the user can't accidentally retarget by Tabbing — we don't
    /// allow Tab inside search anyway.
    pub search_target: Pane,

    /// Rows of the help modal scrolled past. It can be taller than the
    /// terminal.
    pub help_scroll: usize,

    // Main view
    pub current_session: Option<Session>,
    /// Whether `current_session` is on disk under its name — loaded from
    /// there, or saved since. Saving under a name another session already
    /// has is refused; saving under this session's own name updates it.
    pub(crate) current_session_saved: bool,
    pub transport: Option<SharedTransport>,
    /// The folders this connection's uploads have probed, shared with its
    /// dispatcher: replaced at each connect, so a folder is probed afresh
    /// on a new connection (its permissions may have changed).
    upload_folders: crate::transfer::UploadFolders,
    pub local: PaneState,
    /// The directory the local pane's rows were listed from. A refresh of
    /// that same directory keeps the rows up while it lists, as the remote
    /// pane's does; a new one starts blank.
    local_listed: String,
    pub remote: PaneState,
    pub log: std::collections::VecDeque<LogLine>,
    /// Which page the bottom panel renders. Auto-updated when the user Tabs
    /// into Transfers or Log; otherwise sticky.
    pub bottom_pane: BottomPane,
    /// Cursor within the Transfers pane's rows, running jobs then queued,
    /// when it is focused.
    pub transfer_cursor: usize,
    /// The first job the transfer list showed when last drawn, as
    /// [`PaneState::view_offset`] is for a file pane.
    pub transfer_view_offset: std::cell::Cell<usize>,
    /// Rows the log is scrolled back from its newest, counting each row a
    /// long entry wraps onto. Zero follows new lines as they arrive;
    /// anything else holds the view where it is.
    pub log_scroll: usize,
    /// Cancellation in progress: the user has pressed `c` and is being asked
    /// to confirm. Cleared on confirm/cancel.
    pub pending_cancel: Option<PendingCancel>,

    // Rename form
    /// The new name as the user is typing it. Rendered in the modal, so it
    /// must never be seeded with unsanitized server bytes.
    pub rename_input: String,
    /// The current name, sanitized — this is the "from:" line in the modal.
    pub rename_original: String,
    /// The current name exactly as the server reported it. Never rendered;
    /// this is what the rename addresses on the wire.
    pub rename_source: String,
    pub rename_error: Option<String>,

    // Mkdir form
    pub mkdir_input: String,
    pub mkdir_error: Option<String>,

    // Delete confirmation
    pub pending_delete: Option<PendingDelete>,

    // Overwrite confirmation (shared between rename and upload)
    pub pending_overwrite: Option<OverwritePending>,
    /// Walks' overwrite questions not yet asked, oldest first. See
    /// [`App::open_waiting_prompt`].
    waiting_overwrites: std::collections::VecDeque<OverwritePending>,

    // Async plumbing
    app_event_tx: mpsc::UnboundedSender<AppEvent>,
    app_event_rx: Option<mpsc::UnboundedReceiver<AppEvent>>,

    // Transfer dispatcher integration
    /// Cached for the duration of the connected session so the dispatcher
    /// can open new connections per parallel slot. Cleared on disconnect /
    /// quit / connect failure / user cancel.
    ///
    /// Wrapped in `Zeroizing` so the underlying allocation is wiped when
    /// the field is reassigned to `None` or the `App` is dropped — a
    /// long-lived blink process doesn't keep the credential live on the
    /// heap after the auth window closes.
    pending_password: Option<zeroize::Zeroizing<String>>,
    /// Host keys accepted with "trust once" for the connection being opened
    /// (or the one currently up). Created per connect attempt and handed to
    /// the dispatcher so every worker connection shares the decision instead
    /// of re-prompting. Dropped on disconnect, which is the scope the prompt
    /// promises the user.
    pending_trust: crate::known_hosts::SessionTrust,
    pub transfer_manager: Option<TransferManager>,
    dispatcher: Option<Dispatcher>,

    // Host-key verification
    /// Pending host-key prompt. Set when `AppEvent::HostKeyUnknown` arrives;
    /// cleared when the user accepts or rejects.
    pub pending_host_key: Option<PendingHostKey>,
    /// Set when `AppEvent::HostKeyChanged` arrives; displayed until dismissed.
    pub host_key_changed_info: Option<HostKeyChangedInfo>,

    // Walk checkpointing
    /// The checkpoint being tracked for each direction, at most one per
    /// direction. Written to disk before a batch's first job is queued,
    /// updated as jobs end, removed once nothing in it is left to resume,
    /// so a batch interrupted by a crash can be resumed.
    ///
    /// Keyed by kind rather than held as a single slot: a download batch and
    /// an upload batch can be in flight at once, and a single slot meant the
    /// second one to start silently displaced the first — which stopped being
    /// updated and became unresumable while still running.
    active_checkpoints: std::collections::HashMap<CheckpointKind, Checkpoint>,
    /// Maps dispatcher job-id → the checkpoint entry it corresponds to, as
    /// `(kind, index)`, so the transfer-event handler can mark the right
    /// entry without a linear scan of the plan. Holds only jobs still queued
    /// or running: an entry goes when its job ends.
    checkpoint_job_map: std::collections::HashMap<u64, (CheckpointKind, usize)>,
    /// Checkpoint entries that met a full queue, in the order they are owed,
    /// per direction. Queued as earlier jobs finish — see
    /// `App::queue_waiting_jobs`.
    waiting_jobs: std::collections::HashMap<CheckpointKind, std::collections::VecDeque<WaitingJob>>,
    /// How each running batch's jobs have ended so far, by batch id, for
    /// the line that reports the batch's end. See `App::tally_batch`.
    batch_tallies: std::collections::HashMap<u64, BatchTally>,
    /// The batch of each queued or running job that has one, by job id.
    /// Kept here because the manager drops old finished jobs, and may have
    /// dropped one by the time its event is handled.
    job_batches: std::collections::HashMap<u64, u64>,

    // Viewer
    pub viewer: Option<Viewer>,
    /// Where clickable areas were last drawn. See [`crate::tui::hit`].
    pub(crate) hit: crate::tui::hit::HitMap,
    /// The last left press, for double-click detection. See `mouse.rs`.
    last_click: Option<mouse::LastClick>,
    /// The id the next viewer opened gets. See [`Viewer::id`].
    next_viewer_id: u64,
    /// The viewer's fetch task, aborted when the viewer closes. A remote
    /// fetch holds the browsing connection's lock until it ends, and every
    /// remote action waits on that lock.
    view_task: Option<tokio::task::AbortHandle>,
    /// Which connect attempt is current, moved on by each start and cancel. A
    /// connect's result carries its number, and one from an attempt since
    /// cancelled or replaced is dropped.
    connect_attempt: u64,
    /// The connect task in flight, aborted when the user cancels it or
    /// starts another, so a cancelled connect sends nothing more.
    connect_task: Option<tokio::task::AbortHandle>,
    /// Which connection this is, counting disconnects. Walks and listings
    /// keep their own handle on the transport they started with, so they
    /// outlive a disconnect; their results carry this number, and a result
    /// from an earlier connection is dropped rather than applied to the
    /// current one.
    connection: u64,
    /// When the prompt on screen will take its answer keys, for one that
    /// opened on its own. See [`App::open_waiting_prompt`].
    prompt_ready_at: Option<std::time::Instant>,
    /// Set to true when an image viewer needs its graphics escape sequences
    /// re-emitted (initial open, terminal resize). The run loop emits and
    /// clears this flag after each `terminal.draw`.
    image_needs_redraw: bool,
    /// The remote listing in flight, if any — see `refresh_remote_pane`.
    remote_listing: Option<RemoteListing>,
    /// The last unreadable-entries warning given, as (path, readable,
    /// unreadable), so an unchanged directory isn't warned about on every
    /// refresh. See `App::report_unreadable_entries`.
    unreadable_warned: Option<(String, usize, usize)>,
    /// The same, for the local pane. See `App::report_unreadable_local`.
    local_unreadable_warned: Option<(String, usize, usize)>,
    /// Force a full terminal repaint on the next loop iteration. Used when
    /// closing an image viewer: sixel and kitty graphics live outside
    /// ratatui's cell buffer, so ratatui's diffing renderer doesn't know to
    /// repaint those cells when the modal goes away.
    needs_terminal_clear: bool,

    // Misc
    pub should_quit: bool,
    /// Session to connect to automatically on startup, bypassing the session
    /// selector. Set by `blink open` and `blink connect`; `None` in normal
    /// interactive mode.
    autoconnect: Option<Session>,
    /// Whether [`Self::autoconnect`] was built from a URL (`blink connect`)
    /// rather than loaded from disk (`blink open`).
    autoconnect_unsaved: bool,
    /// Warnings from before the log existed — session files that failed to
    /// load during [`App::new`], a configured theme that fell back — drained
    /// into the log by [`App::run`] once there is somewhere to put them.
    pub(crate) startup_warnings: Vec<String>,
}

mod actions;
mod checkpoint_glue;
mod controls;
mod events;
mod handlers;
mod mouse;
mod panes;
mod transfers;
mod viewer;
pub(crate) use viewer::text_scroll_limit;

impl App {
    pub fn new(config: Config, theme: Theme) -> Self {
        // `new` predates the log, so stash any unreadable session files and
        // let `run` report them once the log exists.
        let (sessions, startup_warnings) = match Session::list_all_detailed() {
            Ok(l) => (
                l.sessions,
                l.skipped
                    .into_iter()
                    .map(|skip| format!("unreadable session {skip}"))
                    .collect(),
            ),
            // Without this the selector just said there were none.
            Err(e) => (Vec::new(), vec![format!("could not list sessions: {e}")]),
        };
        let mut local = PaneState::empty();
        local.path = crate::paths::default_local_dir().display().to_string();
        let (tx, rx) = mpsc::unbounded_channel();

        Self {
            config,
            theme,
            screen: Screen::SessionSelect,
            previous_screen: Screen::SessionSelect,
            help_return: Screen::SessionSelect,
            quit_return: Screen::SessionSelect,
            active_pane: Pane::Local,
            sessions,
            session_cursor: 0,
            session_view_offset: std::cell::Cell::new(0),
            pending_session: None,
            pending_session_unsaved: false,
            trust_once_pin: None,
            pending_offers: std::collections::VecDeque::new(),
            password_input: credential_buffer(),
            passphrase_input: credential_buffer(),
            passphrase_error: None,
            passphrase_attempted: false,
            new_session_input: String::new(),
            new_session_error: None,
            edit_session_form: None,
            pending_session_delete: None,
            save_session_input: String::new(),
            save_session_error: None,
            search_input: String::new(),
            help_scroll: 0,
            search_target: Pane::Local,
            current_session: None,
            current_session_saved: false,
            transport: None,
            upload_folders: Default::default(),
            local,
            local_listed: String::new(),
            remote: PaneState::empty(),
            log: std::collections::VecDeque::new(),
            bottom_pane: BottomPane::Log,
            transfer_cursor: 0,
            transfer_view_offset: std::cell::Cell::new(0),
            log_scroll: 0,
            pending_cancel: None,
            rename_input: String::new(),
            rename_original: String::new(),
            rename_source: String::new(),
            rename_error: None,
            mkdir_input: String::new(),
            mkdir_error: None,
            pending_delete: None,
            pending_overwrite: None,
            app_event_tx: tx,
            app_event_rx: Some(rx),
            pending_password: None,
            pending_trust: crate::known_hosts::SessionTrust::new(),
            transfer_manager: None,
            dispatcher: None,
            pending_host_key: None,
            host_key_changed_info: None,
            active_checkpoints: std::collections::HashMap::new(),
            checkpoint_job_map: std::collections::HashMap::new(),
            waiting_jobs: std::collections::HashMap::new(),
            batch_tallies: std::collections::HashMap::new(),
            job_batches: std::collections::HashMap::new(),
            viewer: None,
            hit: Default::default(),
            last_click: None,
            next_viewer_id: 1,
            connect_attempt: 0,
            connect_task: None,
            view_task: None,
            connection: 0,
            prompt_ready_at: None,
            waiting_overwrites: std::collections::VecDeque::new(),
            image_needs_redraw: false,
            remote_listing: None,
            unreadable_warned: None,
            local_unreadable_warned: None,
            needs_terminal_clear: false,
            should_quit: false,
            autoconnect: None,
            autoconnect_unsaved: false,
            startup_warnings,
        }
    }

    /// Re-read the sessions directory, reporting any file that wouldn't load.
    ///
    /// Every caller that mutates sessions on disk goes through here so an
    /// unreadable file is never silently dropped from the selector.
    fn reload_sessions(&mut self) {
        match Session::list_all_detailed() {
            Ok(listing) => {
                self.sessions = listing.sessions;
                for skip in listing.skipped {
                    self.push_log(LogLevel::Warn, format!("unreadable session {skip}"));
                }
            }
            Err(e) => {
                self.push_log(LogLevel::Error, format!("could not list sessions: {e}"));
            }
        }
    }

    /// Build an `App` that automatically connects to `session` on startup,
    /// skipping the session selector entirely. Used by `blink open` and
    /// `blink connect`.
    ///
    /// `unsaved` marks a session built from a URL (`blink connect`), which
    /// has no file behind it — the connect flow offers to persist those.
    pub fn with_session(config: Config, theme: Theme, session: Session, unsaved: bool) -> Self {
        let mut app = Self::new(config, theme);
        app.autoconnect = Some(session);
        app.autoconnect_unsaved = unsaved;
        app
    }

    pub async fn run(self, terminal: &mut TuiTerminal) -> Result<()> {
        self.run_on(terminal).await
    }

    /// [`Self::run`] on any terminal, so a test can give it one that fails.
    async fn run_on<B>(mut self, terminal: &mut ratatui::Terminal<B>) -> Result<()>
    where
        B: ratatui::backend::Backend,
        crate::error::BlinkError: From<B::Error>,
    {
        let rx = self.app_event_rx.take().expect("rx initialized in new()");
        let mut events = EventStream::new(TICK_INTERVAL, rx);

        self.refresh_local_pane();
        self.push_log(
            LogLevel::Info,
            format!("blink {} — ready", env!("CARGO_PKG_VERSION")),
        );
        let (proto, why) = preview::detect_explained(self.config.terminal.image_preview);
        let proto_label = match proto {
            preview::GraphicsProtocol::Kitty => "kitty",
            preview::GraphicsProtocol::Sixel => "sixel",
            preview::GraphicsProtocol::Iterm2 => "iterm2",
            preview::GraphicsProtocol::None => "none",
        };
        self.push_log(
            LogLevel::Info,
            match why {
                Some(why) => format!("graphics protocol: {proto_label} ({why})"),
                None => format!("graphics protocol: {proto_label}"),
            },
        );
        // Session files that wouldn't parse, and a configured theme that
        // wouldn't load. Reported here rather than left to `tracing` (a sink
        // unless BLINK_LOG_FILE is set) or stderr (hidden behind the
        // alternate screen), where there'd be no clue why.
        for warning in std::mem::take(&mut self.startup_warnings) {
            self.push_log(LogLevel::Warn, warning);
        }
        self.drain_path_notices();

        // Autoconnect: `blink open` / `blink connect` pre-populate this
        // field. We trigger the connect here, after the runtime is live and
        // the event channel is wired, so `start_connect`'s tokio::spawn lands
        // in the right context.
        if let Some(session) = self.autoconnect.take() {
            self.pending_session_unsaved = self.autoconnect_unsaved;
            self.begin_connect(session);
        }

        let ended = self
            .event_loop(terminal, &mut events, crate::tui::stop_signal())
            .await;

        // Cleanup, however the loop ended: a terminal error returned
        // straight past it, and marks the checkpoint debounce held back
        // were lost, their jobs transferred again on resume. Stop the
        // dispatcher loop; in-flight workers are orphaned and run on
        // until the runtime is torn down — we don't await them here. The
        // one thing of theirs that is waited for is a file being replaced
        // on the server, once the terminal is restored: see
        // `tui::finish_replaces`. The cached password is dropped along
        // with self.
        if let Some(d) = self.dispatcher.take() {
            d.shutdown().await;
        }
        self.flush_checkpoints();
        self.pending_password = None;

        ended
    }

    /// Draw, wait for an event, handle it; until quit, `stop`, or the
    /// terminal fails. Its errors are returned for [`Self::run_on`] to clean up
    /// after.
    async fn event_loop<B>(
        &mut self,
        terminal: &mut ratatui::Terminal<B>,
        events: &mut EventStream,
        stop: impl Future<Output = ()>,
    ) -> Result<()>
    where
        B: ratatui::backend::Backend,
        crate::error::BlinkError: From<B::Error>,
    {
        tokio::pin!(stop);
        loop {
            if self.needs_terminal_clear {
                terminal.clear()?;
                self.needs_terminal_clear = false;
            }
            terminal.draw(|f| self.draw(f))?;
            self.after_draw(terminal)?;

            let event = tokio::select! {
                biased;
                // No quit prompt: whoever sent it isn't at the keyboard.
                () = &mut stop => return Ok(()),
                event = events.next() => event?,
            };
            match event {
                Event::Key(k) => self.handle_key(k),
                Event::Mouse(m) => self.handle_mouse(m),
                Event::Paste(text) => self.handle_paste(text),
                Event::App(e) => self.handle_app_event(e),
                Event::Tick => {}
                Event::Resize => {
                    self.image_needs_redraw = true;
                }
            }

            self.after_event();

            if self.should_quit {
                return Ok(());
            }
        }
    }

    /// What every turn of the run loop does after its event, whatever the
    /// event was — a tick at the least, so at least ten times a second.
    fn after_event(&mut self) {
        // A folder made private by whatever that event touched — the
        // first `t` creating `themes/`, say — is said now, not next launch.
        self.drain_path_notices();
        self.close_answerless_prompt();
        self.write_due_checkpoints();
    }

    /// Close a host-key prompt on screen whose connection is gone — its
    /// transfer cancelled, or the prompt timed out — and say so. Answering
    /// it did nothing ("accept and save" saved nothing), and it stayed up
    /// until answered.
    fn close_answerless_prompt(&mut self) {
        if self.screen != Screen::ConfirmHostKey {
            return;
        }
        let Some(prompt) = self.pending_host_key.as_ref() else {
            return;
        };
        if !prompt.decision_tx.as_ref().is_none_or(|tx| tx.is_closed()) {
            return;
        }
        let host = prompt.host.clone();
        self.pending_host_key = None;
        self.screen = self.previous_screen.clone();
        self.push_log(
            LogLevel::Warn,
            format!(
                "closed the prompt about {host}'s key: the connection that asked \
                 is gone (its transfer was cancelled, or the prompt timed out)"
            ),
        );
        // A question that waited behind it opens now. Left for the next key
        // to open, that key first ran as a command on the main view.
        self.open_waiting_prompt();
    }

    /// Move [`crate::paths::take_notices`] into the log: a config folder
    /// found open to other users, and made private. And a background
    /// task's panic, from [`crate::tui::take_background_panics`].
    fn drain_path_notices(&mut self) {
        for note in crate::paths::take_notices() {
            self.push_log(LogLevel::Warn, note);
        }
        for panic in crate::tui::take_background_panics() {
            self.push_log(LogLevel::Error, panic);
        }
    }

    fn draw(&self, f: &mut Frame) {
        self.hit.clear();
        self.draw_screen(f, &self.screen);
    }

    /// Draw `screen`, and under a modal, what it was opened over.
    ///
    /// Help and the quit prompt draw the screen they return to, which can be
    /// any other: neither can be opened over itself, nor help over the quit
    /// prompt, so this always ends.
    fn draw_screen(&self, f: &mut Frame, screen: &Screen) {
        match screen {
            Screen::SessionSelect => crate::tui::views::session_select::render(f, self),
            Screen::NewSession => {
                crate::tui::views::session_select::render(f, self);
                crate::tui::views::new_session::render(f, self);
            }
            Screen::EditSession => {
                crate::tui::views::session_select::render(f, self);
                crate::tui::views::edit_session::render(f, self);
            }
            Screen::ConfirmDeleteSession => {
                crate::tui::views::session_select::render(f, self);
                crate::tui::views::confirm_delete_session::render(f, self);
            }
            Screen::PasswordPrompt => {
                crate::tui::views::session_select::render(f, self);
                crate::tui::views::password_prompt::render(f, self);
            }
            Screen::KeyPassphrasePrompt => {
                crate::tui::views::session_select::render(f, self);
                crate::tui::views::key_passphrase_prompt::render(f, self);
            }
            Screen::Connection => {
                crate::tui::views::main::render(f, self);
                crate::tui::views::connection::render(f, self);
            }
            Screen::Main => crate::tui::views::main::render(f, self),
            Screen::Search => {
                crate::tui::views::main::render(f, self);
                crate::tui::views::search::render(f, self);
            }
            Screen::SaveSession => {
                crate::tui::views::main::render(f, self);
                crate::tui::views::save_session::render(f, self);
            }
            Screen::OfferSaveSession => {
                crate::tui::views::main::render(f, self);
                crate::tui::views::offer_save_session::render(f, self);
            }
            Screen::OfferResumeCheckpoint => {
                crate::tui::views::main::render(f, self);
                crate::tui::views::offer_resume_checkpoint::render(f, self);
            }
            Screen::Rename => {
                crate::tui::views::main::render(f, self);
                crate::tui::views::rename::render(f, self);
            }
            Screen::Mkdir => {
                crate::tui::views::main::render(f, self);
                crate::tui::views::mkdir::render(f, self);
            }
            Screen::ConfirmDelete => {
                crate::tui::views::main::render(f, self);
                crate::tui::views::confirm_delete::render(f, self);
            }
            Screen::ConfirmOverwrite => {
                crate::tui::views::main::render(f, self);
                crate::tui::views::confirm_overwrite::render(f, self);
            }
            Screen::Viewer => {
                crate::tui::views::main::render(f, self);
                crate::tui::views::viewer::render(f, self);
            }
            Screen::ConfirmCancel => {
                crate::tui::views::main::render(f, self);
                crate::tui::views::confirm_cancel::render(f, self);
            }
            Screen::ConfirmDisconnect => {
                crate::tui::views::main::render(f, self);
                crate::tui::views::confirm_disconnect::render(f, self);
            }
            Screen::ConfirmHostKey => {
                // A transfer worker can raise this prompt while a session is
                // up. Drawing the selector behind it then reads as though the
                // connection had been dropped; draw whatever the prompt
                // actually interrupted.
                if self.transport.is_some() {
                    crate::tui::views::main::render(f, self);
                } else {
                    crate::tui::views::session_select::render(f, self);
                }
                crate::tui::views::confirm_host_key::render(f, self);
            }
            Screen::HostKeyChanged => {
                // Same reasoning as ConfirmHostKey: a worker can raise this
                // mid-session, and the connection is still up while the
                // warning is on screen — dismissing it is what tears the
                // session down. Draw what is actually behind the modal.
                if self.transport.is_some() {
                    crate::tui::views::main::render(f, self);
                } else {
                    crate::tui::views::session_select::render(f, self);
                }
                crate::tui::views::host_key_changed::render(f, self);
            }
            Screen::Help => {
                self.draw_screen(f, &self.help_return);
                crate::tui::views::help::render(f, self);
            }
            Screen::ConfirmQuit => {
                self.draw_screen(f, &self.quit_return);
                crate::tui::views::confirm_quit::render(f, self);
            }
        }
    }

    // -------------------------------------------------------------------
    // Key handling
    // -------------------------------------------------------------------

    fn handle_key(&mut self, key: KeyEvent) {
        self.dispatch_key(key);
        // The key may have left a screen a waiting prompt held off for.
        self.open_waiting_prompt();
    }

    fn dispatch_key(&mut self, key: KeyEvent) {
        // A key between two clicks breaks the pair: what the second click
        // lands on may no longer be what the first one did.
        self.last_click = None;
        // Ctrl+C quits from anywhere, through the quit prompt like `q`, and
        // pressed again on that prompt, at once.
        if key.code == KeyCode::Char('c') && is_ctrl_chord(key.modifiers) {
            if self.screen == Screen::ConfirmQuit {
                self.should_quit = true;
                return;
            }
            // The viewer closes first: an image it drew sits outside
            // ratatui's buffer, on top of anything drawn over it.
            if self.screen == Screen::Viewer {
                self.close_viewer();
            }
            self.request_quit(self.screen.clone());
            return;
        }
        // '?' opens help, except where it is typed as text, where it would
        // be skipped past unread, and over the quit prompt, which help would
        // then have to draw beneath itself.
        if key.code == KeyCode::Char('?')
            && !matches!(
                self.screen,
                Screen::Help
                    | Screen::ConfirmQuit
                    | Screen::PasswordPrompt
                    | Screen::KeyPassphrasePrompt
                    | Screen::NewSession
                    | Screen::EditSession
                    | Screen::SaveSession
                    | Screen::Search
                    | Screen::Rename
                    | Screen::Mkdir
                    | Screen::Viewer
                    | Screen::ConfirmHostKey
                    | Screen::HostKeyChanged
            )
        {
            self.help_return = self.screen.clone();
            self.screen = Screen::Help;
            self.help_scroll = 0;
            return;
        }

        match self.screen {
            Screen::Help => self.handle_help(key),
            Screen::ConfirmQuit => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.should_quit = true;
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.screen = self.quit_return.clone();
                }
                _ => {}
            },
            Screen::ConfirmCancel => self.handle_confirm_cancel(key),
            Screen::ConfirmDisconnect => self.handle_confirm_disconnect(key),
            Screen::ConfirmHostKey => self.handle_confirm_host_key(key),
            Screen::HostKeyChanged => {
                // Only explicit dismiss keys close this screen — `any key
                // dismisses` lets a fast typist hammer past the MITM warning
                // before they've read it. Make them stop and acknowledge.
                if self.prompt_arming() {
                    return;
                }
                match key.code {
                    KeyCode::Enter | KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => {
                        self.host_key_changed_info = None;
                        // Every connection a session opens runs the host-key
                        // check, so a transfer worker can raise this while the
                        // user is connected. Returning to the selector while
                        // the transport and dispatcher kept running left the
                        // next connect to reassign `self.dispatcher` and
                        // orphan the old loop — and left a session up whose
                        // peer just failed to prove its identity. Tear it
                        // down; `disconnect` lands on the selector itself.
                        if self.transport.is_some() {
                            self.disconnect();
                        } else {
                            // Raised during the initial connect: nothing was
                            // established, so there is nothing to tear down
                            // and nothing to report as a disconnect. The
                            // attempt is over, though, as on Esc.
                            self.cancel_connect();
                            self.pending_session = None;
                            self.screen = Screen::SessionSelect;
                        }
                    }
                    _ => {}
                }
            }
            Screen::SessionSelect => self.handle_session_select(key),
            Screen::NewSession => self.handle_new_session(key),
            Screen::EditSession => self.handle_edit_session(key),
            Screen::ConfirmDeleteSession => self.handle_confirm_delete_session(key),
            Screen::PasswordPrompt => self.handle_password_prompt(key),
            Screen::KeyPassphrasePrompt => self.handle_key_passphrase_prompt(key),
            Screen::Connection => {
                if key.code == KeyCode::Esc {
                    self.cancel_connect();
                    self.pending_session = None;
                    self.pending_password = None;
                    // The next connect's passphrase hasn't been tried.
                    self.passphrase_attempted = false;
                    self.screen = Screen::SessionSelect;
                    self.push_log(LogLevel::Info, "connect cancelled".into());
                }
            }
            Screen::Main => self.handle_main(key),
            Screen::Search => self.handle_search(key),
            Screen::SaveSession => self.handle_save_session(key),
            Screen::OfferSaveSession => self.handle_offer_save_session(key),
            Screen::OfferResumeCheckpoint => self.handle_offer_resume_checkpoint(key),
            Screen::Rename => self.handle_rename(key),
            Screen::Mkdir => self.handle_mkdir(key),
            Screen::ConfirmDelete => self.handle_confirm_delete(key),
            Screen::ConfirmOverwrite => self.handle_confirm_overwrite(key),
            Screen::Viewer => self.handle_viewer(key),
        }
    }

    // -------------------------------------------------------------------
    // Prompts that open on their own
    // -------------------------------------------------------------------

    /// Open a prompt that background work raised, if the user is somewhere
    /// it can open without taking their keystrokes.
    ///
    /// A worker's host-key prompt and a walk's overwrite question arrive
    /// whenever that work gets there, and both answer on single letters. One
    /// opening over a form took the next letter typed as its answer — the
    /// `y` of a rename to `yearly.csv` overwrote every conflict — and threw
    /// the form away. Over the viewer or help it became their return
    /// screen, stranding the user there. So they wait for a screen where
    /// nothing is being typed, and on opening ignore their keys for
    /// [`PROMPT_ARMING_DELAY`], for a key already on its way.
    ///
    /// The host-key prompt goes first: a connection is blocked on it.
    pub(super) fn open_waiting_prompt(&mut self) {
        // A changed host key first of all: dismissing it ends the session.
        if self.host_key_changed_info.is_some()
            && matches!(
                self.screen,
                Screen::Main | Screen::Connection | Screen::SessionSelect
            )
        {
            self.screen = Screen::HostKeyChanged;
            self.prompt_ready_at = Some(Instant::now() + PROMPT_ARMING_DELAY);
            return;
        }
        if let Some(prompt) = self.pending_host_key.as_ref()
            && self.screen != Screen::ConfirmHostKey
            && matches!(
                self.screen,
                Screen::Main | Screen::Connection | Screen::SessionSelect
            )
        {
            // The connection gave up waiting (`HOST_KEY_DECISION_TIMEOUT`)
            // or went away: there is nothing left to answer.
            if prompt.decision_tx.as_ref().is_none_or(|tx| tx.is_closed()) {
                let host = prompt.host.clone();
                self.pending_host_key = None;
                self.push_log(
                    LogLevel::Warn,
                    format!("the host-key prompt for {host} expired while it waited"),
                );
            } else {
                self.previous_screen = self.screen.clone();
                self.screen = Screen::ConfirmHostKey;
                self.prompt_ready_at = Some(Instant::now() + PROMPT_ARMING_DELAY);
                return;
            }
        }
        if self.screen == Screen::Main
            && self.pending_overwrite.is_none()
            && let Some(next) = self.waiting_overwrites.pop_front()
        {
            self.pending_overwrite = Some(next);
            self.screen = Screen::ConfirmOverwrite;
            self.prompt_ready_at = Some(Instant::now() + PROMPT_ARMING_DELAY);
        }
    }

    /// Whether the prompt on screen opened on its own too recently to take
    /// a key as its answer.
    pub(super) fn prompt_arming(&self) -> bool {
        self.prompt_ready_at.is_some_and(|t| Instant::now() < t)
    }

    // -------------------------------------------------------------------
    // Disconnect (return to the session selector)
    // -------------------------------------------------------------------

    /// Tear down the connected session and return to the selector.
    ///
    /// Steps:
    ///   1. Cancel every transfer, running and queued.
    ///   2. Shut the dispatcher down in a detached task.
    ///   3. Close the browsing connection, in another, and retire its number.
    ///   4. Write the checkpoints out, then clear everything scoped to the
    ///      connection: password, transfer manager, session, remote pane.
    ///   5. Focus the local pane (the remote one has nothing to show until
    ///      the user reconnects) and refresh the saved-sessions list: the user
    ///      may have edited or deleted sessions while connected.
    fn disconnect(&mut self) {
        // 1. Cancel what's running and queued, as the confirmation said it
        //    would. Shutting the dispatcher down only stops new jobs from
        //    starting; running workers hold their own connections and would
        //    carry on. Their checkpoint entries stay `in_progress` or
        //    `pending` on disk (the in-memory checkpoints are dropped below
        //    without seeing the cancellations), so the next connect offers to
        //    resume them, and the `Cancelled` events this raises arrive tagged
        //    with the connection number this disconnect retires.
        if let Some(m) = &self.transfer_manager {
            m.cancel_all();
        }
        // 2. Dispatcher: shut down off-thread so we don't block the UI loop.
        if let Some(d) = self.dispatcher.take() {
            tokio::spawn(async move {
                d.shutdown().await;
            });
        }

        // 3. Close the browsing connection off-thread, for the same reason.
        //    The deadline covers the wait for whatever is still using it.
        if let Some(t) = self.transport.take() {
            tokio::spawn(async move {
                let _ = tokio::time::timeout(crate::transfer::dispatcher::CLOSE_TIMEOUT, async {
                    t.lock().await.close().await
                })
                .await;
            });
        }
        // Anything still running on it reports under the old number.
        self.connection += 1;

        let label = self
            .current_session
            .as_ref()
            .map(Session::target)
            .unwrap_or_else(|| "session".to_string());

        // 4. Clear connection-scoped state.
        // Checkpoint bookkeeping is scoped to the connection that created
        // it. The next connection gets a fresh TransferManager whose job
        // ids restart at 1, so a surviving map would alias new jobs onto
        // old checkpoint entries — and a surviving checkpoint would make
        // `resume_walk` refuse a resume the user was just offered. Queued
        // offers are the same class of leftover: `Connected` assigns
        // `pending_offers` wholesale, so leaving a stale queue here is
        // harmless today, but clearing it removes the coupling on that
        // assignment always happening.
        self.flush_checkpoints();
        self.active_checkpoints.clear();
        self.checkpoint_job_map.clear();
        // Their entries stay `pending` on disk, so the next connect offers to
        // resume them with the rest of their batch.
        self.waiting_jobs.clear();
        // Their batches end unreported: the disconnect itself said so.
        self.batch_tallies.clear();
        self.job_batches.clear();
        self.pending_offers.clear();
        self.trust_once_pin = None;
        self.transfer_manager = None;
        // Back to the default theme, if the session had its own.
        if self
            .current_session
            .as_ref()
            .is_some_and(|s| s.theme.is_some())
        {
            match Theme::load(&self.config.general.theme) {
                Ok(theme) => self.theme = theme,
                Err(e) => self.push_log(
                    LogLevel::Warn,
                    format!("theme {} failed to load: {e}", self.config.general.theme),
                ),
            }
        }
        self.current_session = None;
        self.current_session_saved = false;
        // A viewer left open behind a prompt, its image still drawn.
        self.drop_viewer();
        self.pending_password = None;
        // Same class of leftover: a host-key prompt or "changed" modal
        // belongs to the connection attempt that raised it, not to whatever
        // connects next. Clearing `pending_host_key` here drops its
        // `PendingHostKey`, whose `Drop` answers the still-pending one-shot
        // with `Reject` — deliberately: the connection it was guarding is
        // being torn down right now, so the connect task waiting on that
        // decision should unwind rather than block forever.
        self.pending_host_key = None;
        self.host_key_changed_info = None;
        // Forget any "trust once" acceptance — it was scoped to the
        // connection we just tore down.
        self.pending_trust = crate::known_hosts::SessionTrust::new();
        self.pending_cancel = None;
        self.pending_overwrite = None;
        self.waiting_overwrites.clear();
        self.prompt_ready_at = None;
        self.pending_delete = None;
        self.transfer_cursor = 0;
        self.transfer_view_offset.set(0);
        self.bottom_pane = BottomPane::Log;
        self.remote = PaneState::empty();
        self.remote_listing = None;
        self.unreadable_warned = None;

        // 5. Reset local pane focus and refresh the sessions list.
        self.active_pane = Pane::Local;
        self.reload_sessions();
        if self.session_cursor >= self.sessions.len().max(1) {
            self.session_cursor = self.sessions.len().saturating_sub(1);
        }

        self.screen = Screen::SessionSelect;
        self.push_log(LogLevel::Info, format!("disconnected from {label}"));
    }

    // -------------------------------------------------------------------
    // Connect lifecycle
    // -------------------------------------------------------------------

    /// Start connecting to `session`: ask for its password first if it
    /// needs one, otherwise connect now. An anonymous FTP or FTPS login
    /// needs none — blink sends `anonymous@`, so a password typed in was
    /// asked for and then ignored.
    pub(super) fn begin_connect(&mut self, session: Session) {
        if session.needs_password() {
            // Whatever attempt came before is over, however it was left:
            // its result must not find this session pending and be taken
            // for it while the password prompt is up. (`start_connect`
            // sees to the same below.)
            self.cancel_connect();
            self.pending_session = Some(session);
            self.password_input.zeroize();
            self.screen = Screen::PasswordPrompt;
        } else {
            self.pending_session = Some(session.clone());
            self.pending_password = None;
            self.start_connect(session, None);
        }
    }

    /// Stop the connect in flight, if any: it sends no more results, and a
    /// host-key prompt it had open finds its answer channel closed.
    ///
    /// A result it had already sent may be queued behind the key that
    /// cancelled it, where aborting the task can't reach. So the attempt
    /// number moves on as well, and that result is stale to whatever
    /// session is pending when it is read.
    pub(super) fn cancel_connect(&mut self) {
        if let Some(task) = self.connect_task.take() {
            task.abort();
        }
        self.connect_attempt += 1;
    }

    /// Spawn a connect task. The result lands as `AppEvent::Connected` /
    /// `AppEvent::ConnectFailed` / `AppEvent::ConnectKeyNeedsPassphrase`,
    /// numbered with this attempt, and is processed by
    /// [`Self::handle_app_event`]. One still in flight is stopped first.
    fn start_connect(&mut self, session: Session, password: Option<zeroize::Zeroizing<String>>) {
        // Which also moves the attempt number on, to this attempt's.
        self.cancel_connect();
        let attempt = self.connect_attempt;
        self.push_log(
            LogLevel::Info,
            format!(
                "connecting to {} via {}…",
                session.target(),
                session.protocol.as_str()
            ),
        );
        self.screen = Screen::Connection;
        // Clone the app event sender so the transport's host-key handler can
        // send HostKeyUnknown / HostKeyChanged events back to the TUI.
        let tx = self.app_event_tx.clone();
        let tx_for_transport = self.app_event_tx.clone();
        // A fresh store per attempt: an accept-once from a previous session
        // must not silently carry into a new one.
        self.pending_trust = crate::known_hosts::SessionTrust::new();
        let trust = self.pending_trust.clone();
        let task = tokio::spawn(async move {
            // Borrow as &str just for the duration of the connect; the
            // Zeroizing<String> is moved into this task and zeroes on drop
            // when the future returns.
            let pw_borrow = password.as_ref().map(|p| p.as_str());
            // The deadline bounds the server, not the user: it stops while
            // the host-key prompt is open. See `within_deadline_excluding_waits`.
            let (user_wait, waiting) = transport::UserWait::new();
            let result = match transport::within_deadline_excluding_waits(
                CONNECT_TIMEOUT,
                waiting,
                transport::open(&session, pw_borrow, tx_for_transport, trust, user_wait),
            )
            .await
            {
                Some(r) => r,
                None => Err(crate::error::BlinkError::connect("connection timed out")),
            };
            let event = match result {
                Ok(connected) => AppEvent::Connected { attempt, connected },
                Err(crate::error::BlinkError::KeyNeedsPassphrase) => {
                    AppEvent::ConnectKeyNeedsPassphrase { attempt }
                }
                Err(e) => AppEvent::ConnectFailed {
                    attempt,
                    error: e.to_string(),
                },
            };
            let _ = tx.send(event);
        });
        self.connect_task = Some(task.abort_handle());
    }

    // -------------------------------------------------------------------
    // Logging
    // -------------------------------------------------------------------

    /// Append a line to the log pane.
    ///
    /// The message is sanitized here, at the one funnel every log line goes
    /// through, rather than at each of the ~20 call sites. Most of them
    /// interpolate a remote path or filename, and those now carry the
    /// server's own bytes verbatim (see [`crate::transport::RemoteEntry`]) —
    /// so without this a listing could inject escape sequences into the log
    /// pane. Sanitizing centrally means a new call site cannot forget.
    pub fn push_log(&mut self, level: LogLevel, message: String) {
        let message = crate::error::sanitize(message);
        // Scrolled back, the view stays on the lines it shows: it moves back
        // by every row the new entry wraps onto.
        let added = if self.log_scroll > 0 {
            self.log_entry_rows(&message)
        } else {
            0
        };
        self.log.push_back(LogLine {
            time: jiff::ZonedDateTime::now(),
            level,
            message,
        });
        // VecDeque pop_front is O(1); the old Vec drain(0..n) shifted every
        // remaining element down by N on every overflow.
        while self.log.len() > 500 {
            self.log.pop_front();
        }
        if added > 0 {
            self.log_scroll =
                (self.log_scroll + added).min(self.log_total_rows().saturating_sub(1));
        }
    }

    /// Scroll the log `delta` rows back (negative: toward the newest),
    /// stopping with its first line at the top of the pane as last drawn.
    pub(super) fn log_scroll_by(&mut self, delta: isize) {
        let max = self.log_total_rows().saturating_sub(self.log_rows());
        self.log_scroll = self.log_scroll.saturating_add_signed(delta).min(max);
    }

    /// Columns the log pane had when last drawn. Before then, wide enough
    /// that every entry is one row.
    fn log_width(&self) -> usize {
        self.hit
            .get()
            .log_body
            .map_or(usize::MAX, |r| usize::from(r.width))
    }

    /// Rows `message` wraps onto in the log pane, as the pane draws it.
    fn log_entry_rows(&self, message: &str) -> usize {
        crate::tui::widgets::log_message_rows(message, self.log_width()).len()
    }

    /// Rows the whole log wraps onto.
    fn log_total_rows(&self) -> usize {
        self.log
            .iter()
            .map(|e| self.log_entry_rows(&e.message))
            .sum()
    }

    /// Rows of log the pane showed when last drawn; one before then.
    pub(super) fn log_rows(&self) -> usize {
        self.hit
            .get()
            .log_body
            .map_or(1, |r| usize::from(r.height).max(1))
    }

    /// Show the next post-connect offer, or fall through to the main view.
    ///
    /// The offer stays at the front of the queue while it is displayed and
    /// is popped by whichever handler answers it.
    ///
    /// An offer opens on its own, as a connect comes up or as the one
    /// before is answered, so it ignores keys for [`PROMPT_ARMING_DELAY`]
    /// as the other such prompts do. Without that, a key typed as the
    /// connection came up, or a held or double-tapped `d`, answered it:
    /// and `d` on the resume offer deletes the batch's partial files.
    pub(super) fn show_next_offer(&mut self) {
        self.screen = match self.pending_offers.front() {
            Some(PostConnectOffer::ResumeCheckpoint(_)) => Screen::OfferResumeCheckpoint,
            Some(PostConnectOffer::SaveSession) => Screen::OfferSaveSession,
            None => Screen::Main,
        };
        if self.screen != Screen::Main {
            self.prompt_ready_at = Some(Instant::now() + PROMPT_ARMING_DELAY);
        }
    }

    /// The offer currently being shown, if any. Used by its renderer.
    pub(crate) fn pending_offers_front(&self) -> Option<&PostConnectOffer> {
        self.pending_offers.front()
    }

    fn handle_help(&mut self, key: KeyEvent) {
        let page = self
            .hit
            .get()
            .help_body
            .map_or(1, |r| usize::from(r.height).max(1));
        match key.code {
            KeyCode::Char('?') | KeyCode::Esc => self.screen = self.help_return.clone(),
            KeyCode::Up | KeyCode::Char('k') => self.help_scroll_by(-1),
            KeyCode::Down | KeyCode::Char('j') => self.help_scroll_by(1),
            KeyCode::PageUp => self.help_scroll_by(-(page as isize)),
            KeyCode::PageDown => self.help_scroll_by(page as isize),
            KeyCode::Home | KeyCode::Char('g') => self.help_scroll = 0,
            KeyCode::End | KeyCode::Char('G') => {
                self.help_scroll = crate::tui::views::help::max_scroll(self);
            }
            _ => {}
        }
    }

    /// Scroll help by `delta` rows, stopping at either end.
    pub(super) fn help_scroll_by(&mut self, delta: isize) {
        let max = crate::tui::views::help::max_scroll(self);
        self.help_scroll = self.help_scroll.saturating_add_signed(delta).min(max);
    }
}

/// Whether `m` makes a key a Ctrl or an Alt chord — one the letter
/// shortcuts and the text fields leave alone.
///
/// Ctrl and Alt together is not one: Windows reports AltGr that way, and
/// AltGr is how many keyboard layouts type `@`, `\\`, `{` and the like.
pub(super) fn is_chord(m: crossterm::event::KeyModifiers) -> bool {
    use crossterm::event::KeyModifiers;
    m.contains(KeyModifiers::CONTROL) != m.contains(KeyModifiers::ALT)
}

/// Whether `m` is Ctrl without Alt.
fn is_ctrl_chord(m: crossterm::event::KeyModifiers) -> bool {
    use crossterm::event::KeyModifiers;
    m.contains(KeyModifiers::CONTROL) && !m.contains(KeyModifiers::ALT)
}

/// Build the visible entries for the remote pane, prepending `..` unless the
/// path is already root.
fn build_remote_pane_entries(remote_entries: &[RemoteEntry], path: &str) -> Vec<PaneEntry> {
    let entries: Vec<PaneEntry> = remote_entries
        .iter()
        .map(|e| PaneEntry {
            is_link: e.kind == crate::transport::EntryKind::Symlink,
            ..PaneEntry::new(e.raw_name.clone(), e.is_dir(), e.size)
        })
        .collect();
    panes::arrange_rows(entries, path != "/")
}

/// Pull a short display name from a TransferJob — the basename of its remote
/// path, falling back to the local file name if the remote is empty.
///
/// Shared with the transfers pane renderer, which had a byte-identical copy
/// of this. Both needed the same sanitize fix when remote paths started
/// carrying the server's own bytes; had only one been found, half the UI
/// would still be rendering escape sequences from a listing.
pub(crate) fn name_for_job(job: &TransferJob) -> String {
    let from_remote = crate::transport::remote_name(&job.remote_path);
    let raw = if !from_remote.is_empty() {
        from_remote.to_string()
    } else {
        job.local_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| job.remote_path.clone())
    };
    // Server-controlled, and this ends up rendered in the cancel modal.
    crate::error::sanitize(raw)
}

/// Resolve a session's `local_dir` override into a usable filesystem path.
///
/// - `~` and `~/...` expand against the user's home directory
/// - The resolved path is checked for existence and dir-ness; missing or
///   non-directory paths return `None` so the caller can fall back / warn
///
/// Doesn't try to handle `~user/...` (different user's home) — that's a
/// shell convenience the path-resolution crate ecosystem doesn't agree on,
/// and not worth dragging in a dep for.
fn resolve_local_dir(raw: &std::path::Path) -> Option<std::path::PathBuf> {
    let raw_str = raw.to_string_lossy();
    let expanded = if let Some(rest) = raw_str.strip_prefix("~/") {
        let home = directories::UserDirs::new()?.home_dir().to_path_buf();
        home.join(rest)
    } else if raw_str == "~" {
        directories::UserDirs::new()?.home_dir().to_path_buf()
    } else {
        raw.to_path_buf()
    };
    if expanded.is_dir() {
        Some(expanded)
    } else {
        None
    }
}

#[cfg(test)]
pub(super) mod tests_support {
    use super::*;
    use crate::tui::state::PaneEntry;

    /// An app on the main view, local pane `/l` holding `n` files.
    pub(crate) fn app_on_main(n: usize) -> App {
        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        a.screen = Screen::Main;
        a.local.path = "/l".into();
        a.local.set_entries(
            (0..n)
                .map(|i| PaneEntry::new(format!("file{i:03}"), false, 1))
                .collect(),
        );
        a
    }

    /// Draw `a` into a 100x30 test terminal, filling its hit map, and hand
    /// back what was drawn.
    pub(crate) fn draw(a: &App) -> ratatui::buffer::Buffer {
        draw_sized(a, 100, 30)
    }

    /// Press `code`, unmodified, as the run loop hands a key over.
    pub(crate) fn press_key(a: &mut App, code: crossterm::event::KeyCode) {
        a.handle_key(crossterm::event::KeyEvent::new(
            code,
            crossterm::event::KeyModifiers::NONE,
        ));
    }

    /// [`draw`] into a terminal of the given size.
    pub(crate) fn draw_sized(a: &App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut t = ratatui::Terminal::new(backend).unwrap();
        t.draw(|f| a.draw(f)).unwrap();
        t.backend().buffer().clone()
    }

    /// Put `offer` at the back of the post-connect offer queue.
    pub(crate) fn queue_offer(a: &mut App, offer: PostConnectOffer) {
        a.pending_offers.push_back(offer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_buffer_does_not_reallocate_while_typing() {
        // The whole point of pre-sizing: a realloc copies the partial secret
        // into a fresh allocation and frees the old one without wiping it,
        // leaving fragments no later zeroize can reach. Assert the buffer
        // absorbs an unreasonably long credential without growing.
        let mut buf = credential_buffer();
        let capacity_before = buf.capacity();
        let ptr_before = buf.as_ptr();

        for _ in 0..CREDENTIAL_CAPACITY {
            buf.push('x');
        }

        assert_eq!(buf.capacity(), capacity_before, "buffer must not grow");
        assert_eq!(buf.as_ptr(), ptr_before, "buffer must not move");
    }

    // -- offer-to-save flow ------------------------------------------------
    //
    // `n` and `blink connect` build a session from a URL and persist nothing,
    // which reads as "it connected but didn't save" when the selector you came
    // from is titled SAVED SESSIONS. These cover the offer that closes that
    // gap. The key handlers need no terminal — only `run` does — so the state
    // machine can be driven directly.

    use crate::transfer::TransferEvent;

    fn app() -> App {
        App::new(Config::default(), Theme::load("dracula").unwrap())
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
    }

    /// A sessions folder that can't be read is not the same as having no
    /// saved sessions.
    #[test]
    fn an_unreadable_sessions_folder_is_reported_at_startup() {
        let _home = crate::paths::test_home();
        std::fs::write(crate::paths::lookup("sessions").unwrap(), b"a file").unwrap();

        let a = app();

        assert!(a.sessions.is_empty());
        assert_eq!(a.startup_warnings.len(), 1, "{:?}", a.startup_warnings);
        assert!(a.startup_warnings[0].starts_with("could not list sessions: "));
    }

    #[test]
    fn connecting_from_a_url_marks_the_session_unsaved() {
        let mut a = app();
        a.screen = Screen::NewSession;
        a.new_session_input = "sftp://me@host.example.com".into();
        a.handle_new_session(press(KeyCode::Enter));

        assert!(
            a.pending_session_unsaved,
            "a URL-built session has no file behind it",
        );
        assert_eq!(a.screen, Screen::PasswordPrompt);
    }

    #[test]
    fn connecting_to_a_saved_session_does_not_mark_it_unsaved() {
        let mut a = app();
        a.sessions = vec![Session::from_url("sftp://me@saved.example.com").unwrap()];
        a.session_cursor = 0;
        // Poison the flag first, so the test proves it is reset rather than
        // merely observing the default.
        a.pending_session_unsaved = true;

        a.handle_session_select(press(KeyCode::Enter));

        assert!(
            !a.pending_session_unsaved,
            "a session picked from the saved list is already on disk",
        );
    }

    #[test]
    fn declining_the_offer_returns_to_main() {
        let mut a = app();
        a.current_session = Some(Session::from_url("sftp://me@host").unwrap());
        // A real queue, not an empty one: `handle_offer_save_session` must
        // pop this entry, or the next `show_next_offer` sees it again and
        // the modal never lets go — a real-shaped queue is what makes that
        // regression visible; an empty one lets `pop_front` be a no-op.
        a.pending_offers = std::collections::VecDeque::from(vec![PostConnectOffer::SaveSession]);
        a.screen = Screen::OfferSaveSession;

        a.prompt_ready_at = None; // past the arming delay

        a.handle_offer_save_session(press(KeyCode::Char('n')));

        assert_eq!(a.screen, Screen::Main, "declining leaves the connection up");
        assert!(
            a.pending_offers.is_empty(),
            "declining must consume its own queue entry, or show_next_offer \
             re-shows this same offer forever",
        );
        assert!(
            a.log.iter().any(|l| l.message.contains("ctrl+s")),
            "declining must point at the way to save later",
        );
    }

    #[test]
    fn accepting_the_offer_opens_the_save_modal() {
        let mut a = app();
        a.current_session = Some(Session::from_url("sftp://me@host.example.com").unwrap());
        a.pending_offers = std::collections::VecDeque::from(vec![PostConnectOffer::SaveSession]);
        a.screen = Screen::OfferSaveSession;

        a.prompt_ready_at = None; // past the arming delay

        a.handle_offer_save_session(press(KeyCode::Char('y')));

        assert_eq!(a.screen, Screen::SaveSession, "hands off to the save form");
        assert!(
            a.pending_offers.is_empty(),
            "accepting must consume its own queue entry too",
        );
        assert!(
            !a.save_session_input.is_empty(),
            "the save form should arrive pre-filled with a name",
        );
    }

    #[test]
    fn the_offer_ignores_keys_it_does_not_list() {
        // Matches every other confirm modal: unlisted keys do nothing rather
        // than being guessed at as a default, so Enter can't dismiss the
        // offer by accident.
        let mut a = app();
        a.current_session = Some(Session::from_url("sftp://me@host").unwrap());
        a.pending_offers = std::collections::VecDeque::from(vec![PostConnectOffer::SaveSession]);
        a.screen = Screen::OfferSaveSession;

        for code in [KeyCode::Enter, KeyCode::Char('x'), KeyCode::Tab] {
            a.prompt_ready_at = None; // past the arming delay
            a.handle_offer_save_session(press(code));
            assert_eq!(
                a.screen,
                Screen::OfferSaveSession,
                "{code:?} must not dismiss"
            );
        }
        assert_eq!(
            a.pending_offers.len(),
            1,
            "an ignored key must not pop the queue either",
        );
    }

    #[test]
    fn answering_the_save_offer_through_the_queue_drains_it_from_a_checkpoint_offer() {
        // The queue-discipline property that matters: answering one offer
        // through its handler must hand off to the *next* queued offer, not
        // just to Main. A missing `pop_front()` in either arm of
        // `handle_offer_save_session` would strand the user re-showing the
        // save offer forever, or would leave a checkpoint offer stuck behind
        // an already-answered save offer.
        let mut a = app();
        a.current_session = Some(Session::from_url("sftp://me@host").unwrap());
        a.pending_offers = std::collections::VecDeque::from(vec![
            offer(CheckpointKind::Download),
            PostConnectOffer::SaveSession,
        ]);
        a.show_next_offer();
        assert_eq!(a.screen, Screen::OfferResumeCheckpoint);

        // Defer the checkpoint offer — the esc arm doesn't touch disk, so
        // this is safe without a real checkpoint file backing it.
        a.prompt_ready_at = None; // past the arming delay
        a.handle_offer_resume_checkpoint(press(KeyCode::Esc));
        assert_eq!(
            a.screen,
            Screen::OfferSaveSession,
            "answering the first offer must advance to the next queued one",
        );

        a.prompt_ready_at = None; // past the arming delay

        a.handle_offer_save_session(press(KeyCode::Char('n')));

        assert_eq!(a.screen, Screen::Main, "the queue is now empty");
        assert!(
            a.pending_offers.is_empty(),
            "both offers must have been popped",
        );
    }

    #[test]
    fn the_offer_is_made_only_once_per_connect() {
        // The Connected handler consumes the flag with `mem::take`, so a
        // second connect that didn't set it can't inherit a stale offer.
        let mut a = app();
        a.pending_session_unsaved = true;
        let first = std::mem::take(&mut a.pending_session_unsaved);
        let second = std::mem::take(&mut a.pending_session_unsaved);
        assert!(first && !second);
    }

    // -- host-key modal ----------------------------------------------------
    //
    // A worker connection can raise this prompt while the user is connected
    // and working. It used to answer by jumping to the session selector
    // (reject) or the "connecting…" modal (accept) — both wrong for a
    // session that is already up, and the reject path dropped the user into
    // the selector with a live transport and a running dispatcher behind it.
    // The modal must return to whatever it interrupted.

    fn pending_host_key() -> PendingHostKey {
        let (tx, _rx) = tokio::sync::oneshot::channel();
        PendingHostKey {
            subject: crate::tui::event::TrustSubject::SshHostKey,
            host: "h".into(),
            key_type: "ssh-ed25519".into(),
            fingerprint: "SHA256:abc".into(),
            decision_tx: Some(tx),
            opened_at: std::time::Instant::now(),
        }
    }

    /// A transfer cancelled while its connection waited on the prompt left
    /// the prompt up, answering nothing ("accept and save" saved nothing).
    #[test]
    fn a_prompt_whose_connection_is_gone_closes_itself() {
        let mut a = app();
        a.previous_screen = Screen::Main;
        a.screen = Screen::ConfirmHostKey;
        a.pending_host_key = Some(pending_host_key()); // its receiver is gone

        a.close_answerless_prompt();

        assert!(a.pending_host_key.is_none());
        assert_eq!(a.screen, Screen::Main, "back to what it interrupted");
        assert!(
            a.log
                .iter()
                .any(|l| l.message.contains("closed the prompt about h's key"))
        );
    }

    #[test]
    fn a_prompt_still_awaited_stays_up() {
        let mut a = app();
        a.previous_screen = Screen::Main;
        a.screen = Screen::ConfirmHostKey;
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let mut prompt = pending_host_key();
        prompt.decision_tx = Some(tx);
        a.pending_host_key = Some(prompt);

        a.close_answerless_prompt();

        assert!(a.pending_host_key.is_some());
        assert_eq!(a.screen, Screen::ConfirmHostKey);
    }

    /// A connect that fails with the host-key prompt still open — the prompt
    /// expired, or the server gave up first — must take the prompt down.
    /// Leaving it up answered a connection that no longer existed.
    #[test]
    fn a_failed_connect_closes_its_host_key_prompt() {
        let mut a = app();
        a.pending_session = Some(Session::from_url("sftp://me@host").unwrap());
        a.screen = Screen::ConfirmHostKey;
        a.pending_host_key = Some(pending_host_key());

        a.handle_app_event(AppEvent::ConnectFailed {
            attempt: a.connect_attempt,
            error: "ssh connect: rejected".into(),
        });

        assert!(a.pending_host_key.is_none(), "the prompt must be dropped");
        assert_eq!(a.screen, Screen::SessionSelect);
        assert!(
            a.log
                .iter()
                .any(|l| l.message.contains("ssh connect: rejected")),
            "an early failure keeps its own reason",
        );
    }

    /// When the prompt itself ran out, "connection refused" would blame the
    /// server for what was the user's clock: say that the prompt expired.
    #[test]
    fn an_expired_host_key_prompt_is_named_as_the_reason() {
        let mut a = app();
        a.pending_session = Some(Session::from_url("sftp://me@host").unwrap());
        a.screen = Screen::ConfirmHostKey;
        let mut prompt = pending_host_key();
        prompt.opened_at = std::time::Instant::now()
            - crate::transport::HOST_KEY_DECISION_TIMEOUT
            - std::time::Duration::from_secs(1);
        a.pending_host_key = Some(prompt);

        a.handle_app_event(AppEvent::ConnectFailed {
            attempt: a.connect_attempt,
            error: "ssh connect: rejected".into(),
        });

        assert!(a.pending_host_key.is_none());
        assert!(
            a.log
                .iter()
                .any(|l| l.message.contains("host-key prompt timed out")),
            "the log must say the prompt expired",
        );
    }

    #[test]
    fn rejecting_a_host_key_returns_to_the_screen_it_interrupted() {
        let mut a = app();
        a.previous_screen = Screen::Main;
        a.screen = Screen::ConfirmHostKey;
        a.pending_host_key = Some(pending_host_key());

        a.handle_confirm_host_key(press(KeyCode::Char('n')));

        assert_eq!(
            a.screen,
            Screen::Main,
            "rejecting a worker's prompt must not abandon the live session",
        );
    }

    #[test]
    fn accepting_a_host_key_returns_to_the_screen_it_interrupted() {
        let mut a = app();
        a.previous_screen = Screen::Main;
        a.screen = Screen::ConfirmHostKey;
        a.pending_host_key = Some(pending_host_key());

        a.handle_confirm_host_key(press(KeyCode::Char('t')));

        assert_eq!(
            a.screen,
            Screen::Main,
            "accepting mid-session must not show the connecting modal",
        );
    }

    #[test]
    fn rejecting_during_the_initial_connect_leaves_the_connect_to_report_it() {
        // During the first connect the prompt interrupts the Connection
        // screen. Returning there lets the connect task fail and drive the
        // usual ConnectFailed path, which logs why — rather than silently
        // dropping the user in the selector.
        let mut a = app();
        a.previous_screen = Screen::Connection;
        a.screen = Screen::ConfirmHostKey;
        a.pending_session = Some(Session::from_url("sftp://me@host").unwrap());
        a.pending_host_key = Some(pending_host_key());

        a.handle_confirm_host_key(press(KeyCode::Char('n')));

        assert_eq!(a.screen, Screen::Connection);
        assert!(
            a.pending_session.is_some(),
            "ConnectFailed needs the pending session to report the failure",
        );
    }

    #[test]
    fn a_second_host_key_prompt_keeps_the_original_return_screen() {
        // Two prompts arriving back to back must not make ConfirmHostKey its
        // own return target — that would strand the user on the modal.
        let mut a = app();
        a.screen = Screen::Main;

        for _ in 0..2 {
            let (tx, _rx) = tokio::sync::oneshot::channel();
            a.handle_app_event(AppEvent::HostKeyUnknown {
                subject: crate::tui::event::TrustSubject::SshHostKey,
                host: "h".into(),
                key_type: "ssh-ed25519".into(),
                fingerprint: "SHA256:abc".into(),
                decision_tx: tx,
            });
        }

        assert_eq!(a.screen, Screen::ConfirmHostKey);
        assert_eq!(
            a.previous_screen,
            Screen::Main,
            "the return screen must survive a second prompt",
        );
    }

    // -- prompts that open on their own ------------------------------------
    //
    // A walk's overwrite question and a worker's host-key prompt arrive
    // whenever the background work gets there. Both answer on single
    // letters, so one opening mid-word took the next letter typed as its
    // answer: the `y` of a rename to `yearly.csv` overwrote every conflict.

    fn host_key_event() -> (
        AppEvent,
        tokio::sync::oneshot::Receiver<crate::transport::HostKeyDecision>,
    ) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let ev = AppEvent::HostKeyUnknown {
            subject: crate::tui::event::TrustSubject::SshHostKey,
            host: "h".into(),
            key_type: "ssh-ed25519".into(),
            fingerprint: "SHA256:abc".into(),
            decision_tx: tx,
        };
        (ev, rx)
    }

    fn conflicting_walk(a: &App) -> AppEvent {
        AppEvent::WalkComplete {
            connection: a.connection,
            plan: vec![upload(0)],
            conflict_indices: vec![0],
            symlinks_skipped: 0,
            unencodable_skipped: 0,
            unreadable_skipped: 0,
            unsafe_skipped: 0,
            unverifiable_uploads: 0,
            local_dirs: Vec::new(),
            refused: Vec::new(),
            kind: CheckpointKind::Upload,
        }
    }

    fn renaming(a: &mut App) {
        a.screen = Screen::Rename;
        a.rename_input = "ear".into();
    }

    #[test]
    fn a_host_key_prompt_waits_while_the_user_types() {
        let mut a = app();
        renaming(&mut a);
        let (ev, mut rx) = host_key_event();
        a.handle_app_event(ev);

        a.handle_key(press(KeyCode::Char('y')));

        assert_eq!(a.screen, Screen::Rename);
        assert_eq!(a.rename_input, "eary", "the keystroke is the user's");
        assert!(rx.try_recv().is_err(), "and answers nothing");
        assert!(logged(&a, "host-key prompt"), "the wait is said");
    }

    #[test]
    fn an_overwrite_question_waits_while_the_user_types() {
        let mut a = app_with_manager();
        renaming(&mut a);
        a.handle_app_event(conflicting_walk(&a));

        a.handle_key(press(KeyCode::Char('y')));

        assert_eq!(a.screen, Screen::Rename);
        assert_eq!(a.rename_input, "eary");
        assert!(a.transfer_manager.as_ref().unwrap().snapshot().is_empty());
    }

    #[test]
    fn a_waiting_prompt_opens_once_the_user_is_done() {
        let mut a = app_with_manager();
        renaming(&mut a);
        a.handle_app_event(conflicting_walk(&a));

        a.handle_key(press(KeyCode::Esc));

        assert_eq!(a.screen, Screen::ConfirmOverwrite);
        assert!(a.pending_overwrite.is_some());
    }

    /// The overwrite question a self-closing host-key prompt was holding
    /// off opens as that prompt closes. Left for the next key to open, that
    /// key ran first as a command on the main view.
    #[test]
    fn a_waiting_overwrite_question_opens_as_an_answerless_prompt_closes() {
        let mut a = app_with_manager();
        a.screen = Screen::Main;
        let (ev, rx) = host_key_event();
        a.handle_app_event(ev);
        assert_eq!(a.screen, Screen::ConfirmHostKey);
        a.handle_app_event(conflicting_walk(&a));
        assert_eq!(a.screen, Screen::ConfirmHostKey, "one prompt at a time");
        drop(rx); // the connection that asked is gone

        a.close_answerless_prompt();

        assert_eq!(a.screen, Screen::ConfirmOverwrite);
        assert!(a.pending_overwrite.is_some());
        assert!(a.prompt_arming(), "a key on its way is not its answer");
    }

    /// Over the viewer or help, the prompt took their place as the screen to
    /// return to, and Esc from either then returned to itself, for good.
    #[test]
    fn a_host_key_prompt_waits_out_the_viewer() {
        let mut a = app();
        a.screen = Screen::Help;
        a.help_return = Screen::Main;
        let (ev, _rx) = host_key_event();
        a.handle_app_event(ev);
        assert_eq!(a.screen, Screen::Help);

        a.handle_key(press(KeyCode::Esc));
        assert_eq!(a.screen, Screen::ConfirmHostKey);
        a.prompt_ready_at = None;
        a.handle_key(press(KeyCode::Char('n')));

        assert_eq!(a.screen, Screen::Main);
    }

    #[test]
    fn a_host_key_prompt_ignores_keys_as_it_opens() {
        let mut a = app();
        a.screen = Screen::Main;
        let (ev, mut rx) = host_key_event();
        a.handle_app_event(ev);
        assert_eq!(a.screen, Screen::ConfirmHostKey);

        a.handle_key(press(KeyCode::Char('y')));
        assert_eq!(a.screen, Screen::ConfirmHostKey, "too soon to be an answer");
        assert!(rx.try_recv().is_err());

        a.prompt_ready_at = None;
        a.handle_key(press(KeyCode::Char('y')));
        assert_eq!(
            rx.try_recv().unwrap(),
            crate::transport::HostKeyDecision::AcceptAndSave,
        );
    }

    #[test]
    fn an_overwrite_question_ignores_keys_as_it_opens() {
        let mut a = app_with_manager();
        a.screen = Screen::Main;
        a.handle_app_event(conflicting_walk(&a));
        assert_eq!(a.screen, Screen::ConfirmOverwrite);

        a.handle_key(press(KeyCode::Char('y')));

        assert_eq!(
            a.screen,
            Screen::ConfirmOverwrite,
            "too soon to be an answer"
        );
        assert!(a.transfer_manager.as_ref().unwrap().snapshot().is_empty());
    }

    /// Each finished walk replaced the question before it, and the plan it
    /// held was lost unanswered.
    #[test]
    fn a_second_overwrite_question_waits_for_the_first() {
        let mut a = app_with_manager();
        a.screen = Screen::Main;
        a.handle_app_event(conflicting_walk(&a));
        a.handle_app_event(conflicting_walk(&a));

        a.prompt_ready_at = None;
        a.handle_key(press(KeyCode::Char('n')));

        assert_eq!(a.screen, Screen::ConfirmOverwrite, "the second is asked");
        assert!(a.pending_overwrite.is_some());
    }

    /// The worker gives up after `HOST_KEY_DECISION_TIMEOUT`; a prompt it no
    /// longer waits on must not open as if it still mattered.
    #[test]
    fn a_host_key_prompt_abandoned_while_waiting_does_not_open() {
        let mut a = app();
        renaming(&mut a);
        let (ev, rx) = host_key_event();
        a.handle_app_event(ev);
        drop(rx);

        a.handle_key(press(KeyCode::Esc));

        assert_eq!(a.screen, Screen::Main);
        assert!(a.pending_host_key.is_none());
    }

    // -- transfer log lines ------------------------------------------------
    //
    // Every started job announced itself as "downloading:", whatever it was.

    fn app_with_manager() -> App {
        let mut a = app();
        a.transfer_manager = Some(TransferManager::new(1).0);
        a
    }

    fn last_log(a: &App) -> String {
        a.log.back().map(|l| l.message.clone()).unwrap_or_default()
    }

    /// Job ids restart at 1 with each connection's manager, so an event
    /// from one since disconnected names a job of the current one.
    #[test]
    fn a_transfer_event_from_a_retired_connection_is_ignored() {
        let mut a = app_with_manager();
        let id = a
            .transfer_manager
            .as_ref()
            .unwrap()
            .enqueue_download("/r/f.bin".into(), "/l/f.bin".into())
            .unwrap();
        a.checkpoint_job_map
            .insert(id, (CheckpointKind::Download, 0));
        a.connection = 2;

        a.handle_app_event(AppEvent::Transfer {
            connection: 1,
            event: TransferEvent::Complete(job_of(&a, id)),
        });
        assert!(
            a.checkpoint_job_map.contains_key(&id),
            "not this connection's job"
        );
        assert!(!logged(&a, "complete:"));

        a.handle_app_event(AppEvent::Transfer {
            connection: 2,
            event: TransferEvent::Failed {
                job: job_of(&a, id),
                error: "x".into(),
            },
        });
        assert!(!a.checkpoint_job_map.contains_key(&id), "this one is");
    }

    /// A job can finish while its cancel confirmation is open; confirming
    /// then cancels nothing, and must not say it did.
    #[test]
    fn confirming_a_cancel_after_the_job_finished_says_so() {
        let mut a = app_with_manager();
        let m = a.transfer_manager.as_ref().unwrap().clone();
        let id = m
            .enqueue_download("/r/a.bin".into(), "/l/a.bin".into())
            .unwrap();
        m.take_next_pending();
        m.mark(id, crate::transfer::TransferState::Complete);
        a.checkpoint_job_map
            .insert(id, (CheckpointKind::Download, 0));
        a.pending_cancel = Some(crate::tui::state::PendingCancel::Single {
            queued: false,
            id,
            name: "a.bin".into(),
        });
        a.previous_screen = Screen::Main;
        a.screen = Screen::ConfirmCancel;

        a.handle_key(press(KeyCode::Char('y')));

        assert!(logged(&a, "a.bin had already finished"));
        assert!(!logged(&a, "cancelled: a.bin"));
        assert!(
            a.checkpoint_job_map.contains_key(&id),
            "its events settle it"
        );
    }

    /// The disconnect confirmation says in-flight transfers are cancelled;
    /// shutting the dispatcher down alone left them running.
    #[tokio::test]
    async fn disconnecting_cancels_running_and_queued_transfers() {
        let mut a = app_with_manager();
        let m = a.transfer_manager.as_ref().unwrap().clone();
        let running = m
            .enqueue_download("/r/a.bin".into(), "/l/a.bin".into())
            .unwrap();
        let queued = m
            .enqueue_download("/r/b.bin".into(), "/l/b.bin".into())
            .unwrap();
        let worker = tokio::spawn(std::future::pending::<()>());
        assert_eq!(m.take_next_pending().unwrap().id, running);
        m.register_active(running, worker.abort_handle());

        a.disconnect();

        for id in [running, queued] {
            assert_eq!(
                m.job(id).unwrap().state,
                crate::transfer::TransferState::Cancelled
            );
        }
        assert!(
            worker.await.unwrap_err().is_cancelled(),
            "the worker is aborted"
        );
    }

    #[test]
    fn a_started_download_says_downloading() {
        let mut a = app_with_manager();
        let id = a
            .transfer_manager
            .as_ref()
            .unwrap()
            .enqueue_download("/r/f.bin".into(), "/l/f.bin".into())
            .unwrap();
        a.handle_transfer_event(TransferEvent::Started(job_of(&a, id)));
        assert!(
            last_log(&a).starts_with("downloading: "),
            "{}",
            last_log(&a)
        );
    }

    #[test]
    fn a_started_upload_does_not_say_downloading() {
        let mut a = app_with_manager();
        let id = a
            .transfer_manager
            .as_ref()
            .unwrap()
            .enqueue_upload("/l/f.bin".into(), "/r/f.bin".into())
            .unwrap();
        a.handle_transfer_event(TransferEvent::Started(job_of(&a, id)));
        let msg = last_log(&a);
        assert!(msg.starts_with("uploading: "), "{msg}");
    }

    #[test]
    fn a_started_mkdir_says_what_it_is() {
        let mut a = app_with_manager();
        let id = a
            .transfer_manager
            .as_ref()
            .unwrap()
            .enqueue_mkdir("/r/newdir".into())
            .unwrap();
        a.handle_transfer_event(TransferEvent::Started(job_of(&a, id)));
        let msg = last_log(&a);
        assert!(
            !msg.contains("downloading") && !msg.contains("uploading"),
            "a directory creation is neither: {msg}"
        );
        assert!(msg.contains("newdir"), "{msg}");
    }

    #[test]
    fn a_completed_mkdir_does_not_report_a_byte_count() {
        // "complete: /r/newdir (0 B)" reads as a failed transfer.
        let mut a = app_with_manager();
        let id = a
            .transfer_manager
            .as_ref()
            .unwrap()
            .enqueue_mkdir("/r/newdir".into())
            .unwrap();
        a.handle_transfer_event(TransferEvent::Complete(job_of(&a, id)));
        let msg = last_log(&a);
        assert!(!msg.contains(" B)"), "no size for a directory: {msg}");
    }

    #[test]
    fn a_completed_download_still_reports_its_size() {
        let mut a = app_with_manager();
        let m = a.transfer_manager.as_ref().unwrap().clone();
        let id = m
            .enqueue_download("/r/f.bin".into(), "/l/f.bin".into())
            .unwrap();
        m.update_progress(id, 2048, 2048, 0);
        a.handle_transfer_event(TransferEvent::Complete(job_of(&a, id)));
        let msg = last_log(&a);
        assert!(msg.contains("2 KiB"), "{msg}");
    }

    // -- checkpoints across concurrent batches ------------------------------
    //
    // Storage is one checkpoint per (session, direction). Queuing a second
    // batch used to write a fresh one over the top, so a batch that was still
    // running lost its plan — unresumable, and its unfinished downloads'
    // `.blink-part` files unfindable, since the checkpoint is the only record of
    // where they are.

    /// An app whose checkpoints go under a name no real session will use,
    /// plus the test home that keeps them out of every other test's way.
    fn checkpoint_app(tag: &str) -> (App, crate::paths::TestHome) {
        let home = crate::paths::test_home();
        let mut a = app();
        let name = format!("blink-test-{tag}-{}", std::process::id());
        let mut s = Session::from_url("sftp://me@host").unwrap();
        s.name = name.clone();
        a.current_session = Some(s);
        a.transfer_manager = Some(TransferManager::new(1).0);
        (a, home)
    }

    fn download(n: u32) -> crate::tui::plan::PlannedJob {
        crate::tui::plan::PlannedJob::Download {
            remote_path: format!("/r/{n}"),
            local_path: std::path::PathBuf::from(format!("/l/{n}")),
        }
    }

    fn upload(n: u32) -> crate::tui::plan::PlannedJob {
        crate::tui::plan::PlannedJob::Upload {
            local_path: std::path::PathBuf::from(format!("/l/{n}")),
            remote_path: format!("/r/{n}"),
        }
    }

    // -- the post-connect offer queue ---------------------------------------
    //
    // Checkpoints and the save-session offer both want to ask the user
    // something right after a connection comes up. A `VecDeque` owns that
    // sequencing in one place rather than each handler deciding what
    // follows it.

    fn offer(kind: CheckpointKind) -> PostConnectOffer {
        PostConnectOffer::ResumeCheckpoint(crate::checkpoint::CheckpointOffer {
            kind,
            session: "s".into(),
            origin: "me@host:22".into(),
            remaining: 1,
            total: 2,
            age: None,
            sample_paths: vec!["/srv/a.bin".into()],
        })
    }

    #[test]
    fn the_offer_queue_walks_to_each_screen_in_turn() {
        let mut a = app();
        a.pending_offers = std::collections::VecDeque::from(vec![
            offer(CheckpointKind::Download),
            PostConnectOffer::SaveSession,
        ]);

        a.show_next_offer();
        assert_eq!(a.screen, Screen::OfferResumeCheckpoint);

        a.pending_offers.pop_front();
        a.show_next_offer();
        assert_eq!(a.screen, Screen::OfferSaveSession);

        a.pending_offers.pop_front();
        a.show_next_offer();
        assert_eq!(
            a.screen,
            Screen::Main,
            "an empty queue lands on the main view"
        );
    }

    #[test]
    fn an_empty_offer_queue_goes_straight_to_main() {
        let mut a = app();
        a.show_next_offer();
        assert_eq!(a.screen, Screen::Main);
    }

    /// A mark the debounce held back reaches disk when the connection ends,
    /// rather than being dropped with the in-memory checkpoint.
    #[tokio::test]
    async fn disconnecting_writes_marks_the_debounce_held_back() {
        let (mut a, _cleanup) = checkpoint_app("flush-on-disconnect");
        let name = a.current_session.as_ref().unwrap().name.clone();
        let origin = crate::transport::origin_of(a.current_session.as_ref().unwrap());
        let job = |path: &str| crate::checkpoint::CheckpointJob::Download {
            remote_path: format!("/srv/{path}"),
            local_path: std::path::PathBuf::from(format!("/tmp/blink-test-{path}")),
            status: crate::checkpoint::JobStatus::Pending,
        };
        let mut cp = crate::checkpoint::Checkpoint::new(
            &name,
            &origin,
            CheckpointKind::Download,
            vec![job("a.bin"), job("b.bin")],
        );
        cp.flush().unwrap();
        cp.mark_done(0);
        cp.flush_if_due().unwrap();
        assert!(cp.is_dirty(), "within the debounce window: held back");
        a.active_checkpoints.insert(CheckpointKind::Download, cp);

        a.disconnect();

        let on_disk = crate::checkpoint::Checkpoint::load(&name, &origin, CheckpointKind::Download)
            .unwrap()
            .unwrap();
        assert_eq!(on_disk.jobs[0].status(), crate::checkpoint::JobStatus::Done);
    }

    /// A started job is marked `in_progress` in its checkpoint, and the
    /// mark reaches disk: resume tells what was running when blink stopped
    /// from it. Its neighbour is left pending.
    #[tokio::test]
    async fn a_started_job_is_marked_in_progress_in_its_checkpoint() {
        let (mut a, _cleanup) = checkpoint_app("in-progress");
        a.dispatch_plan(vec![download(1), download(2)], CheckpointKind::Download);
        let (&id, &(kind, idx)) = a
            .checkpoint_job_map
            .iter()
            .find(|(_, (_, i))| *i == 0)
            .expect("the plan is recorded");
        assert_eq!(kind, CheckpointKind::Download);

        a.handle_transfer_event(TransferEvent::Started(job_of(&a, id)));
        let status = |cp: &crate::checkpoint::Checkpoint, i: usize| cp.jobs[i].status();
        let cp = &a.active_checkpoints[&CheckpointKind::Download];
        assert_eq!(status(cp, idx), crate::checkpoint::JobStatus::InProgress);
        assert_eq!(status(cp, 1), crate::checkpoint::JobStatus::Pending);

        a.flush_checkpoints();
        let s = a.current_session.as_ref().unwrap();
        let on_disk = crate::checkpoint::Checkpoint::load(
            &s.name,
            &crate::transport::origin_of(s),
            CheckpointKind::Download,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            status(&on_disk, idx),
            crate::checkpoint::JobStatus::InProgress
        );
    }

    /// A terminal whose every draw fails, as crossterm's does once the
    /// terminal has gone away. It still reports a size: `Terminal::new`
    /// asks for one.
    struct GoneTerminal(ratatui::backend::TestBackend);

    impl ratatui::backend::Backend for GoneTerminal {
        type Error = std::io::Error;
        fn draw<'a, I>(&mut self, _: I) -> std::io::Result<()>
        where
            I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
        {
            Err(std::io::Error::other("the terminal is gone"))
        }
        fn hide_cursor(&mut self) -> std::io::Result<()> {
            Ok(())
        }
        fn show_cursor(&mut self) -> std::io::Result<()> {
            Ok(())
        }
        fn get_cursor_position(&mut self) -> std::io::Result<ratatui::layout::Position> {
            Ok(ratatui::layout::Position::ORIGIN)
        }
        fn set_cursor_position<P: Into<ratatui::layout::Position>>(
            &mut self,
            _: P,
        ) -> std::io::Result<()> {
            Ok(())
        }
        fn clear(&mut self) -> std::io::Result<()> {
            Ok(())
        }
        fn clear_region(&mut self, _: ratatui::backend::ClearType) -> std::io::Result<()> {
            Ok(())
        }
        fn size(&self) -> std::io::Result<ratatui::layout::Size> {
            Ok(self.0.size().unwrap())
        }
        fn window_size(&mut self) -> std::io::Result<ratatui::backend::WindowSize> {
            Ok(self.0.window_size().unwrap())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A terminal error ends the run, but not before the cleanup: the
    /// `?`s in the loop returned straight past it, and marks the debounce
    /// held back were lost, their jobs transferred again on resume.
    #[tokio::test]
    async fn a_terminal_error_still_writes_marks_the_debounce_held_back() {
        let (mut a, _cleanup) = checkpoint_app("flush-on-terminal-error");
        let name = a.current_session.as_ref().unwrap().name.clone();
        let origin = crate::transport::origin_of(a.current_session.as_ref().unwrap());
        let job = |path: &str| crate::checkpoint::CheckpointJob::Download {
            remote_path: format!("/srv/{path}"),
            local_path: std::path::PathBuf::from(format!("/tmp/blink-test-{path}")),
            status: crate::checkpoint::JobStatus::Pending,
        };
        let mut cp = crate::checkpoint::Checkpoint::new(
            &name,
            &origin,
            CheckpointKind::Download,
            vec![job("a.bin"), job("b.bin")],
        );
        cp.flush().unwrap();
        cp.mark_done(0);
        cp.flush_if_due().unwrap();
        assert!(cp.is_dirty(), "within the debounce window: held back");
        a.active_checkpoints.insert(CheckpointKind::Download, cp);

        let mut terminal =
            ratatui::Terminal::new(GoneTerminal(ratatui::backend::TestBackend::new(80, 24)))
                .unwrap();
        let err = a.run_on(&mut terminal).await.unwrap_err();
        assert!(err.to_string().contains("the terminal is gone"), "{err}");

        let on_disk = crate::checkpoint::Checkpoint::load(&name, &origin, CheckpointKind::Download)
            .unwrap()
            .unwrap();
        assert_eq!(on_disk.jobs[0].status(), crate::checkpoint::JobStatus::Done);
    }

    /// The browsing connection was dropped, where a worker's is closed: the
    /// server saw it vanish.
    #[tokio::test]
    async fn disconnecting_closes_the_browsing_connection() {
        let _home = crate::paths::test_home();
        let mut a = app();
        let mock = crate::transport::mock::MockTransport::new();
        let closes = mock.closes();
        a.transport = Some(Arc::new(Mutex::new(Box::new(mock) as Box<dyn Transport>)));

        a.disconnect();

        assert!(a.transport.is_none());
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while closes.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the connection is closed");
    }

    /// `me@::1:2222` can't be told from a host `::1:2222` with no port.
    #[tokio::test]
    async fn the_log_brackets_an_ipv6_host() {
        let _home = crate::paths::test_home();
        let mut a = app();
        let s = Session::from_url("sftp://me@[::1]:1").unwrap();
        a.start_connect(s.clone(), None);
        assert!(
            logged(&a, "connecting to me@[::1]:1 via"),
            "{}",
            last_log(&a)
        );
        a.cancel_connect();
        a.current_session = Some(s);
        a.disconnect();
        assert_eq!(last_log(&a), "disconnected from me@[::1]:1");
    }

    /// A signal to stop ends the loop as a quit does, with no prompt, so
    /// its cleanup runs.
    #[tokio::test]
    async fn a_stop_signal_ends_the_loop() {
        let mut a = app();
        let mut events = EventStream::new(TICK_INTERVAL, a.app_event_rx.take().unwrap());
        // Writes into memory; the fixed viewport keeps it from asking the
        // real terminal for its size.
        let mut terminal = ratatui::Terminal::with_options(
            ratatui::backend::CrosstermBackend::new(Vec::new()),
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 80, 24)),
            },
        )
        .unwrap();
        a.event_loop(&mut terminal, &mut events, std::future::ready(()))
            .await
            .unwrap();
        assert!(!a.should_quit);
    }

    /// Cancelled while connecting, a passphrase left the next key's first
    /// prompt saying it was wrong.
    #[test]
    fn cancelling_a_connect_forgets_that_a_passphrase_was_tried() {
        let mut a = connecting();
        a.screen = Screen::Connection;
        a.passphrase_attempted = true;
        a.handle_key(press(KeyCode::Esc));
        assert_eq!(a.screen, Screen::SessionSelect);
        assert!(!a.passphrase_attempted);
    }

    #[tokio::test]
    async fn a_download_of_unknown_size_reports_what_it_received() {
        let (mut a, _cleanup) = checkpoint_app("unknown-size");
        a.dispatch_plan(vec![download(0), download(1)], CheckpointKind::Download);
        let id = batch_ids(&a)[0];
        a.transfer_manager
            .as_ref()
            .unwrap()
            .update_progress(id, 2048, 0, 1);
        finish(&mut a, id, None);
        assert!(last_log(&a).contains("(2 KiB)"), "{}", last_log(&a));
    }

    // -- answering the resume-checkpoint offer ------------------------------

    /// An app with one download checkpoint on disk and its offer queued,
    /// plus the cleanup guard the caller must hold for the test's lifetime.
    fn app_with_queued_offer(tag: &str) -> (App, crate::paths::TestHome) {
        let (mut a, cleanup) = checkpoint_app(tag);
        let name = a.current_session.as_ref().unwrap().name.clone();
        let origin = crate::transport::origin_of(a.current_session.as_ref().unwrap());
        let mut cp = crate::checkpoint::Checkpoint::new(
            &name,
            &origin,
            CheckpointKind::Download,
            vec![crate::checkpoint::CheckpointJob::Download {
                remote_path: "/srv/a.bin".into(),
                local_path: std::path::PathBuf::from("/tmp/blink-test-a.bin"),
                status: crate::checkpoint::JobStatus::Pending,
            }],
        );
        cp.flush().expect("write the checkpoint");
        a.pending_offers =
            std::collections::VecDeque::from(vec![PostConnectOffer::ResumeCheckpoint(
                cp.to_offer(None),
            )]);
        a.show_next_offer();
        (a, cleanup)
    }

    #[tokio::test]
    async fn resuming_from_the_offer_queues_the_outstanding_work() {
        let (mut a, _cleanup) = app_with_queued_offer("resume");

        a.prompt_ready_at = None; // past the arming delay

        a.handle_offer_resume_checkpoint(press(KeyCode::Char('r')));

        let queued = a.transfer_manager.as_ref().unwrap().queue_counts();
        assert!(
            queued.1 > 0 || queued.0 > 0,
            "the outstanding job must be queued"
        );
        assert_eq!(
            a.screen,
            Screen::Main,
            "the queue is empty, so we land on Main"
        );
    }

    /// The offer opens on its own as the connection comes up, and took
    /// the next key as its answer: a `d` on its way deleted the batch's
    /// partial files. It waits out the arming delay as the other such
    /// prompts do.
    #[tokio::test]
    async fn a_key_on_its_way_as_the_offer_opens_answers_nothing() {
        let (mut a, _cleanup) = app_with_queued_offer("offer-arming");
        let name = a.current_session.as_ref().unwrap().name.clone();
        let origin = crate::transport::origin_of(a.current_session.as_ref().unwrap());

        a.handle_key(press(KeyCode::Char('d')));

        assert_eq!(a.screen, Screen::OfferResumeCheckpoint);
        assert_eq!(
            crate::checkpoint::offers_for(&name, &origin).len(),
            1,
            "the checkpoint is still there",
        );
    }

    /// Answering one offer opens the next, armed afresh, so a held or
    /// doubled key doesn't answer both.
    #[test]
    fn the_next_offer_is_armed_as_it_opens() {
        let mut a = app();
        a.current_session = Some(Session::from_url("sftp://me@host").unwrap());
        a.pending_offers = std::collections::VecDeque::from(vec![
            offer(CheckpointKind::Download),
            PostConnectOffer::SaveSession,
        ]);
        a.show_next_offer();
        a.prompt_ready_at = None;
        a.handle_key(press(KeyCode::Esc));
        assert_eq!(a.screen, Screen::OfferSaveSession);

        a.handle_key(press(KeyCode::Esc));

        assert_eq!(
            a.screen,
            Screen::OfferSaveSession,
            "the second Esc came too soon"
        );
    }

    #[tokio::test]
    async fn discarding_from_the_offer_removes_the_checkpoint() {
        let (mut a, _cleanup) = app_with_queued_offer("discard");
        let name = a.current_session.as_ref().unwrap().name.clone();
        let origin = crate::transport::origin_of(a.current_session.as_ref().unwrap());

        a.prompt_ready_at = None; // past the arming delay

        a.handle_offer_resume_checkpoint(press(KeyCode::Char('d')));

        assert!(
            crate::checkpoint::offers_for(&name, &origin).is_empty(),
            "the checkpoint must be gone",
        );
        assert_eq!(a.screen, Screen::Main);
    }

    #[tokio::test]
    async fn deferring_the_offer_leaves_the_checkpoint_on_disk() {
        let (mut a, _cleanup) = app_with_queued_offer("later");
        let name = a.current_session.as_ref().unwrap().name.clone();
        let origin = crate::transport::origin_of(a.current_session.as_ref().unwrap());

        a.prompt_ready_at = None; // past the arming delay

        a.handle_offer_resume_checkpoint(press(KeyCode::Esc));

        assert_eq!(
            crate::checkpoint::offers_for(&name, &origin).len(),
            1,
            "later means later, not never",
        );
        assert_eq!(a.screen, Screen::Main);
    }

    #[tokio::test]
    async fn the_resume_offer_ignores_keys_it_does_not_list() {
        let (mut a, _cleanup) = app_with_queued_offer("stray");

        for code in [KeyCode::Enter, KeyCode::Char('y'), KeyCode::Tab] {
            a.prompt_ready_at = None; // past the arming delay
            a.handle_offer_resume_checkpoint(press(code));
            assert_eq!(
                a.screen,
                Screen::OfferResumeCheckpoint,
                "{code:?} must not dismiss the offer",
            );
            assert_eq!(
                a.pending_offers.len(),
                1,
                "{code:?} must not pop the queue — render bails early on a \
                 non-matching front, which would leave an invisible modal \
                 over Main",
            );
        }
    }

    #[tokio::test]
    async fn a_second_batch_joins_the_first_instead_of_replacing_it() {
        let (mut a, _cleanup) = checkpoint_app("merge");

        a.dispatch_plan(vec![download(0), download(1)], CheckpointKind::Download);
        let first_ids: Vec<u64> = a.checkpoint_job_map.keys().copied().collect();
        assert_eq!(first_ids.len(), 2, "first batch tracked");

        a.dispatch_plan(vec![download(2)], CheckpointKind::Download);

        let cp = a
            .active_checkpoints
            .get(&CheckpointKind::Download)
            .expect("a download checkpoint must still be tracked");
        assert_eq!(cp.jobs.len(), 3, "both batches live in one checkpoint");
        assert_eq!(
            a.checkpoint_job_map.len(),
            3,
            "the first batch's jobs must still be mapped",
        );
        for id in first_ids {
            assert!(
                a.checkpoint_job_map.contains_key(&id),
                "job {id} from the first batch lost its checkpoint entry",
            );
        }

        // Every job maps to a distinct entry — an off-by-one in the append
        // offset would alias two jobs onto one.
        let mut idx: Vec<usize> = a.checkpoint_job_map.values().map(|(_, i)| *i).collect();
        idx.sort_unstable();
        idx.dedup();
        assert_eq!(idx.len(), 3, "checkpoint indices must be distinct");
    }

    /// The remote paths of the checkpoint on disk for the connected
    /// session, in order.
    fn on_disk_jobs(a: &App, kind: CheckpointKind) -> Vec<String> {
        let s = a.current_session.as_ref().unwrap();
        crate::checkpoint::Checkpoint::load(&s.name, &crate::transport::origin_of(s), kind)
            .unwrap()
            .map(|cp| {
                cp.jobs
                    .iter()
                    .map(|j| j.remote_path().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Deferring the offer, then starting another batch, used to write the
    /// new batch over the deferred one: nothing had loaded it, so the new
    /// batch started an empty checkpoint and replaced the file.
    #[tokio::test]
    async fn a_new_batch_keeps_the_deferred_one_on_disk() {
        let (mut a, _cleanup) = app_with_queued_offer("defer-then-new");
        a.prompt_ready_at = None; // past the arming delay
        a.handle_offer_resume_checkpoint(press(KeyCode::Esc));

        a.dispatch_plan(vec![download(0)], CheckpointKind::Download);

        assert_eq!(
            on_disk_jobs(&a, CheckpointKind::Download),
            vec!["/srv/a.bin".to_string(), "/r/0".to_string()],
        );
    }

    /// Once the new batch is done, `r` resumes the deferred work, once.
    #[tokio::test]
    async fn the_deferred_batch_resumes_after_the_new_one_finishes() {
        let (mut a, _cleanup) = app_with_queued_offer("defer-then-resume");
        a.prompt_ready_at = None; // past the arming delay
        a.handle_offer_resume_checkpoint(press(KeyCode::Esc));
        a.dispatch_plan(vec![download(0)], CheckpointKind::Download);
        finish_next(&mut a, crate::transfer::TransferState::Complete).unwrap();

        a.resume_walk(CheckpointKind::Download);

        assert_eq!(
            on_disk_jobs(&a, CheckpointKind::Download),
            vec!["/srv/a.bin".to_string()],
            "the resumed batch is recorded once, without the finished one",
        );
        assert_eq!(pending(&a), 1);
    }

    /// Resuming from the offer records the resumed jobs once, not on top
    /// of the file they were read from.
    #[tokio::test]
    async fn resuming_from_the_offer_does_not_duplicate_the_checkpoint() {
        let (mut a, _cleanup) = app_with_queued_offer("resume-once");

        a.prompt_ready_at = None; // past the arming delay

        a.handle_offer_resume_checkpoint(press(KeyCode::Char('r')));

        assert_eq!(
            on_disk_jobs(&a, CheckpointKind::Download),
            vec!["/srv/a.bin".to_string()],
        );
    }

    /// Saving the session under a new name mid-batch used to leave the
    /// batch's checkpoint under the old name, where `r` didn't look.
    #[tokio::test]
    async fn renaming_the_session_takes_its_checkpoint_along() {
        let (mut a, _cleanup) = checkpoint_app("rename-mid-batch");
        let old = a.current_session.as_ref().unwrap().clone();
        a.dispatch_plan(vec![download(0), download(1)], CheckpointKind::Download);
        let failed = finish_next(
            &mut a,
            crate::transfer::TransferState::Failed("boom".into()),
        );
        assert!(failed.is_some());

        a.open_save_session();
        a.save_session_input = "renamed".into();
        a.handle_save_session(press(KeyCode::Enter));
        assert_eq!(a.current_session.as_ref().unwrap().name, "renamed");

        assert!(
            crate::checkpoint::Checkpoint::load(
                &old.name,
                &crate::transport::origin_of(&old),
                CheckpointKind::Download,
            )
            .unwrap()
            .is_none(),
            "nothing is left under the old name",
        );
        assert_eq!(
            on_disk_jobs(&a, CheckpointKind::Download),
            vec!["/r/0".to_string(), "/r/1".to_string()],
        );
        // The rest of the batch still settles under the new name.
        finish_next(&mut a, crate::transfer::TransferState::Complete).unwrap();
        a.resume_walk(CheckpointKind::Download);
        assert!(!logged(&a, "no checkpoint found"));
        assert_eq!(
            on_disk_jobs(&a, CheckpointKind::Download),
            vec!["/r/0".to_string()],
            "the failed job is resumed under the new name",
        );
    }

    /// An anonymous FTP or FTPS session connects without the password
    /// prompt; a named one still asks.
    #[tokio::test]
    async fn an_anonymous_ftp_session_connects_without_asking_for_a_password() {
        for url in ["ftp://127.0.0.1:1", "ftps://127.0.0.1:1"] {
            let mut a = app();
            a.begin_connect(Session::from_url(url).unwrap());
            assert_ne!(a.screen, Screen::PasswordPrompt, "{url}");
            assert!(a.pending_password.is_none());
        }
        let mut a = app();
        a.begin_connect(Session::from_url("ftp://alice@127.0.0.1:1").unwrap());
        assert_eq!(a.screen, Screen::PasswordPrompt);
    }

    /// Two blinks on one session each wrote their own copy of the
    /// checkpoint, and the last to save wiped the other's batch. The
    /// second now runs its batch unsaved, and leaves the file alone.
    #[tokio::test]
    async fn a_second_blink_runs_its_batch_without_touching_the_checkpoint() {
        use crate::checkpoint::{Checkpoint, StoreLock};
        let (mut a, _cleanup) = checkpoint_app("second-blink");
        let s = a.current_session.as_ref().unwrap().clone();
        let origin = crate::transport::origin_of(&s);
        // The first blink: its batch on disk, its lock held.
        let mut theirs = Checkpoint::new(
            &s.name,
            &origin,
            CheckpointKind::Download,
            vec![crate::checkpoint::CheckpointJob::Download {
                remote_path: "/r/theirs".into(),
                local_path: "/l/theirs".into(),
                status: crate::checkpoint::JobStatus::Pending,
            }],
        );
        theirs.flush().unwrap();
        let held = StoreLock::try_take(&s.name, &origin, CheckpointKind::Download)
            .unwrap()
            .unwrap();

        a.dispatch_plan(vec![download(0)], CheckpointKind::Download);

        assert!(logged(
            &a,
            "another blink is using this session's download checkpoint"
        ));
        assert!(a.active_checkpoints[&CheckpointKind::Download].is_unsaved());
        assert_eq!(
            on_disk_jobs(&a, CheckpointKind::Download),
            vec!["/r/theirs".to_string()],
            "the other blink's batch is untouched",
        );
        // Finishing this batch doesn't remove their file either.
        finish_next(&mut a, crate::transfer::TransferState::Complete).unwrap();
        assert!(!a.active_checkpoints.contains_key(&CheckpointKind::Download));
        assert_eq!(
            on_disk_jobs(&a, CheckpointKind::Download),
            vec!["/r/theirs".to_string()]
        );

        // Nor can it be resumed from here while theirs runs.
        a.resume_walk(CheckpointKind::Download);
        assert!(logged(&a, "another blink is using the download checkpoint"));
        drop(held);
    }

    /// The other blink's batch on disk with its lock held, and this one's
    /// batch run unsaved beside it: `/r/0` failed, `/r/1` finished.
    fn unsaved_batch_with_a_failure(a: &mut App) -> crate::checkpoint::StoreLock {
        use crate::checkpoint::{Checkpoint, CheckpointJob, JobStatus, StoreLock};
        let s = a.current_session.as_ref().unwrap().clone();
        let origin = crate::transport::origin_of(&s);
        Checkpoint::new(
            &s.name,
            &origin,
            CheckpointKind::Download,
            vec![CheckpointJob::Download {
                remote_path: "/r/theirs".into(),
                local_path: "/l/theirs".into(),
                status: JobStatus::Pending,
            }],
        )
        .flush()
        .unwrap();
        let held = StoreLock::try_take(&s.name, &origin, CheckpointKind::Download)
            .unwrap()
            .unwrap();
        a.dispatch_plan(vec![download(0), download(1)], CheckpointKind::Download);
        assert!(a.active_checkpoints[&CheckpointKind::Download].is_unsaved());
        finish_next(a, crate::transfer::TransferState::Failed("boom".into())).unwrap();
        finish_next(a, crate::transfer::TransferState::Complete).unwrap();
        held
    }

    fn queued_paths(a: &App) -> Vec<String> {
        let m = a.transfer_manager.clone().unwrap();
        std::iter::from_fn(|| m.take_next_pending())
            .map(|j| j.remote_path)
            .collect()
    }

    /// An unsaved batch's failures were only in memory, and `r` threw them
    /// away to look at the file, which the other blink still held.
    #[tokio::test]
    async fn an_unsaved_batchs_failures_are_retried_from_memory() {
        let (mut a, _cleanup) = checkpoint_app("unsaved-retry");
        let held = unsaved_batch_with_a_failure(&mut a);

        a.resume_walk(CheckpointKind::Download);

        assert!(logged(&a, "retrying 1 download"), "{:?}", a.log);
        assert_eq!(queued_paths(&a), ["/r/0"]);
        assert_eq!(
            on_disk_jobs(&a, CheckpointKind::Download),
            vec!["/r/theirs".to_string()],
            "the other blink's file is untouched",
        );
        drop(held);
    }

    /// With the other blink gone by the time of `r`, the file was resumed in
    /// place of this blink's failures: the other's batch ran, its own didn't.
    #[tokio::test]
    async fn an_unsaved_batchs_retry_never_resumes_the_file() {
        let (mut a, _cleanup) = checkpoint_app("unsaved-retry-released");
        let held = unsaved_batch_with_a_failure(&mut a);
        drop(held);

        a.resume_walk(CheckpointKind::Download);

        assert_eq!(queued_paths(&a), ["/r/0"]);
    }

    /// Jobs waiting for queue room weren't counted as live, so queueing the
    /// same files again put them in the checkpoint and the queue twice.
    #[tokio::test]
    async fn a_plan_skips_files_already_waiting_for_room() {
        let (mut a, _cleanup) = capped_app("overflow-requeue");
        a.dispatch_plan(
            vec![download(0), download(1), download(2), download(3)],
            CheckpointKind::Download,
        );
        assert_eq!(a.waiting_jobs[&CheckpointKind::Download].len(), 2);

        a.dispatch_plan(vec![download(2), download(3)], CheckpointKind::Download);

        assert!(
            logged(&a, "skipped 2 file(s) already queued or running"),
            "{:?}",
            a.log
        );
        assert_eq!(
            a.active_checkpoints[&CheckpointKind::Download].jobs.len(),
            4
        );
        assert_eq!(a.waiting_jobs[&CheckpointKind::Download].len(), 2);
    }

    /// Without a connection, `r` looked for a `default` checkpoint and said
    /// none was found.
    #[test]
    fn resuming_without_a_connection_says_so() {
        let mut a = app();
        a.resume_walk(CheckpointKind::Download);
        assert!(logged(&a, "not connected"), "{:?}", a.log);
        assert!(!logged(&a, "no checkpoint found"), "{:?}", a.log);
    }

    /// The lock follows the checkpoint to its new name, so another blink
    /// can't take it up mid-batch after a rename.
    #[tokio::test]
    async fn the_checkpoint_lock_follows_a_rename() {
        use crate::checkpoint::StoreLock;
        let (mut a, _cleanup) = checkpoint_app("lock-rename");
        let origin = crate::transport::origin_of(a.current_session.as_ref().unwrap());
        a.dispatch_plan(vec![download(0), download(1)], CheckpointKind::Download);

        a.open_save_session();
        a.save_session_input = "renamed-locked".into();
        a.handle_save_session(press(KeyCode::Enter));

        assert!(
            StoreLock::try_take("renamed-locked", &origin, CheckpointKind::Download)
                .unwrap()
                .is_none(),
            "held under the new name",
        );
        assert!(!a.active_checkpoints[&CheckpointKind::Download].is_unsaved());
    }

    /// `c` used to leave its job pending in the checkpoint, so the
    /// cancelled file came back on the next connect.
    #[tokio::test]
    async fn a_single_cancel_never_comes_back() {
        let (mut a, _cleanup) = checkpoint_app("single-cancel");
        a.dispatch_plan(vec![download(0)], CheckpointKind::Download);
        // `c` cancels a running job.
        let id = a
            .transfer_manager
            .as_ref()
            .unwrap()
            .take_next_pending()
            .unwrap()
            .id;
        a.pending_cancel = Some(crate::tui::state::PendingCancel::Single {
            queued: false,
            id,
            name: "0".into(),
        });
        a.previous_screen = Screen::Main;
        a.screen = Screen::ConfirmCancel;

        a.handle_key(press(KeyCode::Char('y')));

        let s = a.current_session.as_ref().unwrap();
        assert!(
            crate::checkpoint::offers_for(&s.name, &crate::transport::origin_of(s)).is_empty(),
            "a cancelled job is not offered again",
        );
        assert!(!a.active_checkpoints.contains_key(&CheckpointKind::Download));
    }

    /// One file of a batch cancelled with `c` is marked cancelled, and the
    /// rest of the batch keeps its checkpoint.
    #[tokio::test]
    async fn a_single_cancel_inside_a_batch_marks_only_that_job() {
        let (mut a, _cleanup) = checkpoint_app("single-cancel-batch");
        a.dispatch_plan(vec![download(0), download(1)], CheckpointKind::Download);
        // `c` cancels a running job: start the first.
        let id = a
            .transfer_manager
            .as_ref()
            .unwrap()
            .take_next_pending()
            .unwrap()
            .id;
        let (_, idx) = a.checkpoint_job_map[&id];
        a.pending_cancel = Some(crate::tui::state::PendingCancel::Single {
            queued: false,
            id,
            name: "1".into(),
        });
        a.previous_screen = Screen::Main;
        a.screen = Screen::ConfirmCancel;

        a.handle_key(press(KeyCode::Char('y')));

        let cp = &a.active_checkpoints[&CheckpointKind::Download];
        assert_eq!(
            cp.jobs[idx].status(),
            crate::checkpoint::JobStatus::Cancelled
        );
        assert_eq!(cp.pending_count(), 1, "the other job still runs");
    }

    /// A certificate trusted for this connection only stays out of the
    /// session file, even when the session is saved with ctrl+s.
    #[tokio::test]
    async fn saving_the_session_leaves_out_a_trust_once_pin() {
        let (mut a, _cleanup) = checkpoint_app("trust-once");
        let pin = "ab".repeat(32);
        {
            let s = a.current_session.as_mut().unwrap();
            s.protocol = crate::session::Protocol::Ftps;
            s.accept_invalid_certs = true;
            s.cert_sha256 = Some(pin.clone());
        }
        a.trust_once_pin = Some(pin.clone());

        a.open_save_session();
        a.save_session_input = "ftps-site".into();
        a.handle_save_session(press(KeyCode::Enter));

        let saved = Session::list_all()
            .unwrap()
            .into_iter()
            .find(|s| s.name == "ftps-site")
            .expect("saved");
        assert_eq!(
            saved.cert_sha256, None,
            "the pin was for this connection only"
        );
        assert_eq!(
            a.current_session.as_ref().unwrap().cert_sha256,
            Some(pin),
            "this connection still holds it",
        );
    }

    /// The manager's copy of job `id`, as the events about it carry.
    fn job_of(a: &App, id: u64) -> crate::transfer::TransferJob {
        a.transfer_manager.as_ref().unwrap().job(id).unwrap()
    }

    fn logged(a: &App, needle: &str) -> bool {
        a.log.iter().any(|l| l.message.contains(needle))
    }

    /// End job `id` as the dispatcher would: mark it in the manager, then
    /// deliver the event the mark sends.
    fn finish(a: &mut App, id: u64, failed: Option<&str>) {
        let m = a.transfer_manager.clone().unwrap();
        match failed {
            None => {
                m.mark(id, crate::transfer::TransferState::Complete);
                a.handle_transfer_event(TransferEvent::Complete(job_of(a, id)));
            }
            Some(error) => {
                m.mark(id, crate::transfer::TransferState::Failed(error.into()));
                a.handle_transfer_event(TransferEvent::Failed {
                    job: job_of(a, id),
                    error: error.into(),
                });
            }
        }
    }

    fn batch_ids(a: &App) -> Vec<u64> {
        let mut ids: Vec<u64> = a.checkpoint_job_map.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// A failure in a large batch used to leave one `failed:` line, which the
    /// rest of the batch's lines pushed out of the log long before it ended.
    /// The batch then finished on a run of `complete:` lines, which read as
    /// complete success, with the failed files' partials still on disk.
    #[tokio::test]
    async fn a_batch_with_failures_ends_with_a_line_that_says_so() {
        let (mut a, _cleanup) = checkpoint_app("summary-failed");
        a.dispatch_plan(
            vec![download(0), download(1), download(2)],
            CheckpointKind::Download,
        );
        let ids = batch_ids(&a);

        finish(&mut a, ids[0], Some("read /r/0: Timeout"));
        finish(&mut a, ids[1], None);
        assert!(!logged(&a, "batch finished"), "the batch is not over yet");
        finish(&mut a, ids[2], None);

        let last = a.log.back().unwrap();
        assert_eq!(last.level, LogLevel::Error, "{}", last.message);
        assert!(
            last.message.contains("1 of 3 failed") && last.message.contains("press r"),
            "{}",
            last.message,
        );
    }

    #[tokio::test]
    async fn a_batch_that_succeeds_ends_with_a_line_that_says_so() {
        let (mut a, _cleanup) = checkpoint_app("summary-ok");
        a.dispatch_plan(vec![download(0), download(1)], CheckpointKind::Download);
        for id in batch_ids(&a) {
            finish(&mut a, id, None);
        }
        let last = a.log.back().unwrap();
        assert_eq!(last.level, LogLevel::Success);
        assert_eq!(last.message, "download batch finished: all 2 complete");
    }

    /// The manager keeps only the newest finished jobs, so by the time the
    /// interface handles a job's event the manager may have dropped it.
    /// The summary used to find the job's batch there, and then never came.
    #[tokio::test]
    async fn a_batch_is_reported_after_the_manager_forgets_its_jobs() {
        let (mut a, _cleanup) = checkpoint_app("summary-forgotten");
        a.dispatch_plan(vec![download(0), download(1)], CheckpointKind::Download);
        let jobs: Vec<_> = batch_ids(&a).into_iter().map(|id| job_of(&a, id)).collect();
        a.transfer_manager = Some(TransferManager::new(1).0);
        a.handle_transfer_event(TransferEvent::Failed {
            job: jobs[0].clone(),
            error: "boom".into(),
        });
        a.handle_transfer_event(TransferEvent::Complete(jobs[1].clone()));
        assert!(logged(&a, "1 of 2 failed"), "{}", last_log(&a));
    }

    /// A cancelled job is not a failure: the user asked for it. Nor is
    /// it a red `failed:` line of its own; the cancel says so once.
    #[tokio::test]
    async fn a_cancelled_job_is_not_counted_or_logged_as_a_failure() {
        let (mut a, _cleanup) = checkpoint_app("summary-cancel");
        a.dispatch_plan(vec![download(0), download(1)], CheckpointKind::Download);
        let ids = batch_ids(&a);
        let m = a.transfer_manager.clone().unwrap();
        assert!(m.cancel(ids[0]));
        a.handle_transfer_event(TransferEvent::Cancelled(job_of(&a, ids[0])));
        assert!(!logged(&a, "failed:"), "{:?}", a.log);
        finish(&mut a, ids[1], None);
        assert_eq!(
            last_log(&a),
            "download batch finished: 1 complete, 1 cancelled"
        );
    }

    /// A cancel used to be recognised by its error reading "cancelled";
    /// a transport error saying the same was then counted as a cancel.
    #[tokio::test]
    async fn an_error_that_reads_cancelled_is_still_a_failure() {
        let (mut a, _cleanup) = checkpoint_app("summary-cancel-text");
        a.dispatch_plan(vec![download(0), download(1)], CheckpointKind::Download);
        let ids = batch_ids(&a);
        finish(&mut a, ids[0], Some("cancelled"));
        finish(&mut a, ids[1], None);
        assert!(logged(&a, "1 of 2 failed"), "{}", last_log(&a));
    }

    /// The failed jobs of a finished batch stay in its checkpoint, to be
    /// resumed. `r` took those entries for a batch still running and
    /// refused, so they could not be retried until the next connect.
    #[tokio::test]
    async fn the_failed_jobs_of_a_finished_batch_can_be_retried() {
        let (mut a, _cleanup) = checkpoint_app("retry-failed");
        a.dispatch_plan(
            vec![download(0), download(1), download(2)],
            CheckpointKind::Download,
        );
        let ids = batch_ids(&a);
        finish(&mut a, ids[0], Some("read /r/0: Timeout"));
        // Completed after the failure, so their marks are still held back
        // by the debounce when `r` reads the file.
        finish(&mut a, ids[1], None);
        finish(&mut a, ids[2], None);

        a.resume_walk(CheckpointKind::Download);

        assert!(!logged(&a, "still in flight"), "{}", last_log(&a));
        let m = a.transfer_manager.as_ref().unwrap();
        let queued: Vec<String> = m
            .snapshot()
            .into_iter()
            .filter(|j| j.state == crate::transfer::TransferState::Pending)
            .map(|j| j.remote_path)
            .collect();
        assert_eq!(queued, ["/r/0"], "only the failed download is retried");
        assert_eq!(
            a.active_checkpoints[&CheckpointKind::Download].jobs.len(),
            1,
            "the retry starts its own record rather than appending to the old one",
        );
    }

    /// While a batch still has jobs queued or running, `r` is still refused.
    #[tokio::test]
    async fn retrying_waits_for_the_batch_to_finish() {
        let (mut a, _cleanup) = checkpoint_app("retry-running");
        a.dispatch_plan(vec![download(0), download(1)], CheckpointKind::Download);
        let ids = batch_ids(&a);
        finish(&mut a, ids[0], Some("read /r/0: Timeout"));

        a.resume_walk(CheckpointKind::Download);

        assert!(logged(&a, "still in flight"), "{}", last_log(&a));
    }

    /// Downloading a file again while its first download is still queued or
    /// running used to start a second job on the same `.blink-part`, and the two
    /// corrupted it between them. The second must not be queued at all, and
    /// must not reach the checkpoint either: an entry nothing will run stays
    /// pending forever and blocks `r`.
    #[tokio::test]
    async fn a_file_already_queued_is_not_queued_again() {
        let (mut a, _cleanup) = checkpoint_app("dedupe");

        a.dispatch_plan(vec![download(0), download(1)], CheckpointKind::Download);
        a.dispatch_plan(vec![download(1), download(2)], CheckpointKind::Download);

        let (_, pending) = a.transfer_manager.as_ref().unwrap().queue_counts();
        assert_eq!(pending, 3, "download(1) must be queued once");
        let cp = a
            .active_checkpoints
            .get(&CheckpointKind::Download)
            .expect("the download checkpoint is tracked");
        assert_eq!(cp.jobs.len(), 3, "and recorded once");
        assert_eq!(a.checkpoint_job_map.len(), 3);
        assert!(
            logged(&a, "skipped 1 file(s) already queued or running"),
            "the user must be told why fewer jobs were queued",
        );
    }

    /// Two entries of one plan with the same destination — on a
    /// case-insensitive filesystem, `README` and `readme` from one server
    /// directory — are the same collision inside a single batch. The first
    /// wins; the second is named in the log, since it will not be fetched.
    #[tokio::test]
    async fn a_destination_repeated_within_one_batch_is_queued_once() {
        let (mut a, _cleanup) = checkpoint_app("dedupe-batch");

        a.dispatch_plan(
            vec![download(0), download(0), download(1)],
            CheckpointKind::Download,
        );

        let (_, pending) = a.transfer_manager.as_ref().unwrap().queue_counts();
        assert_eq!(pending, 2);
        let cp = a.active_checkpoints.get(&CheckpointKind::Download).unwrap();
        assert_eq!(cp.jobs.len(), 2);
        assert!(
            logged(&a, "not downloading /r/0"),
            "a file that will not be fetched must be named",
        );
    }

    /// Uploads collide on the remote path, not the local one.
    #[tokio::test]
    async fn an_upload_already_queued_is_not_queued_again() {
        let (mut a, _cleanup) = checkpoint_app("dedupe-up");

        a.dispatch_plan(vec![upload(0)], CheckpointKind::Upload);
        a.dispatch_plan(vec![upload(0), upload(1)], CheckpointKind::Upload);

        let (_, pending) = a.transfer_manager.as_ref().unwrap().queue_counts();
        assert_eq!(pending, 2);
        assert!(logged(&a, "skipped 1 file(s) already queued or running"));
    }

    // -- jobs that did not fit in the queue ----------------------------------
    //
    // A batch that met a full queue left the rest `pending` in the checkpoint
    // with no job ids, so nothing ever ran them, the checkpoint never settled,
    // and the "press r" the log suggested was refused for the whole session.
    // They now wait in order and are queued as earlier jobs finish.

    /// An app whose queue holds two pending jobs.
    fn capped_app(tag: &str) -> (App, crate::paths::TestHome) {
        let (mut a, home) = checkpoint_app(tag);
        a.transfer_manager = Some(TransferManager::with_queue_cap(1, 2));
        (a, home)
    }

    /// Start the next queued job and report it finished, as the dispatcher
    /// would. Returns its id, or `None` when nothing is queued.
    fn finish_next(a: &mut App, state: crate::transfer::TransferState) -> Option<u64> {
        let m = a.transfer_manager.clone().unwrap();
        let job = m.take_next_pending()?;
        let event = match &state {
            crate::transfer::TransferState::Failed(e) => TransferEvent::Failed {
                job: job.clone(),
                error: e.clone(),
            },
            _ => TransferEvent::Complete(job.clone()),
        };
        m.mark(job.id, state);
        a.handle_transfer_event(event);
        Some(job.id)
    }

    fn pending(a: &App) -> usize {
        a.transfer_manager.as_ref().unwrap().queue_counts().1
    }

    #[tokio::test]
    async fn jobs_that_did_not_fit_are_queued_as_earlier_ones_finish() {
        let (mut a, _cleanup) = capped_app("overflow");

        a.dispatch_plan(
            vec![
                download(0),
                download(1),
                download(2),
                download(3),
                download(4),
            ],
            CheckpointKind::Download,
        );
        assert_eq!(pending(&a), 2, "the queue takes what fits");
        assert!(
            logged(&a, "3 job(s) will be queued as earlier ones finish"),
            "the log must say the rest are coming, not ask for `r`",
        );

        let mut finished = 0;
        while finish_next(&mut a, crate::transfer::TransferState::Complete).is_some() {
            finished += 1;
            assert!(pending(&a) <= 2, "never past the cap");
        }
        assert_eq!(finished, 5, "every job ran, the overflow included");
        assert!(
            !a.active_checkpoints.contains_key(&CheckpointKind::Download),
            "with everything done the checkpoint settles",
        );
    }

    #[tokio::test]
    async fn a_failed_job_makes_room_too() {
        let (mut a, _cleanup) = capped_app("overflow-fail");

        a.dispatch_plan(
            vec![download(0), download(1), download(2)],
            CheckpointKind::Download,
        );
        finish_next(
            &mut a,
            crate::transfer::TransferState::Failed("boom".into()),
        );
        assert_eq!(pending(&a), 2, "the waiting job was queued");
    }

    #[tokio::test]
    async fn cancelling_a_batch_cancels_its_waiting_jobs() {
        let (mut a, _cleanup) = capped_app("overflow-cancel");

        a.dispatch_plan(
            vec![download(0), download(1), download(2), download(3)],
            CheckpointKind::Download,
        );
        // Job ids start at 1 in a fresh manager.
        let batch_id = a
            .transfer_manager
            .as_ref()
            .unwrap()
            .job(1)
            .and_then(|j| j.batch_id)
            .expect("a multi-job plan is a batch");

        a.pending_cancel = Some(crate::tui::state::PendingCancel::Batch {
            batch_id,
            active: 0,
            pending: 2,
            cursor_name: "x".into(),
        });
        a.handle_confirm_cancel(press(KeyCode::Char('y')));

        assert!(
            finish_next(&mut a, crate::transfer::TransferState::Complete).is_none(),
            "nothing of the cancelled batch may be queued afterwards",
        );
        assert!(
            !a.active_checkpoints.contains_key(&CheckpointKind::Download),
            "a fully cancelled batch leaves nothing to resume",
        );
    }

    /// Jobs waiting outside the queue for room are cancelled with their
    /// batch, and the question and the log count them: both counted only
    /// the manager's queue.
    #[tokio::test]
    async fn a_batch_cancel_counts_the_jobs_waiting_for_room() {
        let (mut a, _cleanup) = capped_app("overflow-count");
        a.dispatch_plan(
            vec![download(0), download(1), download(2), download(3)],
            CheckpointKind::Download,
        );
        a.active_pane = Pane::Transfers;
        a.transfer_cursor = 0;

        a.request_cancel_selected_batch();
        assert!(
            matches!(
                a.pending_cancel,
                Some(crate::tui::state::PendingCancel::Batch {
                    active: 0,
                    pending: 4,
                    ..
                })
            ),
            "{:?}",
            a.pending_cancel
        );
        a.handle_confirm_cancel(press(KeyCode::Char('y')));

        assert!(
            logged(&a, "cancelled batch: 0 active + 4 queued"),
            "{:?}",
            a.log
        );
    }

    #[tokio::test]
    async fn a_waiting_job_that_became_a_duplicate_is_cancelled_not_stranded() {
        let (mut a, _cleanup) = capped_app("overflow-dup");

        a.dispatch_plan(
            vec![download(0), download(1), download(2)],
            CheckpointKind::Download,
        );
        // download(2) waits. Both queued jobs start, which makes room, and a
        // second Ctrl-D queues download(2) by hand in that room. When the
        // first finishes, the waiting entry finds its destination taken.
        let m = a.transfer_manager.clone().unwrap();
        let first = m.take_next_pending().unwrap();
        m.take_next_pending().unwrap();
        m.enqueue_download("/r/2".into(), "/l/2".into()).unwrap();
        m.mark(first.id, crate::transfer::TransferState::Complete);
        a.handle_transfer_event(TransferEvent::Complete(job_of(&a, first.id)));
        assert!(
            a.waiting_jobs
                .get(&CheckpointKind::Download)
                .is_none_or(|q| q.is_empty()),
            "the waiting entry was dealt with, not left waiting",
        );

        let cp = a.active_checkpoints.get(&CheckpointKind::Download).unwrap();
        assert_eq!(
            cp.pending_count(),
            1,
            "only download(1) is still owed; the duplicate entry must not wait forever",
        );
    }

    /// Room can appear before any job finishes — a job starting frees its
    /// pending slot. A new batch must not take that room ahead of jobs that
    /// have been waiting for it.
    #[tokio::test]
    async fn a_new_batch_waits_behind_jobs_already_waiting() {
        let (mut a, _cleanup) = capped_app("overflow-order");

        a.dispatch_plan(
            vec![download(0), download(1), download(2)],
            CheckpointKind::Download,
        );
        let m = a.transfer_manager.clone().unwrap();
        m.take_next_pending().unwrap(); // room for one now

        a.dispatch_plan(vec![download(5)], CheckpointKind::Download);
        let queued: Vec<String> = (1..=10)
            .filter_map(|id| m.job(id))
            .filter(|j| j.state == crate::transfer::TransferState::Pending)
            .map(|j| j.remote_path)
            .collect();
        assert!(
            queued.contains(&"/r/2".to_string()) && !queued.contains(&"/r/5".to_string()),
            "the waiting job takes the room, the new one waits: {queued:?}",
        );
    }

    #[tokio::test]
    async fn disconnecting_forgets_waiting_jobs_but_the_checkpoint_keeps_them() {
        let (mut a, _cleanup) = capped_app("overflow-disconnect");
        let name = a.current_session.as_ref().unwrap().name.clone();
        let origin = crate::transport::origin_of(a.current_session.as_ref().unwrap());

        a.dispatch_plan(
            vec![download(0), download(1), download(2)],
            CheckpointKind::Download,
        );
        a.disconnect();

        assert!(a.waiting_jobs.is_empty(), "the next session starts clean");
        let offers = crate::checkpoint::offers_for(&name, &origin);
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].remaining, 3, "the waiting job is still on disk");
    }

    #[tokio::test]
    async fn disconnecting_clears_checkpoint_state() {
        // A new connection gets a fresh TransferManager whose job ids restart
        // at 1. Leaving the old id map in place lets a new job's id collide
        // with a stale entry and mark the wrong checkpoint entry done.
        let (mut a, _cleanup) = checkpoint_app("disconnect");
        a.dispatch_plan(vec![download(0), download(1)], CheckpointKind::Download);
        a.pending_offers = std::collections::VecDeque::from(vec![offer(CheckpointKind::Download)]);
        assert!(
            !a.active_checkpoints.is_empty(),
            "fixture must set up state"
        );
        assert!(!a.checkpoint_job_map.is_empty());

        a.disconnect();

        assert!(
            a.active_checkpoints.is_empty(),
            "a checkpoint from the previous connection must not survive it",
        );
        assert!(
            a.checkpoint_job_map.is_empty(),
            "stale job ids must not survive"
        );
        assert!(
            a.pending_offers.is_empty(),
            "a queued offer from the previous connection must not survive it",
        );
    }

    #[tokio::test]
    async fn disconnecting_clears_host_key_modal_state() {
        // Same class of connection-scoped leftover as the checkpoint maps
        // above: a pending host-key prompt or "changed" modal belongs to the
        // connection being torn down, not to whatever connects next.
        let mut a = app();
        a.pending_host_key = Some(pending_host_key());
        a.host_key_changed_info = Some(changed_info());

        a.disconnect();

        assert!(
            a.pending_host_key.is_none(),
            "a stale host-key prompt must not survive disconnect",
        );
        assert!(
            a.host_key_changed_info.is_none(),
            "a stale host-key-changed modal must not survive disconnect",
        );
    }

    // -- the completion path must not fsync per job ------------------------
    //
    // `settle_checkpoint` decides whether a state change reaches disk now or
    // is coalesced. An earlier draft of the per-batch work flushed
    // unconditionally, which put an fsync on every completed job — a batch
    // can be 100k of them. The suite was green with that in place; nothing
    // described the contract until these.

    #[tokio::test]
    async fn completing_a_job_coalesces_its_mark_instead_of_writing() {
        let (mut a, _cleanup) = checkpoint_app("debounce");
        a.dispatch_plan(
            vec![download(0), download(1), download(2)],
            CheckpointKind::Download,
        );
        // `dispatch_plan` persists the plan up front, so the checkpoint
        // starts clean and inside the debounce interval.
        let ids: Vec<u64> = a.checkpoint_job_map.keys().copied().collect();
        assert!(
            !a.active_checkpoints[&CheckpointKind::Download].is_dirty(),
            "the initial plan write is unconditional",
        );

        a.handle_transfer_event(TransferEvent::Complete(job_of(&a, ids[0])));

        // Two jobs still pending, so this took the flush branch rather than
        // the drop-the-checkpoint branch. The mark must be held, not written.
        // (The interval is 250ms; these are two function calls.)
        assert!(
            a.active_checkpoints[&CheckpointKind::Download].is_dirty(),
            "a completed job forced a write instead of coalescing",
        );
    }

    /// A held-back mark used to be written only by the next mark. With
    /// small files done inside the window and then one long transfer, there
    /// was none for as long as that took: killed meanwhile, blink took the
    /// finished files for unfinished and transferred them again, over
    /// whatever was there by then. The run loop writes it once it is due.
    #[tokio::test]
    async fn a_held_back_mark_is_written_once_due_though_no_mark_follows() {
        let (mut a, _cleanup) = checkpoint_app("due-with-no-event");
        a.dispatch_plan(vec![download(0), download(1)], CheckpointKind::Download);
        let ids = batch_ids(&a);
        finish(&mut a, ids[0], None);
        let done_on_disk = |a: &App| {
            let s = a.current_session.as_ref().unwrap();
            let origin = crate::transport::origin_of(s);
            crate::checkpoint::Checkpoint::load(&s.name, &origin, CheckpointKind::Download)
                .unwrap()
                .unwrap()
                .done_count()
        };

        a.after_event();
        assert_eq!(done_on_disk(&a), 0, "inside the window, it is still held");

        a.active_checkpoints
            .get_mut(&CheckpointKind::Download)
            .unwrap()
            .age_last_write(std::time::Duration::from_secs(1));
        a.after_event();
        assert_eq!(done_on_disk(&a), 1);
        assert!(!a.active_checkpoints[&CheckpointKind::Download].is_dirty());
    }

    /// A batch with a failure keeps its checkpoint, and when its last job
    /// completes inside the window that mark was held back with nothing to
    /// follow it. The batch ending writes it.
    #[tokio::test]
    async fn a_batch_ending_on_a_completion_writes_the_marks_held_back() {
        let (mut a, _cleanup) = checkpoint_app("batch-end");
        a.dispatch_plan(
            vec![download(0), download(1), download(2)],
            CheckpointKind::Download,
        );
        let ids = batch_ids(&a);
        finish(&mut a, ids[0], Some("disk full"));
        finish(&mut a, ids[1], None);
        assert!(
            a.active_checkpoints[&CheckpointKind::Download].is_dirty(),
            "mid-batch, a completion is still coalesced",
        );

        finish(&mut a, ids[2], None);

        assert!(!a.active_checkpoints[&CheckpointKind::Download].is_dirty());
        let s = a.current_session.as_ref().unwrap();
        let on_disk = crate::checkpoint::Checkpoint::load(
            &s.name,
            &crate::transport::origin_of(s),
            CheckpointKind::Download,
        )
        .unwrap()
        .unwrap();
        assert_eq!(on_disk.done_count(), 2);
    }

    /// Each failure used to write the whole checkpoint, on this thread: a
    /// large batch on a full disk froze the interface.
    #[tokio::test]
    async fn a_failure_writes_at_once_only_when_it_ends_the_batch() {
        let (mut a, _cleanup) = checkpoint_app("debounce-failed");
        a.dispatch_plan(
            vec![download(0), download(1), download(2)],
            CheckpointKind::Download,
        );
        let ids = batch_ids(&a);
        finish(&mut a, ids[0], None);

        finish(&mut a, ids[1], Some("disk full"));
        assert!(
            a.active_checkpoints[&CheckpointKind::Download].is_dirty(),
            "a failure mid-batch forced a write instead of coalescing",
        );

        finish(&mut a, ids[2], Some("disk full"));
        assert!(
            !a.active_checkpoints[&CheckpointKind::Download].is_dirty(),
            "no later mark would write these",
        );
    }

    /// A failed file transferred again by hand left its old entry pending,
    /// and the next `r` transferred it once more over the result.
    #[tokio::test]
    async fn redoing_a_failed_job_by_hand_settles_its_old_entry() {
        let (mut a, _cleanup) = checkpoint_app("redone");
        let mkdir = || crate::tui::plan::PlannedJob::Mkdir {
            remote_path: "/r/d".into(),
        };
        a.dispatch_plan(vec![mkdir(), upload(0), upload(1)], CheckpointKind::Upload);
        for id in batch_ids(&a) {
            finish(&mut a, id, Some("boom"));
        }

        a.dispatch_plan(vec![mkdir(), upload(0)], CheckpointKind::Upload);
        let unfinished: Vec<bool> = a.active_checkpoints[&CheckpointKind::Upload]
            .jobs
            .iter()
            .map(|j| j.needs_resume())
            .collect();
        assert_eq!(unfinished, [false, false, true, true, true]);
        for id in batch_ids(&a) {
            finish(&mut a, id, None);
        }

        a.resume_walk(CheckpointKind::Upload);
        assert_eq!(queued_paths(&a), ["/r/1"], "only what is still undone");
    }

    #[tokio::test]
    async fn cancelling_a_batch_writes_immediately() {
        // The other side of the contract: a cancel is exactly the state the
        // user would lose by quitting straight afterwards, so it is forced
        // rather than coalesced.
        let (mut a, _cleanup) = checkpoint_app("force");
        a.dispatch_plan(
            vec![download(0), download(1), download(2)],
            CheckpointKind::Download,
        );
        let ids: Vec<u64> = a.checkpoint_job_map.keys().copied().collect();

        // Dirty the checkpoint, then cancel one job of the batch.
        a.handle_transfer_event(TransferEvent::Complete(job_of(&a, ids[0])));
        assert!(a.active_checkpoints[&CheckpointKind::Download].is_dirty());

        a.cancel_batch_in_checkpoint(&ids[1..2]);

        assert!(
            !a.active_checkpoints[&CheckpointKind::Download].is_dirty(),
            "a cancel must reach disk rather than waiting out the interval",
        );
    }

    #[tokio::test]
    async fn upload_and_download_batches_keep_separate_checkpoints() {
        // A single slot meant an upload batch displaced a running download
        // batch, across directions as well as within one.
        let (mut a, _cleanup) = checkpoint_app("kinds");

        a.dispatch_plan(vec![download(0), download(1)], CheckpointKind::Download);
        a.dispatch_plan(vec![upload(0), upload(1)], CheckpointKind::Upload);

        assert_eq!(
            a.active_checkpoints.len(),
            2,
            "each direction tracks its own batch",
        );
        assert_eq!(a.checkpoint_job_map.len(), 4);
    }

    #[tokio::test]
    async fn cancelling_one_batch_leaves_the_other_direction_alone() {
        let (mut a, _cleanup) = checkpoint_app("cancel");

        a.dispatch_plan(vec![download(0), download(1)], CheckpointKind::Download);
        let dl_ids: Vec<u64> = a.checkpoint_job_map.keys().copied().collect();
        a.dispatch_plan(vec![upload(0)], CheckpointKind::Upload);

        a.cancel_batch_in_checkpoint(&dl_ids);

        assert!(
            a.active_checkpoints.contains_key(&CheckpointKind::Upload),
            "the upload batch must survive a download cancel",
        );
        assert!(
            !a.active_checkpoints.contains_key(&CheckpointKind::Download),
            "the cancelled download batch has nothing left to resume",
        );
    }

    // -- pane refresh ------------------------------------------------------

    #[tokio::test]
    async fn refreshing_the_remote_pane_keeps_showing_the_current_listing() {
        // Refreshing in place used to blank the pane and only repopulate when
        // the listing came back — which, behind a recursive walk holding the
        // connection, could be minutes.
        let mut a = app();
        a.transport = Some(Arc::new(Mutex::new(
            Box::new(crate::transport::mock::MockTransport::new()) as Box<dyn Transport>,
        )));
        a.remote.path = "/srv".into();
        a.remote
            .set_entries(vec![PaneEntry::new("a.txt".into(), false, 1)]);

        a.refresh_remote_pane("/srv".to_string());

        assert_eq!(
            a.remote.entries.len(),
            1,
            "an in-place refresh must not blank the pane while it waits",
        );
    }

    /// Navigating with a filter on left the old folder's rows in the
    /// filter's copy, and the selection with them: Ctrl-D before the new
    /// listing arrived downloaded the old folder's names from the new one.
    #[tokio::test]
    async fn navigating_away_forgets_the_filtered_rows_and_the_selection() {
        let mut a = app();
        a.transport = Some(Arc::new(Mutex::new(
            Box::new(crate::transport::mock::MockTransport::new()) as Box<dyn Transport>,
        )));
        a.remote.path = "/srv".into();
        a.remote.set_entries(vec![
            PaneEntry::new("sub".into(), true, 0),
            PaneEntry::new("subtitles.srt".into(), false, 1),
        ]);
        a.remote.set_filter("sub".into());
        a.remote.cursor = 1;
        a.remote.toggle_selected();

        a.refresh_remote_pane("/srv/sub".to_string());

        assert!(
            a.remote.selection().is_empty(),
            "{:?}",
            a.remote.selection()
        );
        assert!(a.remote.all_rows().is_empty());
        assert_eq!(a.remote.filter, None);
    }

    // -- a session's local folder ----------------------------------------------

    #[test]
    fn a_local_dir_that_exists_is_used_as_is() {
        let home = crate::paths::test_home();
        assert_eq!(
            resolve_local_dir(home.path()),
            Some(home.path().to_path_buf())
        );
    }

    #[test]
    fn a_local_dir_that_is_missing_or_a_file_is_not_used() {
        let home = crate::paths::test_home();
        assert_eq!(resolve_local_dir(&home.path().join("missing")), None);
        let file = home.path().join("file");
        std::fs::write(&file, b"").unwrap();
        assert_eq!(resolve_local_dir(&file), None);
    }

    #[test]
    fn a_tilde_means_the_home_folder() {
        let Some(user) = directories::UserDirs::new() else {
            return;
        };
        let real_home = user.home_dir().to_path_buf();
        let want = real_home.is_dir().then(|| real_home.clone());
        assert_eq!(resolve_local_dir(std::path::Path::new("~")), want);
        assert_eq!(
            resolve_local_dir(std::path::Path::new("~/surely-not-a-folder-blink-made")),
            None
        );
        // `~user` is not expanded: it names a folder called `~user`.
        assert_eq!(resolve_local_dir(std::path::Path::new("~root")), None);
    }

    // -- local folders of a download ------------------------------------------

    /// An app whose download plan into `home` conflicts, waiting at the
    /// overwrite prompt; returns the folder the plan would create.
    fn at_download_overwrite_prompt(home: &crate::paths::TestHome) -> (App, std::path::PathBuf) {
        let mut a = app_with_manager();
        a.screen = Screen::Main;
        let dir = home.path().join("tree").join("empty");
        let existing = home.path().join("existing.txt");
        std::fs::write(&existing, b"old").unwrap();
        a.handle_app_event(AppEvent::WalkComplete {
            connection: a.connection,
            plan: vec![crate::tui::plan::PlannedJob::Download {
                remote_path: "/r/existing.txt".into(),
                local_path: existing,
            }],
            conflict_indices: vec![0],
            symlinks_skipped: 0,
            unencodable_skipped: 0,
            unreadable_skipped: 0,
            unsafe_skipped: 0,
            unverifiable_uploads: 0,
            local_dirs: vec![dir.clone()],
            refused: Vec::new(),
            kind: CheckpointKind::Download,
        });
        assert_eq!(a.screen, Screen::ConfirmOverwrite);
        // The prompt opened on its own, so it ignores keys for a moment;
        // these tests answer it as a user would after reading it.
        a.prompt_ready_at = None;
        (a, dir)
    }

    #[tokio::test]
    async fn declining_a_download_at_the_prompt_creates_no_folders() {
        let home = crate::paths::test_home();
        let (mut a, dir) = at_download_overwrite_prompt(&home);
        a.dispatch_key(press(KeyCode::Esc));
        assert_eq!(a.screen, Screen::Main, "the prompt was answered");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!dir.exists());
        assert!(!dir.parent().unwrap().exists());
    }

    #[tokio::test]
    async fn going_ahead_with_a_download_creates_its_folders() {
        let home = crate::paths::test_home();
        let (mut a, dir) = at_download_overwrite_prompt(&home);
        a.dispatch_key(press(KeyCode::Char('s')));
        assert_eq!(a.screen, Screen::Main, "the prompt was answered");
        let made = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !dir.is_dir() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(made.is_ok(), "{} was not created", dir.display());
    }

    // -- downloading a remote symlink ------------------------------------------

    /// Plan a download of the remote entry `name`, listed as a symlink in
    /// `/srv`, from a server holding `files`; return the planned jobs.
    async fn plan_download_of_link(
        name: &str,
        files: &[&str],
    ) -> Vec<crate::tui::plan::PlannedJob> {
        let home = crate::paths::test_home();
        let mut mock = crate::transport::mock::MockTransport::new();
        for f in files {
            mock = mock.with_file(f, b"x");
        }
        let mut a = app();
        a.local.path = home.path().display().to_string();
        a.remote.path = "/srv".into();
        a.remote.set_entries(vec![PaneEntry {
            is_link: true,
            ..PaneEntry::new(name.into(), false, 0)
        }]);
        a.transport = Some(Arc::new(Mutex::new(Box::new(mock) as Box<dyn Transport>)));
        a.transfer_manager = Some(TransferManager::new(1).0);
        let mut events = a.app_event_rx.take().unwrap();

        a.enqueue_downloads(vec![(name.into(), false)]);

        loop {
            match events.recv().await.unwrap() {
                AppEvent::WalkComplete { plan, .. } => return plan,
                AppEvent::WalkFailed { error, .. } => panic!("{error}"),
                _ => {}
            }
        }
    }

    /// A remote symlink lists as not a folder: its listing can't say what
    /// it points at. Downloading a link to a folder used to fetch it as a
    /// file, which the server refused.
    #[tokio::test]
    async fn downloading_a_link_to_a_folder_downloads_the_folder() {
        let plan = plan_download_of_link("link", &["/srv/link/a.txt"]).await;
        let remotes: Vec<&str> = plan
            .iter()
            .filter_map(|j| match j {
                crate::tui::plan::PlannedJob::Download { remote_path, .. } => {
                    Some(remote_path.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(remotes, ["/srv/link/a.txt"]);
    }

    #[tokio::test]
    async fn downloading_a_link_to_a_file_downloads_the_file() {
        let plan = plan_download_of_link("flink", &["/srv/flink"]).await;
        assert!(
            matches!(
                plan.as_slice(),
                [crate::tui::plan::PlannedJob::Download { remote_path, .. }]
                    if remote_path == "/srv/flink"
            ),
            "{plan:?}"
        );
    }

    // -- help scrolling -------------------------------------------------------
    //
    // Help is taller than an 80x24 terminal, so it scrolls. The limit comes
    // from where help was last drawn.

    fn help_on_80x24() -> App {
        let mut a = app_on_main(1);
        a.dispatch_key(press(KeyCode::Char('?')));
        assert_eq!(a.screen, Screen::Help);
        super::tests_support::draw_sized(&a, 80, 24);
        a
    }

    #[test]
    fn help_scrolls_down_and_stops_at_the_end() {
        let mut a = help_on_80x24();
        let max = crate::tui::views::help::max_scroll(&a);
        assert!(max > 0, "help should not fit 80x24");

        a.dispatch_key(press(KeyCode::Down));
        assert_eq!(a.help_scroll, 1);
        a.dispatch_key(press(KeyCode::Char('j')));
        assert_eq!(a.help_scroll, 2);
        a.dispatch_key(press(KeyCode::Char('k')));
        assert_eq!(a.help_scroll, 1);

        a.dispatch_key(press(KeyCode::End));
        assert_eq!(a.help_scroll, max);
        a.dispatch_key(press(KeyCode::Down));
        assert_eq!(a.help_scroll, max, "no scrolling past the end");

        a.dispatch_key(press(KeyCode::Char('g')));
        assert_eq!(a.help_scroll, 0);
        a.dispatch_key(press(KeyCode::Up));
        assert_eq!(a.help_scroll, 0, "no scrolling past the top");
    }

    #[test]
    fn help_pages_by_its_visible_height() {
        let mut a = help_on_80x24();
        let page = usize::from(a.hit.get().help_body.unwrap().height);
        let max = crate::tui::views::help::max_scroll(&a);

        a.dispatch_key(press(KeyCode::PageDown));
        assert_eq!(a.help_scroll, page.min(max));
        a.dispatch_key(press(KeyCode::PageUp));
        assert_eq!(a.help_scroll, 0);
    }

    #[test]
    fn help_reopens_at_the_top() {
        let mut a = help_on_80x24();
        a.dispatch_key(press(KeyCode::End));
        assert!(a.help_scroll > 0);
        a.dispatch_key(press(KeyCode::Esc));
        assert_eq!(a.screen, Screen::Main);

        a.dispatch_key(press(KeyCode::Char('?')));
        assert_eq!(a.help_scroll, 0);
    }

    #[test]
    fn the_wheel_scrolls_help_only_over_its_body() {
        use crossterm::event::{MouseEvent, MouseEventKind};
        let mut a = help_on_80x24();
        let body = a.hit.get().help_body.unwrap();
        let wheel = |column, row| MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        };

        a.handle_mouse(wheel(0, 0));
        assert_eq!(a.help_scroll, 0, "outside the modal");

        a.handle_mouse(wheel(body.x, body.y));
        assert!(a.help_scroll > 0);
    }

    #[test]
    fn help_that_fits_does_not_scroll() {
        let mut a = app_on_main(1);
        a.dispatch_key(press(KeyCode::Char('?')));
        super::tests_support::draw_sized(&a, 120, 60);
        a.dispatch_key(press(KeyCode::Down));
        a.dispatch_key(press(KeyCode::End));
        assert_eq!(a.help_scroll, 0);
    }

    // -- the hit map -----------------------------------------------------------
    //
    // Mouse clicks are matched against where things were last drawn. These
    // draw into a TestBackend and read the recorded areas back, checking
    // each against the text the renderer actually put there.

    use super::tests_support::{app_on_main, draw, draw_sized};

    fn text_at(buf: &ratatui::buffer::Buffer, r: ratatui::layout::Rect) -> String {
        (r.x..r.x + r.width)
            .map(|x| buf[(x, r.y)].symbol().to_string())
            .collect()
    }

    #[test]
    fn the_file_list_area_is_recorded_where_its_rows_are_drawn() {
        let a = app_on_main(5);
        let buf = draw(&a);
        let list = a.hit.get().local_list.expect("recorded");
        let first = ratatui::layout::Rect { height: 1, ..list };
        assert!(
            text_at(&buf, first).contains("file000"),
            "{:?}",
            text_at(&buf, first)
        );
        assert!(a.hit.get().local_pane.unwrap().width > list.width);
    }

    #[test]
    fn the_bottom_tabs_are_recorded_over_their_labels() {
        let a = app_on_main(0);
        let buf = draw(&a);
        assert_eq!(
            text_at(&buf, a.hit.get().transfers_tab.unwrap()),
            " TRANSFERS "
        );
        assert_eq!(text_at(&buf, a.hit.get().log_tab.unwrap()), " LOG ");
    }

    /// Too narrow for the title, ratatui cuts the labels short; their
    /// areas must not run on past what is drawn, or a click on the pane's
    /// corner switches to a tab nobody can see.
    #[test]
    fn the_bottom_tabs_answer_only_where_the_title_is_drawn() {
        let a = app_on_main(0);
        let buf = draw_sized(&a, 16, 24);
        let pane = a.hit.get().bottom_pane.expect("recorded");
        for (label, tab) in [
            (" TRANSFERS ", a.hit.get().transfers_tab),
            (" LOG ", a.hit.get().log_tab),
        ] {
            let Some(tab) = tab else { continue };
            assert!(
                tab.right() < pane.right(),
                "{label:?} reaches the pane's corner: {tab:?} in {pane:?}"
            );
            // What it covers is the part of its label that is drawn.
            assert_eq!(text_at(&buf, tab), label[..usize::from(tab.width)]);
        }
        // Unclipped, LOG's area ran three columns past the 16-column screen.
        assert!(a.hit.get().log_tab.unwrap().width < 5);
    }

    #[test]
    fn the_session_rows_are_recorded_below_their_heading() {
        let mut a = app();
        a.sessions = vec![Session::from_url("sftp://me@alpha.example").unwrap()];
        let buf = draw(&a);
        let rows = a.hit.get().session_list.expect("recorded");
        assert!(
            text_at(&buf, ratatui::layout::Rect { height: 1, ..rows }).contains("alpha.example")
        );
    }

    /// A certificate's fingerprint is wider than the modal; all of it must
    /// be drawn, or the user can't compare it.
    #[test]
    fn a_certificate_prompt_draws_the_whole_fingerprint() {
        use sha2::{Digest, Sha256};
        let hex: String = Sha256::digest(b"cert")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let fingerprint = crate::transport::ftps::colon_hex(&hex);
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let mut a = app();
        a.pending_host_key = Some(PendingHostKey {
            subject: crate::tui::event::TrustSubject::FtpsCertificate,
            host: "h:21".into(),
            key_type: "TLS certificate, SHA-256".into(),
            fingerprint: fingerprint.clone(),
            decision_tx: Some(tx),
            opened_at: std::time::Instant::now(),
        });
        a.screen = Screen::ConfirmHostKey;
        let buf = draw(&a);
        let area = buf.area;
        let text: String = (area.y..area.y + area.height)
            .map(|y| {
                text_at(
                    &buf,
                    ratatui::layout::Rect {
                        y,
                        height: 1,
                        ..area
                    },
                )
            })
            .collect::<String>()
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '│' && *c != ':')
            .collect();
        assert!(text.contains("unknowncertificate"));
        assert!(
            text.contains(&hex.to_ascii_uppercase()),
            "every byte pair is drawn, in order"
        );
    }

    /// The local pane left out entries it couldn't read without a word;
    /// it says so once per change, as the remote pane does.
    #[test]
    fn unreadable_local_entries_are_reported_once_per_change() {
        let mut a = app_on_main(0);
        let listed = |a: &mut App, unreadable: usize| {
            let path = a.local.path.clone();
            a.handle_app_event(AppEvent::LocalListed {
                path,
                entries: vec![PaneEntry::new("ok.txt".into(), false, 1)],
                unreadable,
            });
        };
        let warnings = |a: &App| {
            a.log
                .iter()
                .filter(|l| l.message.contains("couldn't be read"))
                .count()
        };

        listed(&mut a, 2);
        assert!(
            logged(&a, "2 entries in /l couldn't be read"),
            "{:?}",
            a.log
        );
        listed(&mut a, 2);
        assert_eq!(
            warnings(&a),
            1,
            "an unchanged folder isn't warned about again"
        );
        listed(&mut a, 0);
        listed(&mut a, 2);
        assert_eq!(warnings(&a), 2, "said again once it changed");
    }

    // -- connect attempts --------------------------------------------------

    /// Whether `task` ends as cancelled within a few seconds. Bounded, so a
    /// task left running fails the test rather than hanging it.
    async fn stopped(task: tokio::task::JoinHandle<()>) -> bool {
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .is_ok_and(|r| r.is_err_and(|e| e.is_cancelled()))
    }

    /// An app with session B's connect pending as attempt 2, after attempt
    /// 1 (to A) was cancelled.
    fn connecting_again() -> App {
        let mut a = app();
        let mut b = Session::from_url("sftp://me@b.example").unwrap();
        b.name = "b".into();
        a.pending_session = Some(b);
        a.pending_password = Some(zeroize::Zeroizing::new("b-password".into()));
        a.connect_attempt = 2;
        a.screen = Screen::Connection;
        a
    }

    /// An encrypted key asks for its passphrase; asked again after one was
    /// tried, it says the last was wrong, with the field wiped for the
    /// next. One for an attempt since replaced changes nothing.
    #[test]
    fn a_key_needing_its_passphrase_asks_and_says_when_one_was_wrong() {
        let mut a = connecting_again();
        a.handle_app_event(AppEvent::ConnectKeyNeedsPassphrase { attempt: 1 });
        assert_eq!(a.screen, Screen::Connection, "a stale attempt's");

        a.handle_app_event(AppEvent::ConnectKeyNeedsPassphrase { attempt: 2 });
        assert_eq!(a.screen, Screen::KeyPassphrasePrompt);
        assert_eq!(a.passphrase_error, None, "nothing tried yet");

        let capacity = a.passphrase_input.capacity();
        a.passphrase_input.push_str("wrong");
        a.passphrase_attempted = true;
        a.screen = Screen::Connection;
        a.handle_app_event(AppEvent::ConnectKeyNeedsPassphrase { attempt: 2 });
        assert_eq!(a.screen, Screen::KeyPassphrasePrompt);
        assert_eq!(
            a.passphrase_error.as_deref(),
            Some("passphrase incorrect, try again")
        );
        assert!(a.passphrase_input.is_empty());
        assert_eq!(a.passphrase_input.capacity(), capacity, "wiped in place");
    }

    /// A local listing that failed is reported for the folder on show; one
    /// for a folder since left is not blamed on the new one.
    #[test]
    fn a_failed_local_listing_is_reported_for_the_folder_shown() {
        let mut a = app_on_main(0);
        a.handle_app_event(AppEvent::LocalListFailed {
            path: "/elsewhere".into(),
            error: "denied".into(),
        });
        assert!(a.log.iter().all(|l| !l.message.contains("denied")));

        a.handle_app_event(AppEvent::LocalListFailed {
            path: "/l".into(),
            error: "denied".into(),
        });
        let line = a.log.back().unwrap();
        assert_eq!(line.level, LogLevel::Error);
        assert_eq!(line.message, "local list /l failed: denied");
    }

    /// A finished rename names the two files, not their paths; a folder's
    /// trailing slash doesn't leave its name empty.
    #[test]
    fn a_rename_reports_the_names_it_changed() {
        let mut a = app_on_main(0);
        a.handle_app_event(AppEvent::Renamed {
            connection: a.connection,
            from: "/srv/old dir/".into(),
            to: "/srv/new dir/".into(),
        });
        let line = a.log.back().unwrap();
        assert_eq!(line.level, LogLevel::Success);
        assert_eq!(line.message, "renamed: old dir → new dir");

        let lines = a.log.len();
        a.handle_app_event(AppEvent::Renamed {
            connection: a.connection + 1,
            from: "/srv/a".into(),
            to: "/srv/b".into(),
        });
        assert_eq!(a.log.len(), lines, "another connection's");
    }

    /// Results that answer an earlier connection, or a folder since left,
    /// change nothing: applied, they would put another server's failure in
    /// the log, or another folder's rows in the pane.
    #[tokio::test]
    async fn stale_results_change_nothing() {
        let mut a = app_on_main(0);
        a.remote.path = "/here".into();
        // Connected, so a result applied would list somewhere.
        a.transport = Some(Arc::new(tokio::sync::Mutex::new(Box::new(
            crate::transport::mock::MockTransport::new(),
        )
            as Box<dyn crate::transport::Transport>)));
        let old = a.connection + 1;
        let lines = a.log.len();
        for ev in [
            AppEvent::ListFailed {
                connection: old,
                path: "/here".into(),
                error: "e".into(),
            },
            AppEvent::RenameFailed {
                connection: old,
                from: "/here/a".into(),
                error: "e".into(),
            },
            AppEvent::MkdirDone {
                connection: old,
                path: "/here/d".into(),
            },
            AppEvent::MkdirFailed {
                connection: old,
                path: "/here/d".into(),
                error: "e".into(),
            },
            AppEvent::LinkResolved {
                connection: old,
                dir: "/here".into(),
                name: "link".into(),
                is_dir: true,
                download: false,
            },
            AppEvent::LinkResolved {
                connection: a.connection,
                dir: "/left".into(),
                name: "link".into(),
                is_dir: true,
                download: false,
            },
        ] {
            a.handle_app_event(ev);
        }
        assert_eq!(a.log.len(), lines, "{:?}", a.log);
        assert_eq!(a.remote.path, "/here");
        assert!(a.remote_listing.is_none(), "nothing listed");

        let rows = a.local.all_rows().len();
        a.handle_app_event(AppEvent::LocalListed {
            path: "/somewhere/else".into(),
            entries: vec![PaneEntry::new("stray.txt".into(), false, 1)],
            unreadable: 0,
        });
        assert_eq!(a.local.all_rows().len(), rows, "another folder's listing");
    }

    /// A link's answer can arrive after the user opened a form over the
    /// file list. Followed then, it moved the remote pane under the form,
    /// and the rename or new folder was sent in the linked folder. It is
    /// dropped, and said: the user did ask for the link.
    #[tokio::test]
    async fn a_link_answered_under_a_prompt_does_not_move_the_pane() {
        for screen in [
            Screen::Rename,
            Screen::Mkdir,
            Screen::SaveSession,
            Screen::ConfirmDelete,
            Screen::Help,
            Screen::Viewer,
        ] {
            for (is_dir, download) in [(true, false), (false, true)] {
                let mut a = app_on_main(0);
                a.remote.path = "/here".into();
                a.transport = Some(Arc::new(tokio::sync::Mutex::new(Box::new(
                    crate::transport::mock::MockTransport::new(),
                )
                    as Box<dyn crate::transport::Transport>)));
                a.transfer_manager = Some(TransferManager::new(1).0);
                a.screen = screen.clone();

                a.handle_app_event(AppEvent::LinkResolved {
                    connection: a.connection,
                    dir: "/here".into(),
                    name: "link".into(),
                    is_dir,
                    download,
                });

                assert_eq!(a.remote.path, "/here", "{screen:?}");
                assert!(a.remote_listing.is_none(), "{screen:?}: nothing listed");
                assert!(!logged(&a, "preparing"), "{screen:?}: nothing fetched");
                assert_eq!(a.screen, screen);
                assert!(
                    logged(&a, "`link` was not opened: its answer arrived"),
                    "{screen:?}: {:?}",
                    a.log
                );
            }
        }
    }

    /// At the file list, the answer is followed as before.
    #[tokio::test]
    async fn a_link_to_a_folder_answered_at_the_file_list_opens_it() {
        let mut a = app_on_main(0);
        a.remote.path = "/here".into();
        a.transport = Some(Arc::new(tokio::sync::Mutex::new(Box::new(
            crate::transport::mock::MockTransport::new(),
        )
            as Box<dyn crate::transport::Transport>)));
        a.handle_app_event(AppEvent::LinkResolved {
            connection: a.connection,
            dir: "/here".into(),
            name: "link".into(),
            is_dir: true,
            download: false,
        });
        assert_eq!(a.remote.path, "/here/link");
    }

    /// The user cancelled before the connect resolved: its transport is
    /// dropped, not taken for a connection.
    #[tokio::test]
    async fn a_connect_resolving_after_its_cancel_is_dropped() {
        let mut a = connecting_again();
        a.pending_session = None;
        a.handle_app_event(AppEvent::Connected {
            attempt: 2,
            connected: crate::transport::Connected {
                transport: Box::new(crate::transport::mock::MockTransport::new()),
                new_cert_pin: None,
            },
        });
        assert!(a.transport.is_none());
        assert!(a.current_session.is_none());
        assert!(a.dispatcher.is_none());
    }

    /// Likewise a passphrase request: the prompt doesn't open over the
    /// screen the user went back to.
    #[test]
    fn a_passphrase_request_after_a_cancel_opens_nothing() {
        let mut a = connecting_again();
        a.pending_session = None;
        a.screen = Screen::SessionSelect;
        a.handle_app_event(AppEvent::ConnectKeyNeedsPassphrase { attempt: 2 });
        assert_eq!(a.screen, Screen::SessionSelect);
    }

    /// A cancelled attempt's result may already be queued behind the key
    /// that cancelled it. The next session, waiting at its password
    /// prompt, must not take it: it would become the current session over
    /// a transport to the other host.
    #[tokio::test]
    async fn a_cancelled_connects_queued_result_is_not_taken_by_the_next_session() {
        let mut a = connecting_again();
        a.handle_key(press(KeyCode::Esc));
        let mut c = Session::from_url("sftp://me@c.example").unwrap();
        c.auth = crate::session::AuthMethod::Password;
        a.begin_connect(c);
        assert_eq!(a.screen, Screen::PasswordPrompt);

        a.handle_app_event(AppEvent::Connected {
            attempt: 2,
            connected: crate::transport::Connected {
                transport: Box::new(crate::transport::mock::MockTransport::new()),
                new_cert_pin: None,
            },
        });

        assert!(a.transport.is_none(), "b's transport is not c's");
        assert!(a.current_session.is_none());
        assert_eq!(a.screen, Screen::PasswordPrompt);
    }

    /// Dismissing the changed-key warning ends the attempt that raised it
    /// as Esc on the connecting screen does.
    #[tokio::test]
    async fn dismissing_a_changed_key_warning_makes_its_connects_result_stale() {
        let mut a = connecting_again();
        a.handle_app_event(changed_event("ssh-rsa", false));
        assert_eq!(a.screen, Screen::HostKeyChanged);
        a.prompt_ready_at = None;
        a.handle_key(press(KeyCode::Enter));
        assert_eq!(a.screen, Screen::SessionSelect);
        let mut c = Session::from_url("sftp://me@c.example").unwrap();
        c.auth = crate::session::AuthMethod::Password;
        a.begin_connect(c);

        a.handle_app_event(AppEvent::Connected {
            attempt: 2,
            connected: crate::transport::Connected {
                transport: Box::new(crate::transport::mock::MockTransport::new()),
                new_cert_pin: None,
            },
        });

        assert!(a.transport.is_none());
        assert!(a.current_session.is_none());
    }

    /// One skipped entry is said in the singular, for each kind of skip.
    #[test]
    fn a_single_skip_is_said_in_the_singular() {
        let mut a = app_on_main(0);
        a.handle_app_event(AppEvent::WalkComplete {
            connection: a.connection,
            plan: Vec::new(),
            conflict_indices: Vec::new(),
            symlinks_skipped: 1,
            unencodable_skipped: 1,
            unreadable_skipped: 1,
            unsafe_skipped: 0,
            unverifiable_uploads: 0,
            local_dirs: Vec::new(),
            refused: Vec::new(),
            kind: CheckpointKind::Upload,
        });
        assert!(logged(
            &a,
            "skipped 1 entry whose type couldn't be read on this computer"
        ));
        assert!(logged(&a, "skipped 1 entry whose name is not valid UTF-8"));
        assert!(logged(&a, "skipped 1 symlink during walk"));
    }

    /// An FTPS certificate's prompt is called one, where it waits and
    /// where it expires.
    #[test]
    fn a_certificate_prompt_is_named_as_one() {
        let mut a = app_on_main(0);
        a.screen = Screen::Rename;
        let (tx, _rx) = tokio::sync::oneshot::channel();
        a.handle_app_event(AppEvent::HostKeyUnknown {
            subject: crate::tui::event::TrustSubject::FtpsCertificate,
            host: "h".into(),
            key_type: "certificate".into(),
            fingerprint: "AB:CD".into(),
            decision_tx: tx,
        });
        assert!(logged(&a, "a certificate prompt for h is waiting"));

        let mut a = app();
        a.pending_session = Some(Session::from_url("ftps://me@host").unwrap());
        a.screen = Screen::ConfirmHostKey;
        let mut prompt = pending_host_key();
        prompt.subject = crate::tui::event::TrustSubject::FtpsCertificate;
        prompt.opened_at = std::time::Instant::now()
            - crate::transport::HOST_KEY_DECISION_TIMEOUT
            - std::time::Duration::from_secs(1);
        a.pending_host_key = Some(prompt);
        a.handle_app_event(AppEvent::ConnectFailed {
            attempt: a.connect_attempt,
            error: "tls: rejected".into(),
        });
        assert!(logged(&a, "the certificate prompt timed out"));
    }

    /// The connection's transfer manager reaches the App through the task
    /// `Connected` starts, tagged with the connection; progress, once
    /// there, does nothing but wake the loop.
    #[tokio::test]
    async fn transfer_events_are_forwarded_tagged_with_their_connection() {
        let _home = crate::paths::test_home();
        let mut a = app();
        let mut rx = a.app_event_rx.take().unwrap();
        a.pending_session = Some(Session::from_url("sftp://me@host.example").unwrap());
        let attempt = a.connect_attempt;
        a.handle_app_event(AppEvent::Connected {
            attempt,
            connected: crate::transport::Connected {
                transport: Box::new(crate::transport::mock::MockTransport::new()),
                new_cert_pin: None,
            },
        });
        a.transfer_manager.as_ref().unwrap().pause();
        let forwarded = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(AppEvent::Transfer { connection, event }) = rx.recv().await {
                    return (connection, event);
                }
            }
        })
        .await
        .expect("forwarded");
        assert_eq!(forwarded.0, a.connection);
        assert!(matches!(forwarded.1, TransferEvent::Paused));

        let lines = a.log.len();
        a.handle_app_event(AppEvent::Transfer {
            connection: a.connection,
            event: TransferEvent::Progress,
        });
        assert_eq!(a.log.len(), lines);
    }

    #[test]
    fn a_failed_walk_says_which_kind_failed() {
        let mut a = app_on_main(0);
        a.handle_app_event(AppEvent::WalkFailed {
            connection: a.connection,
            error: "listing /srv: denied".into(),
            kind: CheckpointKind::Upload,
        });
        let line = a.log.back().unwrap();
        assert_eq!(line.level, LogLevel::Error);
        assert_eq!(
            line.message,
            "preparing uploads failed: listing /srv: denied"
        );

        let lines = a.log.len();
        a.handle_app_event(AppEvent::WalkFailed {
            connection: a.connection + 1,
            error: "stale".into(),
            kind: CheckpointKind::Download,
        });
        assert_eq!(a.log.len(), lines, "another connection's");
    }

    /// What a walk left out is said, so the batch isn't taken for whole:
    /// skipped symlinks as news, names with no remote form as a warning,
    /// and each picked entry refused with its reason.
    #[test]
    fn a_walk_says_what_it_left_out() {
        let mut a = app_on_main(0);
        a.transfer_manager = Some(TransferManager::new(1).0);
        a.handle_app_event(AppEvent::WalkComplete {
            connection: a.connection,
            plan: Vec::new(),
            conflict_indices: Vec::new(),
            symlinks_skipped: 2,
            unencodable_skipped: 1,
            unreadable_skipped: 0,
            unsafe_skipped: 0,
            unverifiable_uploads: 0,
            local_dirs: Vec::new(),
            refused: vec!["not uploading /tmp/x: it is a symlink owned by another user".into()],
            kind: CheckpointKind::Upload,
        });
        let level = |needle: &str| {
            a.log
                .iter()
                .find(|l| l.message.contains(needle))
                .map(|l| l.level)
        };
        assert_eq!(
            level("skipped 2 symlinks during walk"),
            Some(LogLevel::Info)
        );
        assert_eq!(
            level("skipped 1 entry whose name is not valid UTF-8"),
            Some(LogLevel::Warn)
        );
        assert_eq!(
            level("not uploading /tmp/x: it is a symlink owned by another user"),
            Some(LogLevel::Warn)
        );
    }

    /// Discarding an upload checkpoint says how many partials it removed
    /// from the server, and names each it couldn't; none removed is not
    /// news.
    /// A folder refusing renames is named, and so is a probe file left
    /// behind; a folder that renames says nothing; a report from an
    /// earlier connection is dropped.
    #[test]
    fn upload_probes_are_reported_for_this_connection_only() {
        use crate::transport::{ProbeReport, UploadProbe};
        let probed =
            |connection, folder: &str, outcome, stranded: Option<&str>| AppEvent::UploadProbed {
                connection,
                probe: crate::transfer::NewProbe {
                    folder: folder.into(),
                    report: ProbeReport {
                        outcome,
                        stranded: stranded.map(Into::into),
                    },
                },
            };
        let mut a = app_on_main(0);
        let before = a.log.len();
        a.handle_app_event(probed(a.connection, "/pub", UploadProbe::Renames, None));
        assert_eq!(a.log.len(), before, "nothing to say");

        a.handle_app_event(probed(
            a.connection + 1,
            "/old",
            UploadProbe::RefusesRenames,
            Some("/old/.blink-probe-1.blink-part"),
        ));
        assert_eq!(a.log.len(), before, "another connection's");

        a.handle_app_event(probed(
            a.connection,
            "/in",
            UploadProbe::RefusesRenames,
            Some("/in/.blink-probe-2.blink-part"),
        ));
        assert!(logged(&a, "/in refuses renames"));
        assert!(logged(
            &a,
            "couldn't remove the upload probe /in/.blink-probe-2.blink-part"
        ));
    }

    #[test]
    fn removing_partial_uploads_reports_what_was_and_wasnt_removed() {
        let mut a = app_on_main(0);
        a.handle_app_event(AppEvent::RemotePartsRemoved {
            removed: 2,
            failures: vec!["could not remove /srv/a.blink-part: denied".into()],
        });
        let levels: Vec<_> = a
            .log
            .iter()
            .map(|l| (l.level, l.message.as_str()))
            .collect();
        assert!(levels.contains(&(
            LogLevel::Info,
            "removed 2 partial upload(s) from the server"
        )));
        assert!(levels.contains(&(LogLevel::Warn, "could not remove /srv/a.blink-part: denied")));

        let mut a = app_on_main(0);
        let lines = a.log.len();
        a.handle_app_event(AppEvent::RemotePartsRemoved {
            removed: 0,
            failures: Vec::new(),
        });
        assert_eq!(a.log.len(), lines);
    }

    /// A cancelled connect that finished anyway was taken for the next
    /// one: its transport, to the first server, paired with the session
    /// now pending.
    #[tokio::test]
    async fn a_cancelled_attempts_connection_is_not_taken_for_the_next() {
        let mut a = connecting_again();

        a.handle_app_event(AppEvent::Connected {
            attempt: 1,
            connected: crate::transport::Connected {
                transport: Box::new(crate::transport::mock::MockTransport::new()),
                new_cert_pin: None,
            },
        });

        assert!(a.transport.is_none(), "the stale transport is dropped");
        assert!(a.current_session.is_none());
        assert_eq!(
            a.pending_session.as_ref().unwrap().name,
            "b",
            "b still pending"
        );
        assert_eq!(a.screen, Screen::Connection);
    }

    /// Its failure ended the connect now pending, blaming it.
    #[test]
    fn a_cancelled_attempts_failure_leaves_the_next_alone() {
        let mut a = connecting_again();

        a.handle_app_event(AppEvent::ConnectFailed {
            attempt: 1,
            error: "a.example: timed out".into(),
        });

        assert!(a.pending_session.is_some());
        assert!(a.pending_password.is_some());
        assert_eq!(a.screen, Screen::Connection);
        assert!(!logged(&a, "connect failed"), "{:?}", a.log);
    }

    #[test]
    fn a_cancelled_attempts_passphrase_request_is_ignored() {
        let mut a = connecting_again();
        a.handle_app_event(AppEvent::ConnectKeyNeedsPassphrase { attempt: 1 });
        assert_eq!(a.screen, Screen::Connection);
    }

    /// Esc on the connecting screen stops the task, so it sends nothing
    /// more; it used to run on to its end.
    #[tokio::test]
    async fn escaping_a_connect_stops_its_task() {
        let mut a = connecting_again();
        let task = tokio::spawn(std::future::pending::<()>());
        a.connect_task = Some(task.abort_handle());

        a.handle_key(press(KeyCode::Esc));

        assert!(stopped(task).await);
        assert!(a.pending_session.is_none());
    }

    /// A new connect stops the one before it and counts a new attempt.
    #[tokio::test]
    async fn a_new_connect_stops_the_one_in_flight() {
        let mut a = app();
        a.connect_attempt = 1;
        let task = tokio::spawn(std::future::pending::<()>());
        a.connect_task = Some(task.abort_handle());

        // Anonymous FTP needs no password, so this connects at once.
        a.begin_connect(Session::from_url("ftp://127.0.0.1:1").unwrap());

        assert!(stopped(task).await);
        assert_eq!(a.connect_attempt, 2);
    }

    #[test]
    fn escaping_the_password_or_passphrase_prompt_stops_a_connect() {
        for screen in [Screen::PasswordPrompt, Screen::KeyPassphrasePrompt] {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let mut a = connecting_again();
                a.screen = screen.clone();
                let task = tokio::spawn(std::future::pending::<()>());
                a.connect_task = Some(task.abort_handle());
                a.handle_key(press(KeyCode::Esc));
                assert!(stopped(task).await, "{screen:?}");
            });
        }
    }

    fn ftps_connected(pin: &str, save: bool) -> App {
        let mut a = app();
        let mut s = Session::from_url("ftps://me@host.example").unwrap();
        s.name = "it".into();
        s.accept_invalid_certs = true;
        a.pending_session = Some(s);
        let attempt = a.connect_attempt;
        a.handle_app_event(AppEvent::Connected {
            attempt,
            connected: crate::transport::Connected {
                transport: Box::new(crate::transport::mock::MockTransport::new()),
                new_cert_pin: Some(crate::transport::NewCertPin {
                    sha256: pin.into(),
                    save,
                }),
            },
        });
        a
    }

    #[tokio::test]
    async fn a_certificate_trusted_once_is_pinned_for_the_connection_but_not_saved() {
        let _home = crate::paths::test_home();
        let pin = "ab".repeat(32);
        let a = ftps_connected(&pin, false);
        let session = a.current_session.as_ref().unwrap();
        assert_eq!(
            session.cert_sha256.as_deref(),
            Some(pin.as_str()),
            "workers inherit it"
        );
        assert!(Session::list_all().unwrap().is_empty());
        assert!(logged(&a, "AB:AB"));
    }

    /// Saving the session afterwards with ctrl+s still leaves it out.
    #[tokio::test]
    async fn a_certificate_trusted_once_stays_out_of_a_later_save() {
        let _home = crate::paths::test_home();
        let pin = "ab".repeat(32);
        let mut a = ftps_connected(&pin, false);

        a.open_save_session();
        a.handle_save_session(press(KeyCode::Enter));

        let saved = Session::list_all().unwrap();
        assert_eq!(saved.len(), 1, "the save went through");
        assert_eq!(saved[0].cert_sha256, None);
    }

    #[tokio::test]
    async fn an_accepted_certificate_is_saved_and_logged_with_its_fingerprint() {
        let _home = crate::paths::test_home();
        let pin = "ab".repeat(32);
        let a = ftps_connected(&pin, true);
        let saved = Session::list_all().unwrap();
        assert_eq!(saved[0].cert_sha256.as_deref(), Some(pin.as_str()));
        assert!(logged(&a, "pinned FTPS certificate AB:AB"));
    }

    #[test]
    fn a_new_draw_forgets_areas_no_longer_drawn() {
        let mut a = app_on_main(1);
        draw(&a);
        assert!(a.hit.get().local_list.is_some());
        a.screen = Screen::SessionSelect;
        draw(&a);
        assert!(
            a.hit.get().local_list.is_none(),
            "the session selector draws no panes"
        );
    }

    // -- image rendering off the UI thread ------------------------------------
    //
    // Decoding, scaling and encoding an image took up to seconds on the UI
    // thread, inside `after_draw`, on open and again on every resize — the
    // whole TUI, transfer events included, froze meanwhile. It now runs on
    // the blocking pool; `after_draw` only writes finished output.

    use crate::tui::state::{ImageArea, ImageRender, Viewer, ViewerKind};

    fn tiny_png() -> bytes::Bytes {
        let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([200, 30, 30, 255]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        bytes::Bytes::from(out)
    }

    const AREA: ImageArea = ImageArea {
        x: 1,
        y: 1,
        w: 40,
        h: 20,
    };

    /// An app showing `bytes` as an image, over the kitty protocol whatever
    /// the test's own terminal is, with its event receiver in hand.
    fn image_app(bytes: bytes::Bytes) -> (App, tokio::sync::mpsc::UnboundedReceiver<AppEvent>) {
        let mut a = app();
        a.config.terminal.image_preview = crate::config::ImagePreviewMode::Kitty;
        a.viewer = Some(Viewer {
            name: "x.png".into(),
            kind: ViewerKind::Image {
                bytes,
                render: ImageRender::default(),
            },
            id: 1,
        });
        a.image_needs_redraw = true;
        let rx = a.app_event_rx.take().unwrap();
        (a, rx)
    }

    /// An app with the viewer open on `name`, still loading.
    fn loading_viewer_app(name: &str) -> App {
        let mut a = app();
        a.viewer = Some(Viewer {
            name: name.into(),
            kind: ViewerKind::Loading,
            id: 1,
        });
        a
    }

    fn unsupported_reason(a: &App) -> String {
        match &a.viewer.as_ref().expect("the viewer stays open").kind {
            ViewerKind::Unsupported(reason) => reason.clone(),
            _ => panic!("expected the viewer to refuse"),
        }
    }

    /// The text limit was checked against the size in the listing only, but
    /// a fetch may return up to the image cap — 25 times as much — when the
    /// listing understates the size or the file grew since. All of it was
    /// then sanitized and tokenized on the UI thread, freezing the TUI.
    #[test]
    fn text_fetched_past_the_text_limit_is_refused_not_tokenized() {
        let mut a = loading_viewer_app("big.txt");
        let bytes = vec![b'a'; crate::preview::TEXT_VIEW_LIMIT as usize + 1];
        a.handle_app_event(AppEvent::ViewLoaded {
            viewer_id: 1,
            name: "big.txt".into(),
            kind: crate::preview::FileViewKind::Text,
            bytes: bytes::Bytes::from(bytes),
        });
        let reason = unsupported_reason(&a);
        assert!(reason.contains("too large"), "{reason}");
    }

    #[test]
    fn text_at_the_text_limit_still_opens() {
        let mut a = loading_viewer_app("ok.txt");
        let bytes = vec![b'a'; crate::preview::TEXT_VIEW_LIMIT as usize];
        a.handle_app_event(AppEvent::ViewLoaded {
            viewer_id: 1,
            name: "ok.txt".into(),
            kind: crate::preview::FileViewKind::Text,
            bytes: bytes::Bytes::from(bytes),
        });
        assert!(matches!(
            a.viewer.as_ref().unwrap().kind,
            ViewerKind::Text { .. }
        ));
    }

    /// A failed read's error can carry the server's own words — an SFTP
    /// status message, an FTP reply — and the viewer shows it directly, not
    /// through the log, which sanitizes everything it is given.
    #[test]
    fn a_read_error_shown_in_the_viewer_is_sanitized() {
        let mut a = loading_viewer_app("x.txt");
        a.handle_app_event(AppEvent::ViewFailed {
            viewer_id: 1,
            name: "x.txt".into(),
            error: "denied\u{1b}[2J\u{202E}txt.exe".into(),
        });
        let reason = unsupported_reason(&a);
        assert!(reason.starts_with("read failed: denied"), "{reason}");
        assert!(
            !reason.contains('\u{1b}') && !reason.contains('\u{202E}'),
            "{reason:?}"
        );
    }

    /// A fetch can outlive the viewer that started it: open a slow remote
    /// `README.md`, close it, open a local `README.md`. The local one loads
    /// first, and the remote bytes arriving after must not replace it. The
    /// two openings share a name, so only the id tells them apart.
    #[test]
    fn a_load_for_an_earlier_viewer_of_the_same_name_is_ignored() {
        let mut a = loading_viewer_app("README.md");
        a.handle_app_event(AppEvent::ViewLoaded {
            viewer_id: 1,
            name: "README.md".into(),
            kind: crate::preview::FileViewKind::Text,
            bytes: bytes::Bytes::from_static(b"local"),
        });
        a.handle_app_event(AppEvent::ViewLoaded {
            viewer_id: 0,
            name: "README.md".into(),
            kind: crate::preview::FileViewKind::Text,
            bytes: bytes::Bytes::from_static(b"remote"),
        });
        let ViewerKind::Text { tokens, .. } = &a.viewer.as_ref().unwrap().kind else {
            panic!("expected the viewer to show text");
        };
        let shown: String = tokens[0].iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(shown, "local");
    }

    #[test]
    fn a_failure_for_an_earlier_viewer_of_the_same_name_is_ignored() {
        let mut a = loading_viewer_app("README.md");
        a.handle_app_event(AppEvent::ViewFailed {
            viewer_id: 0,
            name: "README.md".into(),
            error: "permission denied".into(),
        });
        assert!(matches!(
            a.viewer.as_ref().unwrap().kind,
            ViewerKind::Loading
        ));
    }

    /// A local file is read through the same limit, so one that is larger
    /// than its listing said — or never ends, like a FIFO or device named
    /// `*.txt` — costs at most one byte past the limit.
    #[tokio::test]
    async fn a_local_view_reads_at_most_one_byte_past_its_limit() {
        let home = crate::paths::test_home();
        let path = home.path().join("big.txt");
        std::fs::write(&path, vec![b'a'; 100]).unwrap();
        let read = super::viewer::read_local_bounded(&path, 10).await.unwrap();
        assert_eq!(read.len(), 11);
        let read = super::viewer::read_local_bounded(&path, 1000)
            .await
            .unwrap();
        assert_eq!(read.len(), 100);
    }

    async fn next_render(rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>) -> AppEvent {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("a render reports back")
            .unwrap();
        assert!(matches!(ev, AppEvent::ImageRendered { .. }));
        ev
    }

    #[tokio::test]
    async fn an_image_renders_off_the_ui_thread_and_is_then_written() {
        let (mut a, mut rx) = image_app(tiny_png());

        assert!(
            a.image_output_for(AREA).is_none(),
            "nothing to write until the render comes back",
        );
        let ev = next_render(&mut rx).await;
        a.handle_app_event(ev);

        let out = a
            .image_output_for(AREA)
            .expect("the finished render is written");
        assert!(out.starts_with(b"\x1b["), "cursor move, then the image");
        assert!(a.image_output_for(AREA).is_none(), "and only once");
    }

    #[tokio::test]
    async fn a_redraw_at_the_same_size_reuses_the_render() {
        let (mut a, mut rx) = image_app(tiny_png());
        a.image_output_for(AREA);
        let ev = next_render(&mut rx).await;
        a.handle_app_event(ev);
        let first = a.image_output_for(AREA).unwrap();

        a.image_needs_redraw = true;
        let again = a.image_output_for(AREA).expect("written again at once");
        assert_eq!(again, first);
        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_err(), "without rendering again");
    }

    #[tokio::test]
    async fn resizing_during_a_render_costs_one_follow_up_at_the_newest_size() {
        let (mut a, mut rx) = image_app(tiny_png());
        let bigger = ImageArea {
            w: 80,
            h: 40,
            ..AREA
        };
        let biggest = ImageArea {
            w: 120,
            h: 50,
            ..AREA
        };

        a.image_output_for(AREA);
        a.image_output_for(bigger);
        a.image_output_for(biggest);
        let ev = next_render(&mut rx).await;
        a.handle_app_event(ev);
        assert!(rx.try_recv().is_err(), "one render at a time");

        assert!(
            a.image_output_for(biggest).is_none(),
            "a render for the old size is not written at the new one",
        );
        let ev = next_render(&mut rx).await;
        match &ev {
            AppEvent::ImageRendered { area, .. } => assert_eq!(*area, biggest),
            _ => unreachable!(),
        }
        a.handle_app_event(ev);
        assert!(a.image_output_for(biggest).is_some());
        tokio::task::yield_now().await;
        assert!(rx.try_recv().is_err(), "and no more than that one");
    }

    #[tokio::test]
    async fn a_render_for_a_viewer_since_replaced_is_dropped() {
        let (mut a, mut rx) = image_app(tiny_png());
        a.image_output_for(AREA);
        a.viewer.as_mut().unwrap().id = 2; // another file opened meanwhile
        let ev = next_render(&mut rx).await;
        a.handle_app_event(ev);

        let Some(Viewer {
            kind: ViewerKind::Image { render, .. },
            ..
        }) = &a.viewer
        else {
            panic!("still an image viewer");
        };
        assert!(render.done.is_none(), "another file's pixels must not land");
    }

    #[tokio::test]
    async fn a_render_for_a_closed_viewer_is_dropped() {
        let (mut a, mut rx) = image_app(tiny_png());
        a.image_output_for(AREA);
        a.viewer = None;
        let ev = next_render(&mut rx).await;
        a.handle_app_event(ev);
        assert!(a.viewer.is_none());
    }

    #[tokio::test]
    async fn a_failed_render_says_why_in_the_viewer() {
        let (mut a, mut rx) = image_app(bytes::Bytes::from_static(b"not an image"));
        a.image_output_for(AREA);
        let ev = next_render(&mut rx).await;
        a.handle_app_event(ev);

        match &a.viewer.as_ref().unwrap().kind {
            ViewerKind::Unsupported(reason) => assert!(reason.contains("image"), "{reason}"),
            other => panic!("expected the failure to be shown, got {other:?}"),
        }
    }

    // -- entries a listing could not read ------------------------------------
    //
    // An FTP server whose listing lines blink cannot parse produced a pane
    // that was short, or empty, with no reason given: the warning went to a
    // debug log discarded by default. The count now reaches the log pane.

    fn listed(a: &mut App, path: &str, entries: usize, unreadable: usize) {
        let entries = (0..entries)
            .map(|i| {
                crate::transport::RemoteEntry::new(
                    format!("f{i}"),
                    crate::transport::EntryKind::File,
                    1,
                    None,
                    None,
                )
            })
            .collect();
        a.remote.path = path.into();
        a.handle_app_event(AppEvent::Listed {
            connection: a.connection,
            path: path.into(),
            entries,
            unreadable,
        });
    }

    #[test]
    fn a_listing_with_unreadable_entries_says_so() {
        let mut a = app();
        listed(&mut a, "/pub", 37, 3);
        assert!(
            logged(&a, "3 of 40 entries in /pub couldn't be read"),
            "{:?}",
            a.log.back().map(|l| &l.message),
        );
    }

    #[test]
    fn a_listing_with_nothing_readable_says_why_the_pane_is_empty() {
        let mut a = app();
        listed(&mut a, "/pub", 0, 12);
        assert!(logged(&a, "none of the 12 entries in /pub could be read"));
    }

    #[test]
    fn a_complete_listing_says_nothing() {
        let mut a = app();
        let before = a.log.len();
        listed(&mut a, "/pub", 5, 0);
        assert_eq!(a.log.len(), before);
    }

    /// Every refresh of the same directory would repeat the same warning;
    /// uploads trigger refreshes by the batch. Say it once per change.
    #[test]
    fn the_same_warning_is_not_repeated_on_every_refresh() {
        let mut a = app();
        listed(&mut a, "/pub", 37, 3);
        let after_first = a.log.len();
        listed(&mut a, "/pub", 37, 3);
        assert_eq!(a.log.len(), after_first, "unchanged, so not repeated");
        listed(&mut a, "/pub", 36, 4);
        assert_eq!(a.log.len(), after_first + 1, "changed, so said again");
    }

    #[test]
    fn uploads_that_could_not_be_checked_are_explained_before_the_prompt() {
        let mut a = app_with_manager();
        a.screen = Screen::Main;
        a.handle_app_event(AppEvent::WalkComplete {
            connection: a.connection,
            plan: vec![upload(0)],
            conflict_indices: vec![0],
            symlinks_skipped: 0,
            unencodable_skipped: 0,
            unreadable_skipped: 0,
            unsafe_skipped: 0,
            unverifiable_uploads: 5,
            local_dirs: Vec::new(),
            refused: Vec::new(),
            kind: CheckpointKind::Upload,
        });
        assert!(
            logged(&a, "can't check 5 upload(s) for existing files"),
            "the prompt's count must not be a mystery",
        );
        assert_eq!(a.screen, Screen::ConfirmOverwrite, "and the user decides");
    }

    /// A walk holds its own handle on the connection it started on, so it
    /// outlives a disconnect. Its plan was made for that server: on the next
    /// one it would upload to, or download from, paths nobody chose there,
    /// past a conflict check made against a different file tree.
    #[tokio::test]
    async fn a_walk_from_an_earlier_connection_is_not_dispatched() {
        let _home = crate::paths::test_home();
        let mut a = app_with_manager();
        let stale = a.connection;
        a.disconnect();
        a.transfer_manager = Some(TransferManager::new(1).0);

        a.handle_app_event(AppEvent::WalkComplete {
            connection: stale,
            plan: vec![upload(0)],
            conflict_indices: Vec::new(),
            symlinks_skipped: 0,
            unencodable_skipped: 0,
            unreadable_skipped: 0,
            unsafe_skipped: 0,
            unverifiable_uploads: 0,
            local_dirs: Vec::new(),
            refused: Vec::new(),
            kind: CheckpointKind::Upload,
        });

        assert!(a.transfer_manager.as_ref().unwrap().snapshot().is_empty());
    }

    #[tokio::test]
    async fn a_walk_from_an_earlier_connection_does_not_ask_to_overwrite() {
        let _home = crate::paths::test_home();
        let mut a = app_with_manager();
        let stale = a.connection;
        a.disconnect();
        a.transfer_manager = Some(TransferManager::new(1).0);
        a.screen = Screen::Main;

        a.handle_app_event(AppEvent::WalkComplete {
            connection: stale,
            plan: vec![upload(0)],
            conflict_indices: vec![0],
            symlinks_skipped: 0,
            unencodable_skipped: 0,
            unreadable_skipped: 0,
            unsafe_skipped: 0,
            unverifiable_uploads: 0,
            local_dirs: Vec::new(),
            refused: Vec::new(),
            kind: CheckpointKind::Upload,
        });

        assert_eq!(a.screen, Screen::Main);
        assert!(a.pending_overwrite.is_none());
    }

    /// The new server's directory can share the old one's path; its rows
    /// must still be its own.
    #[tokio::test]
    async fn a_listing_from_an_earlier_connection_is_ignored() {
        let _home = crate::paths::test_home();
        let mut a = app();
        let stale = a.connection;
        a.disconnect();
        a.remote.path = "/pub".into();
        a.remote_listing = Some(RemoteListing {
            path: "/pub".into(),
            again: false,
        });

        a.handle_app_event(AppEvent::Listed {
            connection: stale,
            path: "/pub".into(),
            entries: vec![crate::transport::RemoteEntry::new(
                "f".into(),
                crate::transport::EntryKind::File,
                1,
                None,
                None,
            )],
            unreadable: 0,
        });

        assert!(a.remote.entries.is_empty(), "not the new server's rows");
        assert!(
            a.remote_listing.is_some(),
            "the new server's own listing is still on its way",
        );
    }

    #[test]
    fn a_download_walk_that_skipped_unsafe_names_says_so() {
        let mut a = app();
        a.handle_app_event(AppEvent::WalkComplete {
            connection: a.connection,
            plan: Vec::new(),
            conflict_indices: Vec::new(),
            symlinks_skipped: 0,
            unencodable_skipped: 0,
            unreadable_skipped: 0,
            unsafe_skipped: 2,
            unverifiable_uploads: 0,
            local_dirs: Vec::new(),
            refused: Vec::new(),
            kind: CheckpointKind::Download,
        });
        assert!(logged(
            &a,
            "skipped 2 entries whose names can't be used as local file names"
        ));
    }

    /// The selection itself went through the same check, and what failed
    /// it vanished without a word.
    #[test]
    fn a_selected_download_with_an_unsafe_name_says_so() {
        let mut a = app_with_manager();
        a.remote.path = "/srv".into();
        a.enqueue_downloads(vec![("back\\slash".into(), false), ("ok".into(), false)]);
        assert!(
            logged(
                &a,
                "skipped 1 entry whose name can't be used as a local file name"
            ),
            "{:?}",
            a.log.iter().map(|l| &l.message).collect::<Vec<_>>(),
        );
        assert!(logged(&a, "preparing 1 download(s)"));
    }

    // -- local names that are not UTF-8 ------------------------------------
    //
    // The local pane addresses files by `String`, so a name that isn't UTF-8
    // was decoded lossily and the decoded name — a file that doesn't exist —
    // was what an upload, the viewer or entering the directory then used.

    fn lossy_entry(is_dir: bool) -> PaneEntry {
        #[cfg(unix)]
        let name = {
            use std::os::unix::ffi::OsStrExt;
            std::ffi::OsStr::from_bytes(b"bad\xffname").to_os_string()
        };
        #[cfg(windows)]
        let name = {
            use std::os::windows::ffi::OsStringExt;
            std::ffi::OsString::from_wide(&[0x62, 0xD800, 0x61])
        };
        PaneEntry::local(&name, is_dir, 1)
    }

    fn on_lossy_local(is_dir: bool) -> App {
        let mut a = app_with_manager();
        a.screen = Screen::Main;
        a.active_pane = Pane::Local;
        a.local.path = "/l".into();
        a.local
            .set_entries(vec![PaneEntry::parent(), lossy_entry(is_dir)]);
        a.local.cursor = 1;
        a
    }

    #[test]
    fn a_local_name_that_is_not_utf8_is_marked() {
        assert!(lossy_entry(false).lossy_name);
        assert!(!PaneEntry::local(std::ffi::OsStr::new("fine"), false, 1).lossy_name);
    }

    #[test]
    fn uploading_a_local_name_that_is_not_utf8_says_why_not() {
        let mut a = on_lossy_local(false);
        a.start_selected_uploads();
        assert!(logged(&a, "not valid UTF-8"));
        assert!(!logged(&a, "preparing"), "nothing is uploaded");
    }

    #[test]
    fn viewing_a_local_name_that_is_not_utf8_says_why_not() {
        let mut a = on_lossy_local(false);
        a.handle_view_request();
        assert!(a.viewer.is_none());
        assert!(logged(&a, "not valid UTF-8"));
    }

    #[test]
    fn entering_a_local_dir_whose_name_is_not_utf8_says_why_not() {
        let mut a = on_lossy_local(true);
        a.local_enter();
        assert_eq!(a.local.path, "/l", "stays put");
        assert!(logged(&a, "not valid UTF-8"));
    }

    #[test]
    fn a_download_walk_that_skipped_unreadable_entries_says_so() {
        let mut a = app();
        a.handle_app_event(AppEvent::WalkComplete {
            connection: a.connection,
            plan: Vec::new(),
            conflict_indices: Vec::new(),
            symlinks_skipped: 0,
            unencodable_skipped: 0,
            unreadable_skipped: 12,
            unsafe_skipped: 0,
            unverifiable_uploads: 0,
            local_dirs: Vec::new(),
            refused: Vec::new(),
            kind: CheckpointKind::Download,
        });
        assert!(logged(
            &a,
            "skipped 12 entries whose listing lines couldn't be read"
        ));
    }

    // -- coalesced remote refreshes -------------------------------------------
    //
    // Every completed upload asked for a listing, and each request spawned
    // its own, queued behind the browsing connection's lock: an upload of N
    // files cost N listings (N data connections on FTP), with navigation
    // waiting behind all of them. Requests for the directory already being
    // listed now fold into one follow-up.

    /// A transport that counts listings and holds each one open until the
    /// test releases it, so a test can ask for more while one is in flight.
    struct CountingTransport {
        lists: Arc<std::sync::atomic::AtomicUsize>,
        release: Arc<tokio::sync::Semaphore>,
        fail: bool,
    }

    #[async_trait::async_trait]
    impl Transport for CountingTransport {
        async fn upload_direct(
            &mut self,
            _: &std::path::Path,
            _: &str,
            _: Option<tokio::sync::mpsc::UnboundedSender<crate::transport::ProgressUpdate>>,
        ) -> crate::error::Result<()> {
            unreachable!("not used by these tests")
        }

        async fn probe_upload_folder(
            &mut self,
            _: &str,
        ) -> crate::error::Result<crate::transport::ProbeReport> {
            unreachable!("not used by these tests")
        }

        fn protocol(&self) -> crate::session::Protocol {
            crate::session::Protocol::Sftp
        }
        async fn list(&mut self, _: &str) -> crate::error::Result<crate::transport::Listing> {
            self.lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.release.acquire().await.unwrap().forget();
            if self.fail {
                Err(crate::error::BlinkError::transport("listing refused"))
            } else {
                Ok(crate::transport::Listing::default())
            }
        }
        async fn download(
            &mut self,
            _: &str,
            _: &std::path::Path,
            _: Option<tokio::sync::mpsc::UnboundedSender<crate::transport::ProgressUpdate>>,
        ) -> crate::error::Result<()> {
            unimplemented!()
        }
        async fn upload(
            &mut self,
            _: &std::path::Path,
            _: &str,
            _: Option<tokio::sync::mpsc::UnboundedSender<crate::transport::ProgressUpdate>>,
        ) -> crate::error::Result<()> {
            unimplemented!()
        }
        async fn rename(&mut self, _: &str, _: &str) -> crate::error::Result<()> {
            unimplemented!()
        }
        async fn rename_over(&mut self, _: &str, _: &str) -> crate::error::Result<()> {
            unimplemented!()
        }
        async fn delete_file(&mut self, _: &str) -> crate::error::Result<()> {
            unimplemented!()
        }
        async fn delete_dir(&mut self, _: &str, _: bool) -> crate::error::Result<()> {
            unimplemented!()
        }
        async fn mkdir(&mut self, _: &str) -> crate::error::Result<()> {
            unimplemented!()
        }
        async fn metadata(
            &mut self,
            _: &str,
        ) -> crate::error::Result<Option<crate::transport::RemoteEntry>> {
            unimplemented!()
        }
        async fn read_to_bytes(&mut self, _: &str, _: u64) -> crate::error::Result<bytes::Bytes> {
            unimplemented!()
        }
        async fn close(&mut self) -> crate::error::Result<()> {
            Ok(())
        }
    }

    struct Listings {
        lists: Arc<std::sync::atomic::AtomicUsize>,
        release: Arc<tokio::sync::Semaphore>,
        events: tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
    }

    impl Listings {
        fn started(&self) -> usize {
            self.lists.load(std::sync::atomic::Ordering::SeqCst)
        }

        /// Let the spawned listing tasks run as far as they can.
        async fn settle() {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
        }

        /// Release one held listing and hand its result to the app.
        async fn finish_one(&mut self, a: &mut App) {
            self.release.add_permits(1);
            let ev = tokio::time::timeout(std::time::Duration::from_secs(5), self.events.recv())
                .await
                .expect("a released listing reports back")
                .expect("the event channel is open");
            a.handle_app_event(ev);
            Self::settle().await;
        }
    }

    /// An app browsing `/srv` over a counting transport, with a transfer
    /// manager for completion events.
    fn app_listing(fail: bool) -> (App, Listings) {
        let mut a = app_with_manager();
        let lists = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        a.transport = Some(Arc::new(Mutex::new(Box::new(CountingTransport {
            lists: Arc::clone(&lists),
            release: Arc::clone(&release),
            fail,
        }) as Box<dyn Transport>)));
        a.remote.path = "/srv".into();
        let events = a.app_event_rx.take().unwrap();
        (
            a,
            Listings {
                lists,
                release,
                events,
            },
        )
    }

    #[tokio::test]
    async fn refreshes_asked_for_during_a_listing_fold_into_one() {
        let (mut a, mut l) = app_listing(false);

        for _ in 0..5 {
            a.refresh_remote_pane("/srv".into());
        }
        Listings::settle().await;
        assert_eq!(l.started(), 1, "one listing while the first is in flight");

        l.finish_one(&mut a).await;
        assert_eq!(l.started(), 2, "then exactly one to catch up");

        l.finish_one(&mut a).await;
        assert_eq!(l.started(), 2, "and nothing after it");
    }

    #[tokio::test]
    async fn a_failed_listing_still_runs_the_one_asked_for_meanwhile() {
        let (mut a, mut l) = app_listing(true);

        a.refresh_remote_pane("/srv".into());
        a.refresh_remote_pane("/srv".into());
        Listings::settle().await;
        l.finish_one(&mut a).await;
        assert_eq!(l.started(), 2, "a failure must not strand the follow-up");
    }

    /// Navigation is never folded away, though it still waits for the one
    /// listing that holds the connection. A follow-up owed to the directory
    /// the user just left is dropped rather than run in front of theirs.
    #[tokio::test]
    async fn navigating_away_drops_the_old_directorys_follow_up() {
        let (mut a, mut l) = app_listing(false);

        a.refresh_remote_pane("/srv".into());
        a.refresh_remote_pane("/srv".into());
        a.refresh_remote_pane("/srv/sub".into());
        Listings::settle().await;
        assert_eq!(a.remote.path, "/srv/sub");

        l.finish_one(&mut a).await; // /srv, now stale
        assert_eq!(l.started(), 2, "/srv/sub runs next");
        l.finish_one(&mut a).await; // /srv/sub
        assert_eq!(l.started(), 2, "and /srv is not listed again");
    }

    fn complete_upload(a: &mut App, remote: &str) {
        let id = a
            .transfer_manager
            .as_ref()
            .unwrap()
            .enqueue_upload("/l/x".into(), remote.into())
            .unwrap();
        a.handle_transfer_event(TransferEvent::Complete(job_of(a, id)));
    }

    /// The manager keeps only the newest finished jobs, so it may have
    /// dropped one by the time the interface handles its completion. The
    /// log line and the refresh both looked the job up there, and were
    /// skipped.
    #[tokio::test]
    async fn an_upload_the_manager_forgot_still_logs_and_refreshes() {
        let (mut a, l) = app_listing(false);
        let id = a
            .transfer_manager
            .as_ref()
            .unwrap()
            .enqueue_upload("/l/x".into(), "/srv/x".into())
            .unwrap();
        let job = job_of(&a, id);
        a.transfer_manager = Some(TransferManager::new(1).0);

        a.handle_transfer_event(TransferEvent::Complete(job));
        Listings::settle().await;
        assert!(logged(&a, "complete: /srv/x"), "{}", last_log(&a));
        assert_eq!(l.started(), 1, "the pane shows the new file");
    }

    #[tokio::test]
    async fn an_upload_elsewhere_does_not_refresh_the_pane() {
        let (mut a, l) = app_listing(false);

        complete_upload(&mut a, "/other/x");
        complete_upload(&mut a, "/srvx/y");
        Listings::settle().await;
        assert_eq!(l.started(), 0, "neither lands in /srv");
    }

    #[tokio::test]
    async fn an_upload_into_the_pane_or_below_it_refreshes_it() {
        let (mut a, mut l) = app_listing(false);

        complete_upload(&mut a, "/srv/x");
        Listings::settle().await;
        assert_eq!(l.started(), 1, "a file in /srv");
        l.finish_one(&mut a).await;

        complete_upload(&mut a, "/srv/new/deep/y");
        Listings::settle().await;
        assert_eq!(l.started(), 2, "a file below /srv: its folder may be new");
    }

    /// A folder made by an upload batch counts as landing: an empty one
    /// never showed, as no file landed in it to trigger the refresh.
    #[tokio::test]
    async fn an_empty_folder_made_in_the_pane_refreshes_it() {
        let (mut a, l) = app_listing(false);
        let id = a
            .transfer_manager
            .as_ref()
            .unwrap()
            .enqueue_mkdir("/srv/empty".into())
            .unwrap();
        a.handle_transfer_event(TransferEvent::Complete(job_of(&a, id)));
        Listings::settle().await;
        assert_eq!(l.started(), 1, "the new folder is shown");
    }

    /// Replies to a rename, mkdir or delete on a connection since closed
    /// are dropped, as a listing is: on the server now connected they
    /// logged what happened elsewhere and refreshed its pane.
    #[tokio::test]
    async fn replies_from_a_closed_connection_are_dropped() {
        let (mut a, l) = app_listing(false);
        let old = a.connection.wrapping_sub(1);
        for ev in [
            AppEvent::Renamed {
                connection: old,
                from: "/srv/a".into(),
                to: "/srv/b".into(),
            },
            AppEvent::MkdirDone {
                connection: old,
                path: "/srv/d".into(),
            },
            AppEvent::Deleted {
                connection: old,
                name: "c".into(),
            },
            AppEvent::DeleteFailed {
                connection: old,
                name: "c".into(),
                error: "x".into(),
            },
        ] {
            a.handle_app_event(ev);
        }
        Listings::settle().await;
        assert_eq!(l.started(), 0, "no refresh");
        assert!(
            !logged(&a, "renamed") && !logged(&a, "created") && !logged(&a, "deleted"),
            "{:?}",
            a.log
        );
    }

    #[tokio::test]
    async fn navigating_the_remote_pane_drops_the_previous_listing() {
        // Navigation is different: the old directory's rows do not belong to
        // the new path, and acting on them would address the wrong files.
        let mut a = app();
        a.transport = Some(Arc::new(Mutex::new(
            Box::new(crate::transport::mock::MockTransport::new()) as Box<dyn Transport>,
        )));
        a.remote.path = "/srv".into();
        a.remote
            .set_entries(vec![PaneEntry::new("a.txt".into(), false, 1)]);

        a.refresh_remote_pane("/srv/sub".to_string());

        assert!(
            a.remote.entries.is_empty(),
            "stale rows must not survive a navigation",
        );
        assert_eq!(a.remote.cursor, 0);
    }

    // -- changed host key --------------------------------------------------
    //
    // A worker connection can raise this while a session is up. Dismissing it
    // returned to the selector but left the transport, manager and dispatcher
    // running behind it — so the next connect reassigned `App::dispatcher`
    // and orphaned the previous loop. A key that *changed* mid-session is
    // also the one case where the connection is definitely not trustworthy,
    // so tearing it down is right on its own merits.

    fn changed_info() -> HostKeyChangedInfo {
        HostKeyChangedInfo {
            host: "h".into(),
            lookup_host: "h".into(),
            lookup_port: 22,
            stored_key_type: "ssh-ed25519".into(),
            presented_key_type: "ssh-rsa".into(),
            fingerprint: "SHA256:abc".into(),
            trusted_once: false,
        }
    }

    // What the user is told when a host is refused outright. Each refusal
    // is followed by the connect failing, which must not bury the reason.

    /// An app waiting on a connect to `h`.
    fn connecting() -> App {
        let mut a = app();
        a.pending_session = Some(Session::from_url("sftp://me@h").unwrap());
        a.screen = Screen::Connection;
        a
    }

    fn changed_event(presented_key_type: &str, trusted_once: bool) -> AppEvent {
        AppEvent::HostKeyChanged {
            host: "[h]:2222".into(),
            lookup_host: "h".into(),
            lookup_port: 2222,
            stored_key_type: "ssh-ed25519".into(),
            presented_key_type: presented_key_type.into(),
            fingerprint: "SHA256:abc".into(),
            trusted_once,
        }
    }

    fn errors(a: &App) -> Vec<&str> {
        a.log
            .iter()
            .filter(|l| l.level == LogLevel::Error)
            .map(|l| l.message.as_str())
            .collect()
    }

    #[test]
    fn a_changed_host_key_stops_the_connect_and_raises_the_warning() {
        let mut a = connecting();

        a.handle_app_event(changed_event("ssh-rsa", true));

        assert_eq!(a.screen, Screen::HostKeyChanged);
        assert!(a.pending_session.is_none(), "the connect is over");
        assert_eq!(
            errors(&a),
            [
                "HOST KEY MISMATCH for [h]:2222: stored ssh-ed25519, got ssh-rsa — connection refused"
            ],
        );
        let info = a
            .host_key_changed_info
            .as_ref()
            .expect("the warning has its facts");
        assert_eq!(
            (
                info.host.as_str(),
                info.lookup_host.as_str(),
                info.lookup_port
            ),
            ("[h]:2222", "h", 2222),
            "shown as connected to, removed as stored",
        );
        assert_eq!(
            (
                info.stored_key_type.as_str(),
                info.presented_key_type.as_str()
            ),
            ("ssh-ed25519", "ssh-rsa"),
        );
        assert_eq!(info.fingerprint, "SHA256:abc");
        assert!(info.trusted_once);
    }

    /// The `ConnectFailed` after a mismatch finds no pending session and
    /// does nothing, so the password typed for that server stayed in
    /// memory. The mismatch drops it.
    #[test]
    fn a_changed_host_key_during_connect_drops_the_password() {
        let mut a = connecting();
        a.pending_password = Some(zeroize::Zeroizing::new("hunter2".into()));
        a.passphrase_input = zeroize::Zeroizing::new("secret".to_string());
        a.passphrase_attempted = true;

        a.handle_app_event(changed_event("ssh-rsa", false));
        a.handle_app_event(AppEvent::ConnectFailed {
            attempt: a.connect_attempt,
            error: "refused".into(),
        });

        assert!(a.pending_password.is_none());
        assert!(a.passphrase_input.is_empty());
        assert!(!a.passphrase_attempted);
        assert_eq!(a.screen, Screen::HostKeyChanged, "the warning stays up");
    }

    /// Raised by a transfer worker mid-session, the warning leaves the
    /// session's password alone: dismissing it disconnects, which drops it.
    #[test]
    fn a_changed_host_key_mid_session_keeps_the_sessions_password() {
        let mut a = app();
        a.screen = Screen::Main;
        a.pending_password = Some(zeroize::Zeroizing::new("hunter2".into()));

        a.handle_app_event(changed_event("ssh-rsa", false));

        assert!(a.pending_password.is_some());
    }

    /// The handler refusing the key makes the connect fail a moment later.
    /// That failure is the same event told twice: it must not take the
    /// warning down or add a vaguer line under it.
    #[test]
    fn the_connect_failing_after_a_changed_key_leaves_the_warning_up() {
        let mut a = connecting();
        a.handle_app_event(changed_event("ssh-rsa", false));

        a.handle_app_event(AppEvent::ConnectFailed {
            attempt: a.connect_attempt,
            error: "ssh connect: rejected".into(),
        });

        assert_eq!(a.screen, Screen::HostKeyChanged);
        assert!(a.host_key_changed_info.is_some());
        assert_eq!(errors(&a).len(), 1, "{:?}", errors(&a));
    }

    /// The key type is the server's own text.
    #[test]
    fn a_changed_keys_type_cant_carry_escapes_into_the_log() {
        let mut a = connecting();

        a.handle_app_event(changed_event("ssh\u{1b}[31m-rsa", false));

        assert!(
            errors(&a)[0].contains("got ssh [31m-rsa"),
            "{:?}",
            errors(&a)
        );
    }

    #[test]
    fn a_host_certificate_is_refused_with_the_reason_and_no_question() {
        let mut a = connecting();

        a.handle_app_event(AppEvent::HostCertificateRejected {
            host: "[h]:2222".into(),
        });

        assert_eq!(
            a.screen,
            Screen::Connection,
            "nothing to decide, so no modal"
        );
        assert_eq!(
            errors(&a),
            [
                "HOST CERTIFICATE for [h]:2222: blink cannot validate host certificates — \
              connection refused"
            ],
        );
        assert!(a.host_key_changed_info.is_none());
        assert!(a.pending_host_key.is_none());
    }

    #[test]
    fn a_revoked_host_key_is_refused_naming_the_key_and_no_question() {
        let mut a = connecting();

        a.handle_app_event(AppEvent::HostKeyRevoked {
            host: "h".into(),
            key_type: "ssh-ed25519".into(),
            fingerprint: "SHA256:abc".into(),
        });

        assert_eq!(a.screen, Screen::Connection);
        assert_eq!(
            errors(&a),
            [
                "REVOKED HOST KEY for h: ssh-ed25519 SHA256:abc is marked @revoked in \
              known_hosts — connection refused"
            ],
        );
        assert!(a.host_key_changed_info.is_none());
        assert!(a.pending_host_key.is_none());
    }

    /// With no modal to hold the screen, the failed connect returns to the
    /// selector, and the reason is still the first thing in the log.
    #[test]
    fn a_refused_certificate_or_revoked_key_ends_back_at_the_selector() {
        let refusals = [
            AppEvent::HostCertificateRejected { host: "h".into() },
            AppEvent::HostKeyRevoked {
                host: "h".into(),
                key_type: "ssh-ed25519".into(),
                fingerprint: "SHA256:abc".into(),
            },
        ];
        for refusal in refusals {
            let mut a = connecting();
            a.handle_app_event(refusal);

            a.handle_app_event(AppEvent::ConnectFailed {
                attempt: a.connect_attempt,
                error: "ssh connect: rejected".into(),
            });

            assert_eq!(a.screen, Screen::SessionSelect);
            assert!(a.pending_session.is_none());
            let errors = errors(&a);
            assert_eq!(errors.len(), 2, "{errors:?}");
            assert!(errors[0].contains("connection refused"), "{errors:?}");
            assert_eq!(errors[1], "connect failed: ssh connect: rejected");
        }
    }

    fn changed_modal_text(info: HostKeyChangedInfo) -> String {
        let mut a = app();
        a.host_key_changed_info = Some(info);
        a.screen = Screen::HostKeyChanged;
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 60)).unwrap();
        t.draw(|f| a.draw(f)).unwrap();
        let buf = t.backend().buffer().clone();
        buf.content().iter().map(|c| c.symbol()).collect()
    }

    #[test]
    fn a_changed_stored_key_points_at_removing_it() {
        let text = changed_modal_text(changed_info());
        assert!(text.contains("blink known-hosts remove h"), "{text}");
    }

    /// A key trusted once was never stored: there is nothing to remove, and
    /// reconnecting is what forgets it.
    #[test]
    fn a_changed_key_trusted_once_points_at_reconnecting() {
        let text = changed_modal_text(HostKeyChangedInfo {
            trusted_once: true,
            ..changed_info()
        });
        assert!(!text.contains("known-hosts remove"), "{text}");
        assert!(text.contains("reconnect and accept it"), "{text}");
    }

    #[tokio::test]
    async fn dismissing_a_changed_host_key_tears_down_a_live_connection() {
        let mut a = app();
        a.transport = Some(Arc::new(Mutex::new(
            Box::new(crate::transport::mock::MockTransport::new()) as Box<dyn Transport>,
        )));
        a.current_session = Some(Session::from_url("sftp://me@host").unwrap());
        a.transfer_manager = Some(TransferManager::new(2).0);
        a.screen = Screen::HostKeyChanged;
        a.host_key_changed_info = Some(changed_info());

        a.handle_key(press(KeyCode::Enter));

        assert!(
            a.transport.is_none(),
            "the connection must not outlive the mismatch warning",
        );
        assert!(a.transfer_manager.is_none(), "manager must be cleared too");
        assert!(a.current_session.is_none());
        assert_eq!(a.screen, Screen::SessionSelect);
        assert!(a.host_key_changed_info.is_none(), "modal state must clear");
    }

    #[tokio::test]
    async fn dismissing_a_changed_host_key_during_the_initial_connect_is_quiet() {
        // No connection was ever established, so there is nothing to tear
        // down and nothing to report as a disconnect.
        let mut a = app();
        a.pending_session = Some(Session::from_url("sftp://me@host").unwrap());
        a.screen = Screen::HostKeyChanged;
        a.host_key_changed_info = Some(changed_info());

        a.handle_key(press(KeyCode::Enter));

        assert_eq!(a.screen, Screen::SessionSelect);
        assert!(a.pending_session.is_none());
        assert!(
            !a.log
                .iter()
                .any(|l| l.message.contains("disconnected from")),
            "nothing was connected, so nothing was disconnected",
        );
    }

    #[tokio::test]
    async fn the_changed_host_key_warning_still_ignores_stray_keys() {
        let mut a = app();
        a.screen = Screen::HostKeyChanged;
        a.host_key_changed_info = Some(changed_info());

        for code in [KeyCode::Char('y'), KeyCode::Char('x'), KeyCode::Tab] {
            a.handle_key(press(code));
            assert_eq!(
                a.screen,
                Screen::HostKeyChanged,
                "{code:?} must not dismiss a MITM warning",
            );
        }
    }

    // -- rename form -------------------------------------------------------

    fn connected_app_with_remote(entries: Vec<PaneEntry>) -> App {
        let mut a = app();
        a.remote.path = "/srv".into();
        a.remote.set_entries(entries);
        a.remote.cursor = 0;
        a.transport = Some(Arc::new(Mutex::new(
            Box::new(crate::transport::mock::MockTransport::new()) as Box<dyn Transport>,
        )));
        a
    }

    #[test]
    fn the_rename_form_shows_a_readable_name_but_renames_the_real_one() {
        // The form's contents are rendered straight into the modal, so they
        // must be the sanitized name. The rename itself still has to address
        // the file the server actually listed.
        let raw = "re\u{202E}port.txt";
        let mut a = connected_app_with_remote(vec![PaneEntry::new(raw.into(), false, 1)]);

        a.open_rename();

        assert_eq!(
            a.rename_original, "re port.txt",
            "the modal must not render the server's control characters",
        );
        assert!(
            !a.rename_input.contains('\u{202E}'),
            "the editable field is rendered too: {:?}",
            a.rename_input,
        );
        assert_eq!(
            a.rename_source, raw,
            "the rename source must be the name on the wire",
        );
    }

    /// The overwrite prompt promised a replacement, and the rename then sent
    /// was the plain one, which an SFTP v3 server — OpenSSH's — refuses when
    /// the target exists. The mock refuses it the same way.
    #[tokio::test]
    async fn a_rename_confirmed_as_an_overwrite_replaces_the_target() {
        let mut a = connected_app_with_remote(vec![
            PaneEntry::new("a.txt".into(), false, 1),
            PaneEntry::new("b.txt".into(), false, 1),
        ]);
        let mock = crate::transport::mock::MockTransport::new();
        let files = mock.files();
        files
            .lock()
            .unwrap()
            .insert("/srv/a.txt".into(), b"from a".to_vec());
        files
            .lock()
            .unwrap()
            .insert("/srv/b.txt".into(), b"old b".to_vec());
        a.transport = Some(Arc::new(Mutex::new(Box::new(mock) as Box<dyn Transport>)));
        let mut rx = a.app_event_rx.take().unwrap();

        a.open_rename();
        a.rename_input = "b.txt".into();
        a.submit_rename();
        assert_eq!(a.screen, Screen::ConfirmOverwrite);
        a.handle_confirm_overwrite(press(KeyCode::Char('y')));

        let ev = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("the rename reports")
            .unwrap();
        if let AppEvent::RenameFailed { error, .. } = &ev {
            panic!("rename failed: {error}");
        }
        assert!(matches!(ev, AppEvent::Renamed { .. }));
        let files = files.lock().unwrap();
        assert_eq!(
            files.get("/srv/b.txt").map(Vec::as_slice),
            Some(&b"from a"[..])
        );
        assert!(!files.contains_key("/srv/a.txt"));
    }

    #[test]
    fn an_ordinary_rename_prefills_the_current_name() {
        let mut a = connected_app_with_remote(vec![PaneEntry::new("notes.md".into(), false, 1)]);
        a.open_rename();
        assert_eq!(a.rename_input, "notes.md");
        assert_eq!(a.rename_source, "notes.md");
    }

    // -- credential buffers survive a submit -------------------------------
    //
    // `credential_buffer` pre-sizes so a per-keystroke `push` never
    // reallocates: a realloc copies the partial secret into a fresh
    // allocation and frees the old one unwiped, leaving fragments no later
    // zeroize can reach. Submitting with `mem::take` handed that allocation
    // away and left `String::default()` — capacity zero — behind, so the
    // protection covered the first attempt and nothing after it. A retry
    // after a wrong password is exactly when it matters.

    #[tokio::test]
    async fn submitting_a_password_leaves_the_buffer_pre_sized() {
        let mut a = app();
        a.pending_session = Some(Session::from_url("sftp://me@host").unwrap());
        a.password_input.push_str("hunter2");
        let capacity_before = a.password_input.capacity();

        a.handle_password_prompt(press(KeyCode::Enter));

        assert!(a.password_input.is_empty(), "buffer must be emptied");
        assert_eq!(
            a.password_input.capacity(),
            capacity_before,
            "the pre-sized allocation must survive for the retry",
        );
    }

    #[tokio::test]
    async fn submitting_a_passphrase_leaves_the_buffer_pre_sized() {
        let mut a = app();
        a.pending_session = Some(Session::from_url("sftp://me@host").unwrap());
        a.passphrase_input.push_str("correct horse");
        let capacity_before = a.passphrase_input.capacity();

        a.handle_key_passphrase_prompt(press(KeyCode::Enter));

        assert!(a.passphrase_input.is_empty());
        assert_eq!(a.passphrase_input.capacity(), capacity_before);
    }

    #[tokio::test]
    async fn retyping_a_password_after_a_failed_attempt_does_not_reallocate() {
        // The end-to-end property: submit, get rejected, type again. The
        // second attempt must not grow the buffer, or it leaves the same
        // heap fragments the pre-sizing exists to prevent.
        let mut a = app();
        a.pending_session = Some(Session::from_url("sftp://me@host").unwrap());
        a.password_input.push_str("wrong");
        a.handle_password_prompt(press(KeyCode::Enter));

        let capacity_before = a.password_input.capacity();
        let ptr_before = a.password_input.as_ptr();
        for _ in 0..CREDENTIAL_CAPACITY {
            a.password_input.push('x');
        }

        assert_eq!(a.password_input.capacity(), capacity_before, "buffer grew");
        assert_eq!(a.password_input.as_ptr(), ptr_before, "buffer moved");
    }

    /// Past the buffer's capacity a key reallocated it, which the pre-sized
    /// buffer is there to prevent. Such keys are refused instead.
    #[test]
    fn a_credential_past_its_capacity_is_refused_not_reallocated() {
        let mut a = app();
        a.pending_session = Some(Session::from_url("sftp://me@host").unwrap());
        a.screen = Screen::PasswordPrompt;
        let ptr_before = a.password_input.as_ptr();
        for _ in 0..CREDENTIAL_CAPACITY + 10 {
            a.handle_password_prompt(press(KeyCode::Char('x')));
        }
        assert_eq!(a.password_input.len(), CREDENTIAL_CAPACITY);
        assert_eq!(a.password_input.as_ptr(), ptr_before, "buffer moved");

        // A wide character that would cross the line is refused too.
        a.password_input.zeroize();
        for _ in 0..CREDENTIAL_CAPACITY - 1 {
            a.password_input.push('x');
        }
        a.handle_password_prompt(press(KeyCode::Char('é')));
        assert_eq!(a.password_input.len(), CREDENTIAL_CAPACITY - 1);

        a.screen = Screen::KeyPassphrasePrompt;
        for _ in 0..CREDENTIAL_CAPACITY + 10 {
            a.handle_key_passphrase_prompt(press(KeyCode::Char('x')));
        }
        assert_eq!(a.passphrase_input.len(), CREDENTIAL_CAPACITY);
    }

    #[test]
    fn escaping_the_password_prompt_says_the_connect_is_cancelled() {
        let mut a = app();
        a.pending_session = Some(Session::from_url("sftp://me@host").unwrap());
        a.screen = Screen::PasswordPrompt;
        a.handle_password_prompt(press(KeyCode::Esc));
        assert!(logged(&a, "connect cancelled"), "{:?}", a.log);
    }

    #[test]
    fn zeroize_keeps_the_capacity_for_the_next_attempt() {
        // Abandon paths call `.zeroize()`, not `.clear()`. It must both empty
        // the buffer and leave the pre-sized allocation in place, or a retry
        // after a wrong password would start reallocating again.
        let mut buf = credential_buffer();
        buf.push_str("hunter2");
        let capacity_before = buf.capacity();

        buf.zeroize();

        assert!(buf.is_empty(), "zeroize must empty the buffer");
        assert_eq!(buf.capacity(), capacity_before, "capacity must survive");
    }
}

#[cfg(test)]
mod session_and_prompt_tests {
    use super::tests_support::app_on_main;
    use super::*;
    use crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn logged(a: &App, needle: &str) -> bool {
        a.log.iter().any(|l| l.message.contains(needle))
    }

    fn connect(a: &mut App, s: Session, unsaved: bool) {
        a.pending_session = Some(s);
        a.pending_session_unsaved = unsaved;
        let attempt = a.connect_attempt;
        a.handle_app_event(AppEvent::Connected {
            attempt,
            connected: crate::transport::Connected {
                transport: Box::new(crate::transport::mock::MockTransport::new()),
                new_cert_pin: None,
            },
        });
    }

    fn themed(theme: &str) -> Session {
        let mut s = Session::from_url("sftp://me@h.example").unwrap();
        s.name = "themed".into();
        s.theme = Some(theme.into());
        s
    }

    /// That SCP is served over SFTP is news, not a risk: it was logged as a
    /// warning on every connect.
    #[tokio::test]
    async fn the_scp_over_sftp_notice_is_not_a_warning() {
        let _home = crate::paths::test_home();
        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        let mut s = Session::from_url("scp://me@h.example").unwrap();
        s.name = "scp".into();
        connect(&mut a, s, false);

        let notice = a
            .log
            .iter()
            .find(|l| l.message.contains("routed through SFTP"))
            .expect("the notice is logged");
        assert!(matches!(notice.level, LogLevel::Info));
    }

    fn level_of(a: &App, needle: &str) -> Option<LogLevel> {
        a.log
            .iter()
            .find(|l| l.message.contains(needle))
            .map(|l| l.level)
    }

    /// The README promises this warning on every plain-FTP connect; FTPS,
    /// being encrypted, gets none.
    #[tokio::test]
    async fn a_plain_ftp_connect_warns_that_it_is_unencrypted() {
        let _home = crate::paths::test_home();
        for (url, warned) in [
            ("ftp://me@h.example", true),
            ("ftps://me@h.example", false),
            ("sftp://me@h.example", false),
        ] {
            let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
            let mut s = Session::from_url(url).unwrap();
            s.name = "s".into();
            connect(&mut a, s, false);
            let level = level_of(&a, "is unencrypted");
            assert_eq!(level.is_some(), warned, "{url}");
            if warned {
                assert!(matches!(level, Some(LogLevel::Warn)), "{url}");
            }
        }
    }

    /// A session's `local_dir` opens the local pane there; one that isn't
    /// there leaves the pane where it was, and says so.
    #[tokio::test]
    async fn a_sessions_local_dir_is_where_the_local_pane_opens() {
        let home = crate::paths::test_home();
        let dir = home.path().join("work");
        std::fs::create_dir(&dir).unwrap();

        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        let mut s = Session::from_url("sftp://me@h.example").unwrap();
        s.name = "s".into();
        s.local_dir = Some(dir.clone());
        connect(&mut a, s, false);
        assert_eq!(a.local.path, dir.display().to_string());

        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        let before = a.local.path.clone();
        let mut s = Session::from_url("sftp://me@h.example").unwrap();
        s.name = "s".into();
        s.local_dir = Some(home.path().join("gone"));
        connect(&mut a, s, false);
        assert_eq!(a.local.path, before);
        assert!(matches!(
            level_of(&a, "not found; keeping"),
            Some(LogLevel::Warn)
        ));
    }

    /// A certificate pin the user asked to save but that couldn't be is an
    /// error, not a note: the next connect would trust any certificate. The
    /// connection itself goes ahead, holding the pin in memory.
    #[tokio::test]
    async fn an_ftps_pin_that_cannot_be_saved_is_an_error() {
        let _home = crate::paths::test_home();
        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        let mut s = Session::from_url("ftps://me@h.example").unwrap();
        s.name = "pinned".into();
        // Refused by `Session::save`, so the save fails.
        s.local_dir = Some("relative/dir".into());
        a.pending_session = Some(s);
        let attempt = a.connect_attempt;
        a.handle_app_event(AppEvent::Connected {
            attempt,
            connected: crate::transport::Connected {
                transport: Box::new(crate::transport::mock::MockTransport::new()),
                new_cert_pin: Some(crate::transport::NewCertPin {
                    sha256: "ab".repeat(32),
                    save: true,
                }),
            },
        });
        assert!(matches!(
            level_of(&a, "could not save the FTPS certificate pin"),
            Some(LogLevel::Error)
        ));
        assert_eq!(
            a.current_session.as_ref().unwrap().cert_sha256.as_deref(),
            Some("ab".repeat(32).as_str()),
            "held in memory for this connection"
        );
    }

    // -- per-session themes ------------------------------------------------------

    #[tokio::test]
    async fn a_sessions_theme_applies_while_connected_and_not_after() {
        let _home = crate::paths::test_home();
        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        let global = a.theme.name.clone();
        connect(&mut a, themed("nord"), false);
        assert_eq!(a.theme.name, Theme::load("nord").unwrap().name);
        assert_eq!(
            a.config.general.theme, "dracula",
            "not saved as the default"
        );

        a.disconnect();
        assert_eq!(a.theme.name, global);
    }

    #[tokio::test]
    async fn a_sessions_unknown_theme_is_reported_and_ignored() {
        let _home = crate::paths::test_home();
        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        let global = a.theme.name.clone();
        connect(&mut a, themed("no-such-theme"), false);
        assert_eq!(a.theme.name, global);
        assert!(logged(&a, "no-such-theme"));
    }

    // -- saving the session --------------------------------------------------------

    fn save_as(a: &mut App, name: &str) {
        a.screen = Screen::SaveSession;
        a.save_session_input = name.into();
        a.dispatch_key(key(KeyCode::Enter));
    }

    fn saved_host(name: &str) -> String {
        Session::list_all()
            .unwrap()
            .into_iter()
            .find(|s| s.name == name)
            .unwrap()
            .host
    }

    #[tokio::test]
    async fn saving_over_another_saved_session_is_refused() {
        let _home = crate::paths::test_home();
        let mut other = Session::from_url("sftp://me@other.example").unwrap();
        other.name = "work".into();
        other.save().unwrap();

        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        connect(
            &mut a,
            Session::from_url("sftp://me@adhoc.example").unwrap(),
            true,
        );
        save_as(&mut a, "work");
        assert_eq!(a.screen, Screen::SaveSession);
        assert!(
            a.save_session_error
                .as_deref()
                .unwrap()
                .contains("already exists")
        );
        assert_eq!(saved_host("work"), "other.example");
    }

    /// A session file that doesn't load is kept out of the list, and the
    /// check against the list alone let Ctrl+S replace it.
    #[tokio::test]
    async fn saving_over_an_unreadable_session_file_is_refused() {
        let _home = crate::paths::test_home();
        let mut broken = Session::from_url("sftp://me@other.example").unwrap();
        broken.name = "work".into();
        broken.save().unwrap();
        let path = broken.path().unwrap();
        std::fs::write(&path, "[session\nhand edit gone wrong").unwrap();

        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        connect(
            &mut a,
            Session::from_url("sftp://me@adhoc.example").unwrap(),
            true,
        );
        save_as(&mut a, "work");
        assert_eq!(a.screen, Screen::SaveSession);
        let error = a.save_session_error.clone().unwrap();
        assert!(error.contains("can't be read"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "[session\nhand edit gone wrong"
        );
    }

    #[tokio::test]
    async fn a_saved_session_can_be_saved_again_under_its_own_name() {
        let _home = crate::paths::test_home();
        let mut s = Session::from_url("sftp://me@mine.example").unwrap();
        s.name = "mine".into();
        s.save().unwrap();

        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        connect(&mut a, s, false);
        save_as(&mut a, "mine");
        assert_eq!(a.screen, Screen::Main, "{:?}", a.save_session_error);
    }

    #[tokio::test]
    async fn an_adhoc_session_once_saved_can_be_saved_again() {
        let _home = crate::paths::test_home();
        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        connect(
            &mut a,
            Session::from_url("sftp://me@adhoc.example").unwrap(),
            true,
        );
        while a.screen != Screen::Main {
            a.dispatch_key(key(KeyCode::Esc));
        }
        save_as(&mut a, "adhoc");
        assert_eq!(a.screen, Screen::Main, "{:?}", a.save_session_error);
        save_as(&mut a, "adhoc");
        assert_eq!(a.screen, Screen::Main, "{:?}", a.save_session_error);
    }

    // -- a changed host key from a worker -------------------------------------------

    fn changed() -> AppEvent {
        AppEvent::HostKeyChanged {
            host: "h".into(),
            lookup_host: "h".into(),
            lookup_port: 22,
            stored_key_type: "ssh-ed25519".into(),
            presented_key_type: "ssh-ed25519".into(),
            fingerprint: "SHA256:x".into(),
            trusted_once: false,
        }
    }

    #[tokio::test]
    async fn a_changed_host_key_waits_for_the_form_to_close() {
        let _home = crate::paths::test_home();
        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        connect(&mut a, Session::from_url("sftp://me@h").unwrap(), false);
        a.screen = Screen::Rename;
        a.rename_input = "re".into();

        a.handle_app_event(changed());
        assert_eq!(a.screen, Screen::Rename, "the form was taken away");
        // A `q` meant for the form must not dismiss the warning unread.
        a.handle_key(key(KeyCode::Char('q')));
        assert_eq!(a.rename_input, "req");
        assert!(a.transport.is_some());

        a.handle_key(key(KeyCode::Esc));
        assert_eq!(a.screen, Screen::HostKeyChanged);
        // Keys already on their way are ignored as it opens.
        a.handle_key(key(KeyCode::Enter));
        assert_eq!(a.screen, Screen::HostKeyChanged);

        a.prompt_ready_at = None;
        a.handle_key(key(KeyCode::Enter));
        assert_eq!(a.screen, Screen::SessionSelect);
        assert!(a.transport.is_none());
    }

    #[test]
    fn a_changed_host_key_during_connect_shows_at_once() {
        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        a.pending_session = Some(Session::from_url("sftp://me@h").unwrap());
        a.screen = Screen::Connection;
        a.handle_app_event(changed());
        assert_eq!(a.screen, Screen::HostKeyChanged);
    }

    #[test]
    fn disconnecting_closes_the_viewer() {
        let mut a = app_on_main(1);
        a.viewer = Some(crate::tui::state::Viewer {
            name: "i.png".into(),
            kind: crate::tui::state::ViewerKind::Image {
                bytes: bytes::Bytes::new(),
                render: Default::default(),
            },
            id: 1,
        });
        a.disconnect();
        assert!(a.viewer.is_none());
        assert!(a.needs_terminal_clear, "the image is still on the terminal");
    }
}

#[cfg(test)]
mod pane_audit_tests {
    use super::tests_support::{app_on_main, draw, draw_sized};
    use super::*;
    use crossterm::event::KeyModifiers;

    fn app() -> App {
        App::new(Config::default(), Theme::load("dracula").unwrap())
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn text(buf: &ratatui::buffer::Buffer) -> String {
        buf.content().iter().map(|c| c.symbol()).collect()
    }

    fn logged(a: &App, needle: &str) -> bool {
        a.log.iter().any(|l| l.message.contains(needle))
    }

    fn file(name: &str) -> PaneEntry {
        PaneEntry::new(name.into(), false, 1)
    }

    fn link(name: &str) -> PaneEntry {
        PaneEntry {
            is_link: true,
            ..PaneEntry::new(name.into(), false, 0)
        }
    }

    fn with_remote(entries: Vec<PaneEntry>, mock: crate::transport::mock::MockTransport) -> App {
        let mut a = app();
        a.screen = Screen::Main;
        a.active_pane = Pane::Remote;
        a.remote.path = "/srv".into();
        a.remote.set_entries(entries);
        a.transport = Some(Arc::new(Mutex::new(Box::new(mock) as Box<dyn Transport>)));
        a.transfer_manager = Some(TransferManager::new(1).0);
        a
    }

    /// Hand `a` its own events until `done` holds.
    async fn run_until(a: &mut App, done: impl Fn(&App) -> bool) {
        let mut events = a.app_event_rx.take().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !done(a) {
                let ev = events.recv().await.unwrap();
                a.handle_app_event(ev);
            }
        })
        .await
        .expect("never got there");
        a.app_event_rx = Some(events);
    }

    // -- rename ---------------------------------------------------------------

    #[test]
    fn renaming_onto_a_name_the_filter_hides_asks_to_overwrite() {
        let mut a = with_remote(
            vec![file("alpha.txt"), file("beta.txt")],
            crate::transport::mock::MockTransport::new(),
        );
        a.remote.set_filter("alpha".into());
        a.remote.cursor = 0;
        a.open_rename();
        a.rename_input = "beta.txt".into();
        a.submit_rename();
        assert_eq!(a.screen, Screen::ConfirmOverwrite);
    }

    /// The listing an upload's landing asks for arrives as any other does;
    /// it used to clear the remote selection, so the next download fetched
    /// the cursor's entry alone.
    #[test]
    fn a_relisting_of_the_folder_shown_keeps_the_remote_selection() {
        let entry = |n: &str| {
            crate::transport::RemoteEntry::new(
                n.into(),
                crate::transport::EntryKind::File,
                1,
                None,
                None,
            )
        };
        let mut a = app_on_main(0);
        a.remote.path = "/srv".into();
        a.handle_app_event(AppEvent::Listed {
            connection: a.connection,
            path: "/srv".into(),
            entries: vec![entry("a.txt"), entry("b.txt")],
            unreadable: 0,
        });
        a.remote.cursor = a
            .remote
            .entries
            .iter()
            .position(|e| e.raw_name == "b.txt")
            .unwrap();
        a.remote.toggle_selected();

        a.handle_app_event(AppEvent::Listed {
            connection: a.connection,
            path: "/srv".into(),
            entries: vec![entry("0new.txt"), entry("a.txt"), entry("b.txt")],
            unreadable: 0,
        });

        assert_eq!(a.remote.selection(), [("b.txt".to_string(), false)]);
        assert_eq!(a.remote.entries[a.remote.cursor].raw_name, "b.txt");
    }

    #[test]
    fn a_failed_rename_names_the_file_not_its_path() {
        let mut a = app_on_main(0);
        a.handle_app_event(AppEvent::RenameFailed {
            connection: a.connection,
            from: "/srv/deep/old.txt".into(),
            error: "nope".into(),
        });
        assert!(logged(&a, "rename old.txt failed: nope"), "{:?}", a.log);
    }

    // -- symlinks ---------------------------------------------------------------

    #[tokio::test]
    async fn enter_on_a_link_to_a_folder_opens_the_folder() {
        let mock = crate::transport::mock::MockTransport::new().with_file("/srv/link/a.txt", b"x");
        let mut a = with_remote(vec![link("link")], mock);
        a.remote_enter();
        run_until(&mut a, |a| a.remote.path == "/srv/link").await;
    }

    #[tokio::test]
    async fn a_double_click_on_a_link_to_a_folder_opens_it_rather_than_downloading() {
        let mock = crate::transport::mock::MockTransport::new().with_file("/srv/link/a.txt", b"x");
        let mut a = with_remote(vec![link("link")], mock);
        a.open_or_transfer(Pane::Remote);
        run_until(&mut a, |a| a.remote.path == "/srv/link").await;
        assert!(!logged(&a, "preparing"), "{:?}", a.log);
    }

    #[tokio::test]
    async fn a_double_click_on_a_link_to_a_file_downloads_it() {
        let home = crate::paths::test_home();
        let mock = crate::transport::mock::MockTransport::new().with_file("/srv/flink", b"x");
        let mut a = with_remote(vec![link("flink")], mock);
        a.local.path = home.path().display().to_string();
        a.open_or_transfer(Pane::Remote);
        run_until(&mut a, |a| logged(a, "preparing 1 download")).await;
        assert_eq!(a.remote.path, "/srv");
    }

    #[test]
    fn a_remote_link_is_marked_in_the_pane() {
        let mut a = with_remote(
            vec![link("lnk"), file("plain")],
            crate::transport::mock::MockTransport::new(),
        );
        a.remote.cursor = 1;
        let shown = text(&draw(&a));
        assert!(shown.contains("↪ lnk"), "{shown}");
    }

    // -- the local pane -------------------------------------------------------------

    #[tokio::test]
    async fn refreshing_the_local_pane_keeps_its_rows_and_cursor() {
        let home = crate::paths::test_home();
        let dir = home.path().join("three");
        std::fs::create_dir(&dir).unwrap();
        for n in ["a", "b", "c"] {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        let mut a = app_on_main(0);
        a.local.path = dir.display().to_string();
        a.refresh_local_pane();
        run_until(&mut a, |a| a.local.entries.len() == 4).await;

        a.local.cursor = 2;
        a.active_pane = Pane::Local;
        a.handle_key(key(KeyCode::F(5)));
        assert_eq!(a.local.entries.len(), 4, "the pane blanked while it listed");
        assert_eq!(a.local.cursor, 2);
        run_until(&mut a, |a| a.local.entries.len() == 4).await;
        assert_eq!(a.local.cursor, 2);
    }

    #[test]
    fn the_footer_does_not_count_the_parent_row() {
        let mut a = app_on_main(0);
        a.local
            .set_entries(vec![PaneEntry::parent(), file("a"), file("b")]);
        let shown = text(&draw(&a));
        assert!(shown.contains(" 2 items"), "{shown}");
    }

    // -- the path line ---------------------------------------------------------------

    #[test]
    fn the_path_line_is_sanitized() {
        let mut a = app_on_main(0);
        a.remote.path = "/srv/re\u{202E}port".into();
        let shown = text(&draw(&a));
        assert!(!shown.contains('\u{202E}'), "{shown}");
        assert!(shown.contains("/srv/re port"), "{shown}");
    }

    #[test]
    fn a_long_path_keeps_its_end() {
        let mut a = app_on_main(0);
        a.remote.path = format!("/srv/{}/the-end", "x".repeat(200));
        let shown = text(&draw_sized(&a, 80, 24));
        assert!(shown.contains("the-end"), "{shown}");
        assert!(shown.contains('…'), "{shown}");
    }

    // -- starting transfers ---------------------------------------------------------

    #[test]
    fn nothing_usable_to_download_prepares_nothing() {
        assert!(crate::tui::plan::safe_local_name("..").is_none());
        let mut a = with_remote(vec![], crate::transport::mock::MockTransport::new());
        a.enqueue_downloads(vec![("..".into(), false)]);
        assert!(!logged(&a, "preparing"), "{:?}", a.log);
    }

    // -- the overwrite prompt ---------------------------------------------------------

    fn conflicts(paths: &[&str]) -> App {
        let mut a = app_on_main(0);
        let plan: Vec<crate::tui::plan::PlannedJob> = paths
            .iter()
            .map(|p| crate::tui::plan::PlannedJob::Download {
                remote_path: (*p).into(),
                local_path: format!("/l{p}").into(),
            })
            .collect();
        a.pending_overwrite = Some(crate::tui::state::OverwritePending::DownloadPlan {
            conflict_indices: (0..plan.len()).collect(),
            plan,
            local_dirs: vec![],
        });
        a.screen = Screen::ConfirmOverwrite;
        a
    }

    #[test]
    fn conflicts_in_different_folders_are_told_apart() {
        let a = conflicts(&["/srv/x/a/readme.md", "/srv/x/b/readme.md"]);
        let shown = text(&draw(&a));
        assert!(shown.contains("a/readme.md"), "{shown}");
        assert!(shown.contains("b/readme.md"), "{shown}");
        assert!(!shown.contains("x/a/readme.md"), "{shown}");
    }

    #[test]
    fn a_lone_conflict_shows_its_name() {
        let a = conflicts(&["/srv/x/readme.md"]);
        let shown = text(&draw(&a));
        assert!(shown.contains("• readme.md"), "{shown}");
    }

    /// The selector's status bar measured the theme label in chars, so a
    /// label in wide characters overran it and pushed the version off the
    /// edge. Measured in columns, the version is always whole when shown.
    #[test]
    fn a_wide_theme_label_never_pushes_the_version_off_the_bar() {
        let _home = crate::paths::test_home();
        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        a.theme.name = "テーマテーマテーマテーマ".into();
        let version = format!("v{}", env!("CARGO_PKG_VERSION"));
        for width in 60..140u16 {
            let buf = super::tests_support::draw_sized(&a, width, 20);
            let row: String = (0..width)
                .map(|x| buf[(x, 19)].symbol().to_string())
                .collect();
            if row.contains("theme:") {
                assert!(row.trim_end().ends_with(&version), "width {width}: {row}");
            }
        }
    }

    /// A background task's panic, queued by the panic hook, reaches the log
    /// pane as an error; it used to go only to `tracing`.
    #[test]
    fn a_background_panic_is_shown_in_the_log() {
        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        crate::tui::note_background_panic("a background task failed: boom".into());

        a.drain_path_notices();

        assert!(
            a.log
                .iter()
                .any(|l| l.message.contains("boom") && l.level == LogLevel::Error),
            "{:?}",
            a.log.iter().map(|l| &l.message).collect::<Vec<_>>()
        );
    }

    /// A folder tightened mid-session (here, the first batch's checkpoint
    /// finding `checkpoints/` open to others) used to wait in the notice
    /// list until the next launch, since the list was only read at startup.
    #[cfg(unix)]
    #[test]
    fn a_folder_made_private_mid_session_is_logged_right_away() {
        use std::os::unix::fs::PermissionsExt;
        let _home = crate::paths::test_home();
        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        let dir = crate::paths::root_dir().unwrap().join("checkpoints");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        // What saving a batch's checkpoint does first.
        crate::paths::checkpoints_dir().unwrap();
        a.drain_path_notices();

        let shown = dir.display().to_string();
        assert!(
            a.log
                .iter()
                .any(|l| l.message.contains(&shown) && l.message.contains("made it private")),
            "the change is in the log"
        );
    }

    #[test]
    fn known_hosts_problems_reach_the_log_at_their_level() {
        let mut a = App::new(Config::default(), Theme::load("dracula").unwrap());
        a.handle_app_event(AppEvent::HostKeyStoreProblem {
            message: "refused one".into(),
            refused: true,
        });
        a.handle_app_event(AppEvent::HostKeyStoreProblem {
            message: "warned one".into(),
            refused: false,
        });
        let level = |m: &str| a.log.iter().find(|l| l.message == m).map(|l| l.level);
        assert_eq!(level("refused one"), Some(LogLevel::Error));
        assert_eq!(level("warned one"), Some(LogLevel::Warn));
    }
}
