//! Background-task event handlers.
//!
//! `handle_app_event` is the central drain for `AppEvent` — every async
//! task that runs against the app (transport list / connect / view fetch,
//! the transfer dispatcher's forwarder, the host-key oneshots) ends with
//! an `app_event_tx.send(AppEvent::...)`. `handle_transfer_event` is the
//! per-event handler for the dispatcher's stream.
//!
//! Pulled out of `mod.rs` so the App lifecycle (new / run / connect /
//! disconnect) reads without the `match` arms inline. The
//! handlers are `pub(super) fn` because the event-loop dispatcher in
//! mod.rs is their only caller.

use std::sync::Arc;

use tokio::sync::Mutex;
use zeroize::Zeroize;

use crate::checkpoint::CheckpointKind;
use crate::preview::{self, FileViewKind};
use crate::transfer::{Direction, Dispatcher, TransferEvent, TransferManager, format_bytes};
use crate::tui::event::{AppEvent, TrustSubject};
use crate::tui::state::{
    HostKeyChangedInfo, OverwritePending, PendingHostKey, PostConnectOffer, ViewerKind,
};

use super::checkpoint_glue::CheckpointFlush;

use super::{App, BatchOutcome, LogLevel, Pane, Screen};

impl App {
    pub(super) fn handle_app_event(&mut self, event: AppEvent) {
        match event {
            AppEvent::Connected { attempt, connected } => {
                // Stale guard: from an attempt since cancelled or replaced,
                // its transport is to another server than the session now
                // pending; or the user cancelled before it resolved.
                if attempt != self.connect_attempt {
                    drop(connected.transport);
                    return;
                }
                self.connect_task = None;
                let Some(mut session) = self.pending_session.take() else {
                    drop(connected.transport);
                    return;
                };

                // FTPS trust on first use: the user accepted a certificate
                // the session had no pin for. Pin it in memory either way,
                // so reconnects and the dispatcher workers spawned below
                // require the same certificate; save it only if asked to.
                if let Some(new_pin) = connected.new_cert_pin {
                    let fingerprint = crate::transport::ftps::colon_hex(&new_pin.sha256);
                    session.cert_sha256 = Some(new_pin.sha256.clone());
                    if !new_pin.save {
                        self.trust_once_pin = Some(new_pin.sha256);
                        self.push_log(
                            LogLevel::Info,
                            format!(
                                "trusting FTPS certificate {fingerprint} for `{}` \
                                 for this connection only",
                                session.name
                            ),
                        );
                    } else if let Err(e) = session.save() {
                        // The pin is the whole of the trust decision for a
                        // session with chain validation disabled: without it
                        // on disk, the *next* connect trusts the first
                        // certificate it is shown all over again. A warning
                        // buried in the log undersells that — this connection
                        // is fine, but the protection the user thinks they
                        // have does not exist yet.
                        self.push_log(
                            LogLevel::Error,
                            format!(
                                "could not save the FTPS certificate pin for `{}`: {e} — \
                                 this connection is verified, but the next one will \
                                 trust whatever certificate it is offered. Fix the \
                                 session file's permissions and reconnect.",
                                session.name
                            ),
                        );
                    } else {
                        self.push_log(
                            LogLevel::Info,
                            format!(
                                "pinned FTPS certificate {fingerprint} for `{}`",
                                session.name
                            ),
                        );
                    }
                }

                let transport = connected.transport;
                let remote_dir = session.remote_dir.clone();
                let password = self.pending_password.clone();
                // Successful connect — clear any leftover passphrase state.
                self.passphrase_input.zeroize();
                self.passphrase_error = None;
                self.passphrase_attempted = false;

                // Apply the session's local_dir override, if any. Empty
                // strings and missing fields fall through to the
                // already-initialized default (typically the user's home).
                if let Some(configured) = session.local_dir.as_ref() {
                    if let Some(resolved) = super::resolve_local_dir(configured) {
                        self.local.path = resolved.display().to_string();
                        self.local.cursor = 0;
                        self.local.clear_filter();
                        self.refresh_local_pane();
                    } else {
                        self.push_log(
                            LogLevel::Warn,
                            format!(
                                "session local_dir `{}` not found; \
                                 keeping {}",
                                configured.display(),
                                self.local.path
                            ),
                        );
                    }
                }

                // Spin up the transfer manager + dispatcher for this session.
                // The dispatcher opens its own connections per parallel slot,
                // so it gets a copy of the password (cached on App for the
                // duration of the session).
                let parallelism = session
                    .parallel_downloads
                    .unwrap_or(self.config.general.parallel_downloads);
                let (manager, mut events_rx) = TransferManager::new(parallelism);
                self.upload_folders = Default::default();
                let dispatcher = Dispatcher::spawn(
                    manager.clone(),
                    session.clone(),
                    password,
                    self.app_event_tx.clone(),
                    // Same store the initial connect used, so a
                    // "trust once" is not re-asked per worker.
                    self.pending_trust.clone(),
                    crate::transfer::dispatcher::Probing {
                        folders: self.upload_folders.clone(),
                        connection: self.connection,
                    },
                );

                // Forwarder: drain the dispatcher's event stream into the App
                // event channel, tagged with this connection so events from a
                // manager outlived by a disconnect can be told apart.
                let app_tx = self.app_event_tx.clone();
                let connection = self.connection;
                tokio::spawn(async move {
                    while let Some(event) = events_rx.recv().await {
                        if app_tx
                            .send(AppEvent::Transfer { connection, event })
                            .is_err()
                        {
                            break;
                        }
                    }
                });

                self.transport = Some(Arc::new(Mutex::new(transport)));
                self.transfer_manager = Some(manager);
                self.dispatcher = Some(dispatcher);
                let is_scp = session.protocol == crate::session::Protocol::Scp;
                let is_cleartext = session.protocol.is_cleartext();
                // Ask about unfinished work before asking about saving the
                // session: checkpoints are keyed by session *name* (and
                // origin), and accepting the save offer can rename it.
                let mut offers: std::collections::VecDeque<PostConnectOffer> =
                    crate::checkpoint::offers_for(
                        &session.name,
                        &crate::transport::origin_of(&session),
                    )
                    .into_iter()
                    .map(PostConnectOffer::ResumeCheckpoint)
                    .collect();
                // An ad-hoc connect leaves nothing on disk. Offer to fix that
                // now that the connection has proven it works — waiting until
                // the user goes looking for the session is how "it connected
                // but didn't save" reads as a bug rather than a design.
                let unsaved = std::mem::take(&mut self.pending_session_unsaved);
                if unsaved {
                    offers.push_back(PostConnectOffer::SaveSession);
                }
                self.current_session_saved = !unsaved;
                self.pending_offers = offers;
                self.apply_session_theme(&session);
                self.current_session = Some(session);
                self.show_next_offer();
                self.active_pane = Pane::Remote;
                self.push_log(
                    LogLevel::Success,
                    format!("connected · {parallelism} parallel slot(s)"),
                );
                // News, not a risk: warnings are for what endangers the
                // user, as the cleartext notice below does.
                if is_scp {
                    self.push_log(
                        LogLevel::Info,
                        "scp:// is routed through SFTP internally; \
                         full file-manager operations are available"
                            .into(),
                    );
                }
                // Every other protocol tells the user something about how it
                // protects them — an unknown host key prompts, a certificate
                // gets pinned. Plain FTP is the one that protects nothing and
                // said nothing about it. Phrased around the connection rather
                // than the credential, so it stays true of an anonymous login
                // too: there is no password worth stealing there, but the file
                // contents are in the clear either way.
                if is_cleartext {
                    self.push_log(
                        LogLevel::Warn,
                        "ftp:// is unencrypted — credentials, file names and \
                         file contents are all sent in the clear. Use ftps:// \
                         or sftp:// if the server offers it"
                            .into(),
                    );
                }
                self.refresh_remote_pane(remote_dir);
            }
            AppEvent::ConnectFailed {
                attempt,
                error: err,
            } => {
                // Not this attempt's: it would end the connect now pending
                // and blame it for another's failure.
                if attempt != self.connect_attempt {
                    return;
                }
                self.connect_task = None;
                if self.pending_session.is_none() {
                    return; // user already moved on
                }
                self.pending_session = None;
                self.pending_password = None;
                self.password_input.zeroize();
                self.passphrase_input.zeroize();
                self.passphrase_error = None;
                self.passphrase_attempted = false;
                self.screen = Screen::SessionSelect;
                // A prompt still up belongs to the connection that just
                // failed; answering it now would answer nothing. If it had
                // been open for its whole allowance, the prompt expiring is
                // why the connect failed, and the server's refusal that
                // followed would blame the wrong party.
                let expired = self.pending_host_key.take().filter(|p| {
                    p.opened_at.elapsed() >= crate::transport::sftp::HOST_KEY_DECISION_TIMEOUT
                });
                if let Some(p) = expired {
                    self.push_log(
                        LogLevel::Error,
                        format!(
                            "connect failed: the {} prompt timed out after {} s \
                             with no answer",
                            match p.subject {
                                TrustSubject::SshHostKey => "host-key",
                                TrustSubject::FtpsCertificate => "certificate",
                            },
                            crate::transport::sftp::HOST_KEY_DECISION_TIMEOUT.as_secs()
                        ),
                    );
                } else {
                    self.push_log(LogLevel::Error, format!("connect failed: {err}"));
                }
            }
            AppEvent::ConnectKeyNeedsPassphrase { attempt } => {
                // Stale guard: another attempt's, or the user escaped out
                // before this result came back.
                if attempt != self.connect_attempt {
                    return;
                }
                self.connect_task = None;
                if self.pending_session.is_none() {
                    return;
                }
                let was_attempted = self.passphrase_attempted;
                self.passphrase_input.zeroize();
                self.passphrase_error = if was_attempted {
                    Some("passphrase incorrect, try again".into())
                } else {
                    None
                };
                self.screen = Screen::KeyPassphrasePrompt;
            }
            AppEvent::Listed {
                connection,
                path,
                entries,
                unreadable,
            } => {
                // From a server since disconnected: neither its rows nor its
                // place as the listing in flight, which may share its path.
                if connection != self.connection {
                    return;
                }
                self.finish_remote_listing(&path);
                // Discard stale responses (user navigated again before this returned).
                if path != self.remote.path {
                    return;
                }
                self.report_unreadable_entries(&path, entries.len(), unreadable);
                self.remote
                    .set_entries(super::build_remote_pane_entries(&entries, &path));
            }
            AppEvent::ListFailed {
                connection,
                path,
                error,
            } => {
                if connection != self.connection {
                    return;
                }
                self.finish_remote_listing(&path);
                self.push_log(LogLevel::Error, format!("list {path} failed: {error}"));
            }
            AppEvent::LocalListed {
                path,
                entries,
                unreadable,
            } => {
                // Stale guard: user may have navigated again before the
                // read_dir returned.
                if path != self.local.path {
                    return;
                }
                self.report_unreadable_local(&path, entries.len(), unreadable);
                self.local.set_entries(entries);
                self.local_listed = path;
            }
            AppEvent::LocalListFailed { path, error } => {
                // Stale guard same as above — don't blame the new path for
                // the old path's failure.
                if path != self.local.path {
                    return;
                }
                self.push_log(
                    LogLevel::Error,
                    format!("local list {path} failed: {error}"),
                );
            }
            // The six replies below are dropped when they come from a
            // connection since closed, as a listing is: on the server now
            // connected they would log what happened elsewhere, unnamed, and
            // refresh a pane that has nothing to do with it.
            AppEvent::Renamed {
                connection,
                from,
                to,
            } => {
                if connection != self.connection {
                    return;
                }
                let from_name = from
                    .rsplit('/')
                    .find(|s| !s.is_empty())
                    .unwrap_or(&from)
                    .to_string();
                let to_name = to
                    .rsplit('/')
                    .find(|s| !s.is_empty())
                    .unwrap_or(&to)
                    .to_string();
                self.push_log(
                    LogLevel::Success,
                    format!("renamed: {from_name} → {to_name}"),
                );
                let path = self.remote.path.clone();
                self.refresh_remote_pane(path);
            }
            AppEvent::RenameFailed {
                connection,
                from,
                error,
            } => {
                if connection != self.connection {
                    return;
                }
                // By name, as the line that says it worked does.
                let name = from.rsplit('/').find(|s| !s.is_empty()).unwrap_or(&from);
                self.push_log(LogLevel::Error, format!("rename {name} failed: {error}"));
            }
            AppEvent::LinkResolved {
                connection,
                dir,
                name,
                is_dir,
                download,
            } => {
                // Answers a question asked of another connection, or about a
                // directory the user has since left.
                if connection != self.connection || dir != self.remote.path {
                    return;
                }
                if is_dir {
                    if let Some(path) = crate::transport::join_remote(&dir, &name) {
                        self.refresh_remote_pane(path);
                    }
                } else if download {
                    self.enqueue_downloads(vec![(name, false)]);
                }
            }
            AppEvent::MkdirDone { connection, path } => {
                if connection != self.connection {
                    return;
                }
                let name = path
                    .rsplit('/')
                    .find(|s| !s.is_empty())
                    .unwrap_or(&path)
                    .to_string();
                self.push_log(LogLevel::Success, format!("created: {name}"));
                let dir = self.remote.path.clone();
                self.refresh_remote_pane(dir);
            }
            AppEvent::MkdirFailed {
                connection,
                path,
                error,
            } => {
                if connection != self.connection {
                    return;
                }
                let name = path
                    .rsplit('/')
                    .find(|s| !s.is_empty())
                    .unwrap_or(&path)
                    .to_string();
                self.push_log(LogLevel::Error, format!("mkdir {name} failed: {error}"));
            }
            AppEvent::Deleted { connection, name } => {
                if connection != self.connection {
                    return;
                }
                self.push_log(LogLevel::Success, format!("deleted: {name}"));
                let path = self.remote.path.clone();
                self.refresh_remote_pane(path);
            }
            AppEvent::DeleteFailed {
                connection,
                name,
                error,
            } => {
                if connection != self.connection {
                    return;
                }
                self.push_log(LogLevel::Error, format!("delete {name} failed: {error}"));
            }
            AppEvent::WalkComplete {
                connection,
                plan,
                conflict_indices,
                symlinks_skipped,
                unencodable_skipped,
                unreadable_skipped,
                unsafe_skipped,
                unverifiable_uploads,
                local_dirs,
                refused,
                kind,
            } => {
                // The plan names paths on the server the walk ran on, and its
                // conflicts were checked there. On any other it would write
                // where nobody chose to, over files nobody was asked about.
                if connection != self.connection {
                    return;
                }
                for why in refused {
                    self.push_log(LogLevel::Warn, why);
                }
                // Said before the overwrite prompt opens, so its count is
                // not a mystery: these may collide with nothing at all.
                if unverifiable_uploads > 0 {
                    self.push_log(
                        LogLevel::Warn,
                        format!(
                            "can't check {unverifiable_uploads} upload(s) for existing \
                             files: the destination's listing couldn't be fully read, \
                             so they are treated as possible overwrites"
                        ),
                    );
                }
                // The walk left these out: the batch is incomplete, and the
                // user would otherwise believe it whole.
                if unreadable_skipped > 0 {
                    let noun = if unreadable_skipped == 1 {
                        "entry"
                    } else {
                        "entries"
                    };
                    let why = match kind {
                        crate::checkpoint::CheckpointKind::Download => {
                            "whose listing lines couldn't be read: the server's listing \
                             format isn't supported"
                        }
                        crate::checkpoint::CheckpointKind::Upload => {
                            "whose type couldn't be read on this computer"
                        }
                    };
                    self.push_log(
                        LogLevel::Warn,
                        format!("skipped {unreadable_skipped} {noun} {why}"),
                    );
                }
                self.report_unsafe_names(unsafe_skipped);
                if unencodable_skipped > 0 {
                    let noun = if unencodable_skipped == 1 {
                        "entry"
                    } else {
                        "entries"
                    };
                    self.push_log(
                        LogLevel::Warn,
                        format!(
                            "skipped {unencodable_skipped} {noun} whose name is not \
                             valid UTF-8 and has no faithful remote form"
                        ),
                    );
                }
                if symlinks_skipped > 0 {
                    let noun = if symlinks_skipped == 1 {
                        "symlink"
                    } else {
                        "symlinks"
                    };
                    self.push_log(
                        LogLevel::Info,
                        format!("skipped {symlinks_skipped} {noun} during walk"),
                    );
                }
                if conflict_indices.is_empty() {
                    self.create_local_dirs(local_dirs);
                    self.dispatch_plan(plan, kind);
                } else {
                    let pending = match kind {
                        CheckpointKind::Download => OverwritePending::DownloadPlan {
                            plan,
                            conflict_indices,
                            local_dirs,
                        },
                        CheckpointKind::Upload => OverwritePending::UploadPlan {
                            plan,
                            conflict_indices,
                        },
                    };
                    // Asked when the user is free to answer, after any
                    // question already asked: see `open_waiting_prompt`.
                    self.waiting_overwrites.push_back(pending);
                    self.open_waiting_prompt();
                    if !self.waiting_overwrites.is_empty() {
                        self.push_log(
                            LogLevel::Info,
                            "a batch is waiting to ask about overwriting; \
                             it asks once you're back at the file list"
                                .into(),
                        );
                    }
                }
            }
            AppEvent::WalkFailed {
                connection,
                error,
                kind,
            } => {
                if connection != self.connection {
                    return;
                }
                let label = kind.plural();
                self.push_log(
                    LogLevel::Error,
                    format!("preparing {label} failed: {error}"),
                );
            }
            AppEvent::ViewLoaded {
                viewer_id,
                name,
                kind,
                bytes,
            } => {
                let mut needs_redraw = false;
                // By id, not name: a fetch can outlive its viewer, and a
                // later one opened on a file of the same name — the local
                // twin of a remote file, say — must not take its bytes.
                if let Some(viewer) = self.viewer.as_mut()
                    && viewer.id == viewer_id
                {
                    viewer.kind = match kind {
                        // The listing's size was checked before the fetch;
                        // this checks what actually came. See `too_large`.
                        _ if let Some(reason) = preview::too_large(&kind, bytes.len() as u64) => {
                            ViewerKind::Unsupported(reason)
                        }
                        FileViewKind::Text => {
                            let text = if preview::is_nfo_file(&name) {
                                preview::decode_nfo(&bytes)
                            } else {
                                String::from_utf8_lossy(&bytes).into_owned()
                            };
                            let lines: Vec<String> =
                                text.lines().map(crate::error::sanitize_line).collect();
                            let tokens = super::viewer::tokenize_lines(&name, &lines);
                            // `lines` is dropped here: the tokens carry
                            // the same text, one Vec per line.
                            ViewerKind::Text { tokens, scroll: 0 }
                        }
                        FileViewKind::Image => {
                            // Only enter Image state if a graphics backend
                            // is available; otherwise show a useful
                            // explanation in the viewer.
                            let (proto, why) =
                                preview::detect_explained(self.config.terminal.image_preview);
                            if matches!(proto, preview::GraphicsProtocol::None)
                                || preview::backend_for(proto).is_none()
                            {
                                ViewerKind::Unsupported(match why {
                                    // A multiplexer: the terminal may well
                                    // draw images, and the fix is the config.
                                    Some(why) => format!("no image preview: {why}"),
                                    None => {
                                        let term = std::env::var("TERM")
                                            .unwrap_or_else(|_| "<unset>".into());
                                        format!(
                                            "no supported graphics protocol \
                                             (TERM={term}). \
                                             supported: kitty, sixel, iterm2"
                                        )
                                    }
                                })
                            } else {
                                needs_redraw = true;
                                ViewerKind::Image {
                                    bytes,
                                    render: Default::default(),
                                }
                            }
                        }
                        FileViewKind::Unsupported(reason) => ViewerKind::Unsupported(reason),
                    };
                }
                if needs_redraw {
                    self.image_needs_redraw = true;
                }
            }
            AppEvent::ViewFailed {
                viewer_id,
                name,
                error,
            } => {
                if let Some(viewer) = self.viewer.as_mut()
                    && viewer.id == viewer_id
                {
                    // Shown as is, not via the log, so sanitized here.
                    viewer.kind = ViewerKind::Unsupported(crate::error::sanitize(format!(
                        "read failed: {error}"
                    )));
                }
                self.push_log(LogLevel::Error, format!("view {name} failed: {error}"));
            }
            AppEvent::ImageRendered {
                viewer_id,
                area,
                result,
            } => self.image_rendered(viewer_id, area, result),
            AppEvent::Transfer { connection, event } => {
                // From a manager since disconnected: its job ids name this
                // connection's jobs.
                if connection == self.connection {
                    self.handle_transfer_event(event);
                }
            }
            AppEvent::HostKeyUnknown {
                subject,
                host,
                key_type,
                fingerprint,
                decision_tx,
            } => {
                // A prompt already up or waiting is replaced: the dropped
                // `PendingHostKey` answers its own oneshot with `Reject`, so
                // the connection it belonged to still unwinds. (The shared
                // `SessionTrust` makes concurrent prompts rare, but the state
                // machine shouldn't depend on that.)
                self.pending_host_key = Some(PendingHostKey {
                    subject,
                    host: host.clone(),
                    key_type,
                    fingerprint,
                    decision_tx: Some(decision_tx),
                    opened_at: std::time::Instant::now(),
                });
                if self.screen == Screen::ConfirmHostKey {
                    // Shown in place, keeping the screen to return to — the
                    // prompt itself must never become that, or it strands
                    // the user on it. Its keys wait as a new prompt's do.
                    self.prompt_ready_at =
                        Some(std::time::Instant::now() + super::PROMPT_ARMING_DELAY);
                } else {
                    self.open_waiting_prompt();
                    if self.screen != Screen::ConfirmHostKey {
                        self.push_log(
                            LogLevel::Warn,
                            format!(
                                "a {} prompt for {host} is waiting; it opens \
                                 once you're back at the file list",
                                match subject {
                                    TrustSubject::SshHostKey => "host-key",
                                    TrustSubject::FtpsCertificate => "certificate",
                                }
                            ),
                        );
                    }
                }
            }
            AppEvent::HostKeyChanged {
                host,
                lookup_host,
                lookup_port,
                stored_key_type,
                presented_key_type,
                fingerprint,
                trusted_once,
            } => {
                self.push_log(
                    LogLevel::Error,
                    format!(
                        "HOST KEY MISMATCH for {host}: stored {stored_key_type}, \
                         got {presented_key_type} — connection refused"
                    ),
                );
                self.host_key_changed_info = Some(HostKeyChangedInfo {
                    host,
                    lookup_host,
                    lookup_port,
                    stored_key_type,
                    presented_key_type,
                    fingerprint,
                    trusted_once,
                });
                // Ending the connect in progress, if it is one: the
                // `ConnectFailed` that follows finds no pending session and
                // does nothing, as it must, or it would switch to the
                // session list over this warning. So the connect's secrets
                // are dropped here, or the password typed for a server that
                // just failed to prove its identity stayed in memory.
                if self.pending_session.take().is_some() {
                    self.pending_password = None;
                    self.password_input.zeroize();
                    self.passphrase_input.zeroize();
                    self.passphrase_error = None;
                    self.passphrase_attempted = false;
                }
                // Raised by a transfer worker, it waits for the user to be
                // free, as the other prompts that arrive on their own do:
                // over a form, a `q` or Enter being typed dismissed it
                // unread, and dismissing it disconnects.
                self.open_waiting_prompt();
                if self.screen != Screen::HostKeyChanged {
                    self.push_log(
                        LogLevel::Warn,
                        "a host-key warning is waiting; it opens once you're back \
                         at the file list"
                            .into(),
                    );
                }
            }
            AppEvent::HostCertificateRejected { host } => {
                // No modal: unlike a changed key there is no recovery command
                // to print and nothing for the user to decide, so the log line
                // carrying the real reason is the whole remedy.
                self.push_log(
                    LogLevel::Error,
                    format!(
                        "HOST CERTIFICATE for {host}: blink cannot validate host \
                         certificates — connection refused"
                    ),
                );
            }
            AppEvent::UploadProbed { connection, probe } => {
                if connection == self.connection {
                    self.log_upload_probe(probe);
                }
            }
            AppEvent::RemotePartsRemoved { removed, failures } => {
                if removed > 0 {
                    self.push_log(
                        LogLevel::Info,
                        format!("removed {removed} partial upload(s) from the server"),
                    );
                }
                for failure in failures {
                    self.push_log(LogLevel::Warn, failure);
                }
            }
            AppEvent::LocalDirsFailed { failures } => {
                for failure in failures {
                    self.push_log(LogLevel::Warn, failure);
                }
            }
            AppEvent::HostKeyStoreProblem { message, refused } => {
                let level = if refused {
                    LogLevel::Error
                } else {
                    LogLevel::Warn
                };
                self.push_log(level, message);
            }
            AppEvent::HostKeyRevoked {
                host,
                key_type,
                fingerprint,
            } => {
                // No modal, as for a certificate: the revocation is the
                // user's own known_hosts line, so there is nothing to decide.
                self.push_log(
                    LogLevel::Error,
                    format!(
                        "REVOKED HOST KEY for {host}: {key_type} {fingerprint} is marked \
                         @revoked in known_hosts — connection refused"
                    ),
                );
            }
        }
    }

    pub(super) fn handle_transfer_event(&mut self, ev: TransferEvent) {
        match ev {
            TransferEvent::Started(j) => {
                let id = j.id;
                // Flip the in-memory state to `in_progress`; the actual disk
                // write is debounced. A crash before the next flush means the
                // job is re-queued on resume (its file-on-disk state still
                // says `pending`) — which is the same safe outcome as a
                // crash mid-transfer, just at a different moment.
                if let Some((kind, cp_idx)) = self.checkpoint_job_map.get(&id).copied()
                    && let Some(cp) = self.active_checkpoints.get_mut(&kind)
                {
                    cp.mark_in_progress(cp_idx);
                    if let Err(e) = cp.flush_if_due() {
                        tracing::warn!(id, cp_idx, "checkpoint in_progress flush failed: {e}");
                    }
                }
                // Say what the job actually is: every started job used to
                // announce itself as a download, including uploads and the
                // mkdirs a recursive upload plans.
                let msg = match j.direction {
                    Direction::Download => format!("downloading: {}", j.remote_path),
                    Direction::Upload => format!("uploading: {}", j.remote_path),
                    Direction::CreateDir => format!("creating directory: {}", j.remote_path),
                };
                self.push_log(LogLevel::Info, msg);
            }
            TransferEvent::Progress => {
                // Deliberately empty. Byte counts live in TransferManager and
                // the transfers pane reads them from `transfer_rows()` as it
                // renders; the only job this event has is waking the run loop
                // for that redraw. Bursts are collapsed upstream by
                // `event::drain_progress`, so keep this a no-op —
                // anything added here would run once per drained burst, not
                // once per update.
            }
            TransferEvent::Complete(j) => {
                let id = j.id;
                // Update in-memory state and either debounce-save (still more
                // work pending) or delete the file (every job is done).
                if let Some((kind, cp_idx)) = self.checkpoint_job_map.remove(&id) {
                    if let Some(cp) = self.active_checkpoints.get_mut(&kind) {
                        cp.mark_done(cp_idx);
                    }
                    // Writes the mark (debounced — one fsync per completed
                    // job would dominate a large batch; a missed mark only
                    // means that job re-runs on resume), and drops the
                    // checkpoint once this direction has nothing left to do
                    // so a later `r` doesn't resume a finished batch. A batch
                    // running the other way keeps its own checkpoint.
                    self.settle_checkpoint(kind, CheckpointFlush::Debounced);
                }
                // A directory creation has no byte count; "(0 B)" next to it
                // reads as a transfer that moved nothing.
                let msg = if j.direction == Direction::CreateDir {
                    format!("created: {}", j.remote_path)
                } else {
                    format!(
                        "complete: {} ({})",
                        j.remote_path,
                        format_bytes(j.bytes_total)
                    )
                };
                self.push_log(LogLevel::Success, msg);
                // Uploads land new files on the remote side; refresh the pane
                // so the user sees them — but only when one lands in the
                // directory shown or below it, where a new folder may have
                // appeared. Requests fold together while a listing is in
                // flight, so a batch costs a listing at a time, not one per
                // file. Skip for downloads — the local pane doesn't
                // auto-refresh on its own either.
                // Folder creation counts as landing too: a folder with
                // files appears as its first one lands, but an empty one, or
                // one whose files all failed, otherwise never did.
                if matches!(j.direction, Direction::Upload | Direction::CreateDir)
                    && lands_under(&j.remote_path, &self.remote.path)
                {
                    let path = self.remote.path.clone();
                    self.refresh_remote_pane(path);
                }
                if let Some(b) = self.job_batches.remove(&id) {
                    self.tally_batch(b, BatchOutcome::Done);
                }
                // A finished job leaves room in the queue for one waiting.
                self.queue_waiting_jobs();
            }
            TransferEvent::Failed { job: j, error } => {
                let id = j.id;
                // Evict the job from the checkpoint map regardless of the
                // failure reason.
                //
                // We do NOT mark the job `done` in the file — a failed job
                // should be re-queued on resume, not silently skipped.
                let failed_entry = self.checkpoint_job_map.remove(&id);

                // Failed jobs are left as `in_progress` in the checkpoint
                // file (the `Started` write already flipped them from
                // `pending`). On resume they will be re-queued, which is
                // safe: a partial download resumes only where its sidecar
                // proves it is this file's and starts over otherwise, and
                // mkdir is idempotent.
                //
                // The marks held back are written at once only when this was
                // the batch's last job, as no later mark would write them.
                // Written at every failure, the whole checkpoint each time
                // on this thread, a large batch whose every job fails (a
                // full disk) froze the interface. A mark lost to a kill only
                // means that job is redone.
                if let Some((kind, _)) = failed_entry {
                    let batch_over = !self.has_unfinished_jobs(kind);
                    if let Some(cp) = self.active_checkpoints.get_mut(&kind) {
                        let written = if batch_over {
                            cp.flush()
                        } else {
                            cp.flush_if_due()
                        };
                        if let Err(e) = written {
                            tracing::warn!(id, "checkpoint flush after failure failed: {e}");
                        }
                    }
                }

                self.push_log(
                    LogLevel::Error,
                    format!("failed: {}: {error}", j.remote_path),
                );
                if let Some(b) = self.job_batches.remove(&id) {
                    self.tally_batch(b, BatchOutcome::Failed);
                }
                // A finished job leaves room in the queue for one waiting.
                self.queue_waiting_jobs();
            }
            TransferEvent::Cancelled(j) => {
                // The cancel marked the entry cancelled and removed it from
                // the map itself; this is a guard for one that didn't.
                self.checkpoint_job_map.remove(&j.id);
                // No line per job: the cancel said so, once, and a batch
                // cancel's red `failed: …: cancelled` apiece buried its own
                // summary and read as a run of failures.
                if let Some(b) = self.job_batches.remove(&j.id) {
                    self.tally_batch(b, BatchOutcome::Cancelled);
                }
                self.queue_waiting_jobs();
            }
            TransferEvent::Paused => {
                self.push_log(LogLevel::Warn, "transfers paused".into());
            }
            TransferEvent::Resumed => {
                self.push_log(LogLevel::Info, "transfers resumed".into());
            }
        }
    }
}

impl App {
    /// Switch to `session`'s own theme, if it names one. Not saved as the
    /// default: [`App::disconnect`] goes back to that.
    fn apply_session_theme(&mut self, session: &crate::session::Session) {
        let Some(name) = session.theme.as_deref() else {
            return;
        };
        match crate::theme::Theme::load(name) {
            Ok(theme) => self.theme = theme,
            Err(e) => self.push_log(
                LogLevel::Warn,
                format!(
                    "session `{}` names theme `{name}`, which failed to load: {e}",
                    session.name
                ),
            ),
        }
    }

    /// Say what a folder's first probe found. Quiet for a folder that
    /// renames, as uploads always have; a folder that doesn't is worth
    /// knowing about, since an interrupted upload there leaves a truncated
    /// file, and so is a probe file left behind.
    fn log_upload_probe(&mut self, probe: crate::transfer::NewProbe) {
        let folder = crate::error::sanitize_line(&probe.folder);
        if probe.report.outcome == crate::transport::UploadProbe::RefusesRenames {
            self.push_log(
                LogLevel::Warn,
                format!(
                    "{folder} refuses renames: uploading there, and into its \
                     subfolders, straight to the final names (an interrupted \
                     upload leaves a truncated file)"
                ),
            );
        }
        if let Some(left) = probe.report.stranded {
            self.push_log(
                LogLevel::Warn,
                format!(
                    "couldn't remove the upload probe {} (the server refused the delete)",
                    crate::error::sanitize_line(&left)
                ),
            );
        }
    }
}

/// Whether `remote_path` is inside `dir` at any depth. A trailing separator
/// is added before comparing, so `/srvx/y` is not inside `/srv`.
fn lands_under(remote_path: &str, dir: &str) -> bool {
    let prefix = if dir.ends_with('/') {
        dir.to_string()
    } else {
        format!("{dir}/")
    };
    remote_path.starts_with(&prefix)
}

impl App {
    /// [`Self::report_unreadable_entries`] for the local pane, with its own
    /// memory of what was said: entries `read_dir` or `metadata` couldn't
    /// read, on a flaky network mount say, or removed mid-listing.
    fn report_unreadable_local(&mut self, path: &str, readable: usize, unreadable: usize) {
        if unreadable == 0 {
            self.local_unreadable_warned = None;
            return;
        }
        let key = (path.to_string(), readable, unreadable);
        if self.local_unreadable_warned.as_ref() == Some(&key) {
            return;
        }
        self.local_unreadable_warned = Some(key);
        let noun = if unreadable == 1 { "entry" } else { "entries" };
        self.push_log(
            LogLevel::Warn,
            format!("{unreadable} {noun} in {path} couldn't be read and aren't shown"),
        );
    }

    /// Tell the user when a listing of the shown directory could not read
    /// some of its entries, instead of leaving the pane short — or empty —
    /// with no reason. Said once per change: a directory is re-listed on
    /// every refresh, and an upload batch refreshes it repeatedly.
    fn report_unreadable_entries(&mut self, path: &str, readable: usize, unreadable: usize) {
        if unreadable == 0 {
            self.unreadable_warned = None;
            return;
        }
        let key = (path.to_string(), readable, unreadable);
        if self.unreadable_warned.as_ref() == Some(&key) {
            return;
        }
        self.unreadable_warned = Some(key);
        let message = if readable == 0 {
            format!(
                "none of the {unreadable} entries in {path} could be read: the server's \
                 listing format isn't supported"
            )
        } else {
            format!(
                "{unreadable} of {} entries in {path} couldn't be read: the server's \
                 listing format isn't supported",
                readable + unreadable
            )
        };
        self.push_log(LogLevel::Warn, message);
    }
}
