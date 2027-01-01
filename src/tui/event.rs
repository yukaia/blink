//! Event multiplexer.
//!
//! Streams keyboard / resize events from crossterm, ticks from a timer, and
//! asynchronous results ([`AppEvent`]) from background tasks into a single
//! source for the App to consume.

use std::time::Duration;

use bytes::Bytes;
use crossterm::event::{
    Event as CrosstermEvent, EventStream as CrosstermEventStream, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use futures::{FutureExt as _, Stream, StreamExt};
use tokio::sync::mpsc;
use tokio::time::{Interval, MissedTickBehavior, interval};

use crate::error::Result;
use crate::preview::FileViewKind;
use crate::transfer::TransferEvent;
use crate::transport::RemoteEntry;

/// Top-level event consumed by the App run loop.
pub enum Event {
    Key(KeyEvent),
    Mouse(MouseEvent),
    /// Text pasted into the terminal, whole: with bracketed paste on (see
    /// `tui::enter_screen`), it isn't typed as keys.
    Paste(String),
    Tick,
    /// The terminal changed size; ratatui reads the new one on the next draw.
    Resize,
    App(AppEvent),
}

/// Asynchronous results delivered back from spawned tasks.
///
/// `AppEvent` is intentionally NOT `Debug` / `Clone`: [`AppEvent::Connected`]
/// carries an owned `Box<dyn Transport>` that can't sensibly be cloned, and
/// debug-formatting a transport is meaningless.
pub enum AppEvent {
    /// A connect task completed successfully. The payload carries the freshly
    /// opened transport and, for FTPS with TOFU, the new cert pin the caller
    /// should persist onto the session.
    ///
    /// Each of the three connect results carries the `attempt` it answers
    /// (see `App::connect_attempt`). A connect cancelled while slow could
    /// still finish, and with nothing to tell it apart its result was taken
    /// for the next connect's: its transport paired with the next session.
    Connected {
        attempt: u64,
        connected: crate::transport::Connected,
    },

    /// A connect task failed.
    ConnectFailed { attempt: u64, error: String },

    /// A connect task failed because the configured SSH key is encrypted and
    /// no passphrase was supplied (or the supplied one was wrong). The App
    /// transitions to the passphrase prompt; on retry, the cached
    /// `pending_session` is reused.
    ConnectKeyNeedsPassphrase { attempt: u64 },

    /// A directory listing completed successfully, on connection
    /// `connection` (see `App::connection`).
    Listed {
        connection: u64,
        path: String,
        entries: Vec<RemoteEntry>,
        /// Entries the server listed that could not be read. See
        /// [`crate::transport::Listing`].
        unreadable: usize,
    },

    /// A directory listing on connection `connection` failed.
    ListFailed {
        connection: u64,
        path: String,
        error: String,
    },

    /// A remote symlink the user opened, in directory `dir`, was looked up
    /// on connection `connection`: `is_dir` says whether it points at a
    /// folder. See `App::open_link`.
    LinkResolved {
        connection: u64,
        dir: String,
        name: String,
        is_dir: bool,
        /// Download it if it is not a folder: it was double-clicked.
        download: bool,
    },

    /// A local directory enumeration completed successfully. Mirror of
    /// `Listed` for the local pane: read_dir + per-entry metadata is
    /// non-trivial on NFS/SMB mounts, so we run it on a worker task and
    /// post the result back here.
    LocalListed {
        path: String,
        entries: Vec<crate::tui::state::PaneEntry>,
        /// Entries the listing had to leave out, unreadable: said once per
        /// change, as for the remote pane.
        unreadable: usize,
    },

    /// Local directory enumeration failed (typically permission denied or
    /// the path was removed). The pane shows just the `..` entry.
    LocalListFailed { path: String, error: String },

    /// A rename completed successfully. Each of these six carries the
    /// `connection` it ran on, as a listing does: a reply from a server
    /// since disconnected is not this one's to report or refresh for.
    Renamed {
        connection: u64,
        from: String,
        to: String,
    },

    /// A rename of `from` failed.
    RenameFailed {
        connection: u64,
        from: String,
        error: String,
    },

    /// A remote mkdir completed successfully.
    MkdirDone { connection: u64, path: String },

    /// A remote mkdir failed.
    MkdirFailed {
        connection: u64,
        path: String,
        error: String,
    },

    /// A delete completed successfully.
    Deleted { connection: u64, name: String },

    /// A delete failed.
    DeleteFailed {
        connection: u64,
        name: String,
        error: String,
    },

    /// A recursive walk finished. The plan is a flat list of jobs to enqueue
    /// in order: directory creations come before any files inside them.
    /// `conflict_indices` lists positions in `plan` whose destination already
    /// exists (file-only; mkdirs are silently merged). `symlinks_skipped`
    /// counts entries deliberately omitted from the plan because they were
    /// symbolic links. `connection` is the connection the walk ran on (see
    /// `App::connection`); the plan is only good for that one.
    WalkComplete {
        connection: u64,
        plan: Vec<crate::tui::plan::PlannedJob>,
        conflict_indices: Vec<usize>,
        symlinks_skipped: usize,
        /// Local entries skipped because their names are not valid UTF-8 and
        /// so have no faithful remote form.
        unencodable_skipped: usize,
        /// Entries skipped because they could not be read: remote listing
        /// lines in no known format for a download, local entries whose type
        /// couldn't be read for an upload.
        unreadable_skipped: usize,
        /// Remote entries skipped because their names can't be used as local
        /// file names. Always zero for an upload walk.
        unsafe_skipped: usize,
        /// Uploads counted as possible conflicts only because their
        /// destination's listing could not be fully read. Always zero for a
        /// download walk.
        unverifiable_uploads: usize,
        /// Local folders to create when the plan is dispatched; see
        /// [`crate::tui::plan::WalkResult::local_dirs`]. Always empty for an
        /// upload walk.
        local_dirs: Vec<std::path::PathBuf>,
        /// Picked entries left out of the plan, one sanitized line each
        /// saying why: for an upload, a symlink owned by another user or
        /// one pointing at nothing (see `plan::upload_source`). Always
        /// empty for a download walk.
        refused: Vec<String>,
        kind: crate::checkpoint::CheckpointKind,
    },

    /// A recursive walk on connection `connection` failed.
    WalkFailed {
        connection: u64,
        error: String,
        kind: crate::checkpoint::CheckpointKind,
    },

    /// File contents fetched for viewer `viewer_id`.
    ViewLoaded {
        viewer_id: u64,
        name: String,
        kind: FileViewKind,
        bytes: Bytes,
    },

    /// File-fetch for viewer `viewer_id` failed.
    ViewFailed {
        viewer_id: u64,
        name: String,
        error: String,
    },

    /// An image render for viewer `viewer_id`, made for `area`, finished:
    /// the escape sequence to write, or why it failed.
    ImageRendered {
        viewer_id: u64,
        area: crate::tui::state::ImageArea,
        result: std::result::Result<Vec<u8>, String>,
    },

    /// A connect met a server identity it has no record of (an SSH host key
    /// not in known_hosts, or an FTPS certificate with no pin) and needs the
    /// user to decide whether to trust it. The `decision_tx` sender must be
    /// resolved (by sending a [`crate::transport::HostKeyDecision`])
    /// before the connect task can proceed.
    HostKeyUnknown {
        /// What is being trusted, which sets the prompt's wording.
        subject: TrustSubject,
        /// Display form of the host, for the modal label. For an SSH host
        /// key, as known_hosts names it: bare for port 22, `[host]:port`
        /// otherwise. For an FTPS certificate, `host:port`, with the host
        /// in brackets only when it is an IPv6 address.
        host: String,
        /// What kind of key: an SSH algorithm such as `ssh-ed25519`, or
        /// `TLS certificate, SHA-256`.
        key_type: String,
        /// SHA-256 fingerprint for display: `SHA256:abc123…` for an SSH key,
        /// colon-separated hex (`AB:CD:…`, as `openssl x509 -fingerprint
        /// -sha256` prints it) for a certificate.
        fingerprint: String,
        decision_tx: tokio::sync::oneshot::Sender<crate::transport::HostKeyDecision>,
    },

    /// The server's host key does not match the stored one — hard reject.
    /// The App should surface this as a clear error before returning to the
    /// session selector.
    HostKeyChanged {
        /// Display form of the host (bare for the default SSH port,
        /// `[host]:port` otherwise) — used for the modal label.
        host: String,
        /// Raw hostname and port as connected. Carried separately from
        /// `host` because the recovery command the modal prints
        /// (`blink known-hosts remove`) takes them unformatted.
        lookup_host: String,
        lookup_port: u16,
        stored_key_type: String,
        presented_key_type: String,
        fingerprint: String,
        /// The expected key was one the user trusted once this session, not
        /// one stored in known_hosts — so there is no entry to remove.
        trusted_once: bool,
    },

    /// The server presented an SSH host certificate, which blink cannot
    /// validate — hard reject. Carries the reason so the TUI shows it
    /// instead of a generic connect failure.
    HostCertificateRejected {
        /// Display form of the host (bare for the default SSH port,
        /// `[host]:port` otherwise).
        host: String,
    },

    /// An upload's folder was probed for the first time on this connection:
    /// see [`crate::transfer::UploadFolders`]. From the upload walk or a
    /// transfer worker.
    UploadProbed {
        connection: u64,
        probe: crate::transfer::NewProbe,
    },

    /// Discarding an upload checkpoint removed its unfinished uploads'
    /// partial files from the server: how many, and what couldn't be.
    RemotePartsRemoved {
        removed: usize,
        failures: Vec<String>,
    },

    /// Folders a download plan records (see `WalkResult::local_dirs`) that
    /// weren't made: one sanitized line each. An empty folder has no file
    /// whose download would fail in its place, so without this nothing
    /// would say it is missing.
    LocalDirsFailed { failures: Vec<String> },

    /// Something went wrong with the known_hosts file itself while checking
    /// or saving a host key. Carried to the TUI because the alternative,
    /// the debug log, is a sink unless `BLINK_LOG_FILE` is set: a file that
    /// couldn't be read refused every connection with no reason given.
    HostKeyStoreProblem {
        /// What happened, ready for the log (sanitized).
        message: String,
        /// Whether the connection was refused because of it; otherwise it
        /// went ahead and this is a warning.
        refused: bool,
    },

    /// The server presented a key a `@revoked` line in known_hosts names —
    /// hard reject. Carries the reason so the TUI shows it instead of a
    /// generic connect failure.
    HostKeyRevoked {
        /// Display form of the host, as for `HostCertificateRejected`.
        host: String,
        /// Algorithm of the presented key (sanitized).
        key_type: String,
        /// SHA-256 fingerprint of the presented key (sanitized).
        fingerprint: String,
    },

    /// The transfer manager of connection `connection` (see
    /// `App::connection`) emitted an event.
    ///
    /// Tagged because job ids are per manager and restart at 1 with each
    /// connection: an event from a manager since disconnected names a job of
    /// the current one that has the same id, and acted on it would mark that
    /// job's checkpoint entry done or failed.
    Transfer {
        connection: u64,
        event: TransferEvent,
    },
}

pub struct EventStream {
    /// Made on the first [`EventStream::next`], not with the stream: making
    /// one starts reading the terminal, and a test that never reads an
    /// event (the run loop's first draw failing, say) may have no terminal.
    crossterm: Option<CrosstermEventStream>,
    tick: Interval,
    app: mpsc::UnboundedReceiver<AppEvent>,
    /// Set by [`drain_progress`] when collapsing a burst of progress events
    /// turns up something that isn't progress. Returned ahead of the channel
    /// on the next call so nothing is reordered or dropped.
    deferred: Option<AppEvent>,
    /// Terminal events read along with a key burst (see [`read_burst`]) and
    /// not yet returned, oldest first.
    queued: std::collections::VecDeque<Result<Event>>,
    /// The key a paste longer than one burst goes on with: see
    /// [`read_burst`].
    paste_rest: Option<KeyEvent>,
}

/// The most keys [`read_burst`] takes in one go. A longer paste arrives as
/// more than one, each a paste of its own, the later ones known for the
/// rest of it by the key `read_burst` hands back.
const MAX_BURST: usize = 4096;

/// What a terminal event is to the App: `None` for one it doesn't want (a
/// key release, a plain mouse move, focus changes).
fn convert(ev: CrosstermEvent) -> Option<Event> {
    match ev {
        // Only presses: Windows also reports each release. A held key
        // arrives as repeated presses, so holding an arrow still moves.
        CrosstermEvent::Key(k) if k.kind == KeyEventKind::Press => Some(Event::Key(k)),
        CrosstermEvent::Resize(_, _) => Some(Event::Resize),
        CrosstermEvent::Mouse(m) if wanted_mouse(&m) => Some(Event::Mouse(m)),
        CrosstermEvent::Paste(text) => Some(Event::Paste(text)),
        _ => None,
    }
}

/// The key `first` and the keys already waiting behind it, read without
/// waiting for more: a paste, where the terminal has no bracketed paste
/// (the Windows console), or keys queued while blink was busy. The first
/// other event or error ends the burst, and is queued after it.
///
/// A burst [`burst_as_paste`] takes for pasted text comes back as one
/// [`Event::Paste`], which the App puts into the open text field, or
/// ignores; otherwise its keys come back one by one, as they would have.
///
/// A paste that fills the burst with a key still waiting behind it is not
/// over. That key is handed back, to start the next burst with `continues`
/// set: the rest of a paste is pasted text whatever it looks like alone.
/// The last of a paste of 4097 characters is one key, and when that was a
/// newline it arrived as a pressed Enter and submitted the prompt.
fn read_burst<S>(
    first: KeyEvent,
    continues: bool,
    stream: &mut S,
    queued: &mut std::collections::VecDeque<Result<Event>>,
) -> Option<KeyEvent>
where
    S: Stream<Item = std::io::Result<CrosstermEvent>> + Unpin,
{
    let mut keys = vec![first];
    let mut after = None;
    while keys.len() < MAX_BURST {
        match stream.next().now_or_never() {
            Some(Some(Ok(CrosstermEvent::Key(k)))) if k.kind == KeyEventKind::Press => {
                keys.push(k);
            }
            // One the App doesn't want (a release) doesn't end the burst.
            Some(Some(Ok(other))) => {
                if let Some(ev) = convert(other) {
                    after = Some(Ok(ev));
                    break;
                }
            }
            Some(Some(Err(e))) => {
                after = Some(Err(e.into()));
                break;
            }
            // Nothing waiting (or, never in crossterm 0.29, the end: the
            // next read reports that).
            Some(None) | None => break,
        }
    }
    let full = keys.len() == MAX_BURST;
    let pasted = match burst_as_paste(&keys, continues) {
        Some(text) => {
            queued.push_back(Ok(Event::Paste(text)));
            true
        }
        None => {
            queued.extend(keys.into_iter().map(|k| Ok(Event::Key(k))));
            false
        }
    };
    // Whether the paste goes on is known only by looking: a key waiting
    // right now came with it, one pressed later will not be here yet.
    let mut rest = None;
    while pasted && full && after.is_none() {
        match stream.next().now_or_never() {
            Some(Some(Ok(CrosstermEvent::Key(k)))) if k.kind == KeyEventKind::Press => {
                rest = Some(k);
                break;
            }
            Some(Some(Ok(other))) => after = convert(other).map(Ok),
            Some(Some(Err(e))) => after = Some(Err(e.into())),
            Some(None) | None => break,
        }
    }
    queued.extend(after);
    rest
}

/// The text `keys` type, if they look pasted rather than pressed: all
/// characters, Enter or Tab, and not one key over and over, which is a
/// held key or keys pressed while blink was busy (or a lone key). With
/// `continues` they go on from a paste (see [`read_burst`]), and one key
/// over and over, or alone, is the end of it.
///
/// The danger this closes: pasted into a prompt as keys, a newline is
/// Enter, which submits it, and the rest of the paste then runs as
/// commands on the main view.
fn burst_as_paste(keys: &[KeyEvent], continues: bool) -> Option<String> {
    if !continues && keys.iter().all(|k| k.code == keys[0].code) {
        return None;
    }
    let mut text = String::with_capacity(keys.len());
    for k in keys {
        // Shift for capitals; Ctrl+Alt is how Windows reports AltGr, which
        // types `@`, `\`, `{` and the like on many layouts. Ctrl alone is a
        // command, Alt alone a shortcut.
        let typing = k.modifiers.is_empty()
            || k.modifiers == KeyModifiers::SHIFT
            || k.modifiers
                .contains(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if !typing {
            return None;
        }
        match k.code {
            KeyCode::Char(c) => text.push(c),
            KeyCode::Enter => text.push('\n'),
            KeyCode::Tab => text.push('\t'),
            _ => return None,
        }
    }
    Some(text)
}

impl EventStream {
    pub fn new(tick_rate: Duration, app: mpsc::UnboundedReceiver<AppEvent>) -> Self {
        Self {
            crossterm: None,
            tick: tick_interval(tick_rate),
            app,
            deferred: None,
            queued: Default::default(),
            paste_rest: None,
        }
    }

    pub async fn next(&mut self) -> Result<Event> {
        // Anything held back by the last coalesce pass goes first.
        if let Some(ev) = self.queued.pop_front() {
            return ev;
        }
        // The rest of a paste, ahead of anything else: it was typed, as
        // far as the user is concerned, with what has just been returned.
        if let Some(k) = self.paste_rest.take() {
            let crossterm = self.crossterm.get_or_insert_with(CrosstermEventStream::new);
            self.paste_rest = read_burst(k, true, crossterm, &mut self.queued);
            if let Some(ev) = self.queued.pop_front() {
                return ev;
            }
        }
        if let Some(ev) = self.deferred.take() {
            return Ok(Event::App(ev));
        }
        let crossterm = self.crossterm.get_or_insert_with(CrosstermEventStream::new);
        loop {
            tokio::select! {
                // Bias the arms so keystrokes and app events drain before
                // the tick. Without this, a burst of app events under
                // sustained keypress can be starved by tokio's default
                // pseudo-random arm selection — the symptom is laggy
                // keyboard response while a recursive walk is feeding
                // events. Ordering: key → app → tick.
                biased;
                ev = crossterm.next() => {
                    match ev {
                        // The Windows console has no bracketed paste
                        // (crossterm reads its input records), so a
                        // paste arrives as keys: see `read_burst`.
                        // Elsewhere it is turned on, and arrives whole.
                        Some(Ok(CrosstermEvent::Key(k)))
                            if cfg!(windows) && k.kind == KeyEventKind::Press =>
                        {
                            self.paste_rest = read_burst(k, false, crossterm, &mut self.queued);
                            if let Some(ev) = self.queued.pop_front() {
                                return ev;
                            }
                        }
                        Some(Ok(other)) => {
                            if let Some(ev) = convert(other) {
                                return Ok(ev);
                            }
                        }
                        Some(Err(e)) => return Err(e.into()),
                        // crossterm 0.29 never ends the stream. Were it
                        // to, returning a tick would spin: the biased
                        // select would find it ended again at once on
                        // every call and never read an app event.
                        None => return Err(std::io::Error::other(
                            "the terminal's event stream ended",
                        )
                        .into()),
                    }
                }
                Some(ev) = self.app.recv() => {
                    if is_progress(&ev) {
                        self.deferred = drain_progress(&mut self.app);
                    }
                    return Ok(Event::App(ev));
                }
                _ = self.tick.tick() => return Ok(Event::Tick),
            }
        }
    }
}

/// The redraw tick. Missed ticks are skipped rather than made up: each is a
/// full redraw, and tokio's default bursts them, so a one-second stall (a
/// large image rendering, say) was followed by ten redraws back to back.
fn tick_interval(rate: Duration) -> Interval {
    let mut tick = interval(rate);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    tick
}

/// What a [`AppEvent::HostKeyUnknown`] prompt asks the user to trust.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustSubject {
    /// An SSH host key, saved to known_hosts on accept.
    SshHostKey,
    /// An FTPS server's leaf certificate, pinned in the session on accept.
    FtpsCertificate,
}

/// The mouse events blink acts on: a left press and the wheel. Capture
/// reports every movement too; dropping the rest here keeps them from
/// waking the run loop into a redraw each.
///
/// A press with Ctrl or Alt held is dropped too, keeping those gestures free
/// for a future selection feature instead of acting as a plain click. Shift
/// is left alone: terminals use it to bypass capture for their own text
/// selection, so a Shift-click seldom reaches blink at all.
fn wanted_mouse(m: &MouseEvent) -> bool {
    match m.kind {
        MouseEventKind::Down(MouseButton::Left) => !m
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT),
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => true,
        _ => false,
    }
}

/// Whether `ev` is a progress update, which means only "redraw".
fn is_progress(ev: &AppEvent) -> bool {
    matches!(
        ev,
        AppEvent::Transfer {
            event: TransferEvent::Progress,
            ..
        }
    )
}

/// Drop every immediately-available [`TransferEvent::Progress`] from `app`,
/// returning the first non-progress event found (which must be handed back to
/// the caller, not discarded) or `None` if the channel drained.
///
/// Every app event wakes the run loop into a full `terminal.draw()`, and the
/// transports emit one progress update per chunk per worker — so a large
/// transfer produces redraw requests far faster than the terminal can absorb
/// them and the backlog only grows. Progress carries no payload (byte counts
/// live in `TransferManager`, and the App's handler for it is a no-op), so N
/// queued back-to-back mean exactly what one means: redraw. Draining them
/// makes the redraw rate self-limiting — whatever piled up during the last
/// frame becomes one frame — while still repainting immediately instead of
/// waiting for the next tick.
fn drain_progress(app: &mut mpsc::UnboundedReceiver<AppEvent>) -> Option<AppEvent> {
    while let Ok(ev) = app.try_recv() {
        if is_progress(&ev) {
            continue;
        }
        return Some(ev);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- key bursts (pastes on the Windows console) ------------------------

    fn press(code: KeyCode, modifiers: KeyModifiers) -> CrosstermEvent {
        CrosstermEvent::Key(KeyEvent::new(code, modifiers))
    }

    fn typed(text: &str) -> Vec<CrosstermEvent> {
        text.chars()
            .map(|c| match c {
                '\n' => press(KeyCode::Enter, KeyModifiers::NONE),
                c if c.is_uppercase() => press(KeyCode::Char(c), KeyModifiers::SHIFT),
                c => press(KeyCode::Char(c), KeyModifiers::NONE),
            })
            .collect()
    }

    /// What `read_burst` makes of `events`, the first a key, then
    /// nothing more waiting: as short labels, and the events it left unread.
    fn burst(events: Vec<CrosstermEvent>) -> (Vec<String>, usize) {
        let mut events = events.into_iter();
        let Some(CrosstermEvent::Key(first)) = events.next() else {
            panic!("a burst starts with a key");
        };
        let rest: Vec<std::io::Result<CrosstermEvent>> = events.map(Ok).collect();
        let total = rest.len();
        let taken = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&taken);
        let mut stream = futures::stream::iter(rest)
            .inspect(move |_| {
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            })
            .chain(futures::stream::pending());
        let mut queued = std::collections::VecDeque::new();
        read_burst(first, false, &mut stream, &mut queued);
        let labels = queued
            .into_iter()
            .map(|ev| match ev.unwrap() {
                Event::Paste(text) => format!("paste {text:?}"),
                Event::Key(k) => format!("key {:?}", k.code),
                Event::Resize => "resize".to_string(),
                _ => "other".to_string(),
            })
            .collect();
        (
            labels,
            total - taken.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// The danger: a two-line paste into a prompt. It comes back as one
    /// paste, newline and all, not as keys with an Enter among them; the
    /// event behind it keeps its place.
    #[test]
    fn a_pasted_burst_becomes_one_paste() {
        let mut events = typed("new Name\nDy");
        events.push(CrosstermEvent::Resize(80, 24));
        let (labels, unread) = burst(events);
        assert_eq!(labels, [r#"paste "new Name\nDy""#, "resize"]);
        assert_eq!(unread, 0);
    }

    /// Windows reports each key's release too: they don't end the burst.
    #[test]
    fn key_releases_inside_a_burst_are_skipped() {
        let mut events = Vec::new();
        for ev in typed("ab") {
            let CrosstermEvent::Key(k) = ev else {
                unreachable!()
            };
            events.push(ev.clone());
            events.push(CrosstermEvent::Key(KeyEvent {
                kind: KeyEventKind::Release,
                ..k
            }));
        }
        assert_eq!(burst(events).0, [r#"paste "ab""#]);
    }

    /// AltGr, which Windows reports as Ctrl+Alt, types characters.
    #[test]
    fn altgr_characters_are_pasted() {
        let events = vec![
            press(KeyCode::Char('a'), KeyModifiers::NONE),
            press(
                KeyCode::Char('@'),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            ),
            press(KeyCode::Char('b'), KeyModifiers::NONE),
        ];
        assert_eq!(burst(events).0, [r#"paste "a@b""#]);
    }

    /// Keys that aren't text, a held key, and a lone key all stay keys, in
    /// order, as they were before.
    #[test]
    fn bursts_that_arent_text_stay_keys() {
        let down = || press(KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(
            burst(vec![down(), down(), down()]).0,
            ["key Down", "key Down", "key Down"]
        );

        let j = || press(KeyCode::Char('j'), KeyModifiers::NONE);
        assert_eq!(burst(vec![j(), j()]).0, ["key Char('j')", "key Char('j')"]);

        let ctrl_s = press(KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert_eq!(
            burst(vec![j(), ctrl_s]).0,
            ["key Char('j')", "key Char('s')"]
        );

        let alt_x = press(KeyCode::Char('x'), KeyModifiers::ALT);
        assert_eq!(
            burst(vec![j(), alt_x]).0,
            ["key Char('j')", "key Char('x')"]
        );

        assert_eq!(burst(vec![j()]).0, ["key Char('j')"]);
    }

    /// What a burst queued goes out before anything else, in order.
    #[tokio::test]
    async fn queued_events_come_first() {
        let (_tx, rx) = mpsc::unbounded_channel();
        let mut events = EventStream::new(Duration::from_secs(60), rx);
        events.deferred = Some(AppEvent::LocalDirsFailed { failures: vec![] });
        events.queued.push_back(Ok(Event::Paste("x".into())));
        events.queued.push_back(Ok(Event::Resize));
        assert!(matches!(events.next().await.unwrap(), Event::Paste(t) if t == "x"));
        assert!(matches!(events.next().await.unwrap(), Event::Resize));
        assert!(matches!(
            events.next().await.unwrap(),
            Event::App(AppEvent::LocalDirsFailed { .. })
        ));
    }

    /// A paste with a Tab in it keeps it; one with a key that isn't text
    /// in it (an arrow) stays keys, in order.
    #[test]
    fn tabs_paste_and_arrows_dont() {
        let mut events = typed("a");
        events.push(press(KeyCode::Tab, KeyModifiers::NONE));
        events.extend(typed("b"));
        assert_eq!(burst(events).0, [r#"paste "a\tb""#]);

        let mut events = typed("ab");
        events.push(press(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(
            burst(events).0,
            ["key Char('a')", "key Char('b')", "key Down"]
        );
    }

    /// A read error ends the burst and is queued after it, not dropped.
    #[test]
    fn a_read_error_ends_the_burst_and_is_kept() {
        let mut rest: Vec<std::io::Result<CrosstermEvent>> =
            typed("bc").into_iter().map(Ok).collect();
        rest.push(Err(std::io::Error::other("console gone")));
        rest.extend(typed("d").into_iter().map(Ok));
        let mut stream = futures::stream::iter(rest).chain(futures::stream::pending());
        let mut queued = std::collections::VecDeque::new();
        let CrosstermEvent::Key(first) = typed("a").remove(0) else {
            unreachable!()
        };
        read_burst(first, false, &mut stream, &mut queued);
        assert!(matches!(queued.pop_front(), Some(Ok(Event::Paste(t))) if t == "abc"));
        let err = queued.pop_front().unwrap().err().expect("the error");
        assert!(err.to_string().contains("console gone"), "{err}");
        assert!(queued.is_empty(), "`d` is left for the next read");
    }

    /// Read `events` as `EventStream::next` does, burst after burst, each
    /// going on from the key the one before handed back: what came out, as
    /// short labels with a paste by its length.
    fn bursts(events: Vec<CrosstermEvent>) -> Vec<String> {
        let mut stream =
            futures::stream::iter(events.into_iter().map(Ok)).chain(futures::stream::pending());
        let mut queued = std::collections::VecDeque::new();
        let mut rest = None;
        loop {
            let (first, continues) = match rest.take() {
                Some(k) => (k, true),
                None => match stream.next().now_or_never() {
                    Some(Some(Ok(CrosstermEvent::Key(k)))) => (k, false),
                    _ => break,
                },
            };
            rest = read_burst(first, continues, &mut stream, &mut queued);
        }
        queued
            .into_iter()
            .map(|ev| match ev.unwrap() {
                Event::Paste(text) => format!("paste of {}", text.chars().count()),
                Event::Key(k) => format!("key {:?}", k.code),
                _ => "other".to_string(),
            })
            .collect()
    }

    /// A paste longer than one burst goes on being a paste. Its last
    /// burst can be a single Enter — a paste of 4097 characters ending in
    /// a newline — which, read as a burst of its own, was a lone key: it
    /// submitted the prompt the rest had just been pasted into.
    #[test]
    fn a_paste_longer_than_one_burst_stays_a_paste_to_its_last_key() {
        let mut text = "ab".repeat(MAX_BURST / 2);
        text.push('\n');
        assert_eq!(bursts(typed(&text)), ["paste of 4096", "paste of 1"]);

        // Likewise a remainder that is one key over and over.
        let mut text = "ab".repeat(MAX_BURST / 2);
        text.push_str("\n\n\n");
        assert_eq!(bursts(typed(&text)), ["paste of 4096", "paste of 3"]);

        // And one longer than two bursts.
        let mut text = "ab".repeat(MAX_BURST);
        text.push('\n');
        assert_eq!(
            bursts(typed(&text)),
            ["paste of 4096", "paste of 4096", "paste of 1"]
        );
    }

    /// Only what was already waiting when the burst filled is the paste's:
    /// a key pressed later is a key, as is one behind a full burst that
    /// was no paste (a held key), or behind a paste that didn't fill one.
    #[test]
    fn a_key_that_does_not_continue_a_paste_stays_a_key() {
        let text = "ab".repeat(MAX_BURST / 2);
        let mut stream = futures::stream::iter(typed(&text).into_iter().skip(1).map(Ok))
            .chain(futures::stream::pending());
        let mut queued = std::collections::VecDeque::new();
        let CrosstermEvent::Key(first) = typed("a").remove(0) else {
            unreachable!()
        };
        let rest = read_burst(first, false, &mut stream, &mut queued);
        assert_eq!(rest, None, "nothing was waiting behind the full burst");

        let mut held = typed(&"j".repeat(MAX_BURST));
        held.extend(typed("\n"));
        let out = bursts(held);
        assert_eq!(out.len(), MAX_BURST + 1);
        assert_eq!(out.last().unwrap(), "key Enter");

        assert_eq!(bursts(typed("ab")), ["paste of 2"]);

        // What the paste goes on with is still judged as text: an arrow
        // behind a full burst is an arrow.
        let mut events = typed(&"ab".repeat(MAX_BURST / 2));
        events.push(press(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(bursts(events), ["paste of 4096", "key Down"]);
    }

    /// What the App gets for each kind of terminal event.
    #[test]
    fn terminal_events_convert_as_the_app_wants_them() {
        let click = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 1,
            row: 2,
            modifiers: KeyModifiers::NONE,
        };
        assert!(matches!(
            convert(CrosstermEvent::Mouse(click)),
            Some(Event::Mouse(_))
        ));
        let moved = MouseEvent {
            kind: MouseEventKind::Moved,
            ..click
        };
        assert!(convert(CrosstermEvent::Mouse(moved)).is_none());
        assert!(matches!(
            convert(CrosstermEvent::Paste("p".into())),
            Some(Event::Paste(t)) if t == "p"
        ));
        assert!(matches!(
            convert(CrosstermEvent::Resize(1, 1)),
            Some(Event::Resize)
        ));
        assert!(convert(CrosstermEvent::FocusGained).is_none());
        let CrosstermEvent::Key(k) = typed("a").remove(0) else {
            unreachable!()
        };
        assert!(matches!(
            convert(CrosstermEvent::Key(k)),
            Some(Event::Key(_))
        ));
        let release = KeyEvent {
            kind: KeyEventKind::Release,
            ..k
        };
        assert!(convert(CrosstermEvent::Key(release)).is_none());
    }

    /// A burst stops at `MAX_BURST` keys; the rest stay for the next read,
    /// but for the one key taken to see that the paste goes on.
    #[test]
    fn a_long_burst_is_read_in_pieces() {
        let text: String = "ab".repeat(MAX_BURST / 2 + 5);
        let (labels, unread) = burst(typed(&text));
        assert_eq!(labels.len(), 1);
        assert!(labels[0].starts_with("paste"), "{labels:?}");
        assert_eq!(unread, 9);
    }

    /// Ctrl- and Alt-clicks are kept free for a future selection gesture:
    /// until then they do nothing, rather than act as a plain click.
    #[test]
    fn a_press_with_ctrl_or_alt_held_is_not_wanted() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let ev = |kind, modifiers| MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers,
        };
        let left = MouseEventKind::Down(MouseButton::Left);
        for m in [
            KeyModifiers::CONTROL,
            KeyModifiers::ALT,
            KeyModifiers::CONTROL | KeyModifiers::ALT,
        ] {
            assert!(!wanted_mouse(&ev(left, m)), "{m:?}-click");
        }
        assert!(
            wanted_mouse(&ev(MouseEventKind::ScrollDown, KeyModifiers::CONTROL)),
            "the wheel still works whatever is held",
        );
    }

    #[test]
    fn only_left_presses_and_the_wheel_are_wanted() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let ev = |kind| MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        assert!(wanted_mouse(&ev(MouseEventKind::Down(MouseButton::Left))));
        assert!(wanted_mouse(&ev(MouseEventKind::ScrollUp)));
        assert!(wanted_mouse(&ev(MouseEventKind::ScrollDown)));
        for kind in [
            MouseEventKind::Moved,
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
            MouseEventKind::Down(MouseButton::Right),
            MouseEventKind::ScrollLeft,
        ] {
            assert!(!wanted_mouse(&ev(kind)), "{kind:?} must not wake the loop");
        }
    }

    fn progress() -> AppEvent {
        AppEvent::Transfer {
            connection: 0,
            event: TransferEvent::Progress,
        }
    }

    #[test]
    fn drains_a_pure_progress_burst() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        for _ in 0..64 {
            tx.send(progress()).unwrap();
        }
        assert!(drain_progress(&mut rx).is_none(), "nothing to defer");
        assert!(rx.try_recv().is_err(), "burst must be fully consumed");
    }

    #[test]
    fn stops_at_the_first_non_progress_event() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(progress()).unwrap();
        tx.send(progress()).unwrap();
        tx.send(AppEvent::ConnectFailed {
            attempt: 0,
            error: "boom".into(),
        })
        .unwrap();
        tx.send(progress()).unwrap();

        // The non-progress event is handed back rather than swallowed...
        match drain_progress(&mut rx) {
            Some(AppEvent::ConnectFailed { error, .. }) => assert_eq!(error, "boom"),
            _ => panic!("expected the ConnectFailed event to be deferred"),
        }
        // ...and draining stops there, leaving what followed it in order.
        assert!(
            matches!(
                rx.try_recv(),
                Ok(AppEvent::Transfer {
                    event: TransferEvent::Progress,
                    ..
                })
            ),
            "events queued after the deferred one must survive",
        );
    }

    #[test]
    fn returns_a_leading_non_progress_event_untouched() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        tx.send(AppEvent::ConnectKeyNeedsPassphrase { attempt: 0 })
            .unwrap();
        assert!(
            matches!(
                drain_progress(&mut rx),
                Some(AppEvent::ConnectKeyNeedsPassphrase { .. })
            ),
            "a non-progress head must not be dropped",
        );
    }

    #[test]
    fn empty_channel_defers_nothing() {
        let (_tx, mut rx) = mpsc::unbounded_channel::<AppEvent>();
        assert!(drain_progress(&mut rx).is_none());
    }

    /// Each tick is a redraw; a stall must not be followed by a burst.
    #[tokio::test]
    async fn missed_ticks_are_skipped_not_made_up() {
        let tick = tick_interval(Duration::from_millis(100));
        assert_eq!(tick.missed_tick_behavior(), MissedTickBehavior::Skip);
    }
}
