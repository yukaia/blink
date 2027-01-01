//! Terminal setup and teardown, the panic hook, and the entry points that
//! run the TUI between them. The run loop itself is `App::run`.

use std::io::{self, Stdout};
use std::time::Duration;

use crossterm::cursor::Show;
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::config::Config;
use crate::error::Result;
use crate::theme::Theme;

pub mod app;
pub mod event;
pub mod hit;
pub mod plan;
pub mod state;
pub mod views;
pub mod widgets;

pub use app::App;

pub type TuiTerminal = Terminal<CrosstermBackend<Stdout>>;

/// Convenience tick interval for the event loop.
pub const TICK_INTERVAL: Duration = Duration::from_millis(100);

/// Panics from background tasks, waiting for the run loop to put them in
/// the log pane. See [`install_panic_hook`].
#[cfg(not(test))]
static BACKGROUND_PANICS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

// `BACKGROUND_PANICS` per test thread: tests run in parallel, and any that
// drains the log's notices would otherwise take another's.
#[cfg(test)]
thread_local! {
    static BACKGROUND_PANICS: std::sync::Mutex<Vec<String>> =
        const { std::sync::Mutex::new(Vec::new()) };
}

/// Run `f` on the queue of background panics.
#[cfg(not(test))]
fn with_panic_queue<T>(f: impl FnOnce(&mut Vec<String>) -> T) -> T {
    f(&mut BACKGROUND_PANICS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner))
}

#[cfg(test)]
fn with_panic_queue<T>(f: impl FnOnce(&mut Vec<String>) -> T) -> T {
    BACKGROUND_PANICS.with(|q| f(&mut q.lock().unwrap_or_else(std::sync::PoisonError::into_inner)))
}

/// How many background panics wait at most; past that, more add nothing
/// the first ones haven't said.
const MAX_BACKGROUND_PANICS: usize = 16;

/// What a background panic says in the log: its message, and where.
fn panic_message(info: &std::panic::PanicHookInfo<'_>) -> String {
    let payload = info.payload();
    let what = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("(no message)");
    let message = match info.location() {
        Some(at) => format!("a background task failed: {what} (at {at})"),
        None => format!("a background task failed: {what}"),
    };
    crate::error::sanitize(message)
}

/// Queue `message` for the log pane. Never panics: it runs inside the
/// panic hook.
pub(crate) fn note_background_panic(message: String) {
    with_panic_queue(|queue| {
        if queue.len() < MAX_BACKGROUND_PANICS {
            queue.push(message);
        }
    });
}

/// The background panics since the last call, for the log pane.
pub(crate) fn take_background_panics() -> Vec<String> {
    with_panic_queue(std::mem::take)
}

/// Restore the terminal from inside a panic on the UI thread, then delegate
/// to the hook that was installed before us.
///
/// [`restore`] only runs on the normal return path — a panic anywhere in the
/// run loop (a render bug, an `unwrap` that turns out to be reachable)
/// unwinds straight past it, and `Terminal`'s `Drop` undoes neither raw mode
/// nor the alternate screen. The user would be left at a shell with no echo
/// and no line editing, with the panic message painted onto the alternate
/// screen they can no longer see.
///
/// Only the UI thread's panics end the TUI, though. The run loop runs on
/// the thread that calls [`setup`] (`main`'s, inside `block_on`); spawned
/// tasks run on the runtime's worker threads, and a panic there is caught
/// by tokio while the app carries on. Restoring the terminal for one of
/// those, as this hook used to for every panic, left the still-running TUI
/// drawing in cooked mode over the main screen, and the default hook's
/// message landed in the middle of it. Those go to the log pane instead,
/// through [`take_background_panics`], as well as to `tracing`: that alone
/// is a sink unless `BLINK_LOG_FILE` is set, and a task that panicked
/// never sends the result the UI is waiting for, so the user saw a wait
/// that never ended with no reason given.
///
/// Idempotent: installing twice would nest the hooks, and both `run` and
/// `run_with_session` call [`setup`].
fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let ui_thread = std::thread::current().id();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if std::thread::current().id() != ui_thread {
                tracing::error!("background task panicked: {info}");
                note_background_panic(panic_message(info));
                return;
            }
            // Best effort — we're already panicking, so a failure here has
            // nowhere useful to go.
            let _ = disable_raw_mode();
            let _ = leave_screen(&mut io::stdout());
            previous(info);
        }));
    });
}

/// Set up the alternate screen, raw mode, and — when `mouse` is on — mouse
/// capture. The matching teardown lives in [`restore`] and MUST run on
/// every exit path; it disables capture either way, which is harmless when
/// it was never enabled.
pub fn setup(mouse: bool) -> Result<TuiTerminal> {
    // Before raw mode, so the hook is in place for anything that follows.
    install_panic_hook();
    enable_raw_mode()?;
    let terminal = undo_on_failure(
        || {
            let mut stdout = io::stdout();
            enter_screen(&mut stdout, mouse)?;
            Terminal::new(CrosstermBackend::new(stdout))
        },
        || {
            let _ = leave_screen(&mut io::stdout());
            let _ = disable_raw_mode();
        },
    )?;
    Ok(terminal)
}

/// Run `steps`, and `undo` if they fail. `setup` turns raw mode on before
/// anything else; a step after it failing used to return with raw mode
/// still on, and the caller's `?` then skipped [`restore`], leaving a shell
/// with no echo and no line editing.
fn undo_on_failure<T>(steps: impl FnOnce() -> io::Result<T>, undo: impl FnOnce()) -> io::Result<T> {
    let done = steps();
    if done.is_err() {
        undo();
    }
    done
}

pub fn restore(terminal: &mut TuiTerminal) -> Result<()> {
    // Each step runs whatever the ones before did: the array is evaluated
    // in order, in full, before `first_failure` looks at it.
    Ok(first_failure([
        disable_raw_mode(),
        leave_screen(terminal.backend_mut()),
        // Already shown by `leave_screen`; this keeps ratatui's own record
        // of the cursor in step.
        terminal.show_cursor(),
    ])?)
}

/// The first failure among steps that have all been run. The way out of the
/// TUI must undo as much as it can: `restore` used to stop at a failed
/// `disable_raw_mode`, leaving the alternate screen up and the cursor
/// hidden.
fn first_failure<const N: usize>(steps: [io::Result<()>; N]) -> io::Result<()> {
    steps
        .into_iter()
        .find(|step| step.is_err())
        .unwrap_or(Ok(()))
}

/// Switch `out` to the alternate screen, capturing the mouse if `mouse`.
///
/// Bracketed paste goes on too, so a paste arrives as one
/// [`event::Event::Paste`] rather than a keystroke per character, where a
/// newline was Enter and the rest ran as commands. Not on Windows:
/// crossterm reads the console's input records there, which have no
/// pastes, and its console API refuses the command, which would stop blink
/// starting on an older console. A paste there still arrives as keys.
fn enter_screen(out: &mut impl io::Write, mouse: bool) -> io::Result<()> {
    execute!(out, EnterAlternateScreen)?;
    #[cfg(not(windows))]
    execute!(out, crossterm::event::EnableBracketedPaste)?;
    if mouse {
        execute!(out, EnableMouseCapture)?;
    }
    Ok(())
}

/// Undo [`enter_screen`] and show the cursor. Shared by [`restore`] and the
/// panic hook, so the two ways out leave the terminal the same. Bracketed
/// paste left on would wrap the shell's next paste in markers it may not
/// expect.
fn leave_screen(out: &mut impl io::Write) -> io::Result<()> {
    // Each step runs whatever the ones before did, as in `restore`.
    first_failure([
        execute!(out, LeaveAlternateScreen),
        execute!(out, DisableMouseCapture),
        #[cfg(not(windows))]
        execute!(out, crossterm::event::DisableBracketedPaste),
        execute!(out, Show),
    ])
}

/// Resolves when blink is told to end from outside: SIGTERM (`kill`, a
/// shutdown), SIGHUP (its terminal closed), or a SIGINT or SIGQUIT sent by
/// another process. Their default is to end the process on the spot, which
/// left the shell in raw mode on the alternate screen, and lost the
/// checkpoint marks not yet written. Never resolves off Unix. The signals
/// are caught from the call on, not from the first poll.
///
/// The keyboard sends neither of the last two here: in raw mode Ctrl+C and
/// Ctrl+\ arrive as keys, and Ctrl+C asks before quitting. So one that
/// does arrive is a `kill -INT`, and means what SIGTERM means.
pub(crate) fn stop_signal() -> impl Future<Output = ()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::signal;
        let mut caught: Vec<_> = stop_signals()
            .into_iter()
            .filter_map(|kind| {
                signal(kind)
                    .inspect_err(|e| tracing::warn!("can't catch a signal: {e}"))
                    .ok()
            })
            .collect();
        std::future::poll_fn(move |cx| {
            if caught.iter_mut().any(|s| s.poll_recv(cx).is_ready()) {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
    }
    #[cfg(not(unix))]
    {
        std::future::pending()
    }
}

/// The signals [`stop_signal`] catches.
#[cfg(unix)]
fn stop_signals() -> [tokio::signal::unix::SignalKind; 4] {
    use tokio::signal::unix::SignalKind;
    [
        SignalKind::terminate(),
        SignalKind::hangup(),
        SignalKind::interrupt(),
        SignalKind::quit(),
    ]
}

/// From here on, the signals [`stop_signal`] caught end the process on the
/// spot, as they do one that never caught them. Called once the terminal
/// is back as it was found, when there is nothing left that a sudden end
/// would spoil.
///
/// tokio never gives a signal it has caught its default action back. So
/// after the run loop ended, with nothing listening any more, Ctrl+C and
/// Ctrl+\ at the restored terminal were swallowed, and so was `kill`:
/// a blink stuck on its way out — waiting on a replace, or on a file
/// operation on a mount that has gone — could only be ended by `kill -9`.
///
/// The default action is carried out from the signal handler itself, so
/// it works whatever the rest of the process is stuck in. What it skips is
/// what was still to come: the wait for replaces in flight, and the notes
/// and error `main` prints last. The checkpoints are written by then.
#[cfg(unix)]
fn stop_signals_end_the_process() {
    let always = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    for kind in stop_signals() {
        let signal = kind.as_raw_value();
        if let Err(e) = signal_hook::flag::register_conditional_default(signal, always.clone()) {
            tracing::warn!("can't give signal {signal} its default action back: {e}");
        }
    }
}

/// Run the TUI to completion. Always restores the terminal even on error.
///
/// `warnings` are things to tell the user from before the TUI started —
/// why the configured theme wasn't used, a logging setting that didn't
/// take — and go to the log, where they can be seen.
pub async fn run(config: Config, theme: Theme, warnings: Vec<String>) -> Result<()> {
    let mouse = config.terminal.mouse;
    run_app(App::new(config, theme), mouse, warnings).await
}

/// Run the TUI starting with an automatic connection to `session`, bypassing
/// the session selector. Used by `blink open` and `blink connect`.
///
/// `unsaved` is true for `blink connect`, whose session comes from a URL and
/// has no file behind it; the connect flow offers to persist those.
pub async fn run_with_session(
    config: Config,
    theme: Theme,
    warnings: Vec<String>,
    session: crate::session::Session,
    unsaved: bool,
) -> Result<()> {
    let mouse = config.terminal.mouse;
    run_app(
        App::with_session(config, theme, session, unsaved),
        mouse,
        warnings,
    )
    .await
}

/// What [`run`] and [`run_with_session`] share once each has built its
/// `App`: set the terminal up, run, and put it back on every way out.
///
/// A failure to put the terminal back is returned when the app itself
/// ended well; it used to be dropped, leaving a broken terminal with no
/// word of why. When the app failed too, its error is the one returned and
/// the restore failure goes to stderr, which is the main screen again by
/// then, or as near to it as restoring got.
async fn run_app(mut app: App, mouse: bool, warnings: Vec<String>) -> Result<()> {
    let mut terminal = setup(mouse)?;
    app.startup_warnings.splice(0..0, warnings);
    let result = app.run(&mut terminal).await;
    let restored = restore(&mut terminal);
    // The terminal is the shell's again, where Ctrl+C is a signal, and the
    // checkpoints are written: nothing is left that an abrupt end would
    // spoil, so a signal may now cut short whatever is still to come.
    #[cfg(unix)]
    stop_signals_end_the_process();
    // After the terminal is restored, not before: the wait can then be
    // seen for what it is, and ended from the keyboard.
    finish_replaces(&crate::transport::REPLACES, &mut io::stderr()).await;
    match (result, restored) {
        (Ok(()), restored) => restored,
        (Err(e), Err(restore_error)) => {
            eprintln!("error: could not restore the terminal: {restore_error}");
            Err(e)
        }
        (Err(e), Ok(())) => Err(e),
    }
}

/// On the way out, give the replaces in flight the time to end: see
/// [`crate::transport::Replaces::finish`]. Said on `out` when there is
/// anything to wait for, since by now the TUI is gone and a quit that sits
/// for seconds with no word looks hung; and again if the wait runs out, as
/// that is the one case that can leave a file under a name the user has
/// never seen.
async fn finish_replaces(replaces: &crate::transport::Replaces, out: &mut impl io::Write) {
    let limit = crate::transport::EXIT_REPLACE_WAIT;
    let in_flight = replaces.in_flight();
    if in_flight > 0 {
        let files = if in_flight == 1 { "file" } else { "files" };
        let _ = writeln!(
            out,
            "blink: finishing the replacement of {in_flight} {files} on the server \
             ({}s at most; Ctrl+C to quit now)",
            limit.as_secs(),
        );
    }
    if !replaces.finish(limit).await {
        let _ = writeln!(
            out,
            "warning: quit before a file on the server had been replaced; \
             the file it had may be beside it, under a name ending .blink-old"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{enter_screen, first_failure, leave_screen, undo_on_failure};

    fn replaces() -> &'static crate::transport::Replaces {
        Box::leak(Box::new(crate::transport::Replaces::new()))
    }

    /// Run `finish_replaces`, returning what it printed and how long it
    /// took.
    async fn finishing(replaces: &crate::transport::Replaces) -> (String, std::time::Duration) {
        let started = tokio::time::Instant::now();
        let mut out = Vec::new();
        super::finish_replaces(replaces, &mut out).await;
        (String::from_utf8(out).unwrap(), started.elapsed())
    }

    /// The usual quit: nothing to wait for, and nothing to say.
    #[tokio::test(start_paused = true)]
    async fn quitting_with_no_replace_in_flight_neither_waits_nor_prints() {
        let (printed, took) = finishing(replaces()).await;
        assert_eq!(printed, "");
        assert_eq!(took, std::time::Duration::ZERO);
    }

    /// The wait is after the terminal is restored, where a quit that sits
    /// for seconds with no word looks hung.
    #[tokio::test(start_paused = true)]
    async fn quitting_during_a_replace_waits_for_it_and_says_so() {
        let replaces = replaces();
        let held = replaces.enter("me@host:22", "/f");
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            drop(held);
        });

        let (printed, took) = finishing(replaces).await;

        assert_eq!(took, std::time::Duration::from_secs(1));
        assert_eq!(printed.lines().count(), 1, "{printed:?}");
        assert!(printed.contains("1 file"), "{printed:?}");
    }

    /// The quit goes ahead at the bound, and says what that may have left.
    #[tokio::test(start_paused = true)]
    async fn quitting_gives_up_on_a_replace_at_the_bound_and_names_what_may_be_left() {
        let replaces = replaces();
        let _held = replaces.enter("me@host:22", "/f");

        let (printed, took) = finishing(replaces).await;

        assert_eq!(took, crate::transport::EXIT_REPLACE_WAIT);
        assert!(printed.contains(".blink-old"), "{printed:?}");
    }

    /// Each signal that ends blink from outside is caught: uncaught, it
    /// ends the process with the terminal raw and on the alternate screen.
    /// SIGINT and SIGQUIT count — in raw mode Ctrl+C and Ctrl+\ are keys,
    /// so those two only ever come from a `kill`.
    #[cfg(unix)]
    #[tokio::test]
    async fn every_signal_that_ends_blink_from_outside_is_caught() {
        use tokio::signal::unix::signal;
        for kind in super::stop_signals() {
            // Held so the signal is survivable if `stop_signal` doesn't
            // catch it: the test fails rather than taking the run with it.
            let _keeps_the_test_alive = signal(kind).unwrap();
            let stop = super::stop_signal();
            // SAFETY: `raise` with a valid signal number, which has a
            // handler installed just above.
            assert_eq!(unsafe { libc::raise(kind.as_raw_value()) }, 0);
            tokio::time::timeout(std::time::Duration::from_secs(5), stop)
                .await
                .unwrap_or_else(|_| panic!("signal {} was not caught", kind.as_raw_value()));
        }
    }

    /// Once a signal has been caught through tokio it is never given its
    /// default action back, so after the run loop ended Ctrl+C and Ctrl+\
    /// did nothing to a blink stuck on its way out: only `kill -9` did.
    ///
    /// The signal ends the process, so the process is a child: this test
    /// run again, alone, with the signal to send itself.
    #[cfg(unix)]
    #[test]
    fn a_stop_signal_after_the_terminal_is_restored_ends_the_process() {
        use std::os::unix::process::ExitStatusExt as _;
        const SIGNAL_TO_RAISE: &str = "BLINK_TEST_STOP_SIGNAL";

        if let Ok(signal) = std::env::var(SIGNAL_TO_RAISE) {
            // SIGQUIT's default action dumps core. Not from a test.
            let no_core = rustix::process::Rlimit {
                current: Some(0),
                maximum: Some(0),
            };
            rustix::process::setrlimit(rustix::process::Resource::Core, no_core).unwrap();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                // As after the run loop: tokio has the signals, and nothing
                // is listening for them any more.
                drop(super::stop_signal());
                super::stop_signals_end_the_process();
                // SAFETY: `raise` with a valid signal number.
                assert_eq!(unsafe { libc::raise(signal.parse().unwrap()) }, 0);
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            });
            // Still here: the signal was swallowed.
            std::process::exit(0);
        }

        for kind in super::stop_signals() {
            let signal = kind.as_raw_value();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tui::tests::a_stop_signal_after_the_terminal_is_restored_ends_the_process",
                ])
                .env(SIGNAL_TO_RAISE, signal.to_string())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            assert_eq!(
                status.signal(),
                Some(signal),
                "signal {signal} must end the process as an uncaught one does: {status:?}"
            );
        }
    }

    #[test]
    fn a_failed_step_after_raw_mode_undoes_it() {
        let mut undone = false;
        let r: std::io::Result<()> =
            undo_on_failure(|| Err(std::io::Error::other("no screen")), || undone = true);
        assert!(r.is_err());
        assert!(undone, "raw mode must not be left on");

        let mut undone = false;
        let r = undo_on_failure(|| Ok(7), || undone = true);
        assert_eq!(r.unwrap(), 7);
        assert!(!undone, "nothing to undo when it worked");
    }

    #[test]
    fn restoring_reports_the_first_failure_of_all_its_steps() {
        let mut ran = Vec::new();
        let mut step = |n: u8, ok: bool| {
            ran.push(n);
            if ok {
                Ok(())
            } else {
                Err(std::io::Error::other(format!("step {n}")))
            }
        };
        // As `restore` builds it: every step evaluated before the result.
        let r = first_failure([step(1, false), step(2, false), step(3, true)]);
        assert_eq!(ran, [1, 2, 3], "a failure doesn't stop the rest");
        assert_eq!(r.unwrap_err().to_string(), "step 1");
        assert!(first_failure([Ok(()), Ok(())]).is_ok());
    }

    /// A background task's panic reaches the log pane, not just `tracing`.
    #[test]
    fn a_background_panic_is_queued_for_the_log_once_each() {
        super::note_background_panic("first".into());
        super::note_background_panic("second".into());
        let taken = super::take_background_panics();
        assert_eq!(taken, ["first", "second"]);
        assert!(super::take_background_panics().is_empty(), "taken once");
    }

    const ALT_SCREEN_ON: &str = "\x1b[?1049h";
    const ALT_SCREEN_OFF: &str = "\x1b[?1049l";
    const MOUSE_ON: &str = "\x1b[?1000h";
    const MOUSE_OFF: &str = "\x1b[?1000l";
    const SHOW_CURSOR: &str = "\x1b[?25h";
    #[cfg(not(windows))]
    const PASTE_ON: &str = "\x1b[?2004h";
    #[cfg(not(windows))]
    const PASTE_OFF: &str = "\x1b[?2004l";

    fn written(f: impl FnOnce(&mut Vec<u8>) -> std::io::Result<()>) -> String {
        let mut out = Vec::new();
        f(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn entering_switches_to_the_alternate_screen_without_the_mouse() {
        let out = written(|o| enter_screen(o, false));
        assert!(out.starts_with(ALT_SCREEN_ON), "{out:?}");
        assert!(!out.contains(MOUSE_ON), "{out:?}");
    }

    /// Leaving stopped at its first failed write, with paste mode still on
    /// and the cursor hidden.
    #[test]
    fn leaving_goes_on_past_a_failed_step_and_reports_it() {
        struct FailsOnce(bool, Vec<u8>);
        impl std::io::Write for FailsOnce {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if !std::mem::replace(&mut self.0, true) {
                    return Err(std::io::Error::other("first write"));
                }
                self.1.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut out = FailsOnce(false, Vec::new());
        let err = leave_screen(&mut out).unwrap_err();
        assert_eq!(err.to_string(), "first write");
        let out = String::from_utf8(out.1).unwrap();
        assert!(out.contains(MOUSE_OFF), "{out:?}");
        #[cfg(not(windows))]
        assert!(out.contains(PASTE_OFF), "{out:?}");
        assert!(out.ends_with(SHOW_CURSOR), "{out:?}");
    }

    /// A paste arrives whole, not as keystrokes, and the shell gets its
    /// terminal back without it.
    #[cfg(not(windows))]
    #[test]
    fn bracketed_paste_is_on_while_the_tui_is_up() {
        let out = written(|o| enter_screen(o, false));
        assert!(out.contains(PASTE_ON), "{out:?}");
        let out = written(leave_screen);
        assert!(out.contains(PASTE_OFF), "{out:?}");
    }

    #[test]
    fn entering_with_the_mouse_on_captures_it_after_switching() {
        let out = written(|o| enter_screen(o, true));
        assert!(out.starts_with(ALT_SCREEN_ON), "{out:?}");
        assert!(out.contains(MOUSE_ON), "{out:?}");
    }

    /// Mouse capture is released whether or not it was taken: leaving does
    /// not know how the screen was entered, and releasing it twice is
    /// harmless where leaving it on is not.
    #[test]
    fn leaving_restores_the_screen_releases_the_mouse_and_shows_the_cursor() {
        let out = written(leave_screen);
        assert!(out.starts_with(ALT_SCREEN_OFF), "{out:?}");
        assert!(out.contains(MOUSE_OFF), "{out:?}");
        assert!(out.ends_with(SHOW_CURSOR), "{out:?}");
    }
}
