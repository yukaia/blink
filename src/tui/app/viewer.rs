//! File viewer: open / scroll / image redraw.
//!
//! The viewer modal lives across two surfaces:
//!
//! - **Text path** — bytes get decoded (with NFO/CP437 fallback in
//!   `events.rs`), tokenised once via [`tokenize_lines`], and rendered
//!   by `views::viewer::render` straight out of the cached token list.
//! - **Image path** — bytes stay raw. Rendering them for the terminal's
//!   graphics protocol runs on the blocking pool (`image_output_for`), and
//!   `after_draw` writes the finished escape codes on top of ratatui's
//!   diff'd buffer. ratatui won't redraw cells it considers unchanged, so
//!   the image persists until `image_needs_redraw` flips back to true
//!   (initial open, resize, a render arriving).

use bytes::Bytes;
use ratatui::layout::Rect;

use crate::preview::{self, FileViewKind};
use crate::transport;
use crate::tui::event::AppEvent;
use crate::tui::state::{ImageArea, ViewSource, Viewer, ViewerKind};

use super::{App, LogLevel, Pane, Screen};

/// Held by the image decode that is running; see [`render_in_turn`].
static DECODING: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

impl App {
    /// Handle 'v' on the main view: classify the cursor file, open the viewer
    /// modal in `Loading` state, and spawn the appropriate fetch task.
    pub(super) fn handle_view_request(&mut self) {
        // `raw_name` addresses the file; `name` is what the modal and the log
        // show. Keeping them apart matters most here: the viewer is the one
        // place a file's own bytes are rendered, so a name that round-tripped
        // through sanitization would open the wrong file (or none).
        let (raw_name, name, size, is_link, source) = match self.active_pane {
            Pane::Local => {
                let entry = match self.local.entries.get(self.local.cursor) {
                    Some(e) if !e.is_dir => e.clone(),
                    _ => return,
                };
                if entry.lossy_name {
                    self.report_unopenable(&entry.display_name);
                    return;
                }
                (
                    entry.raw_name,
                    entry.display_name,
                    entry.size,
                    false,
                    ViewSource::Local,
                )
            }
            Pane::Remote => {
                let entry = match self.remote.entries.get(self.remote.cursor) {
                    Some(e) if !e.is_dir => e.clone(),
                    _ => return,
                };
                (
                    entry.raw_name,
                    entry.display_name,
                    entry.size,
                    entry.is_link,
                    ViewSource::Remote,
                )
            }
            Pane::Log | Pane::Transfers => return,
        };

        // Classify on the real name: the extension is what decides text vs.
        // image, and it has to be the extension the file actually has. A
        // link's listed size is the link's own, so for one this checks
        // nothing; the fetch checks the size of what it points at.
        let kind = preview::detect_view_kind(&raw_name, size);
        if let FileViewKind::Unsupported(reason) = &kind {
            self.push_log(LogLevel::Warn, format!("can't view {name}: {reason}"));
            return;
        }
        let limit = preview::view_limit(&kind);

        // Everything that can refuse a remote file without asking the server
        // is checked before the modal opens, so it doesn't flash up and
        // vanish.
        let remote = match source {
            ViewSource::Local => None,
            ViewSource::Remote => {
                let Some(t) = self.transport.clone() else {
                    self.push_log(LogLevel::Warn, "not connected".into());
                    return;
                };
                let Some(remote_path) = transport::join_remote(&self.remote.path, &raw_name) else {
                    self.push_log(
                        LogLevel::Warn,
                        format!("cannot view `{name}`: unusable name"),
                    );
                    return;
                };
                Some((t, remote_path))
            }
        };

        // Open the modal in Loading state. Subsequent ViewLoaded / ViewFailed
        // events carrying this `id` populate `kind`.
        let id = self.next_viewer_id;
        self.next_viewer_id += 1;
        self.viewer = Some(Viewer {
            name: name.clone(),
            kind: ViewerKind::Loading,
            id,
        });
        self.previous_screen = self.screen.clone();
        self.screen = Screen::Viewer;

        let tx = self.app_event_tx.clone();
        let task = match remote {
            None => {
                let path = std::path::PathBuf::from(&self.local.path).join(&raw_name);
                tokio::spawn(async move {
                    let event = match read_local_bounded(&path, limit).await {
                        Ok(buf) => AppEvent::ViewLoaded {
                            viewer_id: id,
                            name,
                            kind,
                            bytes: Bytes::from(buf),
                        },
                        Err(e) => AppEvent::ViewFailed {
                            viewer_id: id,
                            name,
                            error: e.to_string(),
                        },
                    };
                    let _ = tx.send(event);
                })
            }
            Some((t, remote_path)) => tokio::spawn(async move {
                let mut transport = t.lock().await;
                let event =
                    match remote_view_refusal(&mut **transport, &remote_path, &kind, is_link).await
                    {
                        Some(reason) => AppEvent::ViewLoaded {
                            viewer_id: id,
                            name,
                            kind: FileViewKind::Unsupported(reason),
                            bytes: Bytes::new(),
                        },
                        None => match transport.read_to_bytes(&remote_path, limit).await {
                            Ok(bytes) => AppEvent::ViewLoaded {
                                viewer_id: id,
                                name,
                                kind,
                                bytes,
                            },
                            Err(e) => AppEvent::ViewFailed {
                                viewer_id: id,
                                name,
                                error: e.to_string(),
                            },
                        },
                    };
                let _ = tx.send(event);
            }),
        };
        self.view_task = Some(task.abort_handle());
    }

    pub(super) fn viewer_scroll(&mut self, delta: isize) {
        let rows = self.viewer_rows();
        if let Some(viewer) = self.viewer.as_mut()
            && let ViewerKind::Text { tokens, scroll } = &mut viewer.kind
        {
            *scroll = scroll
                .saturating_add_signed(delta)
                .min(text_scroll_limit(tokens.len(), rows));
        }
    }

    pub(super) fn viewer_scroll_to(&mut self, target: usize) {
        let rows = self.viewer_rows();
        if let Some(viewer) = self.viewer.as_mut()
            && let ViewerKind::Text { tokens, scroll } = &mut viewer.kind
        {
            *scroll = target.min(text_scroll_limit(tokens.len(), rows));
        }
    }

    /// Lines of text the viewer showed when last drawn; one before then.
    pub(super) fn viewer_rows(&self) -> usize {
        self.hit
            .get()
            .viewer_body
            .map_or(1, |r| usize::from(r.height).max(1))
    }

    /// Called after each `terminal.draw` to emit graphics escape sequences
    /// for an active image viewer. Ratatui's diffing renderer leaves cells
    /// alone when their buffer contents don't change, so the image persists
    /// across ticks; we only need to re-emit when `image_needs_redraw` says
    /// so. Writing is all that happens here — see [`Self::image_output_for`].
    pub(super) fn after_draw<B>(
        &mut self,
        terminal: &mut ratatui::Terminal<B>,
    ) -> crate::error::Result<()>
    where
        B: ratatui::backend::Backend,
        crate::error::BlinkError: From<B::Error>,
    {
        if !self.image_needs_redraw {
            return Ok(());
        }
        let size = terminal.size()?;
        let Some(area) = image_area(Rect::new(0, 0, size.width, size.height)) else {
            self.image_needs_redraw = false;
            return Ok(());
        };
        if let Some(escape) = self.image_output_for(area) {
            use std::io::Write;
            let mut stdout = std::io::stdout();
            stdout.write_all(&escape)?;
            stdout.flush()?;
        }
        Ok(())
    }

    /// What to write for the image viewer now, drawn into `area`, if
    /// anything.
    ///
    /// Rendering an image — decode, a scale down to the panel's size, and
    /// encoding for the graphics protocol — ran right here, on the UI thread,
    /// on open and again on every resize, freezing the whole TUI (transfer
    /// events included) for as long as it took. Now a finished render for
    /// `area` is returned at once and reused on later redraws; otherwise one
    /// is started on the blocking pool, unless one is already running, and
    /// `image_rendered` takes the result. It waits there for any other
    /// viewer's decode to end first: see [`render_in_turn`]. While it runs,
    /// resizes only change the area asked for: when the render lands, a result for an area no
    /// longer current is kept but not written, and the next call starts one
    /// render for the current area. However fast a window is dragged, that
    /// is one render running and at most one after it.
    pub(super) fn image_output_for(&mut self, area: ImageArea) -> Option<Vec<u8>> {
        if !self.image_needs_redraw {
            return None;
        }
        let Some(Viewer {
            kind: ViewerKind::Image { bytes, render },
            id,
            ..
        }) = self.viewer.as_mut()
        else {
            self.image_needs_redraw = false;
            return None;
        };
        if let Some((done_area, escape)) = &render.done
            && *done_area == area
        {
            self.image_needs_redraw = false;
            return Some(escape.clone());
        }
        if render.in_flight.is_none() {
            render.in_flight = Some(area);
            let proto = preview::detect(self.config.terminal.image_preview);
            let bytes = bytes.clone();
            let viewer_id = *id;
            let tx = self.app_event_tx.clone();
            let wanted = std::sync::Arc::downgrade(&render.alive);
            tokio::task::spawn_blocking(move || {
                let result = render_in_turn(&wanted, proto, &bytes, area);
                let _ = tx.send(AppEvent::ImageRendered {
                    viewer_id,
                    area,
                    result,
                });
            });
        }
        // Still owed: the next draw asks again.
        None
    }

    /// Take a finished image render. One for a viewer since closed, or since
    /// showing another file, is dropped. A failure replaces the image with
    /// the reason, rather than leaving "rendering image…" up for good.
    pub(super) fn image_rendered(
        &mut self,
        viewer_id: u64,
        area: ImageArea,
        result: Result<Vec<u8>, String>,
    ) {
        let Some(viewer) = self.viewer.as_mut().filter(|v| v.id == viewer_id) else {
            return;
        };
        let ViewerKind::Image { render, .. } = &mut viewer.kind else {
            return;
        };
        render.in_flight = None;
        match result {
            Ok(escape) => {
                render.done = Some((area, escape));
                self.image_needs_redraw = true;
            }
            Err(e) => {
                // The decoder's own words about bytes a server sent, shown
                // here directly; the log below sanitizes what it is given.
                let e = crate::error::sanitize(e);
                viewer.kind = ViewerKind::Unsupported(format!("image preview failed: {e}"));
                self.image_needs_redraw = false;
                self.push_log(LogLevel::Warn, format!("image preview: {e}"));
            }
        }
    }
}

/// Render `bytes` for `area`, once no other image is being decoded.
///
/// A decode can't be stopped once it has started, so closing the viewer
/// leaves it running, and each viewer guards only its own renders. Closing
/// and reopening a large image used to stack one decode per opening, each
/// with working memory up to the cap in [`preview`]. Taking turns keeps
/// that to one at a time. A render whose viewer went away while it waited
/// has nothing to draw into, so it isn't run: it fails, saying so, which
/// `image_rendered` drops as it does any result for a viewer since closed.
fn render_in_turn(
    wanted: &std::sync::Weak<()>,
    proto: preview::GraphicsProtocol,
    bytes: &[u8],
    area: ImageArea,
) -> Result<Vec<u8>, String> {
    let _turn = DECODING.lock();
    if wanted.upgrade().is_none() {
        return Err("the viewer was closed".to_string());
    }
    match preview::backend_for(proto) {
        Some(backend) => backend
            .render(bytes, area.x, area.y, area.w, area.h)
            .map_err(|e| e.to_string()),
        None => Err("no supported graphics protocol".to_string()),
    }
}

/// The furthest a text of `lines` lines scrolls in a viewer `rows` tall:
/// its last line at the bottom, not the top. Shared with the renderer.
pub(crate) fn text_scroll_limit(lines: usize, rows: usize) -> usize {
    lines.saturating_sub(rows.max(1))
}

/// The cells an image is drawn into for a terminal of size `full`: the
/// viewer's body. `None` when nothing fits.
fn image_area(full: Rect) -> Option<ImageArea> {
    let body = crate::tui::views::viewer::body_rect(full);
    (body.width > 0 && body.height > 0).then_some(ImageArea {
        x: body.x,
        y: body.y,
        w: body.width,
        h: body.height,
    })
}

/// Why a remote file shouldn't be fetched for the viewer, if it shouldn't,
/// found by asking the server what a link points at. A link is listed with
/// its own size and as not a folder, so the listing can't say: as Enter and
/// downloads do, ask. A link to a folder is refused, and one to a file too
/// large for `kind` is refused before its bytes are fetched. Where the
/// server can't say (FTP), or the question fails, the fetch goes ahead and
/// its own limit applies.
async fn remote_view_refusal(
    transport: &mut dyn transport::Transport,
    remote_path: &str,
    kind: &FileViewKind,
    is_link: bool,
) -> Option<String> {
    if !is_link {
        return None;
    }
    match transport.metadata(remote_path).await {
        Ok(Some(e)) if e.is_dir() => Some("it is a link to a folder".into()),
        Ok(Some(e)) if e.kind == transport::EntryKind::File => preview::too_large(kind, e.size),
        _ => None,
    }
}

/// Tokenise every line of a file once, at view-load time, so per-frame
/// rendering becomes an array lookup instead of replaying the highlighter
/// from line 0. The viewer redraws on the 100 ms TUI tick — without this
/// cache, a 10k-line file scrolled to the bottom does ~10k tokenize calls
/// per frame just to reach the visible region.
pub(super) fn tokenize_lines(
    name: &str,
    lines: &[String],
) -> Vec<Vec<(crate::highlight::TokenKind, String)>> {
    let lang = crate::highlight::lang_for_name(name);
    let mut state = crate::highlight::LineState::default();
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let (tokens, ns) = crate::highlight::tokenize(lang, line, state);
        state = ns;
        out.push(tokens);
    }
    out
}

/// Read at most `limit + 1` bytes of `path`: enough for the viewer to tell
/// a file over its limit from one at it, however large the file has grown
/// since it was listed.
///
/// Only a regular file is read. Opening a FIFO waits for a writer and
/// reading a device may never end, so on Unix the open doesn't block, and
/// anything that turns out not to be a file is refused.
pub(super) async fn read_local_bounded(
    path: &std::path::Path,
    limit: u64,
) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt as _;
    let mut opts = tokio::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NONBLOCK);
    let file = opts.open(path).await?;
    if !file.metadata().await?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut buf = Vec::new();
    file.take(limit + 1).read_to_end(&mut buf).await?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::{image_area, read_local_bounded};
    use crate::config::ImagePreviewMode;
    use crate::transport::Transport;
    use crate::transport::mock::MockTransport;
    use crate::tui::app::tests_support::{app_on_main, draw};
    use crate::tui::app::{App, Pane, Screen};
    use crate::tui::state::{ImageArea, ImageRender, PaneEntry, Viewer, ViewerKind};
    use ratatui::layout::Rect;

    fn logged(a: &App, needle: &str) -> bool {
        a.log.iter().any(|l| l.message.contains(needle))
    }

    // --- opening a file ---

    /// An app whose local pane is a real folder holding `files`.
    fn app_in(home: &crate::paths::TestHome, files: &[(&str, &[u8])]) -> App {
        for (name, body) in files {
            std::fs::write(home.path().join(name), body).unwrap();
        }
        let mut a = app_on_main(0);
        a.local.path = home.path().display().to_string();
        a.local.set_entries(
            files
                .iter()
                .map(|(n, b)| PaneEntry::new(n.to_string(), false, b.len() as u64))
                .collect(),
        );
        a
    }

    #[tokio::test]
    async fn viewing_a_local_text_file_loads_it_into_the_viewer() {
        let home = crate::paths::test_home();
        let mut a = app_in(&home, &[("notes.txt", b"one\ntwo\nthree\n")]);
        let mut events = a.app_event_rx.take().unwrap();

        a.handle_view_request();

        assert_eq!(a.screen, Screen::Viewer);
        assert_eq!(a.previous_screen, Screen::Main);
        let v = a.viewer.as_ref().unwrap();
        assert_eq!(v.name, "notes.txt");
        assert!(matches!(v.kind, ViewerKind::Loading));

        let event = events.recv().await.unwrap();
        a.handle_app_event(event);
        match &a.viewer.as_ref().unwrap().kind {
            ViewerKind::Text { tokens, scroll } => {
                assert_eq!(tokens.len(), 3);
                assert_eq!(*scroll, 0);
            }
            other => panic!("expected text, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_missing_local_file_shows_why_in_the_viewer() {
        let home = crate::paths::test_home();
        let mut a = app_in(&home, &[]);
        a.local
            .set_entries(vec![PaneEntry::new("gone.txt".into(), false, 3)]);
        let mut events = a.app_event_rx.take().unwrap();

        a.handle_view_request();
        a.handle_app_event(events.recv().await.unwrap());

        assert!(
            matches!(a.viewer.as_ref().unwrap().kind, ViewerKind::Unsupported(_)),
            "{:?}",
            a.viewer.as_ref().unwrap().kind
        );
    }

    #[test]
    fn a_folder_cannot_be_viewed() {
        let mut a = app_on_main(0);
        a.local
            .set_entries(vec![PaneEntry::new("dir".into(), true, 0)]);
        a.handle_view_request();
        assert_eq!(a.screen, Screen::Main);
        assert!(a.viewer.is_none());
    }

    #[test]
    fn an_unsupported_file_is_refused_with_a_reason() {
        let mut a = app_on_main(0);
        a.local
            .set_entries(vec![PaneEntry::new("disk.iso".into(), false, 10)]);
        a.handle_view_request();
        assert_eq!(a.screen, Screen::Main);
        assert!(logged(&a, "can't view disk.iso: unsupported file type"));
    }

    #[test]
    fn a_file_whose_name_is_not_utf8_cannot_be_opened() {
        let mut a = app_on_main(0);
        let mut e = PaneEntry::new("bad.txt".into(), false, 10);
        e.lossy_name = true;
        a.local.set_entries(vec![e]);
        a.handle_view_request();
        assert!(a.viewer.is_none());
        assert!(logged(&a, "not valid UTF-8"));
    }

    #[test]
    fn a_remote_file_without_a_connection_does_not_open_the_viewer() {
        let mut a = app_on_main(0);
        a.active_pane = Pane::Remote;
        a.remote
            .set_entries(vec![PaneEntry::new("r.txt".into(), false, 10)]);
        a.handle_view_request();
        assert_eq!(a.screen, Screen::Main);
        assert!(a.viewer.is_none());
        assert!(logged(&a, "not connected"), "{:?}", a.log);
    }

    // --- remote files ---

    /// An app on the remote pane `/srv` listing `entry`, served by `mock`.
    fn remote_app(entry: PaneEntry, mock: MockTransport) -> App {
        let mut a = app_on_main(0);
        a.active_pane = Pane::Remote;
        a.remote.path = "/srv".into();
        a.remote.set_entries(vec![entry]);
        a.transport = Some(std::sync::Arc::new(tokio::sync::Mutex::new(
            Box::new(mock) as Box<dyn Transport>
        )));
        a
    }

    fn link(name: &str) -> PaneEntry {
        let mut e = PaneEntry::new(name.into(), false, 12);
        e.is_link = true;
        e
    }

    /// Open the viewer on the cursor entry and hand back what it shows once
    /// the fetch answers.
    async fn view(a: &mut App) -> ViewerKind {
        let mut events = a.app_event_rx.take().unwrap();
        a.handle_view_request();
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
            .await
            .expect("an answer within 5 s")
            .unwrap();
        a.handle_app_event(event);
        a.viewer.take().unwrap().kind
    }

    /// Closing the viewer stops its fetch, which would otherwise go on
    /// holding the browsing connection's lock that every remote action
    /// waits on. Here the lock is held elsewhere, so the fetch waits on it:
    /// stopped, it lets go of its handle on the connection.
    #[tokio::test]
    async fn closing_the_viewer_stops_its_remote_fetch() {
        let mut a = remote_app(
            PaneEntry::new("r.txt".into(), false, 2),
            MockTransport::new().with_file("/srv/r.txt", b"hi"),
        );
        let t = a.transport.clone().unwrap();
        let held = t.lock().await;
        a.handle_view_request();
        assert_eq!(a.screen, Screen::Viewer);
        tokio::task::yield_now().await;
        assert_eq!(std::sync::Arc::strong_count(&t), 3, "the fetch holds one");

        a.close_viewer();
        a.transport = None;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while std::sync::Arc::strong_count(&t) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the fetch let go of the connection");
        drop(held);
    }

    /// A remote text file is fetched with the text limit, not the image
    /// one: a file over it is refused by the read, not fetched whole.
    #[tokio::test]
    async fn a_remote_text_file_is_fetched_with_the_text_limit() {
        let big = vec![b'a'; crate::preview::TEXT_VIEW_LIMIT as usize + 1];
        let mut a = remote_app(
            PaneEntry::new("r.txt".into(), false, 10),
            MockTransport::new().with_file("/srv/r.txt", &big),
        );
        let kind = view(&mut a).await;
        assert!(
            matches!(&kind, ViewerKind::Unsupported(r) if r.contains("exceeds preview size limit")),
            "{kind:?}"
        );
    }

    /// A link is listed with its own size and as not a folder; the server
    /// is asked what it points at, as Enter and downloads ask.
    #[tokio::test]
    async fn a_remote_link_to_a_folder_is_refused_with_a_reason() {
        let mut a = remote_app(
            link("ln.txt"),
            MockTransport::new().with_file("/srv/ln.txt/inner", b""),
        );
        let kind = view(&mut a).await;
        assert!(
            matches!(&kind, ViewerKind::Unsupported(r) if r == "it is a link to a folder"),
            "{kind:?}"
        );
    }

    #[tokio::test]
    async fn a_remote_link_to_a_large_file_is_refused_before_fetching() {
        let big = vec![b'a'; crate::preview::TEXT_VIEW_LIMIT as usize + 1];
        let mut a = remote_app(
            link("ln.txt"),
            MockTransport::new().with_file("/srv/ln.txt", &big),
        );
        let kind = view(&mut a).await;
        assert!(
            matches!(&kind, ViewerKind::Unsupported(r) if r.starts_with("text too large")),
            "{kind:?}"
        );
    }

    #[tokio::test]
    async fn a_remote_link_to_a_small_file_opens() {
        let mut a = remote_app(
            link("ln.txt"),
            MockTransport::new().with_file("/srv/ln.txt", b"one\ntwo\n"),
        );
        let kind = view(&mut a).await;
        assert!(
            matches!(&kind, ViewerKind::Text { tokens, .. } if tokens.len() == 2),
            "{kind:?}"
        );
    }

    #[test]
    fn the_bottom_panes_have_nothing_to_view() {
        let mut a = app_on_main(3);
        for pane in [Pane::Log, Pane::Transfers] {
            a.active_pane = pane;
            a.handle_view_request();
            assert!(a.viewer.is_none(), "{pane:?}");
        }
    }

    // --- what a fetched file becomes ---

    /// The viewer, loading, given `bytes` as file `name` of kind `kind`.
    fn loaded(
        a: &mut App,
        name: &str,
        kind: crate::preview::FileViewKind,
        bytes: &'static [u8],
    ) -> ViewerKind {
        a.viewer = Some(Viewer {
            name: name.into(),
            kind: ViewerKind::Loading,
            id: 3,
        });
        a.screen = Screen::Viewer;
        a.handle_app_event(crate::tui::event::AppEvent::ViewLoaded {
            viewer_id: 3,
            name: name.into(),
            kind,
            bytes: bytes::Bytes::from_static(bytes),
        });
        a.viewer.take().unwrap().kind
    }

    fn text_of(kind: &ViewerKind) -> Vec<String> {
        let ViewerKind::Text { tokens, .. } = kind else {
            panic!("not text");
        };
        tokens
            .iter()
            .map(|line| line.iter().map(|(_, t)| t.as_str()).collect())
            .collect()
    }

    /// Scene NFO art is CP437: its box drawing comes out as box drawing,
    /// not replacement characters. A UTF-8 one (as Kodi writes) is read as
    /// UTF-8.
    #[test]
    fn an_nfo_file_is_read_as_cp437_unless_it_is_utf8() {
        let mut a = app_on_main(0);
        let kind = loaded(
            &mut a,
            "release.nfo",
            crate::preview::FileViewKind::Text,
            b"\xc9\xcd\xbb\r\n\xc8\xcd\xbc",
        );
        assert_eq!(text_of(&kind), ["╔═╗", "╚═╝"]);

        let kind = loaded(
            &mut a,
            "movie.nfo",
            crate::preview::FileViewKind::Text,
            "<title>Amélie</title>".as_bytes(),
        );
        assert_eq!(text_of(&kind), ["<title>Amélie</title>"]);
    }

    /// An image is shown when there is a graphics protocol to draw it
    /// with, and owes a draw; without one the viewer says why instead.
    #[test]
    fn an_image_needs_a_graphics_protocol_to_be_shown() {
        let mut a = app_on_main(0);
        a.config.terminal.image_preview = ImagePreviewMode::Kitty;
        a.image_needs_redraw = false;
        let kind = loaded(&mut a, "i.png", crate::preview::FileViewKind::Image, b"png");
        assert!(matches!(kind, ViewerKind::Image { .. }), "{kind:?}");
        assert!(a.image_needs_redraw);

        a.config.terminal.image_preview = ImagePreviewMode::None;
        a.image_needs_redraw = false;
        let kind = loaded(&mut a, "i.png", crate::preview::FileViewKind::Image, b"png");
        let ViewerKind::Unsupported(why) = kind else {
            panic!("{kind:?}");
        };
        assert!(why.contains("no supported graphics protocol"), "{why}");
        assert!(!a.image_needs_redraw);
    }

    // --- image rendering ---

    fn viewing_image(render: ImageRender) -> App {
        let mut a = app_on_main(1);
        a.viewer = Some(Viewer {
            name: "i.png".into(),
            kind: ViewerKind::Image {
                bytes: bytes::Bytes::from_static(b"png"),
                render,
            },
            id: 7,
        });
        a.screen = Screen::Viewer;
        a.image_needs_redraw = true;
        a
    }

    const AREA: ImageArea = ImageArea {
        x: 1,
        y: 2,
        w: 30,
        h: 10,
    };

    /// The image is drawn on top of the cells the viewer leaves blank for
    /// it, so the two must agree.
    #[test]
    fn the_image_area_is_the_viewers_body() {
        let a = viewing_image(ImageRender::default());
        draw(&a);
        let body = a.hit.get().viewer_body.unwrap();
        let area = image_area(Rect::new(0, 0, 100, 30)).unwrap();
        assert_eq!(
            (area.x, area.y, area.w, area.h),
            (body.x, body.y, body.width, body.height)
        );
    }

    #[test]
    fn a_terminal_too_small_for_any_image_has_no_image_area() {
        assert!(image_area(Rect::new(0, 0, 2, 2)).is_none());
    }

    #[test]
    fn nothing_is_written_until_a_redraw_is_owed() {
        let mut a = viewing_image(ImageRender {
            done: Some((AREA, b"esc".to_vec())),
            ..Default::default()
        });
        a.image_needs_redraw = false;
        assert_eq!(a.image_output_for(AREA), None);
    }

    #[test]
    fn a_finished_render_for_this_area_is_written_once() {
        let mut a = viewing_image(ImageRender {
            done: Some((AREA, b"esc".to_vec())),
            ..Default::default()
        });
        assert_eq!(a.image_output_for(AREA), Some(b"esc".to_vec()));
        assert!(!a.image_needs_redraw);
        assert_eq!(a.image_output_for(AREA), None);
    }

    #[test]
    fn a_viewer_that_is_not_an_image_owes_nothing() {
        let mut a = viewing_image(ImageRender::default());
        a.viewer.as_mut().unwrap().kind = ViewerKind::Loading;
        assert_eq!(a.image_output_for(AREA), None);
        assert!(!a.image_needs_redraw);
    }

    #[test]
    fn a_render_already_running_is_not_started_twice() {
        let other = ImageArea { w: 99, ..AREA };
        let mut a = viewing_image(ImageRender {
            in_flight: Some(other),
            ..Default::default()
        });
        // No runtime here: starting a render would panic.
        assert_eq!(a.image_output_for(AREA), None);
        let ViewerKind::Image { render, .. } = &a.viewer.as_ref().unwrap().kind else {
            unreachable!()
        };
        assert_eq!(render.in_flight, Some(other));
        assert!(a.image_needs_redraw, "still owed");
    }

    #[tokio::test]
    async fn a_render_with_no_graphics_protocol_fails_into_the_viewer() {
        let mut a = viewing_image(ImageRender::default());
        a.config.terminal.image_preview = ImagePreviewMode::None;
        let mut events = a.app_event_rx.take().unwrap();

        assert_eq!(a.image_output_for(AREA), None);
        let ViewerKind::Image { render, .. } = &a.viewer.as_ref().unwrap().kind else {
            unreachable!()
        };
        assert_eq!(render.in_flight, Some(AREA));

        a.handle_app_event(events.recv().await.unwrap());

        match &a.viewer.as_ref().unwrap().kind {
            ViewerKind::Unsupported(why) => {
                assert!(why.contains("no supported graphics protocol"), "{why}");
            }
            other => panic!("expected the failure, got {other:?}"),
        }
        assert!(!a.image_needs_redraw);
        assert!(logged(&a, "image preview: no supported graphics protocol"));
    }

    #[test]
    fn a_finished_render_is_kept_and_owed_a_redraw() {
        let mut a = viewing_image(ImageRender {
            in_flight: Some(AREA),
            ..Default::default()
        });
        a.image_needs_redraw = false;
        a.image_rendered(7, AREA, Ok(b"esc".to_vec()));
        let ViewerKind::Image { render, .. } = &a.viewer.as_ref().unwrap().kind else {
            unreachable!()
        };
        assert_eq!(render.in_flight, None);
        assert_eq!(render.done, Some((AREA, b"esc".to_vec())));
        assert!(a.image_needs_redraw);
    }

    #[test]
    fn a_render_for_another_viewer_is_dropped() {
        let mut a = viewing_image(ImageRender {
            in_flight: Some(AREA),
            ..Default::default()
        });
        a.image_rendered(8, AREA, Ok(b"esc".to_vec()));
        let ViewerKind::Image { render, .. } = &a.viewer.as_ref().unwrap().kind else {
            unreachable!()
        };
        assert_eq!(render.done, None);
        assert_eq!(render.in_flight, Some(AREA));
    }

    /// `PreviewError::Decode` carries the decoder's own words about bytes a
    /// server sent. The log sanitizes what it is given; the viewer shows the
    /// reason directly.
    #[test]
    fn a_render_failure_shown_in_the_viewer_is_sanitized() {
        let mut a = viewing_image(ImageRender {
            in_flight: Some(AREA),
            ..Default::default()
        });
        a.image_rendered(7, AREA, Err("bad chunk\u{1b}[2J\u{202E}gnp".into()));
        match &a.viewer.as_ref().unwrap().kind {
            ViewerKind::Unsupported(why) => {
                assert!(why.starts_with("image preview failed: bad chunk"), "{why}");
                assert!(
                    !why.contains('\u{1b}') && !why.contains('\u{202E}'),
                    "{why:?}"
                );
            }
            other => panic!("expected the failure, got {other:?}"),
        }
    }

    fn tiny_png() -> bytes::Bytes {
        let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([200, 30, 30, 255]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        bytes::Bytes::from(out)
    }

    /// A decode can't be stopped once started, and the one-render guard is
    /// per viewer: closing and reopening a large image, over and over, ran
    /// that many decodes at once, each with its own working memory.
    #[tokio::test]
    async fn only_one_image_is_decoded_at_a_time() {
        let mut a = viewing_image(ImageRender::default());
        a.config.terminal.image_preview = ImagePreviewMode::Kitty;
        let Some(Viewer {
            kind: ViewerKind::Image { bytes, .. },
            ..
        }) = a.viewer.as_mut()
        else {
            unreachable!()
        };
        *bytes = tiny_png();
        let mut events = a.app_event_rx.take().unwrap();

        // Another decode is running, on a thread of its own as one would.
        let (started, has_started) = std::sync::mpsc::channel();
        let (finish, finished) = std::sync::mpsc::channel::<()>();
        let running = std::thread::spawn(move || {
            let _turn = super::DECODING.lock();
            started.send(()).unwrap();
            let _ = finished.recv();
        });
        has_started.recv().unwrap();
        assert_eq!(a.image_output_for(AREA), None);
        let early =
            tokio::time::timeout(std::time::Duration::from_millis(200), events.recv()).await;
        assert!(early.is_err(), "decoded alongside the one running");

        drop(finish);
        running.join().unwrap();
        let ev = tokio::time::timeout(std::time::Duration::from_secs(10), events.recv())
            .await
            .expect("it runs once the other is done")
            .unwrap();
        a.handle_app_event(ev);
        let ViewerKind::Image { render, .. } = &a.viewer.as_ref().unwrap().kind else {
            panic!("the image rendered");
        };
        assert!(render.done.is_some());
    }

    /// The decodes waiting behind the one running are for viewers the user
    /// has since closed. Each skips itself when its turn comes.
    #[test]
    fn a_render_whose_viewer_has_closed_is_not_decoded() {
        let png = tiny_png();
        let proto = crate::preview::GraphicsProtocol::Kitty;

        let viewer = ImageRender::default();
        let wanted = std::sync::Arc::downgrade(&viewer.alive);
        assert!(super::render_in_turn(&wanted, proto, &png, AREA).is_ok());

        drop(viewer);
        assert_eq!(
            super::render_in_turn(&wanted, proto, &png, AREA),
            Err("the viewer was closed".to_string()),
        );
    }

    #[tokio::test]
    async fn a_file_is_read_up_to_one_byte_past_the_limit() {
        let home = crate::paths::test_home();
        let path = home.path().join("f.txt");
        std::fs::write(&path, b"0123456789").unwrap();
        assert_eq!(read_local_bounded(&path, 4).await.unwrap(), b"01234");
        assert_eq!(read_local_bounded(&path, 99).await.unwrap(), b"0123456789");
    }

    /// Opening a FIFO waits for a writer, so viewing one left the viewer on
    /// "loading" and a blocking thread held for as long as none came.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_fifo_is_refused_rather_than_waited_on() {
        use std::os::unix::fs::OpenOptionsExt;

        let home = crate::paths::test_home();
        let path = home.path().join("pipe.txt");
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);

        let read = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            read_local_bounded(&path, 100),
        )
        .await;
        // Release an open still waiting, so a failing run ends instead of
        // hanging on the runtime's shutdown.
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path);

        let err = read.expect("must not wait for a writer").unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err}");
    }
}
