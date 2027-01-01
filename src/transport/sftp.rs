//! SFTP transport built on russh + russh-sftp.
//!
//! NOTE: russh and russh-sftp evolve their APIs across minor versions. The
//! shape below targets `russh` 0.66.x and `russh-sftp` 4.0.x. If a `cargo
//! build` reports method-not-found errors here, check the exact constructor /
//! method names against the version actually pulled in by `Cargo.lock`. The
//! trait interface in `transport::Transport` is stable; only this file should
//! need tweaking.
//!
//! Things that moved in the 0.49 → 0.60 jump, for whoever does the next one:
//! `Handler` uses native `async fn` instead of `#[async_trait]`; the
//! `authenticate_*` calls return `AuthResult` rather than `bool`;
//! `authenticate_publickey_with` takes an explicit `hash_alg`; agent
//! identities are `AgentIdentity` (key *or* certificate) rather than bare
//! `PublicKey`; and `PrivateKeyWithHashAlg::new` is infallible.
//!
//! And in the 0.60 → 0.63 jump: `check_server_key` receives a
//! `PublicKeyOrCertificate` rather than a `PublicKey`; the server-side
//! `channel_open_*` callbacks return `()` and take a `ChannelOpenHandle` that
//! must be accepted explicitly (dropping it rejects the channel); and russh
//! dropped its `internal-russh-forked-ssh-key` fork for upstream `ssh-key`.
//!
//! The 0.63 → 0.64 jump needed nothing here. It removed the
//! `legacy-ed25519-pkcs8-parser` feature, which blink never enabled, and
//! added host-key rotation (`hostkeys-00@openssh.com`) support that blink
//! does not use: `known_hosts` learns keys only through the prompt.
//!
//! The 0.64 → 0.65 jump touched only the test server: its
//! `auth_publickey` receives a `server::VerifiedPublicKey` rather than a
//! `&PublicKey`. On the client side `kex_done` now runs after
//! `check_server_key` on the first key exchange, and a signer that fails
//! (an agent declining to sign) no longer leaves the handle stuck. 0.65 also
//! added agent session binding (`Handle::agent_session_binding`), which
//! blink does not use.
//!
//! The 0.65 → 0.66 jump gated algorithms behind cargo features, so
//! `Cargo.toml` names russh's features one by one (with `ring` in place of
//! `aws-lc-rs`; see `ftps.rs`). Leaving out `key-encryption` drops the
//! `Unpad` error variant [`key_needs_passphrase`] reads.
//!
//! The russh-sftp 3 → 4 jump made file handles an opaque `SftpHandle` rather
//! than a `String`, so they are passed by reference. File names stay
//! `String` unless its `raw-string` feature is on, which blink does not
//! enable: a remote name that isn't UTF-8 can't be addressed (see
//! `docs/BACKLOG.md`).

use crate::transfer::MAX_QUEUED_JOBS;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::{FuturesUnordered, StreamExt};
use russh::client::{self, Handle, Handler};
use russh::keys::key::PrivateKeyWithHashAlg;
use russh::keys::ssh_key;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::rawsession::Limits;
use russh_sftp::client::{RawSftpSession, SftpSession};
use russh_sftp::protocol::{FileAttributes, FileType, OpenFlags, SftpHandle, StatusCode};
use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, oneshot};

use crate::error::{self, BlinkError, Result};
use crate::known_hosts::{self, KeyStatus, SessionTrust};
use crate::session::{AuthMethod, Protocol, Session};
use crate::transport::error_map::{map_sftp, map_sftp_io};
use crate::transport::{EntryKind, HostKeyDecision, ProgressUpdate, RemoteEntry, Transport};

// ---------------------------------------------------------------------------
// russh client handler
// ---------------------------------------------------------------------------

/// SSH client handler that enforces the known-hosts policy:
///
/// - If the host+key is in the known-hosts file → accept.
/// - If the host has a *different* key on file → hard reject (possible MITM).
/// - If the host is unknown → send a prompt event to the TUI and wait for the
///   user's decision on `decision_rx`.
struct KnownHostsHandler {
    /// Hostname used for known-hosts lookup. Stored as the user typed it;
    /// `known_hosts` does its own case-folding.
    host: String,
    /// Port the user connected to; combined with `host` to form the
    /// known-hosts lookup key (`host` for port 22, `[host]:port` otherwise).
    port: u16,
    /// Sends unknown-key info to the TUI so a confirmation modal can appear.
    event_tx: Option<mpsc::UnboundedSender<crate::tui::event::AppEvent>>,
    /// Keys the user accepted for this session without saving them. Shared
    /// with every other connection the session opens, so an accept-once is
    /// answered once rather than per worker. See [`SessionTrust`].
    trust: SessionTrust,
    /// Marks the time the prompt waits on the user, so the caller's connect
    /// deadline does not run meanwhile. See [`crate::transport::UserWait`].
    user_wait: crate::transport::UserWait,
}

impl KnownHostsHandler {
    /// Human-readable form of the host, used in TUI prompts and log lines.
    /// Matches the canonical known-hosts form for consistency.
    fn display_host(&self) -> String {
        if self.port == 22 {
            self.host.clone()
        } else {
            format!("[{}]:{}", self.host, self.port)
        }
    }
}

// russh 0.60 declares `Handler` with native `async fn` (RPITIT) rather than
// `#[async_trait]`, so this impl must not be wrapped in the macro.
impl Handler for KnownHostsHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        presented: &russh::keys::PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        // blink has no @cert-authority support: known_hosts stores a host
        // against a literal key, so there is nothing to validate a
        // certificate's CA signature, principals, or validity window against.
        // Pinning one by its key would look like verification while checking
        // none of that, so refuse — fail closed, as the known-hosts read error
        // below does. russh 0.60 could not surface a certificate to this
        // callback, so nothing that works today starts failing.
        let server_public_key = match presented {
            russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } => key,
            russh::keys::PublicKeyOrCertificate::Certificate(_) => {
                tracing::warn!(
                    host = %self.display_host(),
                    "server presented a host certificate — rejecting: \
                     blink does not support host certificates",
                );
                // Send the rejection event so the TUI states the real reason
                // rather than a generic connect failure. Everything here is
                // derived from fields already held, so the arm still returns
                // before any known_hosts read — the reject cannot depend on
                // the filesystem.
                let event = crate::tui::event::AppEvent::HostCertificateRejected {
                    host: self.display_host(),
                };
                if let Some(tx) = self.event_tx.take() {
                    let _ = tx.send(event);
                }
                return Ok(false);
            }
        };

        // Sanitize before any use: a server claiming a non-standard algorithm
        // name could inject ANSI sequences into the host-key modal and log.
        let key_type = error::sanitize(server_public_key.algorithm().as_str().to_string());
        // Fail closed, as the known-hosts read error below does.
        let Some(key_b64) = host_key_b64(server_public_key.to_bytes()) else {
            tracing::error!(
                host = %self.display_host(),
                "the server's host key could not be encoded — rejecting connection",
            );
            return Ok(false);
        };

        let fingerprint = error::sanitize(
            server_public_key
                .fingerprint(ssh_key::HashAlg::Sha256)
                .to_string(),
        );

        let display_host = self.display_host();

        // Not in the file, but the user may already have accepted a key for
        // this host this session. Every worker connection lands here, and
        // re-asking would pop a modal mid-transfer for each one. That key
        // vouches for the host as a stored one does, so another is changed.
        let (status, trusted_once) =
            match known_hosts::check(&self.host, self.port, &key_type, &key_b64) {
                Ok(KeyStatus::Unknown) => (
                    self.trust.check(&self.host, self.port, &key_type, &key_b64),
                    true,
                ),
                Ok(status) => (status, false),
                Err(e) => {
                    // Fail closed: if we cannot read the known-hosts file we
                    // cannot verify the host key, so reject the connection
                    // rather than prompting the user (which would be
                    // fail-open). And say why: logged only to `tracing`, it
                    // was a connect failure with no reason given.
                    tracing::error!(
                        host = %display_host,
                        "known_hosts read error — rejecting connection: {e}"
                    );
                    let event = crate::tui::event::AppEvent::HostKeyStoreProblem {
                        message: error::sanitize(format!(
                            "could not check {display_host}'s host key, so the \
                             connection was refused: {e}"
                        )),
                        refused: true,
                    };
                    if let Some(tx) = self.event_tx.take() {
                        let _ = tx.send(event);
                    }
                    return Ok(false);
                }
            };

        match status {
            KeyStatus::Trusted => return Ok(true),
            KeyStatus::Changed {
                stored_key_type, ..
            } => {
                tracing::warn!(
                    host = %display_host,
                    stored = %stored_key_type,
                    presented = %key_type,
                    trusted_once,
                    "host key mismatch — rejecting connection",
                );
                // Send the changed-key event so the TUI can surface a clear
                // error message rather than a generic connect failure.
                let event = crate::tui::event::AppEvent::HostKeyChanged {
                    host: display_host,
                    lookup_host: self.host.clone(),
                    lookup_port: self.port,
                    stored_key_type,
                    presented_key_type: key_type,
                    fingerprint,
                    trusted_once,
                };
                if let Some(tx) = self.event_tx.take() {
                    let _ = tx.send(event);
                }
                return Ok(false);
            }
            KeyStatus::Revoked => {
                tracing::warn!(
                    host = %display_host,
                    key_type = %key_type,
                    %fingerprint,
                    "host key is revoked in known_hosts — rejecting connection",
                );
                let event = crate::tui::event::AppEvent::HostKeyRevoked {
                    host: display_host,
                    key_type,
                    fingerprint,
                };
                if let Some(tx) = self.event_tx.take() {
                    let _ = tx.send(event);
                }
                return Ok(false);
            }
            KeyStatus::Unknown => {}
        }

        // Unknown key: send the details to the TUI and await the user's call.
        let (decision_tx, decision_rx) = oneshot::channel();

        let event = crate::tui::event::AppEvent::HostKeyUnknown {
            subject: crate::tui::event::TrustSubject::SshHostKey,
            host: display_host.clone(),
            key_type: key_type.clone(),
            fingerprint,
            decision_tx,
        };

        let tx = match self.event_tx.take() {
            Some(tx) => tx,
            None => return Ok(false),
        };
        if tx.send(event).is_err() {
            return Ok(false);
        }

        let decision =
            crate::transport::await_trust_decision(&display_host, decision_rx, &self.user_wait)
                .await;

        match decision {
            HostKeyDecision::AcceptAndSave => {
                match known_hosts::append(&self.host, self.port, &key_type, &key_b64) {
                    Ok(known_hosts::Saved::Added | known_hosts::Saved::AlreadyTrusted) => {
                        // Also trusted for the session: if the file becomes
                        // unreadable later, the workers still don't ask.
                        self.trust.trust(&self.host, self.port, &key_type, &key_b64);
                        Ok(true)
                    }
                    Ok(known_hosts::Saved::Conflict(_)) => {
                        // Another blink saved a different key for this host
                        // (or revoked this one) while the prompt was open.
                        // One of the two is suspect; don't pick for the user.
                        tracing::warn!(
                            host = %display_host,
                            "known_hosts changed while deciding — rejecting connection",
                        );
                        let _ = tx.send(crate::tui::event::AppEvent::HostKeyStoreProblem {
                            message: format!(
                                "while you were deciding, known_hosts got a different \
                                 entry for {display_host} (from another blink?), so the \
                                 connection was refused; connect again to check the key"
                            ),
                            refused: true,
                        });
                        Ok(false)
                    }
                    Err(e) => {
                        // Trusted for the session anyway, as the user chose,
                        // so the workers that follow don't each ask again —
                        // they used to, mid-transfer, once per worker.
                        self.trust.trust(&self.host, self.port, &key_type, &key_b64);
                        tracing::warn!("could not save host key: {e}");
                        let _ = tx.send(crate::tui::event::AppEvent::HostKeyStoreProblem {
                            message: error::sanitize(format!(
                                "accepted {display_host}'s host key for this session, \
                                 but could not save it: {e}"
                            )),
                            refused: false,
                        });
                        Ok(true)
                    }
                }
            }
            HostKeyDecision::AcceptOnce => {
                // Scope the decision to this session so the connections that
                // follow — one per transfer worker — don't ask again.
                self.trust.trust(&self.host, self.port, &key_type, &key_b64);
                Ok(true)
            }
            HostKeyDecision::Reject => Ok(false),
        }
    }
}

/// A host key's wire encoding in base64, as `known_hosts` stores it, or
/// `None` for a key that did not encode. Such a key has nothing to compare
/// or store, and standing the empty string in for it would let the user
/// trust a blob any other key that failed the same way matches.
fn host_key_b64<E>(wire: std::result::Result<Vec<u8>, E>) -> Option<String> {
    use base64::Engine as _;
    let wire = wire.ok().filter(|w| !w.is_empty())?;
    Some(base64::engine::general_purpose::STANDARD.encode(wire))
}

/// The host-key algorithms to offer, those of a type `known_hosts` already
/// holds for this host first.
///
/// The client's order decides which of its keys a server proves itself
/// with. Asking for a stored type first means a server with several keys
/// presents one blink can check, so `known_hosts::check` can treat any
/// other type as a changed key without rejecting honest servers. This is
/// OpenSSH's behaviour too. The rest of the default list follows in its own
/// order, so a host seen for the first time negotiates as before.
fn host_key_preference(stored_types: &[String]) -> Vec<ssh_key::Algorithm> {
    // Stored types are key types, as `PublicKey::algorithm` names them; the
    // three RSA signature algorithms all verify an `ssh-rsa` key.
    let key_type = |alg: &ssh_key::Algorithm| match alg {
        ssh_key::Algorithm::Rsa { .. } => "ssh-rsa".to_string(),
        other => other.as_str().to_string(),
    };
    let (mut known, rest): (Vec<_>, Vec<_>) = russh::Preferred::default()
        .key
        .iter()
        .cloned()
        .partition(|alg| stored_types.contains(&key_type(alg)));
    known.extend(rest);
    known
}

/// Hash algorithm to request for a public-key authentication attempt.
///
/// RSA keys must ask for `rsa-sha2-512` explicitly: OpenSSH 8.8+ (Sept 2021)
/// disables `ssh-rsa` (SHA-1) by default, so leaving this `None` silently
/// fails against modern servers. Other key types have no hash to choose
/// (Ed25519 in particular) and take `None`.
fn rsa_hash_alg(algorithm: &ssh_key::Algorithm) -> Option<ssh_key::HashAlg> {
    matches!(algorithm, ssh_key::Algorithm::Rsa { .. }).then_some(ssh_key::HashAlg::Sha512)
}

/// The methods a server listed as still worth trying, for a message:
/// `publickey, keyboard-interactive`, or `None` when it listed none.
fn method_list(methods: &russh::MethodSet) -> Option<String> {
    let names: Vec<&str> = methods.iter().map(<&str>::from).collect();
    (!names.is_empty()).then(|| names.join(", "))
}

/// Why a login with `method` failed, from what the server said: that it
/// wanted another step besides (`partial`), or which methods it would take.
/// It used to be "rejected by server" whatever happened, so a wrong
/// password, a server that only takes keys, and one that wants a key *and*
/// a password all read the same.
fn auth_failure(method: &str, remaining: &russh::MethodSet, partial: bool) -> BlinkError {
    let methods = method_list(remaining);
    BlinkError::auth(match (partial, methods) {
        (true, Some(m)) => format!(
            "the server accepted the {method} but wants another step as well ({m}); \
             blink logs in with one method only"
        ),
        (true, None) => format!(
            "the server accepted the {method} but wants another step as well; \
             blink logs in with one method only"
        ),
        (false, Some(m)) => format!("{method} rejected by server (it accepts: {m})"),
        (false, None) => format!("{method} rejected by server"),
    })
}

/// How many rounds of questions a keyboard-interactive login may take: a
/// server may send empty rounds before or after the password one.
const MAX_KBD_ROUNDS: usize = 8;

/// The answers to one keyboard-interactive round, given the password, as
/// OpenSSH answers PAM's usual single hidden "Password:" prompt.
///
/// A round with no prompts gets no answers. One hidden prompt gets the
/// password, but only once: asked again, the server is saying it was
/// wrong, and answering again would only spend the server's login attempts.
/// Anything else (a code, a second factor, a visible question) is a
/// question blink has no answer for, so it says what was asked.
fn kbd_answers(
    prompts: &[russh::client::Prompt],
    password: &str,
    answered: bool,
) -> Result<Vec<String>> {
    match prompts {
        [] => Ok(Vec::new()),
        // A copy blink can't wipe: russh takes the answers by value.
        [only] if !only.echo && !answered => Ok(vec![password.to_string()]),
        [only] if !only.echo => Err(BlinkError::auth(
            "keyboard-interactive rejected by server: it asked for the password again",
        )),
        _ => {
            let asked: Vec<String> = prompts
                .iter()
                .map(|p| error::sanitize(p.prompt.trim().to_string()))
                .collect();
            Err(BlinkError::auth(format!(
                "the server asks for more than a password ({}); blink can only answer \
                 a single password prompt",
                asked.join(" / ")
            )))
        }
    }
}

/// Log in with `password` by keyboard-interactive, for a server that takes
/// passwords only that way (PAM, with `PasswordAuthentication no`). See
/// [`kbd_answers`] for which questions get answered.
async fn keyboard_interactive<H: Handler>(
    handle: &mut Handle<H>,
    username: &str,
    password: &str,
) -> Result<()> {
    use russh::client::KeyboardInteractiveAuthResponse as R;
    let failed = |e: russh::Error| BlinkError::auth(format!("keyboard-interactive: {e}"));
    let mut reply = handle
        .authenticate_keyboard_interactive_start(username, None::<String>)
        .await
        .map_err(failed)?;
    let mut answered = false;
    for _ in 0..MAX_KBD_ROUNDS {
        match reply {
            R::Success => return Ok(()),
            R::Failure {
                remaining_methods,
                partial_success,
            } => {
                return Err(auth_failure(
                    "keyboard-interactive",
                    &remaining_methods,
                    partial_success,
                ));
            }
            R::InfoRequest { prompts, .. } => {
                let answers = kbd_answers(&prompts, password, answered)?;
                answered |= !answers.is_empty();
                reply = handle
                    .authenticate_keyboard_interactive_respond(answers)
                    .await
                    .map_err(failed)?;
            }
        }
    }
    Err(BlinkError::auth(
        "keyboard-interactive: the server kept asking questions",
    ))
}

/// What to suggest when the agent holds no keys.
#[cfg(windows)]
const AGENT_EMPTY_HINT: &str = "try `ssh-add` or load keys into Pageant";
#[cfg(not(windows))]
const AGENT_EMPTY_HINT: &str = "try `ssh-add`";

/// Offer every identity in the agent until the server accepts one.
///
/// Shared by every platform's agent, so a failure reads the same wherever
/// blink runs: the message says whether the agent was empty or every key
/// was refused, and carries the last error a key's attempt raised. Errors
/// come back as the message alone so a caller can add where the agent was
/// found. Generic over the stream rather than `Box<dyn AgentStream>` so
/// the compiler can check the `Send` bound on every path.
#[cfg(any(unix, windows))]
async fn try_agent_identities<H, S>(
    handle: &mut Handle<H>,
    username: &str,
    agent: &mut russh::keys::agent::client::AgentClient<S>,
) -> std::result::Result<(), String>
where
    H: Handler,
    S: russh::keys::agent::client::AgentStream
        + tokio::io::AsyncRead
        + tokio::io::AsyncWrite
        + Unpin
        + Send
        + 'static,
{
    let identities = agent
        .request_identities()
        .await
        .map_err(|e| format!("ssh-agent request_identities: {e}"))?;
    if identities.is_empty() {
        return Err(format!(
            "ssh-agent has no identities loaded ({AGENT_EMPTY_HINT})"
        ));
    }

    let mut last_err: Option<String> = None;
    let mut last_failure: Option<(russh::MethodSet, bool)> = None;
    for identity in identities {
        // russh 0.60 models agent identities as plain keys OR OpenSSH
        // certificates; `public_key` normalises both.
        let pubkey = identity.public_key().into_owned();
        let hash_alg = rsa_hash_alg(&pubkey.algorithm());
        match handle
            .authenticate_publickey_with(username, pubkey, hash_alg, agent)
            .await
        {
            Ok(russh::client::AuthResult::Success) => return Ok(()),
            Ok(russh::client::AuthResult::Failure {
                remaining_methods,
                partial_success,
            }) => last_failure = Some((remaining_methods, partial_success)),
            Err(e) => {
                tracing::debug!("ssh-agent identity rejected: {e}");
                last_err = Some(e.to_string());
            }
        }
        // A server that counts attempts (OpenSSH's MaxAuthTries) hangs up
        // once they run out; every later key would only fail the same way.
        if handle.is_closed() {
            break;
        }
    }
    if let Some((remaining, true)) = &last_failure {
        return Err(auth_failure("ssh-agent key", remaining, true).to_string());
    }
    let accepts = last_failure
        .as_ref()
        .and_then(|(remaining, _)| method_list(remaining))
        .map(|m| format!(" (the server accepts: {m})"))
        .unwrap_or_default();
    Err(format!(
        "ssh-agent: no identity accepted{accepts}{}",
        last_err
            .map(|e| format!(" (last error: {e})"))
            .unwrap_or_default()
    ))
}

pub struct SftpTransport {
    handle: Handle<KnownHostsHandler>,
    sftp: SftpSession,
    /// Bytes `sftp` has received from the server, counted to bound a
    /// listing. See [`CountedStream`].
    received: Arc<std::sync::atomic::AtomicU64>,
    /// Lazily-opened second SFTP channel used solely for pipelined byte
    /// transfers; all control ops stay on `sftp`. Opened on the first
    /// download/upload and reused for the connection's lifetime.
    transfer: Option<Transfer>,
    /// Where downloads' bytes come from, recorded in their resume sidecars.
    /// See [`super::origin_of`].
    origin: String,
    /// The session asked for `scp://`, which this transport serves; see
    /// `scp.rs`. Only changes what a refused SFTP subsystem says.
    scp: bool,
}

/// How long the server may take to answer the `sftp` subsystem request.
const SUBSYSTEM_REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Open a session channel and start the `sftp` subsystem on it, once the
/// server has said yes. `what` names the channel in errors.
///
/// russh's `request_subsystem` only sends the request, so a server without
/// SFTP (one offering only legacy SCP, say) used to surface as a failed or
/// timed-out SFTP `init` that said nothing of why. The answer is read here
/// instead; the server sends it before any data, so nothing is lost by
/// reading the channel before handing it over as a stream.
///
/// A connection found dead is `Disconnected`, so the dispatcher retries the
/// job on a fresh one: a pooled connection the server dropped while idle is
/// found out here when it has moved no file yet.
async fn open_sftp_channel(
    handle: &Handle<KnownHostsHandler>,
    what: &str,
    scp: bool,
) -> Result<russh::Channel<client::Msg>> {
    let mut channel = handle.channel_open_session().await.map_err(|e| {
        let msg = format!("open {what}: {e}");
        match e {
            // The server's answer, so it is there.
            russh::Error::ChannelOpenFailure(_) => BlinkError::transport(msg),
            _ => BlinkError::disconnected(msg),
        }
    })?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| BlinkError::disconnected(format!("request sftp: {e}")))?;
    let answer = tokio::time::timeout(SUBSYSTEM_REPLY_TIMEOUT, async {
        loop {
            match channel.wait().await {
                Some(russh::ChannelMsg::Success) => return Some(true),
                Some(
                    russh::ChannelMsg::Failure | russh::ChannelMsg::Close | russh::ChannelMsg::Eof,
                ) => return Some(false),
                // Ended with no answer at all: the connection went.
                None => return None,
                // Window adjustments and the like, before the answer.
                Some(_) => {}
            }
        }
    })
    .await;
    match answer {
        Ok(Some(true)) => Ok(channel),
        Ok(None) => Err(BlinkError::disconnected(format!(
            "open {what}: the connection closed before SFTP started"
        ))),
        Ok(Some(false)) => Err(BlinkError::connect(sftp_refused(scp))),
        Err(_) => Err(BlinkError::connect(format!(
            "the server didn't answer the SFTP request within {} s",
            SUBSYSTEM_REPLY_TIMEOUT.as_secs()
        ))),
    }
}

/// What a refused `sftp` subsystem means, for an `sftp://` or `scp://`
/// session.
fn sftp_refused(scp: bool) -> String {
    let refused = "the server refused SFTP (its sftp subsystem is off or missing)";
    if scp {
        format!(
            "{refused}; blink's scp:// runs over SFTP, as OpenSSH's scp has since 9.0, \
             and doesn't speak the legacy SCP protocol this server may offer instead"
        )
    } else {
        refused.to_string()
    }
}

/// A dedicated SFTP session for bulk transfers, plus the per-direction request
/// sizes negotiated with the server and which extensions it supports.
struct Transfer {
    raw: Arc<RawSftpSession>,
    read_chunk: usize,
    write_chunk: usize,
    fsync: bool,
    /// Server supports `posix-rename@openssh.com` (rename that atomically
    /// replaces an existing target). Used to finalize uploads.
    posix_rename: bool,
}

/// Maximum bytes per SFTP read/write request. Matches russh-sftp's own default
/// cap (255 KiB); a smaller negotiated server limit clamps it further.
const TRANSFER_CHUNK: usize = 261_120;

/// Number of SFTP read/write requests kept in flight at once. A single SFTP
/// stream without pipelining is RTT-bound — one request per network
/// round-trip — so throughput collapses on anything but a LAN. Overlapping N
/// requests makes single-stream transfers bandwidth-bound instead, the way
/// OpenSSH's own sftp client does.
const TRANSFER_CONCURRENCY: usize = 16;

/// Advertised SSH channel receive window. Must comfortably exceed
/// `TRANSFER_CHUNK * TRANSFER_CONCURRENCY` (~4 MiB) so pipelined downloads
/// aren't throttled by flow control before the requests can overlap. This is
/// an upper bound on in-flight data, not a preallocation.
const CHANNEL_WINDOW: u32 = 16 * 1024 * 1024;

/// SSH-layer keepalive interval. The russh session sends a global request
/// at this cadence; if the peer drops the connection or the network
/// silently dies, the next [`KEEPALIVE_MAX`] unanswered probes
/// (~`interval × max`) tear the session down with an error instead of
/// pinning the worker indefinitely.
///
/// Without this, only `connect+auth` had a deadline — a stalled `read_dir`
/// or `read` mid-walk would wait on the underlying TCP keepalive (often
/// many minutes on Linux) before erroring.
const KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
const KEEPALIVE_MAX: usize = 3;

/// How long a transfer may go without a reply before it counts as lost: a
/// minute, as FTP's data connection gets.
///
/// This measures silence, not how long one request takes. russh-sftp's own
/// per-request limit starts its clock when a request is sent, and the
/// pipeline keeps [`TRANSFER_CONCURRENCY`] of them queued. On a slow link a
/// request can wait in line longer than any fixed limit while data arrives
/// the whole time, so that limit is raised out of the way (see
/// [`transfer_request_timeout`]) and this one guards every call instead.
const SFTP_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// [`SFTP_IDLE_TIMEOUT`], except where a test has shortened it for its own
/// thread, as FTP's `op_timeout` does.
#[cfg(not(test))]
fn idle_timeout() -> std::time::Duration {
    SFTP_IDLE_TIMEOUT
}

#[cfg(test)]
thread_local! {
    static IDLE_TIMEOUT: std::cell::Cell<std::time::Duration> =
        const { std::cell::Cell::new(SFTP_IDLE_TIMEOUT) };
}

#[cfg(test)]
fn idle_timeout() -> std::time::Duration {
    IDLE_TIMEOUT.get()
}

/// The most a server may send in answer to one directory listing.
///
/// A listing is read until the server says it has ended, and nothing made
/// it say so: one that kept sending names grew the listing until memory
/// ran out, each reply well inside its deadline. Room for
/// [`MAX_QUEUED_JOBS`] entries, the most a walk takes from a tree, each
/// with the longest name a filesystem allows: an entry is its name, the
/// `ls -l` line that repeats it, and some 100 bytes of attributes and
/// columns around them. Real names are a tenth of that, so in practice
/// this is a folder of several hundred thousand entries.
const MAX_LISTING_BYTES: u64 = 64 * 1024 * 1024;

/// [`MAX_LISTING_BYTES`], except where a test has lowered it for its own
/// thread, as [`idle_timeout`] is.
#[cfg(not(test))]
fn listing_cap() -> u64 {
    MAX_LISTING_BYTES
}

#[cfg(test)]
thread_local! {
    static LISTING_CAP: std::cell::Cell<u64> = const { std::cell::Cell::new(MAX_LISTING_BYTES) };
}

#[cfg(test)]
fn listing_cap() -> u64 {
    LISTING_CAP.get()
}

/// A stream that counts the bytes read from it into `received`.
///
/// russh-sftp's `read_dir` collects a whole listing before returning any
/// of it, and its session can't be asked how much has arrived. Counting
/// under the session is what lets [`SftpTransport::read_dir_capped`] stop
/// a listing part way.
struct CountedStream<S> {
    inner: S,
    received: Arc<std::sync::atomic::AtomicU64>,
}

impl<S: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for CountedStream<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let read = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        let n = (buf.filled().len() - before) as u64;
        self.received
            .fetch_add(n, std::sync::atomic::Ordering::Relaxed);
        read
    }
}

impl<S: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for CountedStream<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// russh-sftp's per-request limit for the transfer session, in seconds.
///
/// A request waits behind at most [`TRANSFER_CONCURRENCY`] others, and each
/// of those finishes within [`idle_timeout`] of the one before or the
/// transfer has already failed. So a request still waiting after that many
/// idle periods is past anything a working connection does, and this limit
/// never decides a live transfer.
fn transfer_request_timeout() -> u64 {
    let periods = TRANSFER_CONCURRENCY as u32 + 1;
    (idle_timeout() * periods).as_secs().max(1)
}

/// Run one transfer request under [`idle_timeout`]. Silence past it reads as
/// a lost connection, since the transfer's state is then unknown: the
/// dispatcher closes the connection after a failed job rather than pooling
/// it.
async fn within_idle<T>(
    op: &str,
    path: &str,
    fut: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let idle = idle_timeout();
    tokio::time::timeout(idle, fut).await.unwrap_or_else(|_| {
        Err(BlinkError::disconnected(format!(
            "{op} {path}: no reply for {}s",
            idle.as_secs_f32(),
        )))
    })
}

/// Load the private key at `path`, with `passphrase` if one was given.
///
/// [`BlinkError::KeyNeedsPassphrase`] when the key is encrypted and either
/// no passphrase was given or the one given didn't decrypt it, so the TUI
/// asks (again); a load error otherwise.
fn load_key(path: &Path, passphrase: Option<&str>) -> Result<russh::keys::PrivateKey> {
    let load_error =
        |e: &dyn std::fmt::Display| BlinkError::auth(format!("load key {}: {e}", path.display()));
    // The file is the key itself when it has no passphrase, so the copy
    // read here is wiped when done with. What russh decodes from it is
    // russh's to look after.
    let text = zeroize::Zeroizing::new(std::fs::read_to_string(path).map_err(|e| load_error(&e))?);
    russh::keys::decode_secret_key(&text, passphrase).or_else(|e| {
        if key_needs_passphrase(&e, &text, passphrase.is_some()) {
            return Err(BlinkError::KeyNeedsPassphrase);
        }
        // Given a passphrase, russh decodes a plain PKCS#8 key as an
        // encrypted one and fails on its structure. A passphrase left over
        // for a key that doesn't need one (replaced since it was asked for)
        // must not stop it loading, so try once without.
        if passphrase.is_some()
            && let Ok(key) = russh::keys::decode_secret_key(&text, None)
        {
            return Ok(key);
        }
        // Of legacy PEM's ciphers russh knows only AES-128-CBC
        // (`decode_secret_key`, 0.66.2). It parses a key under any other as
        // a plain one, so no passphrase helps, and none is asked for.
        if let Some(cipher) = unsupported_pem_cipher(&text) {
            return Err(BlinkError::auth(format!(
                "load key {path}: blink can't read a legacy PEM key encrypted with \
                 {cipher}. `ssh-keygen -p -f {path}` rewrites it in the OpenSSH \
                 format, which loads, keeping a passphrase ({e})",
                path = path.display(),
            )));
        }
        // russh decrypts an encrypted legacy-PEM ECDSA key and then parses
        // it as RSA (`decode_pkcs5`, still so in 0.66.2), so it never loads,
        // and its error is about ASN.1 tags. Say what does work.
        if passphrase.is_some() && is_encrypted_pem_ec_key(&text) {
            return Err(BlinkError::auth(format!(
                "load key {path}: blink can't read an encrypted ECDSA key in the \
                 legacy PEM format (BEGIN EC PRIVATE KEY). `ssh-keygen -p -f {path}` \
                 rewrites it in the OpenSSH format, which loads, keeping a \
                 passphrase ({e})",
                path = path.display(),
            )));
        }
        Err(load_error(&e))
    })
}

/// The cipher of an encrypted legacy-PEM key, when it's one russh can't
/// decrypt: anything but AES-128-CBC. AES-256-CBC is a common choice with
/// `openssl genrsa -traditional`.
fn unsupported_pem_cipher(text: &str) -> Option<&str> {
    let mut lines = text.trim_start().lines();
    if !matches!(
        lines.next(),
        Some("-----BEGIN RSA PRIVATE KEY-----" | "-----BEGIN EC PRIVATE KEY-----")
    ) {
        return None;
    }
    let (cipher, _iv) = lines
        .find_map(|l| l.strip_prefix("DEK-Info: "))?
        .split_once(',')?;
    (cipher != "AES-128-CBC").then_some(cipher)
}

/// Whether `text` is an ECDSA key in the legacy PEM format, encrypted.
fn is_encrypted_pem_ec_key(text: &str) -> bool {
    let mut lines = text.trim_start().lines();
    // `lines` takes a CRLF ending off too.
    lines.next() == Some("-----BEGIN EC PRIVATE KEY-----")
        && lines.any(|l| l == "Proc-Type: 4,ENCRYPTED")
}

/// Whether `err`, from decoding the key `text`, means a passphrase is
/// missing or wrong.
///
/// By error variant rather than message text, which upstream can reword.
/// The variants, per format, as russh 0.66 reports them:
///
/// | format                  | no passphrase        | wrong passphrase            |
/// |-------------------------|----------------------|-----------------------------|
/// | OpenSSH                 | `KeyIsEncrypted`     | `SshKey(Crypto)`            |
/// | legacy PEM (`Proc-Type`)| `KeyIsEncrypted`     | `Unpad(_)`                  |
/// | PKCS#8 (`ENCRYPTED …`)  | a DER parse error    | `Pkcs8(EncryptedPrivateKey)`|
///
/// russh doesn't recognise an encrypted PKCS#8 key as encrypted, and parses
/// it as a plain one, so for that format the PEM label decides. The
/// wrong-passphrase variants count only when a passphrase was given: from
/// an unencrypted key they would mean corruption, not a missing secret.
/// `sftp_test_keys` holds one encrypted key per format to pin this table.
fn key_needs_passphrase(err: &russh::keys::Error, text: &str, passphrase_given: bool) -> bool {
    use russh::keys::Error as E;
    let pkcs8_encrypted = text
        .trim_start()
        .starts_with("-----BEGIN ENCRYPTED PRIVATE KEY-----");
    match err {
        E::KeyIsEncrypted => true,
        E::SshKey(ssh_key::Error::Crypto) | E::Unpad(_) => passphrase_given,
        E::Pkcs8(_) if pkcs8_encrypted => passphrase_given,
        _ => pkcs8_encrypted && !passphrase_given,
    }
}

impl SftpTransport {
    pub async fn connect(
        session: &Session,
        password: Option<&str>,
        app_event_tx: mpsc::UnboundedSender<crate::tui::event::AppEvent>,
        trust: SessionTrust,
        user_wait: crate::transport::UserWait,
    ) -> Result<Self> {
        let stored_types = known_hosts::stored_key_types(&session.host, session.port);
        let config = Arc::new(client::Config {
            keepalive_interval: Some(KEEPALIVE_INTERVAL),
            keepalive_max: KEEPALIVE_MAX,
            window_size: CHANNEL_WINDOW,
            preferred: russh::Preferred {
                key: host_key_preference(&stored_types).into(),
                ..russh::Preferred::default()
            },
            ..client::Config::default()
        });
        let addr = super::ftp_impl::host_port(&session.host, session.port);

        let handler = KnownHostsHandler {
            host: session.host.clone(),
            port: session.port,
            event_tx: Some(app_event_tx),
            trust,
            user_wait,
        };

        let mut handle = client::connect(config, (session.host.as_str(), session.port), handler)
            .await
            .map_err(|e| BlinkError::connect(format!("ssh connect to {addr}: {e}")))?;

        // ---- Authenticate ----
        let username = &session.username;
        match &session.auth {
            AuthMethod::Password => {
                let pw = password
                    .ok_or_else(|| BlinkError::auth("password required but none provided"))?;
                let result = handle
                    .authenticate_password(username, pw)
                    .await
                    .map_err(|e| BlinkError::auth(e.to_string()))?;
                match result {
                    client::AuthResult::Success => {}
                    // As OpenSSH does: a server taking passwords only
                    // through keyboard-interactive (PAM) gets it that way.
                    client::AuthResult::Failure {
                        remaining_methods,
                        partial_success: false,
                    } if remaining_methods.contains(&russh::MethodKind::KeyboardInteractive) => {
                        keyboard_interactive(&mut handle, username, pw).await?;
                    }
                    client::AuthResult::Failure {
                        remaining_methods,
                        partial_success,
                    } => {
                        return Err(auth_failure(
                            "password",
                            &remaining_methods,
                            partial_success,
                        ));
                    }
                }
            }
            AuthMethod::Key { path } => {
                let passphrase = password.filter(|p| !p.is_empty());
                let kp = load_key(path, passphrase)?;
                let hash_alg = rsa_hash_alg(&kp.algorithm());
                let kp = PrivateKeyWithHashAlg::new(Arc::new(kp), hash_alg);
                let result = handle
                    .authenticate_publickey(username, kp)
                    .await
                    .map_err(|e| BlinkError::auth(e.to_string()))?;
                if let client::AuthResult::Failure {
                    remaining_methods,
                    partial_success,
                } = result
                {
                    return Err(auth_failure("key", &remaining_methods, partial_success));
                }
            }
            AuthMethod::Agent => {
                #[cfg(unix)]
                {
                    let mut agent = russh::keys::agent::client::AgentClient::connect_env()
                        .await
                        .map_err(|e| BlinkError::auth(format!("ssh-agent connect: {e}")))?;
                    try_agent_identities(&mut handle, username, &mut agent)
                        .await
                        .map_err(BlinkError::auth)?;
                }
                #[cfg(windows)]
                {
                    use russh::keys::agent::client::AgentClient;

                    const OPENSSH_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";

                    match AgentClient::connect_named_pipe(OPENSSH_PIPE).await {
                        Ok(mut agent) => try_agent_identities(&mut handle, username, &mut agent)
                            .await
                            .map_err(BlinkError::auth)?,
                        Err(pipe_err) => {
                            // russh 0.60 made connect_pageant fallible;
                            // it previously returned the client directly.
                            let mut agent = AgentClient::connect_pageant().await.map_err(|e| {
                                BlinkError::auth(format!(
                                    "ssh-agent: no agent found (OpenSSH pipe error: \
                                     {pipe_err}; Pageant error: {e})"
                                ))
                            })?;
                            // Pageant answered, so the failure is its keys'.
                            // Name it, and why the OpenSSH agent wasn't used.
                            try_agent_identities(&mut handle, username, &mut agent)
                                .await
                                .map_err(|e| {
                                    BlinkError::auth(format!(
                                        "{e} (via Pageant; OpenSSH pipe error: {pipe_err})"
                                    ))
                                })?
                        }
                    }
                }
                #[cfg(not(any(unix, windows)))]
                {
                    return Err(BlinkError::auth(
                        "ssh-agent auth is not supported on this platform",
                    ));
                }
            }
        }

        // ---- Open SFTP subsystem ----
        let scp = session.protocol == Protocol::Scp;
        let channel = open_sftp_channel(&handle, "session", scp).await?;
        let received = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let sftp = SftpSession::new(CountedStream {
            inner: channel.into_stream(),
            received: Arc::clone(&received),
        })
        .await
        .map_err(|e| BlinkError::transport(format!("init sftp: {e}")))?;
        // The library's 10 s default gave folder operations (listing, stat,
        // rename, delete, preview) a sixth of what transfers and FTP get, so
        // a slow server read as a dropped connection. Set once the session
        // is up, so the default still bounds the handshake.
        sftp.set_timeout(idle_timeout().as_secs().max(1));

        Ok(Self {
            handle,
            sftp,
            received,
            transfer: None,
            origin: super::origin_of(session),
            scp,
        })
    }

    /// Open (once) and return the dedicated transfer session. A second SFTP
    /// channel is used so the high-level `sftp` session keeps serving control
    /// ops untouched, while bulk transfers drive `RawSftpSession` directly —
    /// the only way to issue the concurrent, pipelined reads/writes that make
    /// a single stream fast.
    async fn transfer_session(&mut self) -> Result<&Transfer> {
        if self.transfer.is_none() {
            let channel = open_sftp_channel(&self.handle, "transfer session", self.scp).await?;
            let mut raw = RawSftpSession::new(channel.into_stream());
            let version = raw.init().await.map_err(|e| map_sftp("init", "sftp", e))?;

            let fsync = version
                .extensions
                .get("fsync@openssh.com")
                .is_some_and(|v| v == "1");
            let posix_rename = version
                .extensions
                .get("posix-rename@openssh.com")
                .is_some_and(|v| v == "1");

            // Clamp our request size to whatever the server advertises so a
            // peer with tighter limits than the 255 KiB default doesn't reject
            // oversized reads/writes.
            let mut read_chunk = TRANSFER_CHUNK;
            let mut write_chunk = TRANSFER_CHUNK;
            if version
                .extensions
                .get("limits@openssh.com")
                .is_some_and(|v| v == "1")
                && let Ok(ext) = raw.limits().await
            {
                let limits = Limits::from(ext);
                if let Some(r) = limits.read_len {
                    read_chunk = read_chunk.min(r as usize);
                }
                if let Some(w) = limits.write_len {
                    write_chunk = write_chunk.min(w as usize);
                }
                raw.set_limits(limits);
            }
            // Only once the session is up: until then the default limit
            // bounds the handshake, which nothing else does.
            raw.set_timeout(transfer_request_timeout());

            self.transfer = Some(Transfer {
                raw: Arc::new(raw),
                read_chunk: read_chunk.max(1),
                write_chunk: write_chunk.max(1),
                fsync,
                posix_rename,
            });
        }
        Ok(self.transfer.as_ref().unwrap())
    }

    /// List `path`, giving up once the server has sent [`listing_cap`]
    /// bytes in answer.
    ///
    /// russh-sftp sends one `READDIR` at a time and is woken by each reply,
    /// so the count is looked at once a reply, and a listing is stopped
    /// within one reply (256 KiB at most) of the cap. Stopped, it leaves
    /// its directory handle open on the server until the connection
    /// closes: the handle is russh-sftp's, and can't be closed from here.
    async fn read_dir_capped(&self, path: &str) -> Result<russh_sftp::client::fs::ReadDir> {
        use std::sync::atomic::Ordering;
        let cap = listing_cap();
        let start = self.received.load(Ordering::Relaxed);
        let mut listing = std::pin::pin!(self.sftp.read_dir(path));
        std::future::poll_fn(|cx| {
            if self.received.load(Ordering::Relaxed) - start > cap {
                return std::task::Poll::Ready(Err(BlinkError::transport(format!(
                    "readdir {path}: the listing is too large — the server sent more \
                     than {} MiB of entries",
                    cap / (1024 * 1024),
                ))));
            }
            listing
                .as_mut()
                .poll(cx)
                .map_err(|e| map_sftp("readdir", path, e))
        })
        .await
    }

    /// `delete_dir` with the pending-work ceiling spelled out, so the guard
    /// can be exercised without standing up a tree of `MAX_QUEUED_JOBS`
    /// entries.
    async fn delete_dir_capped(
        &mut self,
        remote_path: &str,
        recursive: bool,
        limit: usize,
    ) -> Result<()> {
        if !recursive {
            return self
                .sftp
                .remove_dir(remote_path)
                .await
                .map_err(|e| map_sftp("rmdir", remote_path, e));
        }

        enum Op {
            Visit(String),
            Remove(String),
        }

        let mut stack = vec![Op::Visit(remote_path.to_string())];
        while let Some(op) = stack.pop() {
            // Same ceiling, and the same reason, as `walk_remote`: a server
            // is free to serve a tree deeper or wider than this process can
            // hold, and the stack is what grows with it. Checked after the
            // pop so the count is the work still outstanding, matching the
            // walk.
            if stack.len() > limit {
                return Err(BlinkError::transport(format!(
                    "recursive delete exceeded {limit} entries — \
                     narrow the target or remove it in smaller parts",
                )));
            }
            match op {
                Op::Visit(path) => {
                    // Only descend into what is a directory *now*, by lstat.
                    // The root's kind came from a listing the user may have
                    // read minutes ago, and a subdirectory's from its
                    // parent's listing; one swapped for a symlink since would
                    // be followed by READDIR, emptying wherever it points.
                    let attrs = self
                        .sftp
                        .symlink_metadata(&path)
                        .await
                        .map_err(|e| map_sftp("lstat", &path, e))?;
                    if entry_kind(&attrs) != EntryKind::Directory {
                        return Err(BlinkError::transport(format!(
                            "{path} is no longer a directory — not deleted",
                        )));
                    }
                    let entries = self.read_dir_capped(&path).await?;

                    stack.push(Op::Remove(path.clone()));

                    let mut to_recurse: Vec<Op> = Vec::new();
                    for e in entries {
                        let name = e.file_name();
                        if name == "." || name == ".." {
                            continue;
                        }
                        // A name that can't be joined (`..`, `.`) is a
                        // hostile or broken listing entry. Skip it; joining
                        // used to fall back to `path` itself, so this
                        // unlinked the directory being walked.
                        let Some(child) = super::join_remote(&path, &name) else {
                            tracing::warn!(
                                dir = %path,
                                "skipping unusable entry name in recursive delete",
                            );
                            continue;
                        };
                        // Only a real directory is recursed into. A symlink
                        // is a leaf and gets unlinked: recursing through one
                        // would walk outside the subtree the user asked to
                        // delete (and possibly outside the connection's
                        // chroot). Sockets and devices are leaves too.
                        if entry_kind(&e.metadata()) == EntryKind::Directory {
                            to_recurse.push(Op::Visit(child));
                        } else {
                            self.sftp
                                .remove_file(&child)
                                .await
                                .map_err(|err| map_sftp("remove", &child, err))?;
                        }
                    }
                    for op in to_recurse.into_iter().rev() {
                        stack.push(op);
                    }
                }
                Op::Remove(path) => {
                    self.sftp
                        .remove_dir(&path)
                        .await
                        .map_err(|e| map_sftp("rmdir", &path, e))?;
                }
            }
        }
        Ok(())
    }
}

/// Classify an SFTP entry by the whole `S_IFMT` field of its mode.
///
/// Not by `is_dir()` / `is_symlink()` / `is_regular()`: those test whether
/// the type code *contains* a flag's bits, and the codes overlap — a socket
/// or block device contains the directory bit, a symlink the regular-file bit.
/// `file_type()` compares the field for equality. Every site that turns
/// attributes into an [`EntryKind`] goes through here so they cannot drift
/// apart.
fn entry_kind(attrs: &FileAttributes) -> EntryKind {
    match attrs.file_type() {
        FileType::Dir => EntryKind::Directory,
        FileType::Symlink => EntryKind::Symlink,
        FileType::File => EntryKind::File,
        FileType::Other => EntryKind::Other,
    }
}

/// Bytes of a read reply that may be accepted, given how many are still
/// wanted.
///
/// A server must never return more than was asked for. If it does, its idea
/// of the request and ours disagree, and since `pipelined_download` writes
/// chunks in order, accepting the surplus shifts every later chunk and
/// corrupts the file. Refuse instead of guessing which end is wrong.
fn reply_within_request(reply_len: usize, requested: u32, label: &str) -> Result<u32> {
    if reply_len as u64 > u64::from(requested) {
        return Err(BlinkError::transport(format!(
            "{label}: server returned more data than requested \
             ({reply_len} bytes for a {requested}-byte read)"
        )));
    }
    Ok(reply_len as u32)
}

/// Read the byte range `[offset, offset + len)` fully into a `Vec`, looping to
/// absorb short reads (SFTP servers may return fewer bytes than requested).
/// A short reply is followed by a request for the rest; only an empty reply
/// or an `Eof` status marks end-of-file, so the returned `Vec` may be shorter
/// than `len` only at the end of the file. A reply longer than what was asked
/// for is refused — see [`reply_within_request`].
async fn read_full(
    raw: &RawSftpSession,
    handle: &SftpHandle,
    label: &str,
    offset: u64,
    len: u32,
) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(len as usize);
    let mut pos = offset;
    let mut remaining = len;
    while remaining > 0 {
        match raw.read(handle, pos, remaining).await {
            Ok(data) => {
                let n = reply_within_request(data.data.len(), remaining, label)?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&data.data);
                pos += u64::from(n);
                remaining -= n;
            }
            Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => break,
            Err(e) => return Err(map_sftp("read", label, e)),
        }
    }
    Ok(buf)
}

/// Yield `(offset, len)` request specs tiling `[start, end)` in `chunk`-sized
/// pieces. Lazy so a multi-GB file doesn't materialise a giant Vec.
fn chunk_offsets(start: u64, end: u64, chunk: usize) -> impl Iterator<Item = (u64, u32)> {
    let chunk = chunk.max(1) as u64;
    let mut off = start;
    std::iter::from_fn(move || {
        if off >= end {
            return None;
        }
        let len = chunk.min(end - off);
        let spec = (off, len as u32);
        off += len;
        Some(spec)
    })
}

/// Pipelined download: keep `concurrency` range reads in flight at once and
/// write their results to `local` in order. When the server reports a size we
/// tile the range and overlap the requests; otherwise we fall back to a
/// sequential read-until-EOF.
#[allow(clippy::too_many_arguments)]
async fn pipelined_download(
    raw: &Arc<RawSftpSession>,
    handle: &SftpHandle,
    label: &str,
    start: u64,
    size: Option<u64>,
    chunk: usize,
    concurrency: usize,
    local: &mut super::PartFile,
    total: u64,
    progress: &Option<mpsc::UnboundedSender<ProgressUpdate>>,
) -> Result<u64> {
    let mut done = start;

    if let Some(end) = size {
        let mut stream = futures::stream::iter(chunk_offsets(start, end, chunk))
            .map(|(off, len)| {
                let raw = Arc::clone(raw);
                let handle = handle.clone();
                let label = label.to_string();
                async move {
                    let data = read_full(&raw, &handle, &label, off, len).await?;
                    Ok::<_, BlinkError>((off, data))
                }
            })
            .buffered(concurrency);

        while let Some(chunk) =
            within_idle("read", label, async { Ok(stream.next().await) }).await?
        {
            let (off, data) = chunk?;
            if data.is_empty() {
                break;
            }
            // Chunks are appended, not written at their offsets, so each must
            // start where the last one ended. One that doesn't follows a
            // chunk that hit end of file early: appending it would put every
            // byte from here on at the wrong place in the file.
            if off != done {
                return Err(BlinkError::transport(format!(
                    "{label}: the server reported end of file at byte {done}, \
                     then sent data from byte {off}"
                )));
            }
            local
                .write_all(&data)
                .await
                .map_err(|e| BlinkError::transport(format!("{label}: write the partial: {e}")))?;
            done += data.len() as u64;
            if let Some(tx) = progress {
                let _ = tx.send(ProgressUpdate {
                    bytes_done: done,
                    bytes_total: total,
                });
            }
        }
        drop(stream);
    }

    // Drain anything past the reported size: a file that grew mid-transfer
    // would otherwise be silently truncated, and this is the whole transfer
    // when the size was unknown. Usually a single read that returns EOF.
    loop {
        let data = within_idle(
            "read",
            label,
            read_full(raw, handle, label, done, chunk as u32),
        )
        .await?;
        if data.is_empty() {
            break;
        }
        local
            .write_all(&data)
            .await
            .map_err(|e| BlinkError::transport(format!("{label}: write the partial: {e}")))?;
        done += data.len() as u64;
        if let Some(tx) = progress {
            let _ = tx.send(ProgressUpdate {
                bytes_done: done,
                bytes_total: total.max(done),
            });
        }
    }

    // The file shrank mid-transfer (a chunk read hit EOF before the size
    // reported at open). Fail rather than rename a short file onto the
    // final path as if the download had succeeded; the stale `.blink-part` is
    // detected and discarded on the next attempt.
    if let Some(end) = size
        && done < end
    {
        return Err(BlinkError::transport(format!(
            "{label}: remote file truncated during transfer \
                 (expected {end} bytes, got {done})"
        )));
    }
    Ok(done)
}

/// Fill `buf` from `src`, looping over short reads until full or EOF. Returns
/// the number of bytes read (`< buf.len()` only at EOF).
async fn read_local_full<R: tokio::io::AsyncRead + Unpin>(
    src: &mut R,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = src.read(&mut buf[filled..]).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

/// Move `part` onto `dest`, replacing `dest` if it exists.
///
/// Prefers the `posix-rename@openssh.com` extension, which replaces the
/// target atomically. Without it, SFTP v3 `RENAME` fails on an existing
/// target, so the fallback is: try the plain rename (covers the common
/// no-target case), and when it's refused, move the target aside (see
/// [`super::remote_aside_path`]), rename again, and remove the old file
/// only once that lands; if it doesn't, the old file is moved back. That
/// fallback has a non-atomic window, but it only ever exposes "old file
/// present" or "old file aside, complete new file at `part`" — never a
/// truncated file under the final name, and never neither file. Once the
/// old file starts to move, the rest runs whether or not the caller is
/// still there to wait for it (see [`replace_via_aside`]), and `dest` on
/// `origin` is recorded as being replaced until it has (see
/// [`super::Replaces`]).
async fn finalize_remote_rename(
    raw: &Arc<RawSftpSession>,
    origin: &str,
    posix_rename: bool,
    part: &str,
    dest: &str,
) -> Result<()> {
    if posix_rename {
        // Payload is two SSH strings (u32 BE length + bytes): oldpath, newpath.
        let mut data = Vec::with_capacity(8 + part.len() + dest.len());
        for s in [part, dest] {
            data.extend_from_slice(&(s.len() as u32).to_be_bytes());
            data.extend_from_slice(s.as_bytes());
        }
        use russh_sftp::protocol::Packet;
        let replaced = async {
            match raw.extended("posix-rename@openssh.com", data).await {
                Ok(Packet::Status(s)) if s.status_code == StatusCode::Ok => Ok(()),
                Ok(Packet::Status(s)) => Err(map_sftp("posix-rename", dest, SftpError::Status(s))),
                Ok(_) => Err(BlinkError::transport(format!(
                    "posix-rename {dest}: unexpected reply packet"
                ))),
                Err(e) => Err(map_sftp("posix-rename", dest, e)),
            }
        };
        return within_idle("posix-rename", dest, replaced).await;
    }

    let Err(refused) = rename_step(raw, dest, part, dest).await else {
        return Ok(());
    };
    // A dead connection won't recover by retrying.
    if matches!(refused, BlinkError::Disconnected(_)) {
        return Err(refused);
    }
    // Only a file in the way is moved. Nothing there means the rename
    // failed for another reason, and a folder is not this rename's to
    // replace: moved aside, it would stay there, since it can't be removed
    // as a file is.
    let in_the_way = tokio::time::timeout(idle_timeout(), raw.lstat(dest))
        .await
        .is_ok_and(|r| r.is_ok_and(|a| entry_kind(&a.attrs) != EntryKind::Directory));
    if !in_the_way {
        return Err(refused);
    }
    // In a task of its own, so that it runs to its end whatever becomes of
    // this one. Cancelling a transfer aborts its task; awaited here, an
    // abort between two steps dropped the rest with the old file moved
    // aside and nothing under its name, and nothing to say so. The task
    // holds the session, which keeps the connection up until it's done.
    //
    // Recorded as in flight from before the task starts until the task is
    // gone: the next upload to `dest` waits for that, and so does quitting.
    let in_flight = super::REPLACES.enter(origin, dest);
    in_flight.may_move_aside(dest)?;
    let replace = tokio::spawn(replace_via_aside(
        in_flight,
        Arc::clone(raw),
        part.to_string(),
        dest.to_string(),
        refused,
    ));
    match replace.await {
        Ok(replaced) => replaced,
        Err(e) => match e.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(e) => Err(BlinkError::transport(format!("rename {dest}: {e}"))),
        },
    }
}

/// One rename of [`finalize_remote_rename`]'s fallback, reported against
/// `dest` whichever names it moves between.
///
/// Each step has the deadline to itself. Under one for them all, a stall
/// part way dropped the rest with the old file moved aside, and the error
/// couldn't say so.
async fn rename_step(raw: &RawSftpSession, dest: &str, from: &str, to: &str) -> Result<()> {
    within_idle("rename", dest, async {
        raw.rename(from, to)
            .await
            .map(|_| ())
            .map_err(|e| map_sftp("rename", dest, e))
    })
    .await
}

/// Put `part` in the place of the file at `dest`, on a server whose rename
/// `refused` to: move the file aside, rename, and remove the old file, or
/// move it back if the rename fails again. See [`finalize_remote_rename`],
/// which runs this where a cancel can't stop it half way.
///
/// `_in_flight` is held to the end, however that comes.
async fn replace_via_aside(
    _in_flight: super::ReplaceInFlight,
    raw: Arc<RawSftpSession>,
    part: String,
    dest: String,
    refused: BlinkError,
) -> Result<()> {
    let (part, dest) = (part.as_str(), dest.as_str());
    let rename = async |from: &str, to: &str| rename_step(&raw, dest, from, to).await;
    let aside = super::remote_aside_path(dest);
    // A step that got no answer may still have been carried out.
    let maybe_aside = |e: BlinkError| {
        BlinkError::transport(format!(
            "{e}; the file it was replacing may now be at {aside}"
        ))
    };
    let mut moved = rename(dest, &aside).await;
    // The aside name is the same every time, so a file left under it (by a
    // stall, or a remove that failed) refused this move on every later
    // attempt, and the file could never be replaced again. `dest` is
    // there, so what's aside is an older copy of a file being replaced
    // anyway: clear it and move again.
    if matches!(&moved, Err(e) if !matches!(e, BlinkError::Disconnected(_)))
        && tokio::time::timeout(idle_timeout(), raw.lstat(&aside))
            .await
            .is_ok_and(|r| r.is_ok())
    {
        let cleared = within_idle("remove", &aside, async {
            raw.remove(&aside)
                .await
                .map(|_| ())
                .map_err(|e| map_sftp("remove", &aside, e))
        })
        .await;
        match cleared {
            Ok(()) => moved = rename(dest, &aside).await,
            Err(e @ BlinkError::Disconnected(_)) => return Err(e),
            // The name is one the user has never seen: say it.
            Err(e) => {
                return Err(BlinkError::transport(format!(
                    "{refused}; {aside}, left by an earlier upload, is in the way \
                     and can't be removed ({e})"
                )));
            }
        }
    }
    match moved {
        Ok(()) => {}
        Err(e @ BlinkError::Disconnected(_)) => return Err(maybe_aside(e)),
        Err(_) => return Err(refused),
    }
    let Err(failed) = rename(part, dest).await else {
        match tokio::time::timeout(idle_timeout(), raw.remove(&aside)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                tracing::warn!(path = %aside, error = %e, "could not remove the replaced file");
            }
            Err(_) => {
                tracing::warn!(path = %aside, "no reply to removing the replaced file");
            }
        }
        return Ok(());
    };
    // Tried after a stall too: requests are carried out in order, so if the
    // rename did land after all, this is refused and the new file stays.
    match rename(&aside, dest).await {
        Ok(()) => Err(failed),
        Err(BlinkError::Disconnected(_)) => Err(maybe_aside(failed)),
        Err(_) if matches!(failed, BlinkError::Disconnected(_)) => Err(maybe_aside(failed)),
        Err(_) => Err(BlinkError::transport(format!(
            "{failed}; the file it was replacing is now at {aside}"
        ))),
    }
}

/// Pipelined upload: read the local file in chunks and keep `concurrency`
/// writes in flight. Writes carry explicit offsets, so completion order is
/// irrelevant to correctness; progress reports cumulative acknowledged bytes.
/// Returns how many bytes were sent.
#[allow(clippy::too_many_arguments)]
async fn pipelined_upload(
    raw: &Arc<RawSftpSession>,
    handle: &SftpHandle,
    label: &str,
    local: &mut tokio::fs::File,
    chunk: usize,
    concurrency: usize,
    total: u64,
    progress: &Option<mpsc::UnboundedSender<ProgressUpdate>>,
) -> Result<u64> {
    let chunk = chunk.max(1);
    let mut inflight = FuturesUnordered::new();
    let mut offset = 0u64;
    let mut done = 0u64;
    let mut eof = false;

    while !eof || !inflight.is_empty() {
        while !eof && inflight.len() < concurrency {
            let mut buf = vec![0u8; chunk];
            let n = read_local_full(local, &mut buf)
                .await
                .map_err(|e| BlinkError::transport(format!("read the file to send: {e}")))?;
            if n == 0 {
                eof = true;
                break;
            }
            buf.truncate(n);
            let off = offset;
            offset += n as u64;
            let raw = Arc::clone(raw);
            let handle = handle.clone();
            let label = label.to_string();
            inflight.push(async move {
                raw.write(handle, off, buf)
                    .await
                    .map(|_| n as u64)
                    .map_err(|e| map_sftp("write", &label, e))
            });
        }

        if let Some(res) = within_idle("write", label, async { Ok(inflight.next().await) }).await? {
            done += res?;
            if let Some(tx) = progress {
                let _ = tx.send(ProgressUpdate {
                    bytes_done: done,
                    bytes_total: total,
                });
            }
        }
    }
    Ok(offset)
}

/// Check the server holds the `sent` bytes an upload wrote to `handle`, as
/// FTP's upload checks `SIZE`. A server that acknowledged a write it then
/// dropped would otherwise have its short file renamed into place as
/// complete. A server that can't say how big the file is can't be checked.
async fn check_stored(
    raw: &RawSftpSession,
    handle: &SftpHandle,
    label: &str,
    sent: u64,
) -> Result<()> {
    let stored = within_idle("fstat", label, async {
        raw.fstat(handle)
            .await
            .map_err(|e| map_sftp("fstat", label, e))
    })
    .await?
    .attrs
    .size;
    match stored {
        Some(stored) if stored != sent => Err(BlinkError::transport(format!(
            "{label}: sent {sent} bytes, but the server stored {stored}"
        ))),
        _ => Ok(()),
    }
}

/// The permission bits an upload onto `path` has to keep: those of the
/// regular file there now, if there is one.
///
/// By lstat, since the rename replaces what has the name: over a symlink
/// the upload becomes a new file, not the link's target. Only the `rwx`
/// bits: a write clears setuid and setgid, so writing the file in place,
/// as OpenSSH's `put` does, would not have kept them either.
async fn mode_to_keep(raw: &RawSftpSession, path: &str) -> Option<u32> {
    let attrs = tokio::time::timeout(idle_timeout(), raw.lstat(path))
        .await
        .ok()?
        .ok()?
        .attrs;
    (entry_kind(&attrs) == EntryKind::File).then_some(attrs.permissions? & 0o777)
}

#[async_trait]
impl Transport for SftpTransport {
    fn protocol(&self) -> Protocol {
        Protocol::Sftp
    }

    async fn list(&mut self, remote_path: &str) -> Result<super::Listing> {
        let entries = self.read_dir_capped(remote_path).await?;

        let mut out = Vec::new();
        for e in entries {
            // Keep the server's own bytes: `RemoteEntry::new` derives the
            // sanitized form for rendering, and every path blink builds from
            // this entry uses the raw name. Sanitizing here instead would
            // name a file that does not exist.
            let raw_name = e.file_name();
            if raw_name == "." || raw_name == ".." {
                continue;
            }
            let attrs = e.metadata();
            out.push(RemoteEntry::new(
                raw_name,
                entry_kind(&attrs),
                attrs.size.unwrap_or(0),
                attrs
                    .mtime
                    .and_then(|t| jiff::Timestamp::from_second(i64::from(t)).ok()),
                attrs.permissions,
            ));
        }
        // Structured replies: every entry is read.
        Ok(super::Listing::complete(out))
    }

    async fn download(
        &mut self,
        remote_path: &str,
        local_path: &Path,
        progress: Option<mpsc::UnboundedSender<ProgressUpdate>>,
    ) -> Result<()> {
        // Stream into the partial (`part_path`) and rename onto the final
        // path only on success. This keeps the user's existing file (if any) untouched
        // until the download is fully complete and fsynced, and isolates
        // partial bytes from a previous attempt under a recognisable suffix.
        let part = super::part_path(local_path);
        // Before anything looks at the partial: see `transport::lease_part`.
        let lease = super::lease_part(&part).await;
        let origin = self.origin.clone();

        let xfer = self.transfer_session().await?;
        let raw = Arc::clone(&xfer.raw);
        let read_chunk = xfer.read_chunk;

        let remote_handle = within_idle("open", remote_path, async {
            raw.open(remote_path, OpenFlags::READ, FileAttributes::default())
                .await
                .map_err(|e| map_sftp("open", remote_path, e))
        })
        .await?
        .handle;

        // Everything that can fail while the remote file is open runs in
        // here, so the handle is closed on every path out: a local error
        // (resolving the partial, creating the folder, opening the file)
        // used to return early and leave it open on the server.
        let result: Result<(super::PartFile, u64)> = async {
            let attrs = tokio::time::timeout(idle_timeout(), raw.fstat(&remote_handle))
                .await
                .ok()
                .and_then(|r| r.ok())
                .map(|a| a.attrs);
            let reported_size = attrs.as_ref().and_then(|a| a.size);
            let stamp = super::RemoteStamp {
                size: reported_size,
                mtime: attrs.as_ref().and_then(|a| a.mtime).map(u64::from),
            };

            let total = reported_size.unwrap_or(0);

            // Resume only a partial we can positively identify as this
            // file — see `transport::decide_resume`. Anything unproven (a
            // partial of a different remote file that shares this local
            // name, one from an older blink, or one whose file has since
            // been replaced) is discarded here so the create below starts
            // from a clean state.
            // A folder above the destination that another user replaced
            // with a symlink is refused before the partial is looked at:
            // resolving it reads the sidecar and may remove both, and
            // through such a link that would reach wherever it points.
            super::refuse_foreign_symlinks_above(local_path).await?;
            let offset = super::resume_offset(local_path, remote_path, stamp, &origin).await?;

            if let Some(parent) = local_path.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| BlinkError::local_io("create folder", parent, &e))?;
            }
            let mut local = super::open_part(&lease, &part, offset)
                .await
                .map_err(|e| BlinkError::local_io("open", &part, &e))?;
            // Record what these bytes are before writing any, so an
            // interrupt at any point leaves an identifiable partial rather
            // than an anonymous one that the next attempt has to throw away.
            super::write_part_meta(local_path, remote_path, stamp, &origin).await;

            let done = pipelined_download(
                &raw,
                &remote_handle,
                remote_path,
                offset,
                reported_size,
                read_chunk,
                TRANSFER_CONCURRENCY,
                &mut local,
                total,
                &progress,
            )
            .await?;
            Ok((local, done))
        }
        .await;
        let _ = tokio::time::timeout(idle_timeout(), raw.close(&remote_handle)).await;
        let (mut local, done) = result?;

        // Flush + fsync the partial so its bytes are durable, then atomically
        // rename onto the final path. Drop the handle first; renaming an
        // open file is fine on Unix but tokio's tempfile/rename pairing is
        // simpler when the source is closed.
        local
            .flush()
            .await
            .map_err(|e| BlinkError::local_io("write", &part, &e))?;
        local
            .sync_all()
            .await
            .map_err(|e| BlinkError::local_io("sync", &part, &e))?;
        let owner = local.owner();
        drop(local);
        super::finish_download(&lease, owner, &part, local_path, done).await?;
        Ok(())
    }

    async fn upload(
        &mut self,
        local_path: &Path,
        remote_path: &str,
        progress: Option<mpsc::UnboundedSender<ProgressUpdate>>,
    ) -> Result<()> {
        let (mut local, total) = super::open_upload_source(local_path).await?;

        let origin = self.origin.clone();
        let xfer = self.transfer_session().await?;
        let raw = Arc::clone(&xfer.raw);
        let write_chunk = xfer.write_chunk;
        let do_fsync = xfer.fsync;
        let posix_rename = xfer.posix_rename;

        // Before anything is asked about the destination or done to its
        // partial: an earlier upload's replace may still be moving both.
        // See `Replaces::wait_for`.
        super::REPLACES
            .wait_for(&origin, remote_path, idle_timeout())
            .await?;

        // Stream into the remote partial (`remote_part_path`) and rename
        // onto the final name only on success — the remote mirror of the download path. An
        // interrupted or failed upload must never leave a truncated file
        // under the destination name.
        let part = super::remote_part_path(remote_path);

        // The partial is a new file, which the server gives its default
        // mode, and it takes the destination's place: without this a file
        // kept private came back readable by everyone, and a script lost
        // its exec bit. A destination that isn't there yet has no mode to
        // keep, and gets the server's, as from OpenSSH's `put`.
        let keep_mode = mode_to_keep(&raw, remote_path).await;

        // The partial's name is predictable, and a server's open follows
        // symlinks, so in a folder other users can write to someone could
        // plant one there aimed at any file this account can write. So clear
        // the name, then create exclusively: `EXCLUDE` doesn't follow a link,
        // and fails if one is put back in between, rather than writing
        // through it. Removing a symlink removes the link, not its target.
        let _ = within_idle("remove", &part, async {
            raw.remove(&part)
                .await
                .map_err(|e| map_sftp("remove", &part, e))
        })
        .await;
        let remote_handle = within_idle("open", &part, async {
            raw.open(
                &part,
                OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                FileAttributes::default(),
            )
            .await
            .map_err(|e| map_sftp("open", &part, e))
        })
        .await?
        .handle;

        // Before any data, so the bytes of a private file are never under a
        // wider mode than the file they replace. Set on the handle rather
        // than asked for in the open, where the server's umask would trim
        // it. A server that won't still gets the upload it was asked for.
        if let Some(mode) = keep_mode {
            let attrs = FileAttributes {
                permissions: Some(mode),
                ..FileAttributes::empty()
            };
            let set = within_idle("chmod", &part, async {
                raw.fsetstat(&remote_handle, attrs)
                    .await
                    .map_err(|e| map_sftp("chmod", &part, e))
            })
            .await;
            if let Err(e) = set {
                tracing::warn!(
                    path = %remote_path,
                    mode = %format_args!("{mode:o}"),
                    error = %e,
                    "could not keep the replaced file's permissions",
                );
            }
        }

        let sent = pipelined_upload(
            &raw,
            &remote_handle,
            remote_path,
            &mut local,
            write_chunk,
            TRANSFER_CONCURRENCY,
            total,
            &progress,
        )
        .await;
        let mut result = match sent {
            Ok(sent) => check_stored(&raw, &remote_handle, remote_path, sent).await,
            Err(e) => Err(e),
        };

        // Durably flush before closing, but only when the server advertised
        // fsync support — otherwise the extended request is just rejected.
        //
        // What the fsync and the close answer is part of the upload: storage
        // that is full, over quota or failing may say so only here, having
        // acknowledged every write. Their answers used to be dropped, and
        // the file was then renamed over the good one it replaces. No answer
        // is no word that the file is stored, so that fails it too.
        if result.is_ok() && do_fsync {
            result = within_idle("fsync", remote_path, async {
                raw.fsync(&remote_handle)
                    .await
                    .map(|_| ())
                    .map_err(|e| map_sftp("fsync", remote_path, e))
            })
            .await;
        }
        let closed = within_idle("close", remote_path, async {
            raw.close(&remote_handle)
                .await
                .map(|_| ())
                .map_err(|e| map_sftp("close", remote_path, e))
        })
        .await;
        // After an earlier failure the close has nothing to add.
        let result = result.and(closed);

        match result {
            Ok(()) => finalize_remote_rename(&raw, &origin, posix_rename, &part, remote_path).await,
            Err(e) => {
                // Uploads don't resume, so a partial has no future value —
                // remove it best-effort so failed uploads don't litter the
                // server. (Pointless on Disconnected, harmless to try.)
                let _ = tokio::time::timeout(idle_timeout(), raw.remove(&part)).await;
                Err(e)
            }
        }
    }

    /// SFTP always uploads by rename: its servers allow one wherever they
    /// allow the upload, and `upload_mode` is an FTP setting.
    async fn upload_direct(
        &mut self,
        _local_path: &Path,
        remote_path: &str,
        _progress: Option<mpsc::UnboundedSender<ProgressUpdate>>,
    ) -> Result<()> {
        Err(BlinkError::transport(format!(
            "upload {remote_path}: direct uploads are for FTP and FTPS only"
        )))
    }

    async fn probe_upload_folder(&mut self, _dir: &str) -> Result<super::ProbeReport> {
        Ok(super::ProbeReport {
            outcome: super::UploadProbe::Renames,
            stranded: None,
        })
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        // The mapper takes a single `path` for its message; combine
        // from→to so the user can see both endpoints. NotFound /
        // PermissionDenied classification still applies — usually
        // against the source path.
        let label = format!("{from} -> {to}");
        self.sftp
            .rename(from, to)
            .await
            .map_err(|e| map_sftp("rename", &label, e))
    }

    async fn rename_over(&mut self, from: &str, to: &str) -> Result<()> {
        // Without `posix-rename`, the rename below moves `to` aside to make
        // room, and back if it then fails. Asking first spares a source
        // that has gone since the listing that round trip. By lstat: the
        // source is renamed as itself, so a symlink whose target is gone
        // is still there to rename.
        if let Err(e) = self.sftp.symlink_metadata(from).await {
            return Err(match map_sftp("lstat", from, e) {
                BlinkError::NotFound(_) => BlinkError::not_found(format!("rename {from}")),
                other => other,
            });
        }
        let xfer = self.transfer_session().await?;
        let (raw, posix_rename) = (Arc::clone(&xfer.raw), xfer.posix_rename);
        finalize_remote_rename(&raw, &self.origin, posix_rename, from, to).await
    }

    async fn delete_file(&mut self, remote_path: &str) -> Result<()> {
        self.sftp
            .remove_file(remote_path)
            .await
            .map_err(|e| map_sftp("remove", remote_path, e))
    }

    async fn delete_dir(&mut self, remote_path: &str, recursive: bool) -> Result<()> {
        self.delete_dir_capped(remote_path, recursive, MAX_QUEUED_JOBS)
            .await
    }
    async fn mkdir(&mut self, remote_path: &str) -> Result<()> {
        if let Ok(Some(existing)) = self.metadata(remote_path).await {
            if existing.is_dir() {
                return Ok(());
            }
            return Err(BlinkError::transport(format!(
                "mkdir {remote_path}: path exists and is not a directory"
            )));
        }
        self.sftp
            .create_dir(remote_path)
            .await
            .map_err(|e| map_sftp("mkdir", remote_path, e))
    }

    async fn metadata(&mut self, remote_path: &str) -> Result<Option<RemoteEntry>> {
        // `Ok(None)` means "this path does not exist on the server" — only
        // a NotFound classification maps there. Everything else (permission
        // denied, connection dropped, unexpected packet) is a real failure
        // that has to propagate; collapsing it to "not found" was masking
        // mid-walk connection drops as "the file disappeared", which was
        // both wrong and confusing in the TUI log.
        let attrs = match self.sftp.metadata(remote_path).await {
            Ok(a) => a,
            Err(e) => match map_sftp("metadata", remote_path, e) {
                BlinkError::NotFound(_) => return Ok(None),
                err => return Err(err),
            },
        };
        let kind = entry_kind(&attrs);
        let raw_name = super::remote_name(remote_path).to_string();
        Ok(Some(RemoteEntry::new(
            raw_name,
            kind,
            attrs.size.unwrap_or(0),
            attrs
                .mtime
                .and_then(|t| jiff::Timestamp::from_second(i64::from(t)).ok()),
            attrs.permissions,
        )))
    }

    async fn read_to_bytes(&mut self, remote_path: &str, limit: u64) -> Result<Bytes> {
        let remote = self
            .sftp
            .open_with_flags(remote_path, OpenFlags::READ)
            .await
            .map_err(|e| map_sftp("open", remote_path, e))?;
        let mut buf = Vec::new();
        remote
            .take(limit.saturating_add(1))
            .read_to_end(&mut buf)
            .await
            .map_err(|e| map_sftp_io("read", remote_path, e))?;
        if buf.len() as u64 > limit {
            return Err(BlinkError::transport(format!(
                "read {remote_path}: file exceeds preview size limit"
            )));
        }
        Ok(Bytes::from(buf))
    }

    async fn close(&mut self) -> Result<()> {
        let _ = self
            .handle
            .disconnect(russh::Disconnect::ByApplication, "bye", "")
            .await;
        Ok(())
    }
}

#[cfg(test)]
mod host_key_encoding_tests {
    use super::host_key_b64;

    #[test]
    fn a_key_is_encoded_as_known_hosts_stores_it() {
        assert_eq!(
            host_key_b64(Ok::<_, ()>(b"abc".to_vec())).as_deref(),
            Some("YWJj")
        );
    }

    /// A key that would not encode used to become the empty string, which
    /// the user could then be asked to trust, and which every other key
    /// that failed the same way would match.
    #[test]
    fn a_key_that_fails_to_encode_has_no_blob() {
        assert_eq!(host_key_b64(Err::<Vec<u8>, _>("no")), None);
    }

    #[test]
    fn an_empty_encoding_has_no_blob() {
        assert_eq!(host_key_b64(Ok::<_, ()>(Vec::new())), None);
    }
}

#[cfg(test)]
mod key_passphrase_tests {
    use super::super::sftp_test_keys::*;
    use super::*;

    /// Write `key` to a file of its own and load it.
    fn load(key: &str, passphrase: Option<&str>) -> Result<russh::keys::PrivateKey> {
        let home = crate::paths::test_home();
        let path = home.path().join("id");
        std::fs::write(&path, key).unwrap();
        load_key(&path, passphrase)
    }

    const ENCRYPTED: [(&str, &str); 3] = [
        ("OpenSSH", ED25519_KEY_ENCRYPTED),
        ("legacy PEM", RSA_PEM_KEY_ENCRYPTED),
        ("PKCS#8", ECDSA_PKCS8_KEY_ENCRYPTED),
    ];

    #[test]
    fn an_encrypted_key_without_a_passphrase_asks_for_one() {
        for (format, key) in ENCRYPTED {
            assert!(
                matches!(load(key, None), Err(BlinkError::KeyNeedsPassphrase)),
                "{format}"
            );
        }
    }

    #[test]
    fn a_wrong_passphrase_asks_again() {
        for (format, key) in ENCRYPTED {
            assert!(
                matches!(
                    load(key, Some("wrong")),
                    Err(BlinkError::KeyNeedsPassphrase)
                ),
                "{format}"
            );
        }
    }

    #[test]
    fn the_right_passphrase_loads_the_key() {
        for (format, key) in ENCRYPTED {
            assert!(load(key, Some(TEST_PASSPHRASE)).is_ok(), "{format}");
        }
    }

    /// A plain key in every format, for the cases below.
    const PLAIN: [(&str, &str); 3] = [
        ("OpenSSH", ED25519_KEY),
        ("legacy PEM", RSA_PEM_KEY),
        ("PKCS#8", ECDSA_PKCS8_KEY),
    ];

    /// `key_needs_passphrase` reads the PEM label for PKCS#8 and falls back
    /// on a catch-all otherwise: a plain key in any format must load, and
    /// never be taken for one that needs a passphrase.
    #[test]
    fn a_plain_key_in_any_format_loads_without_a_passphrase() {
        for (format, key) in PLAIN {
            assert!(load(key, None).is_ok(), "{format}");
        }
    }

    /// The passphrase prompt can leave one behind for a key that turns out
    /// not to need it; it must not stop a plain key from loading.
    #[test]
    fn a_plain_key_loads_with_a_passphrase_given_anyway() {
        for (format, key) in PLAIN {
            let loaded = load(key, Some(TEST_PASSPHRASE));
            assert!(
                !matches!(loaded, Err(BlinkError::KeyNeedsPassphrase)),
                "{format}: {loaded:?}"
            );
            assert!(loaded.is_ok(), "{format}: {:?}", loaded.err());
        }
    }

    /// The encrypted PEM fixture was 1024-bit, below what current tools
    /// accept, so a library tightening its minimum would have failed the
    /// passphrase tests for an unrelated reason.
    #[test]
    fn the_rsa_fixtures_are_at_least_2048_bits() {
        for (name, key, passphrase) in [
            ("RSA_KEY", RSA_KEY, None),
            ("RSA_PEM_KEY", RSA_PEM_KEY, None),
            (
                "RSA_PEM_KEY_ENCRYPTED",
                RSA_PEM_KEY_ENCRYPTED,
                Some(TEST_PASSPHRASE),
            ),
        ] {
            let key = load(key, passphrase).unwrap();
            let rsa = key.key_data().rsa().expect("an RSA key");
            let bits = rsa.public().key_size();
            assert!(bits >= 2048, "{name} is {bits}-bit");
        }
    }

    /// russh can't load this one (see `load_key`). Without a passphrase,
    /// or with a wrong one, it asks, as for any encrypted key; with the
    /// right one the error says what to do instead of naming ASN.1 tags.
    #[test]
    fn an_encrypted_pem_ecdsa_key_names_the_conversion() {
        assert!(matches!(
            load(ECDSA_PEM_KEY_ENCRYPTED, None),
            Err(BlinkError::KeyNeedsPassphrase)
        ));
        assert!(matches!(
            load(ECDSA_PEM_KEY_ENCRYPTED, Some("wrong")),
            Err(BlinkError::KeyNeedsPassphrase)
        ));
        let err = load(ECDSA_PEM_KEY_ENCRYPTED, Some(TEST_PASSPHRASE))
            .unwrap_err()
            .to_string();
        assert!(err.contains("ssh-keygen -p -f "), "{err}");
        assert!(err.contains("legacy PEM format"), "{err}");
    }

    /// russh takes a legacy PEM key under another cipher for a plain one, so
    /// the error was about ASN.1 tags, and no passphrase was asked for. The
    /// header alone decides that, so the ciphertext needn't match it here.
    #[test]
    fn a_pem_key_under_another_cipher_names_the_conversion() {
        for key in [RSA_PEM_KEY_ENCRYPTED, ECDSA_PEM_KEY_ENCRYPTED] {
            let key = key.replace("AES-128-CBC", "AES-256-CBC");
            for passphrase in [None, Some(TEST_PASSPHRASE)] {
                let err = load(&key, passphrase).unwrap_err().to_string();
                assert!(err.contains("encrypted with AES-256-CBC"), "{err}");
                assert!(err.contains("ssh-keygen -p -f "), "{err}");
            }
        }
        for key in [RSA_PEM_KEY_ENCRYPTED, RSA_PEM_KEY, ED25519_KEY] {
            assert_eq!(unsupported_pem_cipher(key), None);
        }
    }

    /// Only that format gets the hint: a plain PEM RSA key that fails for
    /// another reason, and other keys, don't.
    #[test]
    fn only_encrypted_pem_ecdsa_keys_are_taken_for_that_format() {
        assert!(is_encrypted_pem_ec_key(ECDSA_PEM_KEY_ENCRYPTED));
        assert!(is_encrypted_pem_ec_key(
            &ECDSA_PEM_KEY_ENCRYPTED.replace('\n', "\r\n")
        ));
        for key in [
            RSA_PEM_KEY_ENCRYPTED,
            RSA_PEM_KEY,
            ECDSA_PKCS8_KEY_ENCRYPTED,
            ECDSA_KEY,
        ] {
            assert!(!is_encrypted_pem_ec_key(key));
        }
        let plain_ec = ECDSA_PEM_KEY_ENCRYPTED.replace("Proc-Type: 4,ENCRYPTED\n", "");
        assert!(!is_encrypted_pem_ec_key(&plain_ec));
        let err = load("-----BEGIN EC PRIVATE KEY-----\ngarbage\n", Some("x"))
            .unwrap_err()
            .to_string();
        assert!(!err.contains("ssh-keygen"), "{err}");
    }

    #[test]
    fn an_unreadable_key_is_a_load_error_not_a_passphrase_prompt() {
        for passphrase in [None, Some("anything")] {
            let err = load("not a key", passphrase).unwrap_err();
            assert!(
                !matches!(err, BlinkError::KeyNeedsPassphrase),
                "{passphrase:?}"
            );
        }
        assert!(load(ED25519_KEY, None).is_ok(), "a plain key needs nothing");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        chunk_offsets, host_key_preference, read_local_full, reply_within_request, rsa_hash_alg,
    };

    #[test]
    fn a_host_seen_before_is_asked_for_its_stored_key_types_first() {
        use super::ssh_key::{Algorithm, EcdsaCurve, HashAlg};

        let default = russh::Preferred::default().key.to_vec();
        assert_eq!(
            host_key_preference(&[]),
            default,
            "a new host: default order"
        );

        let pref = host_key_preference(&["ssh-rsa".to_string()]);
        assert_eq!(
            pref[..3],
            [
                Algorithm::Rsa {
                    hash: Some(HashAlg::Sha512)
                },
                Algorithm::Rsa {
                    hash: Some(HashAlg::Sha256)
                },
                Algorithm::Rsa { hash: None },
            ],
            "every RSA signature algorithm verifies a stored ssh-rsa key",
        );
        assert_eq!(
            pref[3],
            Algorithm::Ed25519,
            "the rest follow in default order"
        );
        assert_eq!(pref.len(), default.len(), "nothing is dropped");

        let pref =
            host_key_preference(&["ecdsa-sha2-nistp384".to_string(), "ssh-ed25519".to_string()]);
        assert_eq!(
            pref[..2],
            [
                Algorithm::Ed25519,
                Algorithm::Ecdsa {
                    curve: EcdsaCurve::NistP384
                },
            ],
            "stored types keep the default order among themselves",
        );
    }

    /// OpenSSH 8.8+ disabled `ssh-rsa` (SHA-1) by default in Sept 2021, so an
    /// RSA key that does not ask for `rsa-sha2-512` fails against any current
    /// server. The README lists that as an enforced property; nothing checked
    /// it until now.
    ///
    /// This pins the *request*, which is the part blink controls. What no test
    /// here can pin is the algorithm that ends up on the wire: russh does not
    /// pass the signature algorithm to a server's `auth_publickey` callback,
    /// and `ssh-key`'s verifier accepts a SHA-1 RSA signature, so the
    /// integration test would go green either way.
    #[test]
    fn rsa_keys_request_sha512_and_others_request_nothing() {
        use super::ssh_key::{Algorithm, EcdsaCurve, HashAlg};

        assert_eq!(
            rsa_hash_alg(&Algorithm::Rsa { hash: None }),
            Some(HashAlg::Sha512),
            "an RSA key must ask for rsa-sha2-512",
        );
        assert_eq!(
            rsa_hash_alg(&Algorithm::Rsa {
                hash: Some(HashAlg::Sha256)
            }),
            Some(HashAlg::Sha512),
            "the key's own hash must not lower the requested one",
        );
        assert_eq!(
            rsa_hash_alg(&Algorithm::Ed25519),
            None,
            "Ed25519 has no hash to choose",
        );
        assert_eq!(
            rsa_hash_alg(&Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP256
            }),
            None,
            "ECDSA carries its hash in the curve",
        );
    }

    // -- over-long read replies --------------------------------------------
    //
    // `read_full` appended whatever came back and decremented with
    // `saturating_sub`, so a reply longer than the request overran its chunk.
    // `pipelined_download` writes chunks in order, so that shifts every later
    // chunk — a corrupt file from a server we simply believed.

    #[test]
    fn a_reply_within_the_request_is_accepted() {
        assert_eq!(reply_within_request(100, 250, "/f").unwrap(), 100);
        assert_eq!(reply_within_request(250, 250, "/f").unwrap(), 250);
    }

    #[test]
    fn an_over_long_reply_is_refused() {
        let err = reply_within_request(300, 250, "/f").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("more data than requested"), "{msg}");
    }

    #[test]
    fn an_empty_reply_is_accepted_as_eof() {
        assert_eq!(reply_within_request(0, 250, "/f").unwrap(), 0);
    }

    #[test]
    fn chunk_offsets_splits_evenly() {
        let v: Vec<_> = chunk_offsets(0, 1000, 250).collect();
        assert_eq!(v, vec![(0, 250), (250, 250), (500, 250), (750, 250)]);
    }

    #[test]
    fn chunk_offsets_handles_remainder() {
        let v: Vec<_> = chunk_offsets(0, 900, 250).collect();
        assert_eq!(v, vec![(0, 250), (250, 250), (500, 250), (750, 150)]);
    }

    #[test]
    fn chunk_offsets_respects_resume_start() {
        let v: Vec<_> = chunk_offsets(300, 800, 250).collect();
        assert_eq!(v, vec![(300, 250), (550, 250)]);
    }

    #[test]
    fn chunk_offsets_empty_when_start_at_or_past_end() {
        assert!(chunk_offsets(500, 500, 250).next().is_none());
        assert!(chunk_offsets(600, 500, 250).next().is_none());
    }

    // The contiguity invariant: every byte of [0, end) is covered exactly once,
    // with no gaps or overlaps. A violation here corrupts a downloaded file.
    #[test]
    fn chunk_offsets_tile_contiguously() {
        let end = 1_000_003u64;
        let mut expected = 0u64;
        for (off, len) in chunk_offsets(0, end, 261_120) {
            assert_eq!(off, expected, "gap or overlap between chunks");
            assert!(len > 0);
            expected += len as u64;
        }
        assert_eq!(expected, end, "chunks must cover the whole range");
    }

    #[tokio::test]
    async fn read_local_full_fills_then_reports_eof() {
        let mut src = std::io::Cursor::new(vec![7u8; 1000]);
        let mut buf = vec![0u8; 400];

        assert_eq!(read_local_full(&mut src, &mut buf).await.unwrap(), 400);
        assert_eq!(read_local_full(&mut src, &mut buf).await.unwrap(), 400);
        assert_eq!(read_local_full(&mut src, &mut buf).await.unwrap(), 200);
        assert_eq!(read_local_full(&mut src, &mut buf).await.unwrap(), 0);
    }

    // `FileAttributes::is_dir()` and friends are bitwise subset tests, and the
    // `S_IFMT` type codes are not disjoint bit patterns: a socket (0o140000)
    // and a block device (0o060000) both contain the directory bit (0o040000),
    // and a symlink (0o120000) contains the regular-file bit. Classifying with
    // those predicates made sockets directories. Every type code is pinned
    // here, with permission bits set so they cannot be what decides it.
    #[test]
    fn entry_kind_compares_the_whole_file_type_field() {
        use super::entry_kind;
        use crate::transport::EntryKind;
        use russh_sftp::protocol::FileAttributes;

        let cases = [
            (0o010000, EntryKind::Other),     // fifo
            (0o020000, EntryKind::Other),     // character device
            (0o040000, EntryKind::Directory), // directory
            (0o060000, EntryKind::Other),     // block device
            (0o100000, EntryKind::File),      // regular file
            (0o120000, EntryKind::Symlink),   // symlink
            (0o140000, EntryKind::Other),     // socket
        ];
        for (ty, want) in cases {
            let attrs = FileAttributes {
                permissions: Some(ty | 0o7777),
                ..Default::default()
            };
            assert_eq!(entry_kind(&attrs), want, "type code {ty:o}");
        }
    }

    #[test]
    fn entry_kind_without_permissions_is_other() {
        use super::entry_kind;
        use crate::transport::EntryKind;
        use russh_sftp::protocol::FileAttributes;

        assert_eq!(entry_kind(&FileAttributes::default()), EntryKind::Other);
    }
}

/// End-to-end test of the real pipelined [`SftpTransport`] download/upload
/// paths against an in-process russh SSH server fronting a russh-sftp server.
/// No external SSH daemon is required. The server answers reads in short
/// slices to exercise `read_full`'s short-read re-request loop, and the test
/// files are larger than the in-flight window so ordered reassembly is
/// genuinely stressed.
#[cfg(test)]
mod integration {
    use std::collections::HashMap;
    use std::sync::Arc;

    use russh::server::{Auth, ChannelOpenHandle, Msg, Session as ServerSession};
    use russh::{Channel, ChannelId};
    use russh_sftp::protocol::{
        Attrs, Data, FileAttributes, Handle, OpenFlags, SftpHandle, Status, StatusCode, Version,
    };
    use tokio::sync::Mutex;

    use super::{MAX_QUEUED_JOBS, SftpTransport};
    use crate::session::{AuthMethod, Protocol, Session};
    use crate::transport::HostKeyDecision;
    use crate::transport::Transport;
    use crate::tui::event::AppEvent;

    /// The store key a handle names. The harness hands out paths (and
    /// `dir:`-prefixed paths) as handles, so the bytes are always UTF-8.
    fn store_key(handle: &SftpHandle) -> String {
        String::from_utf8(handle.as_bytes().to_vec()).expect("harness handles are UTF-8")
    }

    /// Path -> file contents, shared by every SFTP channel on the connection.
    type Store = Arc<Mutex<HashMap<String, Vec<u8>>>>;

    /// Rename the folder `from`, and everything under it, to `to`; false
    /// when there is no folder `from`.
    fn move_folder(store: &mut HashMap<String, Vec<u8>>, from: &str, to: &str) -> bool {
        let prefix = format!("{from}/");
        if !store.contains_key(&prefix) {
            return false;
        }
        let under: Vec<String> = store
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        for key in under {
            let data = store.remove(&key).unwrap();
            store.insert(format!("{to}/{}", &key[prefix.len()..]), data);
        }
        true
    }

    /// Cap on bytes returned per read reply. Smaller than the transfer chunk so
    /// each chunk needs several reads, exercising the short-read handling.
    const SHORT_READ: usize = 60_000;

    // ---- SSH server side ------------------------------------------------

    struct SshServer {
        channels: Arc<Mutex<HashMap<ChannelId, Channel<Msg>>>>,
        store: Store,
        /// Refuse every public key, as a server would whose
        /// `authorized_keys` holds none of the client's.
        reject_publickeys: bool,
        /// Refuse the `sftp` subsystem, as a server offering only legacy
        /// SCP does.
        refuse_sftp: bool,
        /// How a password login goes.
        login: Login,
    }

    /// How the test server treats a password login. The password it takes
    /// is `pw`.
    #[derive(Clone, Copy, Default, PartialEq, Eq)]
    enum Login {
        /// The `password` method, with any password.
        #[default]
        AnyPassword,
        /// Passwords only by keyboard-interactive, one hidden "Password:"
        /// prompt, as PAM does with `PasswordAuthentication no`. A wrong
        /// answer is asked again, as PAM does.
        KbdPassword,
        /// Keyboard-interactive asking for a password and a visible code.
        KbdPasswordAndCode,
        /// No passwords: only keys.
        KeysOnly,
        /// The password is right, but a key is wanted as well.
        PasswordThenKey,
    }

    /// Each keyboard-interactive answer the test server got, in order.
    fn kbd_answer_key(n: usize) -> String {
        format!("\0kbd-answer:{n}")
    }

    fn methods(kinds: &[russh::MethodKind]) -> Option<russh::MethodSet> {
        Some(russh::MethodSet::from(kinds))
    }

    // Native `async fn` in trait as of russh 0.60 — see the client Handler.
    impl russh::server::Handler for SshServer {
        type Error = russh::Error;

        async fn auth_password(&mut self, _u: &str, _p: &str) -> Result<Auth, Self::Error> {
            use russh::MethodKind as M;
            Ok(match self.login {
                Login::AnyPassword => Auth::Accept,
                Login::KbdPassword | Login::KbdPasswordAndCode => Auth::Reject {
                    proceed_with_methods: methods(&[M::PublicKey, M::KeyboardInteractive]),
                    partial_success: false,
                },
                Login::KeysOnly => Auth::Reject {
                    proceed_with_methods: methods(&[M::PublicKey]),
                    partial_success: false,
                },
                Login::PasswordThenKey => Auth::Reject {
                    proceed_with_methods: methods(&[M::PublicKey]),
                    partial_success: true,
                },
            })
        }

        async fn auth_keyboard_interactive<'a>(
            &'a mut self,
            _user: &str,
            _submethods: &str,
            response: Option<russh::server::Response<'a>>,
        ) -> Result<Auth, Self::Error> {
            let prompts: &'static [(std::borrow::Cow<'static, str>, bool)] = match self.login {
                Login::KbdPassword => &[(std::borrow::Cow::Borrowed("Password: "), false)],
                Login::KbdPasswordAndCode => &[
                    (std::borrow::Cow::Borrowed("Password: "), false),
                    (std::borrow::Cow::Borrowed("Verification code: "), true),
                ],
                _ => return Ok(Auth::reject()),
            };
            let ask = Auth::Partial {
                name: "".into(),
                instructions: "".into(),
                prompts: std::borrow::Cow::Borrowed(prompts),
            };
            let Some(response) = response else {
                return Ok(ask);
            };
            let answers: Vec<Vec<u8>> = response.map(|b| b.to_vec()).collect();
            let mut store = self.store.lock().await;
            for answer in &answers {
                let n = (0..)
                    .find(|n| !store.contains_key(&kbd_answer_key(*n)))
                    .unwrap();
                store.insert(kbd_answer_key(n), answer.clone());
            }
            Ok(
                if answers.first().map(Vec::as_slice) == Some(b"pw".as_slice()) {
                    Auth::Accept
                } else {
                    ask
                },
            )
        }

        /// Accept any key. russh verifies the client's signature against the
        /// offered public key *before* calling this, so reaching it at all
        /// means the signature checked out — which is the whole point of the
        /// key-auth tests: they prove the crypto backend verified an RSA or
        /// ECDSA signature, not merely that blink sent something.
        async fn auth_publickey(
            &mut self,
            _user: &str,
            _key: russh::server::VerifiedPublicKey<'_>,
        ) -> Result<Auth, Self::Error> {
            if self.reject_publickeys {
                return Ok(Auth::reject());
            }
            Ok(Auth::Accept)
        }

        // russh 0.63 replaced the `Ok(true)`/`Ok(false)` return with an
        // explicit accept/reject handle. Dropping the handle rejects the
        // channel, so `reply.accept()` is what keeps the SFTP subsystem
        // reachable — the old `Ok(true)` has no equivalent in the return type.
        async fn channel_open_session(
            &mut self,
            channel: Channel<Msg>,
            reply: ChannelOpenHandle,
            _session: &mut ServerSession,
        ) -> Result<(), Self::Error> {
            self.channels.lock().await.insert(channel.id(), channel);
            reply.accept().await;
            Ok(())
        }

        async fn subsystem_request(
            &mut self,
            id: ChannelId,
            name: &str,
            session: &mut ServerSession,
        ) -> Result<(), Self::Error> {
            if name == "sftp" && !self.refuse_sftp {
                let channel = self
                    .channels
                    .lock()
                    .await
                    .remove(&id)
                    .expect("channel was registered on open");
                session.channel_success(id)?;
                let sftp = SftpServer {
                    store: self.store.clone(),
                    listings: std::collections::HashMap::new(),
                };
                // Spawn instead of awaiting: blink opens a second channel for
                // the pipelined transfer session, and awaiting the sftp loop
                // here would block the SSH event loop from ever servicing it.
                tokio::spawn(russh_sftp::server::run(channel.into_stream(), sftp));
            } else {
                session.channel_failure(id)?;
            }
            Ok(())
        }
    }

    // ---- SFTP server side (minimal, in-memory) --------------------------

    struct SftpServer {
        store: Store,
        /// What each open directory handle has left to send. SFTP has no "no
        /// more entries" field: `readdir` is called repeatedly and signals
        /// the end by returning `Eof`, so the server has to remember how far
        /// it got. The listing is taken on the first `readdir` and handed out
        /// [`READDIR_BATCH`] entries at a time.
        listings: std::collections::HashMap<String, std::vec::IntoIter<(String, bool)>>,
    }

    /// Entries per `readdir` reply, as OpenSSH's server sends. One reply for
    /// a whole large directory would be one packet past the 256 KiB russh-sftp
    /// accepts since 3.0.1, which no real server sends.
    const READDIR_BATCH: usize = 100;

    /// POSIX mode bits for the two kinds this store can hold. `FileAttributes`
    /// derives `is_dir` from these, and `is_dir` is what the client's walk
    /// branches on.
    const MODE_DIR: u32 = 0o040_755;
    const MODE_FILE: u32 = 0o100_644;

    /// Immediate children of `dir` as (name, is_dir). A key ending in `/` is
    /// a directory, matching the FTP harness's convention.
    fn children_of(files: &HashMap<String, Vec<u8>>, dir: &str) -> Vec<(String, bool)> {
        let prefix = if dir.ends_with('/') {
            dir.to_string()
        } else {
            format!("{dir}/")
        };
        let mut out = Vec::new();
        for path in files.keys() {
            let Some(rest) = path.strip_prefix(&prefix) else {
                continue;
            };
            let trimmed = rest.trim_end_matches('/');
            if trimmed.is_empty() || trimmed.contains('/') {
                continue;
            }
            out.push((trimmed.to_string(), path.ends_with('/')));
        }
        out
    }

    /// Fault: reads of `path` at an offset in `[start, end)` report end of
    /// file, as a misbehaving server or a file rewritten mid-transfer can.
    /// Stored in the store under [`eof_gap_key`] as `start..end`.
    fn eof_gap_key(path: &str) -> String {
        format!("\0eof-gap:{path}")
    }

    fn in_eof_gap(files: &HashMap<String, Vec<u8>>, path: &str, offset: u64) -> bool {
        let Some(spec) = files.get(&eof_gap_key(path)) else {
            return false;
        };
        let spec = String::from_utf8_lossy(spec);
        let (start, end) = spec.split_once("..").unwrap();
        (start.parse().unwrap()..end.parse().unwrap()).contains(&offset)
    }

    /// Fault: every read and write reply waits this many milliseconds,
    /// stored as decimal text. The server answers one request at a time, so
    /// requests queued behind others wait for all of theirs: a slow link,
    /// as one connection of several sharing it sees. A huge value is a
    /// server that has stopped answering.
    const IO_DELAY_KEY: &str = "\0io-delay-ms";

    async fn io_delay(store: &Store) {
        let ms = store
            .lock()
            .await
            .get(IO_DELAY_KEY)
            .map(|v| String::from_utf8_lossy(v).parse::<u64>().unwrap());
        if let Some(ms) = ms {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        }
    }

    /// Marks `path` as a symlink. The path's own entries (a `path/`
    /// directory and what's under it) are what following the link finds;
    /// only `lstat` sees the mark.
    fn symlink_key(path: &str) -> String {
        format!("\0symlink:{path}")
    }

    /// Fault: `path` is a symlink to the path stored as its value, as one
    /// planted in a shared folder would be. Opening it for writing without
    /// `EXCLUDE` writes the target, as a real server's open follows links;
    /// `remove` takes away the link alone.
    fn link_key(path: &str) -> String {
        format!("\0link:{path}")
    }

    /// Fault: a link from [`link_key`] can't be removed, as another user's
    /// can't in a sticky folder such as `/tmp`.
    const STICKY_LINKS_KEY: &str = "\0sticky-links";

    /// Fault: acknowledge every write past the first, but store nothing,
    /// as a server that loses data would.
    const DROP_LATER_WRITES_KEY: &str = "\0drop-later-writes";

    /// Fault: an upload's partial is never renamed onto a free name; the
    /// request goes unanswered. With a file in the way it is refused as usual.
    const STALL_PART_RENAME_KEY: &str = "\0stall-part-rename";

    /// The permission bits of `path`, as octal text, once something has set
    /// them. A file without the key has the server's default,
    /// [`MODE_FILE`]. The key follows the file through a rename.
    fn mode_key(path: &str) -> String {
        format!("\0mode:{path}")
    }

    /// The permission bits of the file at `path`.
    fn mode_of(files: &HashMap<String, Vec<u8>>, path: &str) -> u32 {
        files
            .get(&mode_key(path))
            .map(|m| u32::from_str_radix(&String::from_utf8_lossy(m), 8).unwrap())
            .unwrap_or(MODE_FILE & 0o777)
    }

    /// Each write and each change of permissions the server carried out,
    /// one per line and in order, so a test can see which came first. Kept
    /// only by a store that has the key to start with.
    const OPS_LOG_KEY: &str = "\0ops-log";

    fn log_op(files: &mut HashMap<String, Vec<u8>>, line: String) {
        if let Some(log) = files.get_mut(OPS_LOG_KEY) {
            log.extend_from_slice(line.as_bytes());
            log.push(b'\n');
        }
    }

    /// Fault: changing a file's permissions is refused, as a server
    /// configured without `chmod` does.
    const REFUSE_SETSTAT_KEY: &str = "\0refuse-setstat";

    /// The server offers `fsync@openssh.com`, which it otherwise doesn't.
    const FSYNC_KEY: &str = "\0fsync";

    /// Fault: `fsync` reports a failure, as storage that finds it is full
    /// only when the data is flushed does. Implies [`FSYNC_KEY`].
    const FAIL_FSYNC_KEY: &str = "\0fail-fsync";

    /// Fault: closing an upload's partial reports a failure, as a
    /// filesystem that writes behind (NFS, a quota) does.
    const FAIL_PART_CLOSE_KEY: &str = "\0fail-part-close";

    /// Fault: closing an upload's partial goes unanswered.
    const STALL_PART_CLOSE_KEY: &str = "\0stall-part-close";

    /// Fault: `path` can't be removed.
    fn undeletable_key(path: &str) -> String {
        format!("\0undeletable:{path}")
    }

    /// Fault: a file is moved aside at once, but the reply waits this many
    /// milliseconds (decimal text), leaving a test time to act in between
    /// the steps of a replacement.
    const SLOW_ASIDE_REPLY_KEY: &str = "\0slow-aside-reply-ms";

    /// Fault: a listing never ends: every `readdir` is answered with
    /// another batch of names.
    const ENDLESS_LISTING_KEY: &str = "\0endless-listing";

    /// Present while a file handle on `path` is open: set by `open`, cleared
    /// by `close`, so a test can see a handle left open.
    fn open_handle_key(path: &str) -> String {
        format!("\0open:{path}")
    }

    fn ok_status(id: u32) -> Status {
        Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "Ok".to_string(),
            language_tag: "en-US".to_string(),
        }
    }

    impl russh_sftp::server::Handler for SftpServer {
        type Error = StatusCode;

        fn unimplemented(&self) -> StatusCode {
            StatusCode::OpUnsupported
        }

        async fn init(
            &mut self,
            _version: u32,
            _extensions: HashMap<String, String>,
        ) -> Result<Version, Self::Error> {
            let mut version = Version::new();
            let store = self.store.lock().await;
            if store.contains_key(FSYNC_KEY) || store.contains_key(FAIL_FSYNC_KEY) {
                version
                    .extensions
                    .insert("fsync@openssh.com".to_string(), "1".to_string());
            }
            Ok(version)
        }

        /// Only `fsync@openssh.com`, and only when it was advertised.
        async fn extended(
            &mut self,
            id: u32,
            request: String,
            _data: Vec<u8>,
        ) -> Result<russh_sftp::protocol::Packet, Self::Error> {
            let store = self.store.lock().await;
            if request != "fsync@openssh.com" {
                return Err(StatusCode::OpUnsupported);
            }
            if store.contains_key(FAIL_FSYNC_KEY) {
                return Err(StatusCode::Failure);
            }
            Ok(ok_status(id).into())
        }

        async fn setstat(
            &mut self,
            id: u32,
            path: String,
            attrs: FileAttributes,
        ) -> Result<Status, Self::Error> {
            self.fsetstat(id, path.into(), attrs).await
        }

        async fn fsetstat(
            &mut self,
            id: u32,
            handle: SftpHandle,
            attrs: FileAttributes,
        ) -> Result<Status, Self::Error> {
            let path = store_key(&handle);
            let mut store = self.store.lock().await;
            if store.contains_key(REFUSE_SETSTAT_KEY) {
                return Err(StatusCode::PermissionDenied);
            }
            if !store.contains_key(&path) {
                return Err(StatusCode::NoSuchFile);
            }
            if let Some(mode) = attrs.permissions {
                store.insert(mode_key(&path), format!("{mode:o}").into_bytes());
                log_op(&mut store, format!("chmod {mode:o} {path}"));
            }
            Ok(ok_status(id))
        }

        async fn open(
            &mut self,
            id: u32,
            filename: String,
            pflags: OpenFlags,
            _attrs: FileAttributes,
        ) -> Result<Handle, Self::Error> {
            let mut store = self.store.lock().await;
            let link = store
                .get(&link_key(&filename))
                .map(|t| String::from_utf8_lossy(t).into_owned());
            let mut filename = filename;
            if pflags.contains(OpenFlags::WRITE) {
                if pflags.contains(OpenFlags::EXCLUDE) {
                    // O_EXCL: anything there, a link included, refuses.
                    if store.contains_key(&filename) || link.is_some() {
                        return Err(StatusCode::Failure);
                    }
                } else if let Some(target) = link {
                    // Without it, the open follows the link.
                    filename = target;
                }
                // CREATE | TRUNCATE semantics for the upload path.
                store.insert(filename.clone(), Vec::new());
            } else if !store.contains_key(&filename) {
                return Err(StatusCode::NoSuchFile);
            }
            store.insert(open_handle_key(&filename), Vec::new());
            Ok(Handle {
                id,
                handle: filename.into(),
            })
        }

        async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
            let handle = store_key(&handle);
            let mut store = self.store.lock().await;
            store.remove(&open_handle_key(&handle));
            if handle.ends_with(".blink-part") {
                if store.contains_key(FAIL_PART_CLOSE_KEY) {
                    return Err(StatusCode::Failure);
                }
                if store.contains_key(STALL_PART_CLOSE_KEY) {
                    drop(store);
                    std::future::pending::<()>().await;
                    unreachable!();
                }
            }
            Ok(ok_status(id))
        }

        async fn read(
            &mut self,
            id: u32,
            handle: SftpHandle,
            offset: u64,
            len: u32,
        ) -> Result<Data, Self::Error> {
            let handle = store_key(&handle);
            io_delay(&self.store).await;
            let store = self.store.lock().await;
            let content = store.get(&handle).ok_or(StatusCode::NoSuchFile)?;
            let off = offset as usize;
            if off >= content.len() || in_eof_gap(&store, &handle, offset) {
                return Err(StatusCode::Eof);
            }
            // Deliberately short: forces the client to re-request the rest.
            let want = (len as usize).min(SHORT_READ);
            let end = (off + want).min(content.len());
            Ok(Data {
                id,
                data: content[off..end].to_vec(),
            })
        }

        async fn write(
            &mut self,
            id: u32,
            handle: SftpHandle,
            offset: u64,
            data: Vec<u8>,
        ) -> Result<Status, Self::Error> {
            let handle = store_key(&handle);
            io_delay(&self.store).await;
            let mut store = self.store.lock().await;
            if offset > 0 && store.contains_key(DROP_LATER_WRITES_KEY) {
                return Ok(ok_status(id));
            }
            log_op(&mut store, format!("write {handle}"));
            let content = store.get_mut(&handle).ok_or(StatusCode::NoSuchFile)?;
            let off = offset as usize;
            let end = off + data.len();
            if content.len() < end {
                content.resize(end, 0);
            }
            content[off..end].copy_from_slice(&data);
            Ok(ok_status(id))
        }

        async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, Self::Error> {
            let handle = store_key(&handle);
            let store = self.store.lock().await;
            let size = store.get(&handle).map(|c| c.len() as u64).unwrap_or(0);
            // A directory is stored under a key ending in `/`, but the client
            // asks about it without one.
            let is_dir = store.contains_key(&format!("{handle}/"));
            let mode = if is_dir {
                MODE_DIR
            } else {
                0o100_000 | mode_of(&store, &handle)
            };
            Ok(Attrs {
                id,
                attrs: FileAttributes {
                    size: Some(size),
                    permissions: Some(mode),
                    atime: Some(HARNESS_MTIME),
                    mtime: Some(HARNESS_MTIME),
                    ..Default::default()
                },
            })
        }

        async fn mkdir(
            &mut self,
            id: u32,
            path: String,
            _attrs: FileAttributes,
        ) -> Result<Status, Self::Error> {
            // A directory is a key ending in `/`. As a real server does,
            // refuse a name already taken, by a directory or by a file.
            let path = path.trim_end_matches('/').to_string();
            let mut store = self.store.lock().await;
            if store.contains_key(&path) || store.contains_key(&format!("{path}/")) {
                return Err(StatusCode::Failure);
            }
            store.insert(format!("{path}/"), Vec::new());
            Ok(ok_status(id))
        }

        async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
            let key = format!("{}/", path.trim_end_matches('/'));
            if !self.store.lock().await.contains_key(&key) {
                return Err(StatusCode::NoSuchFile);
            }
            // Namespaced so a directory handle cannot be mistaken for the
            // file handle of the same path, which `fstat` would size.
            let handle = format!("dir:{key}");
            self.listings.remove(&handle);
            Ok(Handle {
                id,
                handle: handle.into(),
            })
        }

        async fn readdir(
            &mut self,
            id: u32,
            handle: SftpHandle,
        ) -> Result<russh_sftp::protocol::Name, Self::Error> {
            let handle = store_key(&handle);
            if self.store.lock().await.contains_key(ENDLESS_LISTING_KEY) {
                let files = (0..READDIR_BATCH)
                    .map(|n| {
                        russh_sftp::protocol::File::new(
                            format!("file-{n}"),
                            FileAttributes {
                                size: Some(0),
                                permissions: Some(MODE_FILE),
                                ..Default::default()
                            },
                        )
                    })
                    .collect();
                return Ok(russh_sftp::protocol::Name { id, files });
            }
            if !self.listings.contains_key(&handle) {
                let Some(dir) = handle.strip_prefix("dir:") else {
                    return Err(StatusCode::Failure);
                };
                let children = children_of(&*self.store.lock().await, dir);
                self.listings.insert(handle.clone(), children.into_iter());
            }
            let remaining = self.listings.get_mut(&handle).expect("inserted above");
            let batch: Vec<_> = remaining.by_ref().take(READDIR_BATCH).collect();
            if batch.is_empty() {
                return Err(StatusCode::Eof);
            }
            let files = batch
                .into_iter()
                .map(|(name, is_dir)| {
                    russh_sftp::protocol::File::new(
                        name,
                        FileAttributes {
                            size: Some(0),
                            permissions: Some(if is_dir { MODE_DIR } else { MODE_FILE }),
                            ..Default::default()
                        },
                    )
                })
                .collect();
            Ok(russh_sftp::protocol::Name { id, files })
        }

        async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, Self::Error> {
            let key = format!("{}/", path.trim_end_matches('/'));
            let mut store = self.store.lock().await;
            if !store.contains_key(&key) {
                return Err(StatusCode::NoSuchFile);
            }
            // Real servers refuse to unlink a directory that still holds
            // entries; the walk's bottom-up order is only a contract if the
            // server would punish getting it wrong.
            if !children_of(&store, &key).is_empty() {
                return Err(StatusCode::Failure);
            }
            store.remove(&key);
            Ok(ok_status(id))
        }

        /// `stat` without following a symlink: a path marked with
        /// [`symlink_key`] is a link, whatever `stat` makes of it.
        async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
            if self.store.lock().await.contains_key(&symlink_key(&path)) {
                return Ok(Attrs {
                    id,
                    attrs: FileAttributes {
                        size: Some(0),
                        permissions: Some(0o120_777),
                        atime: Some(HARNESS_MTIME),
                        mtime: Some(HARNESS_MTIME),
                        ..Default::default()
                    },
                });
            }
            self.stat(id, path).await
        }

        async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
            // A path that is in the store neither as a file nor as a
            // directory does not exist, as a real server would say.
            {
                let store = self.store.lock().await;
                if !store.contains_key(&path) && !store.contains_key(&format!("{path}/")) {
                    return Err(StatusCode::NoSuchFile);
                }
            }
            self.fstat(id, path.into()).await
        }

        async fn rename(
            &mut self,
            id: u32,
            oldpath: String,
            newpath: String,
        ) -> Result<Status, Self::Error> {
            let mut store = self.store.lock().await;
            // SFTP v3 semantics: RENAME fails when the target exists, file
            // or folder. This deliberately exercises the client's
            // move-aside-then-rename fallback for upload finalization.
            if store.contains_key(&newpath)
                || store.contains_key(&format!("{newpath}/"))
                || store.contains_key(&symlink_key(&newpath))
            {
                return Err(StatusCode::Failure);
            }
            if store.contains_key(STALL_PART_RENAME_KEY) && oldpath.ends_with(".blink-part") {
                drop(store);
                std::future::pending::<()>().await;
                unreachable!();
            }
            // A symlink moves as the link, whatever it points at.
            if let Some(link) = store.remove(&symlink_key(&oldpath)) {
                store.insert(symlink_key(&newpath), link);
                return Ok(ok_status(id));
            }
            if move_folder(&mut store, &oldpath, &newpath) {
                return Ok(ok_status(id));
            }
            let Some(data) = store.remove(&oldpath) else {
                return Err(StatusCode::NoSuchFile);
            };
            match store.remove(&mode_key(&oldpath)) {
                Some(mode) => store.insert(mode_key(&newpath), mode),
                None => store.remove(&mode_key(&newpath)),
            };
            let moved_aside = newpath.ends_with(".blink-old");
            store.insert(newpath, data);
            let wait = store
                .get(SLOW_ASIDE_REPLY_KEY)
                .filter(|_| moved_aside)
                .map(|v| String::from_utf8_lossy(v).parse::<u64>().unwrap());
            drop(store);
            if let Some(ms) = wait {
                tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
            }
            Ok(ok_status(id))
        }

        async fn remove(&mut self, id: u32, filename: String) -> Result<Status, Self::Error> {
            let mut store = self.store.lock().await;
            if store.contains_key(&link_key(&filename)) && store.contains_key(STICKY_LINKS_KEY) {
                return Err(StatusCode::PermissionDenied);
            }
            if store.contains_key(&undeletable_key(&filename)) {
                return Err(StatusCode::PermissionDenied);
            }
            store.remove(&mode_key(&filename));
            if store.remove(&link_key(&filename)).is_some() || store.remove(&filename).is_some() {
                Ok(ok_status(id))
            } else {
                Err(StatusCode::NoSuchFile)
            }
        }
    }

    /// Deterministic pseudo-random bytes (xorshift64) so the test is
    /// reproducible without pulling in an RNG dependency.
    fn pseudo_random(n: usize) -> Vec<u8> {
        let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                (s & 0xff) as u8
            })
            .collect()
    }

    /// Start the in-process SSH+SFTP server. Returns the bound port and a
    /// counter of accepted TCP connections (used to assert that the
    /// dispatcher's connection pool actually reuses connections).
    async fn start_server(store: Store) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        start_server_with_host_key(store, super::super::sftp_test_keys::ED25519_KEY).await
    }

    /// As [`start_server`], but with the host key given as an OpenSSH-format
    /// private key. The algorithm the server proves its identity with is what
    /// `check_server_key` verifies and what `known_hosts` records a keytype
    /// for, so it has to be variable to be tested.
    async fn start_server_with_host_key(
        store: Store,
        host_key: &str,
    ) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        start_server_with_host_keys(store, &[host_key]).await
    }

    /// As [`start_server_with_host_key`], for a server holding several host
    /// keys — the case where the client's preference picks which one it
    /// proves itself with.
    async fn start_server_with_host_keys(
        store: Store,
        host_keys: &[&str],
    ) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        start_server_inner(store, host_keys, false, false, Login::default()).await
    }

    /// As [`start_server`], with `login` deciding how passwords are taken.
    async fn start_server_with_login(store: Store, login: Login) -> u16 {
        let keys = [super::super::sftp_test_keys::ED25519_KEY];
        start_server_inner(store, &keys, false, false, login)
            .await
            .0
    }

    /// As [`start_server`], but refusing every public key.
    async fn start_server_rejecting_keys(store: Store) -> u16 {
        let keys = [super::super::sftp_test_keys::ED25519_KEY];
        start_server_inner(store, &keys, true, false, Login::default())
            .await
            .0
    }

    /// As [`start_server`], but refusing the `sftp` subsystem.
    async fn start_server_without_sftp(store: Store) -> u16 {
        let keys = [super::super::sftp_test_keys::ED25519_KEY];
        start_server_inner(store, &keys, false, true, Login::default())
            .await
            .0
    }

    async fn start_server_inner(
        store: Store,
        host_keys: &[&str],
        reject_publickeys: bool,
        refuse_sftp: bool,
        login: Login,
    ) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let config = Arc::new(russh::server::Config {
            keys: host_keys
                .iter()
                .map(|k| {
                    russh::keys::PrivateKey::from_openssh(k).expect("test host key should parse")
                })
                .collect(),
            ..Default::default()
        });

        let connects = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let connects_l = Arc::clone(&connects);
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                connects_l.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let cfg = config.clone();
                let handler = SshServer {
                    channels: Arc::new(Mutex::new(HashMap::new())),
                    store: store.clone(),
                    reject_publickeys,
                    refuse_sftp,
                    login,
                };
                tokio::spawn(async move {
                    // RunningSession is dropped here; the session task it spawns
                    // keeps running (a dropped JoinHandle detaches, not aborts).
                    let _ = russh::server::run_stream(cfg, socket, handler).await;
                });
            }
        });
        (port, connects)
    }

    /// "Trust once" must cover every connection the session opens, not just
    /// the first. Each dispatcher worker opens its own; before the shared
    /// trust store, every one of them raised a fresh host-key prompt
    /// mid-transfer — and that prompt takes over the whole UI.
    /// End to end: a prompt answered after the connect deadline would have
    /// passed still connects, because time with the prompt open does not
    /// count. The deadline is shortened to half a second and the answer
    /// comes after a full one.
    #[tokio::test]
    async fn a_prompt_answered_after_the_connect_deadline_still_connects() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let (port, _c) = start_server(store).await;
        let session = test_session(port);
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
        let (user_wait, waiting) = crate::transport::UserWait::new();

        let connect = crate::transport::within_deadline_excluding_waits(
            std::time::Duration::from_millis(500),
            waiting,
            SftpTransport::connect(
                &session,
                Some("pw"),
                ev_tx,
                crate::known_hosts::SessionTrust::new(),
                user_wait,
            ),
        );
        let answer_slowly = async {
            if let Some(AppEvent::HostKeyUnknown { decision_tx, .. }) = ev_rx.recv().await {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                let _ = decision_tx.send(HostKeyDecision::AcceptOnce);
            }
        };
        let (result, ()) = tokio::join!(connect, answer_slowly);
        let mut transport = result
            .expect("the deadline must not run while the prompt is open")
            .expect("and the connect must succeed");
        let _ = transport.close().await;
    }

    #[tokio::test]
    async fn accept_once_covers_later_connections_of_the_same_session() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let (port, _c) = start_server(store).await;
        let session = test_session(port);
        let trust = crate::known_hosts::SessionTrust::new();

        // First connection: unknown key, user picks "trust once".
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
        let mut first = Box::pin(SftpTransport::connect(
            &session,
            Some("pw"),
            ev_tx,
            trust.clone(),
            crate::transport::UserWait::new().0,
        ));
        let mut prompts = 0usize;
        let mut first = loop {
            tokio::select! {
                res = &mut first => break res.expect("first connect"),
                Some(ev) = ev_rx.recv() => {
                    if let AppEvent::HostKeyUnknown { decision_tx, .. } = ev {
                        prompts += 1;
                        let _ = decision_tx.send(HostKeyDecision::AcceptOnce);
                    }
                }
            }
        };
        assert_eq!(prompts, 1, "the first connection must ask");

        // Second connection, same session, same trust store — as a worker
        // would. It must not ask again.
        let (ev_tx2, mut ev_rx2) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
        let mut second = SftpTransport::connect(
            &session,
            Some("pw"),
            ev_tx2,
            trust,
            crate::transport::UserWait::new().0,
        )
        .await
        .expect("second connect should succeed without a prompt");

        assert!(
            ev_rx2.try_recv().is_err(),
            "a session-trusted key must not raise a second prompt",
        );

        let _ = first.close().await;
        let _ = second.close().await;
    }

    /// The modification time the harness reports for every stored file.
    const HARNESS_MTIME: u32 = 1_767_268_800;

    /// The sidecar an interrupted download of a `len`-byte harness file
    /// leaves.
    fn harness_stamp(len: usize) -> crate::transport::RemoteStamp {
        crate::transport::RemoteStamp {
            size: Some(len as u64),
            mtime: Some(u64::from(HARNESS_MTIME)),
        }
    }

    fn test_session(port: u16) -> Session {
        Session {
            name: "it".to_string(),
            protocol: Protocol::Sftp,
            host: "127.0.0.1".to_string(),
            port,
            username: "tester".to_string(),
            remote_dir: "/".to_string(),
            local_dir: None,
            auth: AuthMethod::Password,
            parallel_downloads: None,
            theme: None,
            accept_invalid_certs: false,
            cert_sha256: None,
            upload_mode: None,
            file: None,
        }
    }

    /// A nested tree under `/tree`, plus a sibling the walk must not touch.
    /// Mirrors the FTP harness's `tree_store`.
    async fn tree_store() -> Store {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/tree/".to_string(), Vec::new());
            files.insert("/tree/a.txt".to_string(), b"a".to_vec());
            files.insert("/tree/sub/".to_string(), Vec::new());
            files.insert("/tree/sub/b.txt".to_string(), b"b".to_vec());
            files.insert("/sibling.txt".to_string(), b"keep".to_vec());
        }
        store
    }

    /// `n` sibling directories under `/wide`. Only directories accumulate on
    /// the delete walk's stack — files are unlinked inline — so width is what
    /// drives it towards the ceiling.
    async fn wide_store(n: usize) -> Store {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/wide/".to_string(), Vec::new());
            for i in 0..n {
                files.insert(format!("/wide/d{i}/"), Vec::new());
            }
        }
        store
    }

    /// The recursive SFTP delete walk, which had no coverage at all until the
    /// harness learned to list directories. The server refuses `rmdir` on a
    /// directory that still holds entries, so bottom-up order is not merely
    /// asserted here — getting it wrong fails the delete outright.
    #[tokio::test]
    async fn a_recursive_delete_removes_a_nested_tree_bottom_up() {
        let store = tree_store().await;
        let (port, _connects) = start_server(store.clone()).await;
        let mut transport = connect(port).await;

        transport
            .delete_dir("/tree", true)
            .await
            .expect("recursive delete should succeed");

        let mut remaining: Vec<String> = store.lock().await.keys().cloned().collect();
        remaining.sort();
        assert_eq!(
            remaining,
            vec!["/sibling.txt".to_string()],
            "the walk should take the tree and nothing else",
        );
    }

    /// The guard itself: a listing wider than the ceiling must stop the walk
    /// rather than let the stack grow with it. Run at a small limit so the
    /// behaviour is visible without a tree of `MAX_QUEUED_JOBS` entries;
    /// `a_recursive_delete_refuses_a_tree_wider_than_the_real_cap` pins that
    /// the production entry point supplies the real one.
    #[tokio::test]
    async fn a_recursive_delete_does_not_follow_a_directory_swapped_for_a_symlink() {
        let store = tree_store().await;
        store
            .lock()
            .await
            .insert(symlink_key("/tree/sub"), Vec::new());
        let (port, _) = start_server(Arc::clone(&store)).await;
        let mut t = connect(port).await;

        let err = t.delete_dir("/tree", true).await.unwrap_err();
        assert!(err.to_string().contains("no longer a directory"), "{err}");
        let files = store.lock().await;
        assert!(
            files.contains_key("/tree/sub/b.txt"),
            "nothing behind the link is deleted"
        );
    }

    #[tokio::test]
    async fn a_recursive_delete_stops_once_pending_work_passes_the_cap() {
        let store = wide_store(4).await;
        let (port, _connects) = start_server(store.clone()).await;
        let mut transport = connect(port).await;

        let err = transport
            .delete_dir_capped("/wide", true, 2)
            .await
            .expect_err("a listing wider than the ceiling must be refused");

        assert!(
            err.to_string().contains("exceeded") && err.to_string().contains('2'),
            "expected the delete budget error naming the limit, got: {err}",
        );

        // The guard has to fire before the walk acts, not after: a partially
        // deleted tree would be worse than a refused one.
        assert_eq!(
            store.lock().await.len(),
            5,
            "nothing should have been removed",
        );
    }

    /// The production entry point must supply the *real* ceiling, not merely
    /// have one. Cheap despite its size: with the guard in place the walk
    /// stops on the iteration after the first listing, so this reads one
    /// directory and removes nothing.
    #[tokio::test]
    async fn a_recursive_delete_refuses_a_tree_wider_than_the_real_cap() {
        let store = wide_store(MAX_QUEUED_JOBS + 1).await;
        let (port, _connects) = start_server(store.clone()).await;
        let mut transport = connect(port).await;

        let err = transport
            .delete_dir("/wide", true)
            .await
            .expect_err("a tree this wide must not be walked");

        assert!(
            err.to_string().contains(&MAX_QUEUED_JOBS.to_string()),
            "the error must name the real ceiling, got: {err}",
        );
        assert_eq!(
            store.lock().await.len(),
            MAX_QUEUED_JOBS + 2,
            "nothing should have been removed",
        );
    }

    async fn connect(port: u16) -> SftpTransport {
        let session = Session {
            name: "it".to_string(),
            protocol: Protocol::Sftp,
            host: "127.0.0.1".to_string(),
            port,
            username: "tester".to_string(),
            remote_dir: "/".to_string(),
            local_dir: None,
            auth: AuthMethod::Password,
            parallel_downloads: None,
            theme: None,
            accept_invalid_certs: false,
            cert_sha256: None,
            upload_mode: None,
            file: None,
        };
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
        let mut fut = Box::pin(SftpTransport::connect(
            &session,
            Some("pw"),
            ev_tx,
            crate::known_hosts::SessionTrust::new(),
            crate::transport::UserWait::new().0,
        ));
        loop {
            tokio::select! {
                res = &mut fut => return res.expect("connect should succeed"),
                Some(ev) = ev_rx.recv() => {
                    // First connect to this ephemeral host is always an unknown
                    // key; trust it for the session so the handshake proceeds.
                    if let AppEvent::HostKeyUnknown { decision_tx, .. } = ev {
                        let _ = decision_tx.send(HostKeyDecision::AcceptOnce);
                    }
                }
            }
        }
    }

    // --- scp:// ---
    //
    // SCP is SFTP under another name: every method of `ScpTransport` hands
    // straight to an `SftpTransport`. These run each one against the server
    // to show the hand-off reaches it.

    async fn connect_scp(port: u16) -> crate::transport::scp::ScpTransport {
        let mut session = test_session(port);
        session.protocol = Protocol::Scp;
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
        let mut fut = Box::pin(crate::transport::scp::ScpTransport::connect(
            &session,
            Some("pw"),
            ev_tx,
            crate::known_hosts::SessionTrust::new(),
            crate::transport::UserWait::new().0,
        ));
        loop {
            tokio::select! {
                res = &mut fut => return res.expect("connect should succeed"),
                Some(ev) = ev_rx.recv() => {
                    if let AppEvent::HostKeyUnknown { decision_tx, .. } = ev {
                        let _ = decision_tx.send(HostKeyDecision::AcceptOnce);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn scp_reports_itself_as_scp_and_does_everything_through_sftp() {
        let home = crate::paths::test_home();
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let (port, _connects) = start_server(store.clone()).await;
        let mut t = connect_scp(port).await;
        assert_eq!(t.protocol(), Protocol::Scp);

        t.mkdir("/d").await.unwrap();
        assert!(store.lock().await.contains_key("/d/"));

        let up = home.path().join("up.txt");
        std::fs::write(&up, b"hello").unwrap();
        t.upload(&up, "/d/a.txt", None).await.unwrap();
        assert_eq!(
            store.lock().await.get("/d/a.txt").map(Vec::as_slice),
            Some(&b"hello"[..])
        );

        // `upload_mode` is FTP's: SFTP always renames, so its probe says
        // so without a file stored, and a direct upload is refused.
        let probe = t.probe_upload_folder("/d").await.unwrap();
        assert_eq!(probe.outcome, crate::transport::UploadProbe::Renames);
        assert_eq!(probe.stranded, None);
        let direct = t.upload_direct(&up, "/d/x.txt", None).await.unwrap_err();
        assert!(direct.to_string().contains("FTP and FTPS only"), "{direct}");
        assert!(!store.lock().await.contains_key("/d/x.txt"));
        assert_eq!(store.lock().await.len(), 2, "nothing else stored");

        let listing = t.list("/d").await.unwrap();
        let names: Vec<&str> = listing
            .entries
            .iter()
            .map(|e| e.raw_name.as_str())
            .collect();
        assert!(names.contains(&"a.txt"), "{names:?}");

        let meta = t.metadata("/d/a.txt").await.unwrap().expect("exists");
        assert_eq!(meta.size, 5);
        assert!(t.metadata("/d/none").await.unwrap().is_none());

        assert_eq!(
            &t.read_to_bytes("/d/a.txt", crate::preview::IMAGE_VIEW_LIMIT)
                .await
                .unwrap()[..],
            b"hello"
        );

        let down = home.path().join("down.txt");
        t.download("/d/a.txt", &down, None).await.unwrap();
        assert_eq!(std::fs::read(&down).unwrap(), b"hello");

        t.rename("/d/a.txt", "/d/b.txt").await.unwrap();
        store
            .lock()
            .await
            .insert("/d/c.txt".to_string(), b"old".to_vec());
        t.rename_over("/d/b.txt", "/d/c.txt").await.unwrap();
        assert_eq!(
            store.lock().await.get("/d/c.txt").map(Vec::as_slice),
            Some(&b"hello"[..])
        );

        t.delete_file("/d/c.txt").await.unwrap();
        t.delete_dir("/d", false).await.unwrap();
        assert!(
            store.lock().await.is_empty(),
            "{:?}",
            store.lock().await.keys()
        );

        t.close().await.unwrap();
    }

    /// Connect with `auth`, returning the transport and the host key type the
    /// TOFU prompt reported. The key type is the only place the negotiated
    /// host-key algorithm is observable from outside — `SessionTrust` keeps
    /// the decision in memory, so nothing reaches a `known_hosts` file to
    /// read back, and test isolation would forbid touching the real one.
    /// Connect as `session` through [`super::super::open`], accepting the
    /// host key once, and return the error the connect ended in.
    async fn connect_error(session: &Session) -> crate::error::BlinkError {
        match connect_result(session, "pw").await {
            Ok(_) => panic!("the connect should fail"),
            Err(e) => e,
        }
    }

    /// Connect as `session` with `password` through [`super::super::open`],
    /// accepting the host key once.
    async fn connect_result(
        session: &Session,
        password: &str,
    ) -> crate::error::Result<crate::transport::Connected> {
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
        let mut fut = Box::pin(super::super::open(
            session,
            Some(password),
            ev_tx,
            crate::known_hosts::SessionTrust::new(),
            crate::transport::UserWait::new().0,
        ));
        loop {
            tokio::select! {
                res = &mut fut => return res,
                Some(ev) = ev_rx.recv() => {
                    if let AppEvent::HostKeyUnknown { decision_tx, .. } = ev {
                        let _ = decision_tx.send(HostKeyDecision::AcceptOnce);
                    }
                }
            }
        }
    }

    /// A refused subsystem used to show only as a failed or timed-out SFTP
    /// `init`, since russh doesn't wait for the server's answer to the
    /// request. It now fails at once, saying why.
    #[tokio::test]
    async fn a_server_without_sftp_says_so() {
        let _home = crate::paths::test_home();
        let port = start_server_without_sftp(Arc::new(Mutex::new(HashMap::new()))).await;

        let started = std::time::Instant::now();
        let err = connect_error(&test_session(port)).await;

        let msg = err.to_string();
        assert!(msg.contains("refused SFTP"), "{msg}");
        assert!(
            !msg.contains("scp://"),
            "nothing about SCP for sftp://: {msg}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    /// The legacy-SCP-only server is the one case where blink's `scp://`,
    /// which is SFTP underneath, differs from what the user asked for.
    #[tokio::test]
    async fn an_scp_session_to_a_server_without_sftp_explains_why() {
        let _home = crate::paths::test_home();
        let port = start_server_without_sftp(Arc::new(Mutex::new(HashMap::new()))).await;
        let session = Session {
            protocol: Protocol::Scp,
            ..test_session(port)
        };

        let msg = connect_error(&session).await.to_string();

        assert!(msg.contains("refused SFTP"), "{msg}");
        assert!(msg.contains("legacy SCP"), "{msg}");
    }

    async fn connect_with(port: u16, auth: AuthMethod) -> (SftpTransport, String) {
        let session = Session {
            name: "it".to_string(),
            protocol: Protocol::Sftp,
            host: "127.0.0.1".to_string(),
            port,
            username: "tester".to_string(),
            remote_dir: "/".to_string(),
            local_dir: None,
            auth,
            parallel_downloads: None,
            theme: None,
            accept_invalid_certs: false,
            cert_sha256: None,
            upload_mode: None,
            file: None,
        };
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
        let mut fut = Box::pin(SftpTransport::connect(
            &session,
            Some("pw"),
            ev_tx,
            crate::known_hosts::SessionTrust::new(),
            crate::transport::UserWait::new().0,
        ));
        let mut seen_key_type = String::new();
        loop {
            tokio::select! {
                res = &mut fut => {
                    return (res.expect("connect should succeed"), seen_key_type);
                }
                Some(ev) = ev_rx.recv() => {
                    if let AppEvent::HostKeyUnknown { decision_tx, key_type, .. } = ev {
                        seen_key_type = key_type;
                        let _ = decision_tx.send(HostKeyDecision::AcceptOnce);
                    }
                }
            }
        }
    }

    /// Connect to `port` without answering any host-key prompt, reporting
    /// whether one was raised and whether the key was refused as changed.
    async fn connect_unprompted(port: u16) -> (crate::error::Result<SftpTransport>, bool, bool) {
        connect_unprompted_trusting(port, crate::known_hosts::SessionTrust::new()).await
    }

    /// As [`connect_unprompted`], with `trust` as the session's accept-once
    /// store.
    async fn connect_unprompted_trusting(
        port: u16,
        trust: crate::known_hosts::SessionTrust,
    ) -> (crate::error::Result<SftpTransport>, bool, bool) {
        let session = Session {
            name: "it".to_string(),
            protocol: Protocol::Sftp,
            host: "127.0.0.1".to_string(),
            port,
            username: "tester".to_string(),
            remote_dir: "/".to_string(),
            local_dir: None,
            auth: AuthMethod::Password,
            parallel_downloads: None,
            theme: None,
            accept_invalid_certs: false,
            cert_sha256: None,
            upload_mode: None,
            file: None,
        };
        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
        let mut fut = Box::pin(SftpTransport::connect(
            &session,
            Some("pw"),
            ev_tx,
            trust,
            crate::transport::UserWait::new().0,
        ));
        let (mut prompted, mut changed) = (false, false);
        loop {
            tokio::select! {
                res = &mut fut => {
                    // The handler sends its event before the connect fails,
                    // but `select!` may see both ready and take this arm.
                    while let Ok(ev) = ev_rx.try_recv() {
                        prompted |= matches!(ev, AppEvent::HostKeyUnknown { .. });
                        changed |= matches!(ev, AppEvent::HostKeyChanged { .. });
                    }
                    return (res, prompted, changed);
                }
                Some(ev) = ev_rx.recv() => match ev {
                    AppEvent::HostKeyUnknown { decision_tx, .. } => {
                        prompted = true;
                        let _ = decision_tx.send(HostKeyDecision::Reject);
                    }
                    AppEvent::HostKeyChanged { .. } => changed = true,
                    _ => {}
                },
            }
        }
    }

    /// `pem`'s public key as its type and base64 blob, as known_hosts holds it.
    fn host_key_entry(pem: &str) -> (String, String) {
        use base64::Engine as _;
        let public = russh::keys::PrivateKey::from_openssh(pem)
            .unwrap()
            .public_key()
            .clone();
        let b64 = base64::engine::general_purpose::STANDARD.encode(public.to_bytes().unwrap());
        (public.algorithm().as_str().to_string(), b64)
    }

    /// Store `pem`'s public key in this test's known_hosts for 127.0.0.1.
    fn store_host_key(port: u16, pem: &str) {
        let (key_type, b64) = host_key_entry(pem);
        crate::known_hosts::append("127.0.0.1", port, &key_type, &b64).unwrap();
    }

    /// A key trusted once vouches for its host for the session. A worker
    /// connection that meets another key there is refused as a changed key —
    /// not prompted for, where a stray keypress could accept the impostor.
    #[tokio::test]
    async fn a_key_other_than_the_one_trusted_once_is_refused() {
        let _home = crate::paths::test_home();
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let (port, _c) =
            start_server_with_host_key(store, super::super::sftp_test_keys::ED25519_KEY).await;
        let trust = crate::known_hosts::SessionTrust::new();
        let (key_type, b64) = host_key_entry(super::super::sftp_test_keys::RSA_KEY);
        trust.trust("127.0.0.1", port, &key_type, &b64);

        let (res, prompted, changed) = connect_unprompted_trusting(port, trust).await;
        assert!(res.is_err(), "the connection must be refused");
        assert!(changed, "as a changed key");
        assert!(!prompted, "never as a first connection");
    }

    #[tokio::test]
    async fn the_key_trusted_once_is_accepted_again() {
        let _home = crate::paths::test_home();
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let (port, _c) =
            start_server_with_host_key(store, super::super::sftp_test_keys::ED25519_KEY).await;
        let trust = crate::known_hosts::SessionTrust::new();
        let (key_type, b64) = host_key_entry(super::super::sftp_test_keys::ED25519_KEY);
        trust.trust("127.0.0.1", port, &key_type, &b64);

        let (res, prompted, changed) = connect_unprompted_trusting(port, trust).await;
        assert!(!prompted && !changed);
        res.expect("the trusted key is accepted")
            .close()
            .await
            .unwrap();
    }

    /// A server with several host keys proves itself with the one the client
    /// asks for first. blink asks for the stored type first, so a known host
    /// that also holds a key of a type blink prefers is still recognised —
    /// not prompted for as if new, and not refused as changed.
    #[tokio::test]
    async fn a_known_host_is_recognised_by_its_stored_key_type() {
        let _home = crate::paths::test_home();
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let (port, _c) = start_server_with_host_keys(
            store,
            &[
                super::super::sftp_test_keys::ED25519_KEY,
                super::super::sftp_test_keys::RSA_KEY,
            ],
        )
        .await;
        store_host_key(port, super::super::sftp_test_keys::RSA_KEY);

        let (res, prompted, changed) = connect_unprompted(port).await;
        assert!(!prompted, "a known host must not be prompted for");
        assert!(!changed, "nor refused as changed");
        res.expect("the stored RSA key must be negotiated and trusted")
            .close()
            .await
            .unwrap();
    }

    /// The downgrade: a known host that presents only a key of a type not
    /// stored for it is refused as changed, not offered as a new host.
    #[tokio::test]
    async fn a_known_host_presenting_a_new_key_type_is_refused() {
        let _home = crate::paths::test_home();
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let (port, _c) =
            start_server_with_host_key(store, super::super::sftp_test_keys::ED25519_KEY).await;
        store_host_key(port, super::super::sftp_test_keys::RSA_KEY);

        let (res, prompted, changed) = connect_unprompted(port).await;
        assert!(res.is_err(), "the connection must be refused");
        assert!(changed, "as a changed key");
        assert!(!prompted, "never as a first connection");
    }

    /// Write a fixture key where `AuthMethod::Key` can find it. Named per
    /// test so concurrent tests cannot race on one path, as the FTP harness's
    /// `tempdir_for_test` does.
    fn write_key_fixture(tag: &str, pem: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("blink-sftp-key-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("id_test");
        std::fs::write(&path, pem).unwrap();
        path
    }

    /// The host key is what `check_server_key` verifies, so its algorithm is
    /// the crypto path a backend swap actually exercises. Before this, the
    /// harness only ever offered Ed25519 — the one algorithm whose signatures
    /// say nothing about whether RSA or ECDSA verification works.
    #[tokio::test]
    async fn a_server_host_key_is_verified_for_every_algorithm() {
        for (label, pem, expected_type) in [
            (
                "ed25519",
                super::super::sftp_test_keys::ED25519_KEY,
                "ssh-ed25519",
            ),
            (
                "ecdsa",
                super::super::sftp_test_keys::ECDSA_KEY,
                "ecdsa-sha2-nistp256",
            ),
            ("rsa", super::super::sftp_test_keys::RSA_KEY, "ssh-rsa"),
        ] {
            let store: Store = Arc::new(Mutex::new(HashMap::new()));
            let (port, _c) = start_server_with_host_key(store, pem).await;

            let (mut transport, key_type) = connect_with(port, AuthMethod::Password).await;

            assert_eq!(
                key_type, expected_type,
                "{label}: the prompt should name the host key's own algorithm",
            );
            transport.close().await.expect("close should be clean");
        }
    }

    /// `AuthMethod::Key` had no coverage against a server at all: every
    /// existing test authenticates with a password, so the whole key-auth
    /// path — including the RSA hash negotiation below — was never run.
    ///
    /// The server accepts any key, but russh verifies the signature before
    /// the accept callback runs, so a pass here means the backend really did
    /// verify an ECDSA or RSA signature.
    #[tokio::test]
    async fn client_key_authentication_works_for_every_algorithm() {
        for (tag, pem) in [
            ("ed25519", super::super::sftp_test_keys::ED25519_KEY),
            ("ecdsa", super::super::sftp_test_keys::ECDSA_KEY),
            ("rsa", super::super::sftp_test_keys::RSA_KEY),
        ] {
            let store: Store = Arc::new(Mutex::new(HashMap::new()));
            let (port, _c) = start_server(store).await;
            let path = write_key_fixture(tag, pem);

            let (mut transport, _) =
                connect_with(port, AuthMethod::Key { path: path.clone() }).await;

            transport
                .close()
                .await
                .unwrap_or_else(|e| panic!("{tag}: close should be clean: {e}"));
            let _ = std::fs::remove_file(&path);
        }
    }

    #[tokio::test]
    async fn a_download_that_fails_locally_still_closes_the_remote_file() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/f.bin".to_string(), b"data".to_vec());
        let (port, _connects) = start_server(store.clone()).await;
        let mut transport = connect(port).await;
        // The local parent is a file, so creating it fails after the
        // remote file is open.
        let home = crate::paths::test_home();
        let blocker = home.path().join("blocker");
        std::fs::write(&blocker, b"").unwrap();

        assert!(
            transport
                .download("/f.bin", &blocker.join("f.bin"), None)
                .await
                .is_err()
        );
        assert!(
            !store.lock().await.contains_key(&open_handle_key("/f.bin")),
            "the remote handle must be closed"
        );
    }

    /// A download on a slow connection completes when its reads wait in
    /// line longer than the deadline, as long as one of them finishes inside
    /// it.
    ///
    /// The pipeline keeps 16 reads queued, so the last one waits for the 15
    /// ahead of it. With several downloads sharing a link, that wait passed
    /// russh-sftp's 10 s per-request limit, which starts when a request is
    /// sent. The read then failed as a lost connection, and the job failed
    /// with its partial left on disk. Here each reply takes 100 ms, so the
    /// last read of the first round waits about 1.6 s against a 1 s deadline.
    #[tokio::test]
    async fn a_slow_download_whose_reads_queue_past_the_deadline_completes() {
        super::IDLE_TIMEOUT.set(std::time::Duration::from_secs(1));
        let payload = pseudo_random(16 * SHORT_READ);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/slow.bin".to_string(), payload.clone());
            files.insert(IO_DELAY_KEY.to_string(), b"100".to_vec());
        }
        let (port, _connects) = start_server(store).await;
        let mut transport = connect(port).await;
        let raw = Arc::clone(&transport.transfer_session().await.unwrap().raw);
        let handle = raw
            .open("/slow.bin", OpenFlags::READ, FileAttributes::default())
            .await
            .unwrap()
            .handle;
        let home = crate::paths::test_home();
        let path = home.path().join("slow.bin");
        let lease = crate::transport::lease_part(&path).await;
        let mut local = crate::transport::open_part(&lease, &path, 0).await.unwrap();

        // One reply per read, so the queue is the 16 reads and nothing else.
        with_timeout(
            super::pipelined_download(
                &raw,
                &handle,
                "/slow.bin",
                0,
                Some(payload.len() as u64),
                SHORT_READ,
                super::TRANSFER_CONCURRENCY,
                &mut local,
                payload.len() as u64,
                &None,
            ),
            "slow download",
        )
        .await
        .expect("reads waiting their turn are not a stalled connection");
        drop(local);
        assert!(std::fs::read(&path).unwrap() == payload, "bytes mismatch");
    }

    /// A server that stops answering fails the download after the idle
    /// deadline, and fails it as a lost connection, so the dispatcher
    /// closes it rather than pooling it.
    #[tokio::test]
    async fn a_download_from_a_server_that_stops_answering_fails() {
        super::IDLE_TIMEOUT.set(std::time::Duration::from_millis(500));
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/f.bin".to_string(), pseudo_random(SHORT_READ));
            files.insert(IO_DELAY_KEY.to_string(), b"3600000".to_vec());
        }
        let (port, _connects) = start_server(store).await;
        let mut transport = connect(port).await;
        let home = crate::paths::test_home();

        // Well under russh-sftp's own 10 s limit, which is what ended a
        // stall before.
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            transport.download("/f.bin", &home.path().join("f.bin"), None),
        )
        .await
        .expect("a stalled download must fail after the idle deadline")
        .expect_err("and must not succeed");
        assert!(
            matches!(err, crate::error::BlinkError::Disconnected(_)),
            "{err:?}"
        );
    }

    /// A pooled connection the server dropped while idle is replaced and the
    /// job retried, for which the failure must read as a lost connection. One
    /// that had moved no file yet finds out on opening its transfer channel.
    #[tokio::test]
    async fn a_dead_connection_that_moved_no_file_yet_reads_as_disconnected() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let (port, _c) = start_server(store).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_port = listener.local_addr().unwrap().port();
        let proxy = tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut server = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
        });
        let mut transport = connect(proxy_port).await;
        proxy.abort();
        let _ = proxy.await;

        let home = crate::paths::test_home();
        let err = with_timeout(
            transport.download("/f.bin", &home.path().join("f.bin"), None),
            "the dead connection to be noticed",
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, crate::error::BlinkError::Disconnected(_)),
            "{err:?}"
        );
    }

    /// The old file has been moved aside when the server goes quiet: the
    /// error must say where it is.
    #[tokio::test]
    async fn a_stall_while_replacing_a_file_says_where_the_old_one_is() {
        super::IDLE_TIMEOUT.set(std::time::Duration::from_millis(300));
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/f.bin".to_string(), b"old".to_vec());
            files.insert(STALL_PART_RENAME_KEY.to_string(), Vec::new());
        }
        let (port, _c) = start_server(store.clone()).await;
        let mut transport = connect(port).await;
        let home = crate::paths::test_home();
        let src = home.path().join("f.bin");
        std::fs::write(&src, b"new").unwrap();

        let err = with_timeout(
            transport.upload(&src, "/f.bin", None),
            "the stalled rename to be given up on",
        )
        .await
        .unwrap_err();

        let aside = crate::transport::remote_aside_path("/f.bin");
        assert_eq!(store.lock().await.get(&aside).unwrap(), b"old");
        assert!(err.to_string().contains(&aside), "{err}");
    }

    /// "io error: Permission denied" said nothing of which file.
    #[cfg(unix)]
    #[tokio::test]
    async fn local_errors_in_a_transfer_name_the_file() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/f.bin".to_string(), b"x".to_vec());
        let (port, _c) = start_server(store).await;
        let mut transport = connect(port).await;
        let home = crate::paths::test_home();
        let not_a_folder = home.path().join("plain");
        std::fs::write(&not_a_folder, b"").unwrap();

        let err = transport
            .download("/f.bin", &not_a_folder.join("sub/f.bin"), None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("plain/sub"), "{err}");

        let gone = home.path().join("gone.bin");
        let err = transport.upload(&gone, "/up.bin", None).await.unwrap_err();
        assert!(err.to_string().contains("gone.bin"), "{err}");
    }

    /// Some mounts (sshfs, NFS with `all_squash`) report the files a user
    /// creates as another's. Every download there was fetched whole and then
    /// refused as someone else's file.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_download_lands_on_a_mount_that_reports_another_owner() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/f.bin".to_string(), b"data".to_vec());
        let (port, _c) = start_server(store).await;
        let mut transport = connect(port).await;
        let home = crate::paths::test_home();
        let local = home.path().join("f.bin");

        crate::transport::EFFECTIVE_UID.set(Some(rustix::process::geteuid().as_raw() + 1));
        let result = transport.download("/f.bin", &local, None).await;
        crate::transport::EFFECTIVE_UID.set(None);

        result.unwrap();
        assert_eq!(std::fs::read(&local).unwrap(), b"data");
    }

    /// As above, for an upload.
    #[tokio::test]
    async fn an_upload_to_a_server_that_stops_answering_fails() {
        super::IDLE_TIMEOUT.set(std::time::Duration::from_millis(500));
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert(IO_DELAY_KEY.to_string(), b"3600000".to_vec());
        let (port, _connects) = start_server(store).await;
        let mut transport = connect(port).await;
        let home = crate::paths::test_home();
        let src = home.path().join("up.bin");
        std::fs::write(&src, pseudo_random(SHORT_READ)).unwrap();

        let err = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            transport.upload(&src, "/up.bin", None),
        )
        .await
        .expect("a stalled upload must fail after the idle deadline")
        .expect_err("and must not succeed");
        assert!(
            matches!(err, crate::error::BlinkError::Disconnected(_)),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn pipelined_download_upload_preserve_bytes() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));

        // Both files span more than the 16-wide in-flight window and are not
        // chunk-aligned, so ordered reassembly and the final partial chunk are
        // both exercised.
        let download_bytes = pseudo_random(17 * super::TRANSFER_CHUNK + 137);
        store
            .lock()
            .await
            .insert("/download.bin".to_string(), download_bytes.clone());

        let (port, _connects) = start_server(store.clone()).await;
        let mut transport = connect(port).await;

        // ---- download ----
        let dl_dst = std::env::temp_dir().join(format!("blink-it-dl-{port}.bin"));
        let _ = tokio::fs::remove_file(&dl_dst).await;
        let _ = tokio::fs::remove_file(crate::transport::part_path(&dl_dst)).await;

        transport
            .download("/download.bin", &dl_dst, None)
            .await
            .expect("download should succeed");
        let got = tokio::fs::read(&dl_dst).await.unwrap();
        assert_eq!(got.len(), download_bytes.len(), "downloaded size mismatch");
        assert!(got == download_bytes, "downloaded bytes mismatch");
        let _ = tokio::fs::remove_file(&dl_dst).await;

        // ---- upload ----
        let upload_bytes = pseudo_random(19 * super::TRANSFER_CHUNK + 4096);
        let ul_src = std::env::temp_dir().join(format!("blink-it-ul-{port}.bin"));
        tokio::fs::write(&ul_src, &upload_bytes).await.unwrap();

        transport
            .upload(&ul_src, "/uploaded.bin", None)
            .await
            .expect("upload should succeed");
        let stored = store
            .lock()
            .await
            .get("/uploaded.bin")
            .cloned()
            .expect("uploaded file should be present");
        assert_eq!(stored.len(), upload_bytes.len(), "uploaded size mismatch");
        assert!(stored == upload_bytes, "uploaded bytes mismatch");
        assert!(
            !store
                .lock()
                .await
                .contains_key(&crate::transport::remote_part_path("/uploaded.bin")),
            "the upload's partial must be renamed away after a successful upload"
        );

        // ---- upload over an existing remote file ----
        // The test server enforces SFTP v3 rename semantics (fails when the
        // target exists), so this exercises the move-aside-then-rename fallback
        // that finalizes an overwriting upload.
        let replacement = pseudo_random(3 * super::TRANSFER_CHUNK + 99);
        tokio::fs::write(&ul_src, &replacement).await.unwrap();
        transport
            .upload(&ul_src, "/uploaded.bin", None)
            .await
            .expect("overwriting upload should succeed");
        let stored = store
            .lock()
            .await
            .get("/uploaded.bin")
            .cloned()
            .expect("uploaded file should be present");
        assert!(stored == replacement, "overwritten bytes mismatch");
        assert!(
            !store
                .lock()
                .await
                .contains_key(&crate::transport::remote_part_path("/uploaded.bin")),
            "the upload's partial must be renamed away after an overwriting upload"
        );
        let _ = tokio::fs::remove_file(&ul_src).await;

        let _ = transport.close().await;
    }

    /// Bound a harness call, so a regression hangs for seconds rather than
    /// forever. Mirrors the FTP harness's helper of the same name.
    async fn with_timeout<F: std::future::Future>(fut: F, what: &str) -> F::Output {
        tokio::time::timeout(std::time::Duration::from_secs(10), fut)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    /// Previews read through russh-sftp's `File`, which since 3.0 probes the
    /// server's read size with one request and then keeps 16 in flight. The
    /// server caps every reply at `SHORT_READ`, so the probe comes back short
    /// and sets the size the pipeline uses; the file spans more than a full
    /// window of those and ends mid-chunk, so the last read is short too.
    /// SCP previews go through the same code, via `ScpTransport`.
    #[tokio::test]
    async fn a_preview_returns_every_byte() {
        let payload = pseudo_random(17 * SHORT_READ + 137);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/file.bin".to_string(), payload.clone());
        let (port, _connects) = start_server(store).await;
        let mut transport = connect(port).await;

        let got = with_timeout(
            transport.read_to_bytes("/file.bin", crate::preview::IMAGE_VIEW_LIMIT),
            "preview",
        )
        .await
        .expect("a file under the cap should preview");
        assert_eq!(got.len(), payload.len(), "preview size mismatch");
        assert!(got[..] == payload[..], "preview bytes mismatch");
    }

    /// The cap is inclusive: `read_to_bytes` reads one byte past it to tell a
    /// file that exactly fits from one that does not.
    #[tokio::test]
    async fn a_preview_of_exactly_the_cap_succeeds() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store.lock().await.insert(
            "/full.bin".to_string(),
            vec![7u8; crate::preview::IMAGE_VIEW_LIMIT as usize],
        );
        let (port, _connects) = start_server(store).await;
        let mut transport = connect(port).await;

        let got = with_timeout(
            transport.read_to_bytes("/full.bin", crate::preview::IMAGE_VIEW_LIMIT),
            "preview at the cap",
        )
        .await
        .expect("a file of exactly the cap should preview");
        assert_eq!(got.len() as u64, crate::preview::IMAGE_VIEW_LIMIT);
    }

    /// The limit is the caller's: the viewer passes the text limit for a text
    /// file, and a file one byte over it is refused, not fetched whole.
    #[tokio::test]
    async fn a_preview_obeys_the_limit_it_is_given() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/five.txt".to_string(), b"hello".to_vec());
        let (port, _connects) = start_server(store).await;
        let mut transport = connect(port).await;

        let err = with_timeout(transport.read_to_bytes("/five.txt", 4), "over the limit")
            .await
            .expect_err("five bytes are over a limit of four");
        assert!(
            err.to_string()
                .contains("/five.txt: file exceeds preview size limit"),
            "{err}"
        );
        let got = with_timeout(transport.read_to_bytes("/five.txt", 5), "at the limit")
            .await
            .expect("five bytes fit a limit of five");
        assert_eq!(&got[..], b"hello");
    }

    /// Hitting the cap is not a dropped connection, and it leaves the
    /// connection usable. The read stops at the cap with up to 16 requests
    /// still in flight and drops the `File`; their replies still arrive, so
    /// the listing and preview afterwards show nothing mistakes one for its
    /// own. The preview runs on the browsing connection, so both must work.
    /// Mirrors the FTP test of the same name.
    #[tokio::test]
    async fn an_oversized_preview_is_a_transport_error_and_the_connection_survives() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            // The harness only lists a directory that has its own key.
            files.insert("/".to_string(), Vec::new());
            files.insert(
                "/big.bin".to_string(),
                vec![7u8; crate::preview::IMAGE_VIEW_LIMIT as usize + 1],
            );
            files.insert("/small.txt".to_string(), b"hello".to_vec());
        }
        let (port, _connects) = start_server(store).await;
        let mut transport = connect(port).await;

        let err = with_timeout(
            transport.read_to_bytes("/big.bin", crate::preview::IMAGE_VIEW_LIMIT),
            "oversized preview",
        )
        .await
        .expect_err("a file one byte over the cap must not preview");
        assert!(
            matches!(err, crate::error::BlinkError::Transport(_)),
            "the cap is not a disconnect: {err:?}",
        );
        assert!(err.to_string().contains("preview size limit"), "{err}");

        let entries = with_timeout(transport.list("/"), "list after the preview")
            .await
            .expect("the connection must still serve a listing")
            .entries;
        let mut names: Vec<_> = entries.iter().map(|e| e.display_name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["big.bin", "small.txt"]);
        let small = with_timeout(
            transport.read_to_bytes("/small.txt", crate::preview::IMAGE_VIEW_LIMIT),
            "second preview",
        )
        .await
        .expect("and a preview under the cap");
        assert_eq!(&small[..], b"hello");
    }

    /// A partial recorded for another server — same path, same size — must
    /// not be continued. The planted partial holds the wrong bytes, so a
    /// resume would show in the result.
    #[tokio::test]
    async fn a_partial_from_another_server_is_not_resumed() {
        let bytes = pseudo_random(3 * SHORT_READ);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/c.bin".to_string(), bytes.clone());
        let (port, _c) = start_server(store).await;
        let mut transport = connect(port).await;

        let dst = std::env::temp_dir().join(format!("blink-other-origin-{port}.bin"));
        let _ = std::fs::remove_file(&dst);
        std::fs::write(crate::transport::part_path(&dst), vec![0u8; 15_000]).unwrap();
        crate::transport::write_part_meta(
            &dst,
            "/c.bin",
            harness_stamp(bytes.len()),
            "tester@elsewhere.example:22",
        )
        .await;

        transport.download("/c.bin", &dst, None).await.unwrap();
        assert!(
            std::fs::read(&dst).unwrap() == bytes,
            "the download must start over, not continue another server's bytes",
        );
        let _ = std::fs::remove_file(&dst);
        let _ = transport.close().await;
    }

    /// Chunks are fetched in parallel and appended in order. One that ended
    /// early, with later chunks still returning data, had the rest appended
    /// straight after it: every byte past the gap landed at the wrong
    /// offset, the drain after the last chunk made the size come out right,
    /// and the scrambled file was renamed into place as a success.
    #[tokio::test]
    async fn a_download_that_ends_early_mid_file_fails() {
        let payload = pseudo_random(3 * super::TRANSFER_CHUNK);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/gap.bin".to_string(), payload.clone());
            // Inside the first chunk, ending at the second.
            let gap = format!("100000..{}", super::TRANSFER_CHUNK);
            files.insert(eof_gap_key("/gap.bin"), gap.into_bytes());
        }
        let (port, _c) = start_server(store).await;
        let mut transport = connect(port).await;

        let dst = std::env::temp_dir().join(format!("blink-eof-gap-{port}.bin"));
        let _ = std::fs::remove_file(&dst);
        let res = transport.download("/gap.bin", &dst, None).await;

        assert!(res.is_err(), "a download with a hole in it must fail");
        assert!(!dst.exists(), "and nothing is renamed into place");
        let _ = std::fs::remove_file(crate::transport::part_path(&dst));
        crate::transport::clear_part_meta(&dst).await;
        let _ = transport.close().await;
    }

    /// A rename the user confirmed as an overwrite. SFTP v3 rename, which
    /// OpenSSH's server implements, refuses a target that exists — as this
    /// harness does — so the confirmation promised what the rename then
    /// failed to do.
    #[tokio::test]
    async fn a_confirmed_rename_replaces_the_target() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/a.txt".to_string(), b"from a".to_vec());
            files.insert("/b.txt".to_string(), b"old b".to_vec());
        }
        let (port, _c) = start_server(Arc::clone(&store)).await;
        let mut transport = connect(port).await;

        transport.rename_over("/a.txt", "/b.txt").await.unwrap();

        let files = store.lock().await;
        assert_eq!(files.get("/b.txt").map(Vec::as_slice), Some(&b"from a"[..]));
        assert!(!files.contains_key("/a.txt"));
        assert!(
            !files.keys().any(|k| k.ends_with(".blink-old")),
            "the replaced file is removed once the rename lands: {:?}",
            files.keys()
        );
        drop(files);
        let _ = transport.close().await;
    }

    /// Making room for the rename deletes the target. With the source gone —
    /// renamed or deleted since the listing — that would destroy the target
    /// and then fail, losing the file the user meant to replace for nothing.
    #[tokio::test]
    async fn a_confirmed_rename_of_a_missing_file_keeps_the_target() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/b.txt".to_string(), b"old b".to_vec());
        let (port, _c) = start_server(Arc::clone(&store)).await;
        let mut transport = connect(port).await;

        assert!(transport.rename_over("/gone.txt", "/b.txt").await.is_err());

        assert_eq!(
            store.lock().await.get("/b.txt").map(Vec::as_slice),
            Some(&b"old b"[..])
        );
        let _ = transport.close().await;
    }

    // -- mkdir, delete_file and rename, against the server -----------------
    //
    // The TUI's tests run these against a mock; these are the calls
    // themselves, and how the server's answers are read.

    /// A server holding `/a.txt` and the folder `/dir`, and a connection.
    async fn serving_a_file_and_a_folder() -> (Store, SftpTransport) {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/a.txt".to_string(), b"a".to_vec());
            files.insert("/dir/".to_string(), Vec::new());
        }
        let (port, _c) = start_server(Arc::clone(&store)).await;
        (store, connect(port).await)
    }

    #[tokio::test]
    async fn mkdir_creates_the_folder() {
        let (store, mut transport) = serving_a_file_and_a_folder().await;

        transport.mkdir("/new").await.unwrap();

        assert!(store.lock().await.contains_key("/new/"));
        let made = transport.metadata("/new").await.unwrap().unwrap();
        assert!(made.is_dir());
        let _ = transport.close().await;
    }

    /// A recursive upload makes every folder on its way, most of which are
    /// there already. That isn't a failure, and the server isn't asked.
    #[tokio::test]
    async fn mkdir_of_a_folder_that_exists_succeeds() {
        let (_store, mut transport) = serving_a_file_and_a_folder().await;

        transport.mkdir("/dir").await.unwrap();
        transport.mkdir("/dir").await.unwrap();

        let _ = transport.close().await;
    }

    #[tokio::test]
    async fn mkdir_where_a_file_is_fails_and_leaves_the_file() {
        let (store, mut transport) = serving_a_file_and_a_folder().await;

        let err = transport.mkdir("/a.txt").await.unwrap_err();

        assert!(err.to_string().contains("not a directory"), "{err}");
        let files = store.lock().await;
        assert_eq!(files.get("/a.txt").map(Vec::as_slice), Some(&b"a"[..]));
        assert!(!files.contains_key("/a.txt/"));
        drop(files);
        let _ = transport.close().await;
    }

    #[tokio::test]
    async fn delete_file_removes_the_file_and_nothing_else() {
        let (store, mut transport) = serving_a_file_and_a_folder().await;

        transport.delete_file("/a.txt").await.unwrap();

        let files = store.lock().await;
        assert!(!files.contains_key("/a.txt"));
        assert!(files.contains_key("/dir/"));
        drop(files);
        let _ = transport.close().await;
    }

    /// Told apart from other failures, so a caller can treat "already
    /// gone" as it sees fit.
    #[tokio::test]
    async fn delete_file_of_a_missing_file_is_not_found() {
        let (_store, mut transport) = serving_a_file_and_a_folder().await;

        let err = transport.delete_file("/gone.txt").await.unwrap_err();

        assert!(
            matches!(err, crate::error::BlinkError::NotFound(_)),
            "{err}"
        );
        assert!(err.to_string().contains("/gone.txt"), "{err}");
        let _ = transport.close().await;
    }

    #[tokio::test]
    async fn rename_moves_the_file() {
        let (store, mut transport) = serving_a_file_and_a_folder().await;

        transport.rename("/a.txt", "/b.txt").await.unwrap();

        let files = store.lock().await;
        assert_eq!(files.get("/b.txt").map(Vec::as_slice), Some(&b"a"[..]));
        assert!(!files.contains_key("/a.txt"));
        drop(files);
        let _ = transport.close().await;
    }

    /// Plain rename is the one for a rename the user did not confirm as an
    /// overwrite: a target that turned up since the listing must stop it.
    #[tokio::test]
    async fn rename_onto_an_existing_file_fails_and_changes_nothing() {
        let (store, mut transport) = serving_a_file_and_a_folder().await;
        store
            .lock()
            .await
            .insert("/b.txt".to_string(), b"b".to_vec());

        let err = transport.rename("/a.txt", "/b.txt").await.unwrap_err();

        assert!(err.to_string().contains("/a.txt -> /b.txt"), "{err}");
        let files = store.lock().await;
        assert_eq!(files.get("/a.txt").map(Vec::as_slice), Some(&b"a"[..]));
        assert_eq!(files.get("/b.txt").map(Vec::as_slice), Some(&b"b"[..]));
        drop(files);
        let _ = transport.close().await;
    }

    #[tokio::test]
    async fn rename_of_a_missing_file_is_not_found() {
        let (_store, mut transport) = serving_a_file_and_a_folder().await;

        let err = transport.rename("/gone.txt", "/b.txt").await.unwrap_err();

        assert!(
            matches!(err, crate::error::BlinkError::NotFound(_)),
            "{err}"
        );
        let _ = transport.close().await;
    }

    /// Without `posix-rename`, replacing a file used to mean deleting it and
    /// renaming the new one into place. When that rename failed too, for
    /// whatever made the first one fail, the old file was already gone.
    #[tokio::test]
    async fn a_replacement_that_fails_keeps_the_old_file() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/b.txt".to_string(), b"old b".to_vec());
        let (port, _c) = start_server(Arc::clone(&store)).await;
        let mut transport = connect(port).await;
        let raw = Arc::clone(&transport.transfer_session().await.unwrap().raw);

        let replaced =
            super::finalize_remote_rename(&raw, "a@test:1", false, "/gone.txt", "/b.txt").await;

        assert!(replaced.is_err());
        let files = store.lock().await;
        assert_eq!(files.get("/b.txt").map(Vec::as_slice), Some(&b"old b"[..]));
        assert!(
            !files.keys().any(|k| k.ends_with(".blink-old")),
            "the old file is put back, not left aside: {:?}",
            files.keys()
        );
        drop(files);
        let _ = transport.close().await;
    }

    /// A symlink whose target is gone is still there to rename. The check
    /// that the source exists used to stat it, which follows the link, so
    /// replacing a file with a dangling link failed as "not found".
    #[tokio::test]
    async fn a_dangling_symlink_can_be_renamed_over_a_file() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert(symlink_key("/link"), Vec::new());
            files.insert("/b.txt".to_string(), b"b".to_vec());
        }
        let (port, _c) = start_server(Arc::clone(&store)).await;
        let mut transport = connect(port).await;

        transport.rename_over("/link", "/b.txt").await.unwrap();

        let files = store.lock().await;
        let mut keys: Vec<&String> = files.keys().collect();
        keys.sort();
        assert_eq!(keys, [&symlink_key("/b.txt")]);
        drop(files);
        let _ = transport.close().await;
    }

    #[tokio::test]
    async fn renaming_over_from_a_source_that_is_gone_is_not_found() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/b.txt".to_string(), b"b".to_vec());
        let (port, _c) = start_server(Arc::clone(&store)).await;
        let mut transport = connect(port).await;

        let err = transport.rename_over("/gone", "/b.txt").await.unwrap_err();

        assert!(
            matches!(err, crate::error::BlinkError::NotFound(_)),
            "{err}"
        );
        assert_eq!(
            store.lock().await.get("/b.txt").map(Vec::as_slice),
            Some(&b"b"[..])
        );
        let _ = transport.close().await;
    }

    /// A folder where the upload is going is not the upload's to replace.
    /// Moved aside like a file, it would stay there: the fallback removes
    /// what it moved aside as a file, and a folder can't be.
    #[tokio::test]
    async fn an_upload_onto_a_folder_leaves_the_folder_alone() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/up.bin/".to_string(), Vec::new());
            files.insert("/up.bin/inner.txt".to_string(), b"mine".to_vec());
            files.insert("/up.bin.blink-part".to_string(), b"new".to_vec());
        }
        let (port, _c) = start_server(Arc::clone(&store)).await;
        let mut transport = connect(port).await;
        let raw = Arc::clone(&transport.transfer_session().await.unwrap().raw);

        let replaced =
            super::finalize_remote_rename(&raw, "a@test:2", false, "/up.bin.blink-part", "/up.bin")
                .await;

        assert!(replaced.is_err());
        let files = store.lock().await;
        assert!(files.contains_key("/up.bin/"), "{:?}", files.keys());
        assert_eq!(
            files.get("/up.bin/inner.txt").map(Vec::as_slice),
            Some(&b"mine"[..])
        );
        assert!(
            !files.keys().any(|k| k.contains(".blink-old")),
            "nothing is moved aside: {:?}",
            files.keys()
        );
        drop(files);
        let _ = transport.close().await;
    }

    /// The harness itself: it renames folders, so the test above shows the
    /// guard, not the server, keeping the folder in place.
    #[tokio::test]
    async fn the_harness_renames_a_folder_with_its_contents() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/a/".to_string(), Vec::new());
            files.insert("/a/f.txt".to_string(), b"f".to_vec());
        }
        let (port, _c) = start_server(Arc::clone(&store)).await;
        let mut transport = connect(port).await;

        transport.rename("/a", "/b").await.unwrap();

        let files = store.lock().await;
        let mut keys: Vec<&String> = files.keys().collect();
        keys.sort();
        assert_eq!(keys, ["/b/", "/b/f.txt"]);
        drop(files);
        let _ = transport.close().await;
    }

    /// Somebody else's `x.part` — a browser's, another tool's — sitting
    /// beside a download of `x` used to be deleted (it could not be
    /// identified as a partial of `x`) or truncated. blink's partials now
    /// have a name of their own, and a foreign `.part` is none of its
    /// business.
    #[tokio::test]
    async fn a_download_leaves_another_tools_part_file_alone() {
        let payload = pseudo_random(3 * SHORT_READ);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/report.pdf".to_string(), payload.clone());
        let (port, _c) = start_server(store).await;
        let mut transport = connect(port).await;

        let dir = std::env::temp_dir().join(format!("blink-foreign-part-{port}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let local = dir.join("report.pdf");
        let theirs = dir.join("report.pdf.part");
        std::fs::write(&theirs, b"someone else's partial").unwrap();

        transport
            .download("/report.pdf", &local, None)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&local).unwrap(), payload);
        assert_eq!(
            std::fs::read(&theirs).unwrap(),
            b"someone else's partial",
            "a file blink did not write must survive",
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = transport.close().await;
    }

    // ---- logins --------------------------------------------------------

    async fn kbd_answers_seen(store: &Store) -> Vec<String> {
        let store = store.lock().await;
        (0..)
            .map_while(|n| store.get(&kbd_answer_key(n)))
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect()
    }

    /// A server taking passwords only by keyboard-interactive (PAM, with
    /// `PasswordAuthentication no`) gets the password that way, as OpenSSH
    /// does. blink tried only the `password` method and failed.
    #[tokio::test]
    async fn a_password_is_given_by_keyboard_interactive_when_thats_the_only_way() {
        let _home = crate::paths::test_home();
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let port = start_server_with_login(store.clone(), Login::KbdPassword).await;

        connect_result(&test_session(port), "pw")
            .await
            .expect("logged in by keyboard-interactive");

        assert_eq!(kbd_answers_seen(&store).await, ["pw"]);
    }

    /// Asked again, the server is saying the password was wrong; answering
    /// again would only spend its login attempts.
    #[tokio::test]
    async fn a_wrong_password_is_given_to_keyboard_interactive_once() {
        let _home = crate::paths::test_home();
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let port = start_server_with_login(store.clone(), Login::KbdPassword).await;

        let err = connect_result(&test_session(port), "wrong")
            .await
            .err()
            .expect("the password is wrong");

        assert!(
            matches!(err, crate::error::BlinkError::AuthFailed(_)),
            "{err:?}"
        );
        assert!(
            err.to_string().contains("asked for the password again"),
            "{err}"
        );
        assert_eq!(kbd_answers_seen(&store).await, ["wrong"]);
    }

    /// A second factor is a question blink has no answer for: it says what
    /// was asked, and gives the password to nothing.
    #[tokio::test]
    async fn keyboard_interactive_asking_for_more_than_a_password_says_what() {
        let _home = crate::paths::test_home();
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let port = start_server_with_login(store.clone(), Login::KbdPasswordAndCode).await;

        let err = connect_result(&test_session(port), "pw")
            .await
            .err()
            .expect("blink can't answer a code");

        let msg = err.to_string();
        assert!(msg.contains("Verification code"), "{msg}");
        assert!(
            kbd_answers_seen(&store).await.is_empty(),
            "nothing answered"
        );
    }

    /// "rejected by server" was all a failed login said.
    #[tokio::test]
    async fn a_refused_password_says_which_methods_the_server_takes() {
        let _home = crate::paths::test_home();
        let port =
            start_server_with_login(Arc::new(Mutex::new(HashMap::new())), Login::KeysOnly).await;

        let err = connect_result(&test_session(port), "pw")
            .await
            .err()
            .expect("the server takes keys only");

        assert!(
            matches!(err, crate::error::BlinkError::AuthFailed(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("it accepts: publickey"), "{err}");
    }

    #[tokio::test]
    async fn a_password_that_needs_a_key_as_well_says_so() {
        let _home = crate::paths::test_home();
        let port =
            start_server_with_login(Arc::new(Mutex::new(HashMap::new())), Login::PasswordThenKey)
                .await;

        let err = connect_result(&test_session(port), "pw")
            .await
            .err()
            .expect("one method isn't enough here");

        let msg = err.to_string();
        assert!(msg.contains("wants another step as well"), "{msg}");
        assert!(msg.contains("publickey"), "{msg}");
    }

    #[test]
    fn keyboard_interactive_answers_one_hidden_prompt_once() {
        use russh::client::Prompt;
        let hidden = || Prompt {
            prompt: "Password: ".into(),
            echo: false,
        };
        assert!(super::kbd_answers(&[], "pw", false).unwrap().is_empty());
        assert!(super::kbd_answers(&[], "pw", true).unwrap().is_empty());
        assert_eq!(
            super::kbd_answers(&[hidden()], "pw", false).unwrap(),
            ["pw"]
        );
        assert!(super::kbd_answers(&[hidden()], "pw", true).is_err());
        let visible = Prompt {
            prompt: "Username: ".into(),
            echo: true,
        };
        assert!(super::kbd_answers(&[visible], "pw", false).is_err());
    }

    /// A folder above the download swapped for a planted symlink after the
    /// walk checked it, while the overwrite prompt was up, say: the download
    /// refuses before making anything.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_download_refuses_a_symlink_planted_above_it_since_the_walk() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/a.txt".to_string(), b"data".to_vec());
        let (port, _c) = start_server(store).await;
        let mut transport = connect(port).await;
        let home = crate::paths::test_home();
        let target = home.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, home.path().join("dl")).unwrap();

        // The test's own link stands in for another user's.
        crate::transport::EFFECTIVE_UID.set(Some(rustix::process::geteuid().as_raw() + 1));
        let result = transport
            .download("/a.txt", &home.path().join("dl/sub/a.txt"), None)
            .await;
        crate::transport::EFFECTIVE_UID.set(None);

        let err = result.expect_err("planted link above the file");
        assert!(err.to_string().contains("owned by another user"), "{err}");
        assert!(!target.join("sub").exists(), "nothing made through it");
    }

    // ---- uploads ------------------------------------------------------

    /// The partial's name is predictable, and a server's open follows a
    /// symlink: one planted there wrote the upload into its target.
    #[tokio::test]
    async fn an_upload_doesnt_write_through_a_symlink_planted_as_its_partial() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let part = crate::transport::remote_part_path("/drop/data.csv");
        {
            let mut files = store.lock().await;
            files.insert("/drop/".to_string(), Vec::new());
            files.insert("/home/victim".to_string(), b"precious".to_vec());
            files.insert(link_key(&part), b"/home/victim".to_vec());
        }
        let (port, _c) = start_server(store.clone()).await;
        let mut transport = connect(port).await;
        let home = crate::paths::test_home();
        let src = home.path().join("data.csv");
        std::fs::write(&src, b"a,b\n").unwrap();

        transport
            .upload(&src, "/drop/data.csv", None)
            .await
            .unwrap();

        let files = store.lock().await;
        assert_eq!(
            files.get("/home/victim").map(Vec::as_slice),
            Some(&b"precious"[..]),
            "the link's target is untouched"
        );
        assert_eq!(
            files.get("/drop/data.csv").map(Vec::as_slice),
            Some(&b"a,b\n"[..])
        );
        assert!(!files.contains_key(&link_key(&part)), "the link is gone");
    }

    /// In a sticky folder another user's link can't be removed, so only the
    /// exclusive create stands between the upload and the link's target.
    #[tokio::test]
    async fn an_upload_fails_rather_than_write_through_a_link_it_cant_remove() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let part = crate::transport::remote_part_path("/tmp/data.csv");
        {
            let mut files = store.lock().await;
            files.insert("/tmp/".to_string(), Vec::new());
            files.insert("/home/victim".to_string(), b"precious".to_vec());
            files.insert(link_key(&part), b"/home/victim".to_vec());
            files.insert(STICKY_LINKS_KEY.to_string(), Vec::new());
        }
        let (port, _c) = start_server(store.clone()).await;
        let mut transport = connect(port).await;
        let home = crate::paths::test_home();
        let src = home.path().join("data.csv");
        std::fs::write(&src, b"a,b\n").unwrap();

        transport
            .upload(&src, "/tmp/data.csv", None)
            .await
            .expect_err("the partial's name is taken");

        let files = store.lock().await;
        assert_eq!(
            files.get("/home/victim").map(Vec::as_slice),
            Some(&b"precious"[..])
        );
        assert!(!files.contains_key("/tmp/data.csv"));
    }

    /// A server that acknowledges writes it then drops: FTP checks `SIZE`
    /// after an upload, and SFTP renamed the short file into place.
    #[tokio::test]
    async fn an_upload_the_server_stored_short_is_not_put_in_place() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert(DROP_LATER_WRITES_KEY.to_string(), Vec::new());
        let (port, _c) = start_server(store.clone()).await;
        let mut transport = connect(port).await;
        let home = crate::paths::test_home();
        let src = home.path().join("big.bin");
        let payload = pseudo_random(3 * super::TRANSFER_CHUNK);
        std::fs::write(&src, &payload).unwrap();

        let err = transport
            .upload(&src, "/big.bin", None)
            .await
            .expect_err("the server kept less than was sent");

        assert!(err.to_string().contains("but the server stored"), "{err}");
        let files = store.lock().await;
        assert!(!files.contains_key("/big.bin"), "nothing in place");
        assert!(
            !files.contains_key(&crate::transport::remote_part_path("/big.bin")),
            "and the partial is cleared"
        );
    }

    /// Upload `bytes` to `remote` from a file of the test's own.
    async fn upload_bytes(
        transport: &mut SftpTransport,
        remote: &str,
        bytes: &[u8],
    ) -> crate::error::Result<()> {
        let home = crate::paths::test_home();
        let src = home.path().join("upload-source");
        std::fs::write(&src, bytes).unwrap();
        transport.upload(&src, remote, None).await
    }

    /// A store holding `/f.bin` with the contents `old`, and `faults`.
    async fn store_with_old_file(faults: &[&str]) -> Store {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/f.bin".to_string(), b"old".to_vec());
            for fault in faults {
                files.insert(fault.to_string(), Vec::new());
            }
        }
        store
    }

    fn ops_log(files: &HashMap<String, Vec<u8>>) -> Vec<String> {
        let log = files.get(OPS_LOG_KEY).cloned().unwrap_or_default();
        String::from_utf8(log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The upload is a new file renamed over the old one, and a new file
    /// gets the server's default mode: a private key came back readable by
    /// everyone, a script without its exec bit. The partial holds the same
    /// bytes, so it has the mode before it has any of them.
    #[tokio::test]
    async fn an_upload_over_a_file_keeps_its_permissions() {
        let store = store_with_old_file(&[OPS_LOG_KEY]).await;
        store
            .lock()
            .await
            .insert(mode_key("/f.bin"), b"600".to_vec());
        let (port, _c) = start_server(store.clone()).await;
        let mut transport = connect(port).await;

        upload_bytes(&mut transport, "/f.bin", b"new")
            .await
            .unwrap();

        let files = store.lock().await;
        assert_eq!(files.get("/f.bin").map(Vec::as_slice), Some(&b"new"[..]));
        assert_eq!(
            mode_of(&files, "/f.bin"),
            0o600,
            "mode {:o}",
            mode_of(&files, "/f.bin")
        );
        let part = crate::transport::remote_part_path("/f.bin");
        assert_eq!(
            ops_log(&files),
            [format!("chmod 600 {part}"), format!("write {part}")],
            "the mode is set before anything is written"
        );
    }

    /// As OpenSSH's `put` does: there is no mode to keep.
    #[tokio::test]
    async fn an_upload_to_a_new_name_takes_the_servers_default_permissions() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert(OPS_LOG_KEY.to_string(), Vec::new());
        let (port, _c) = start_server(store.clone()).await;
        let mut transport = connect(port).await;

        upload_bytes(&mut transport, "/new.bin", b"new")
            .await
            .unwrap();

        let files = store.lock().await;
        assert_eq!(files.get("/new.bin").map(Vec::as_slice), Some(&b"new"[..]));
        let part = crate::transport::remote_part_path("/new.bin");
        assert_eq!(ops_log(&files), [format!("write {part}")]);
    }

    /// Some servers refuse every chmod. The upload is what was asked for.
    #[tokio::test]
    async fn an_upload_still_lands_when_the_server_wont_set_permissions() {
        let store = store_with_old_file(&[REFUSE_SETSTAT_KEY]).await;
        store
            .lock()
            .await
            .insert(mode_key("/f.bin"), b"600".to_vec());
        let (port, _c) = start_server(store.clone()).await;
        let mut transport = connect(port).await;

        upload_bytes(&mut transport, "/f.bin", b"new")
            .await
            .unwrap();

        let files = store.lock().await;
        assert_eq!(files.get("/f.bin").map(Vec::as_slice), Some(&b"new"[..]));
    }

    /// After an upload that failed late: the old file is where it was, and
    /// the partial is gone.
    async fn assert_old_file_kept(store: &Store) {
        let files = store.lock().await;
        assert_eq!(
            files.get("/f.bin").map(Vec::as_slice),
            Some(&b"old"[..]),
            "the old file is untouched"
        );
        assert!(
            !files.contains_key(&crate::transport::remote_part_path("/f.bin")),
            "and the partial is cleared"
        );
    }

    /// Storage can report a full disk or a quota only when the data is
    /// flushed. The fsync's answer was thrown away, and the file renamed
    /// over the good one.
    #[tokio::test]
    async fn an_upload_whose_fsync_fails_is_not_put_in_place() {
        let store = store_with_old_file(&[FAIL_FSYNC_KEY]).await;
        let (port, _c) = start_server(store.clone()).await;
        let mut transport = connect(port).await;

        let err = upload_bytes(&mut transport, "/f.bin", b"new")
            .await
            .expect_err("the server could not store the file");

        assert!(err.to_string().contains("fsync"), "{err}");
        assert_old_file_kept(&store).await;
    }

    /// The control: an fsync that succeeds changes nothing.
    #[tokio::test]
    async fn an_upload_to_a_server_with_fsync_lands() {
        let store = store_with_old_file(&[FSYNC_KEY]).await;
        let (port, _c) = start_server(store.clone()).await;
        let mut transport = connect(port).await;

        upload_bytes(&mut transport, "/f.bin", b"new")
            .await
            .unwrap();

        let files = store.lock().await;
        assert_eq!(files.get("/f.bin").map(Vec::as_slice), Some(&b"new"[..]));
    }

    /// As above, for a failure reported when the file is closed, which is
    /// where a filesystem that writes behind reports one.
    #[tokio::test]
    async fn an_upload_whose_close_fails_is_not_put_in_place() {
        let store = store_with_old_file(&[FAIL_PART_CLOSE_KEY]).await;
        let (port, _c) = start_server(store.clone()).await;
        let mut transport = connect(port).await;

        let err = upload_bytes(&mut transport, "/f.bin", b"new")
            .await
            .expect_err("the server could not store the file");

        assert!(err.to_string().contains("close"), "{err}");
        assert_old_file_kept(&store).await;
    }

    /// No answer to the close is no word that the file was stored.
    #[tokio::test]
    async fn an_upload_whose_close_goes_unanswered_fails() {
        super::IDLE_TIMEOUT.set(std::time::Duration::from_millis(300));
        let store = store_with_old_file(&[STALL_PART_CLOSE_KEY]).await;
        let (port, _c) = start_server(store.clone()).await;
        let mut transport = connect(port).await;

        let err = with_timeout(
            upload_bytes(&mut transport, "/f.bin", b"new"),
            "the unanswered close to be given up on",
        )
        .await
        .expect_err("the server never said the file was stored");

        assert!(
            matches!(err, crate::error::BlinkError::Disconnected(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("close"), "{err}");
        assert_eq!(
            store.lock().await.get("/f.bin").map(Vec::as_slice),
            Some(&b"old"[..])
        );
    }

    /// The aside name is the same every time. One left behind (by a stall,
    /// or a remove that failed) refused the move aside, so that file could
    /// never be replaced again.
    #[tokio::test]
    async fn a_leftover_aside_file_doesnt_stop_a_file_being_replaced() {
        let store = store_with_old_file(&[]).await;
        let aside = crate::transport::remote_aside_path("/f.bin");
        store.lock().await.insert(aside.clone(), b"older".to_vec());
        let (port, _c) = start_server(store.clone()).await;
        let mut transport = connect(port).await;

        upload_bytes(&mut transport, "/f.bin", b"new")
            .await
            .unwrap();

        let files = store.lock().await;
        assert_eq!(files.get("/f.bin").map(Vec::as_slice), Some(&b"new"[..]));
        assert!(!files.contains_key(&aside), "nothing is left aside");
    }

    /// Where it can't be cleared, the error says which file is in the way:
    /// the name is one the user has never seen.
    #[tokio::test]
    async fn a_leftover_aside_file_that_cant_be_removed_is_named() {
        let store = store_with_old_file(&[]).await;
        let aside = crate::transport::remote_aside_path("/f.bin");
        {
            let mut files = store.lock().await;
            files.insert(aside.clone(), b"older".to_vec());
            files.insert(undeletable_key(&aside), Vec::new());
        }
        let (port, _c) = start_server(store.clone()).await;
        let mut transport = connect(port).await;

        let err = upload_bytes(&mut transport, "/f.bin", b"new")
            .await
            .expect_err("the aside name is taken");

        assert!(err.to_string().contains(&aside), "{err}");
        let files = store.lock().await;
        assert_eq!(files.get("/f.bin").map(Vec::as_slice), Some(&b"old"[..]));
        assert_eq!(files.get(&aside).map(Vec::as_slice), Some(&b"older"[..]));
    }

    /// Cancelling a transfer aborts its task, connection and all. Landing
    /// between the old file moving aside and the new one taking its name,
    /// that left nothing under the name, and said nothing.
    #[tokio::test]
    async fn a_cancel_while_replacing_a_file_still_puts_the_new_one_in_place() {
        let store = store_with_old_file(&[]).await;
        store
            .lock()
            .await
            .insert(SLOW_ASIDE_REPLY_KEY.to_string(), b"300".to_vec());
        let (port, _c) = start_server(store.clone()).await;
        let mut transport = connect(port).await;
        let home = crate::paths::test_home();
        let src = home.path().join("f.bin");
        std::fs::write(&src, b"new").unwrap();
        let aside = crate::transport::remote_aside_path("/f.bin");

        let job = tokio::spawn(async move { transport.upload(&src, "/f.bin", None).await });
        with_timeout(
            async {
                while !store.lock().await.contains_key(&aside) {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            },
            "the old file to be moved aside",
        )
        .await;
        job.abort();
        assert!(job.await.unwrap_err().is_cancelled());

        with_timeout(
            async {
                loop {
                    let files = store.lock().await;
                    if files.get("/f.bin").map(Vec::as_slice) == Some(&b"new"[..])
                        && !files.contains_key(&aside)
                    {
                        break;
                    }
                    drop(files);
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            },
            "the replacement to finish after the cancel",
        )
        .await;
    }

    /// A cancelled upload's destination is free at once, but its replace
    /// carries on. The same file queued again used to clear the partial
    /// and write it anew while that replace was still to rename it: here
    /// the first replace then found the second upload in its place and
    /// couldn't put the old file back, and on a server that answers in
    /// another order it put a half-written partial under the name.
    #[tokio::test]
    async fn an_upload_requeued_after_a_cancel_waits_for_the_replace_still_running() {
        let store = store_with_old_file(&[]).await;
        store
            .lock()
            .await
            .insert(SLOW_ASIDE_REPLY_KEY.to_string(), b"300".to_vec());
        let (port, _c) = start_server(store.clone()).await;
        let mut first = connect(port).await;
        let mut second = connect(port).await;
        let home = crate::paths::test_home();
        let src = home.path().join("f.bin");
        std::fs::write(&src, b"new").unwrap();
        let aside = crate::transport::remote_aside_path("/f.bin");

        let job = tokio::spawn(async move { first.upload(&src, "/f.bin", None).await });
        with_timeout(
            async {
                while !store.lock().await.contains_key(&aside) {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            },
            "the old file to be moved aside",
        )
        .await;
        job.abort();
        assert!(job.await.unwrap_err().is_cancelled());
        // No slow reply for the second upload's own replace.
        store.lock().await.remove(SLOW_ASIDE_REPLY_KEY);

        with_timeout(
            upload_bytes(&mut second, "/f.bin", b"newer"),
            "the second upload",
        )
        .await
        .unwrap();

        let files = store.lock().await;
        assert_eq!(files.get("/f.bin").map(Vec::as_slice), Some(&b"newer"[..]));
        let left: Vec<&String> = files.keys().filter(|k| k.contains(".blink-")).collect();
        assert!(left.is_empty(), "both replaces ran to their end: {left:?}");
    }

    /// The wait has the deadline every step has. Past it the upload fails
    /// before it has touched the partial the replace is using.
    #[tokio::test]
    async fn an_upload_gives_up_on_a_replace_that_never_ends() {
        super::IDLE_TIMEOUT.set(std::time::Duration::from_millis(300));
        let store = store_with_old_file(&[]).await;
        let part = crate::transport::remote_part_path("/f.bin");
        store.lock().await.insert(part.clone(), b"theirs".to_vec());
        let (port, _c) = start_server(store.clone()).await;
        let mut transport = connect(port).await;
        let origin = crate::transport::origin_of(&test_session(port));
        let _replacing = crate::transport::REPLACES.enter(&origin, "/f.bin");

        let err = with_timeout(
            upload_bytes(&mut transport, "/f.bin", b"new"),
            "the wait to be given up on",
        )
        .await
        .expect_err("the file is still being replaced");

        assert!(err.to_string().contains("still being replaced"), "{err}");
        let files = store.lock().await;
        assert_eq!(files.get("/f.bin").map(Vec::as_slice), Some(&b"old"[..]));
        assert_eq!(files.get(&part).map(Vec::as_slice), Some(&b"theirs"[..]));
    }

    /// A listing is read until the server says it has ended, and one that
    /// never says so grew until memory ran out: each reply comes in time,
    /// so no deadline fires.
    #[tokio::test]
    async fn a_listing_that_never_ends_is_refused() {
        super::LISTING_CAP.set(256 * 1024);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/big/".to_string(), Vec::new());
            files.insert(ENDLESS_LISTING_KEY.to_string(), Vec::new());
        }
        let (port, _c) = start_server(store).await;
        let mut transport = connect(port).await;

        let err = with_timeout(transport.list("/big"), "the listing to be given up on")
            .await
            .expect_err("a listing past the cap is refused");

        assert!(err.to_string().contains("/big"), "{err}");
        assert!(err.to_string().contains("too large"), "{err}");
    }

    /// The recursive delete reads listings the same way.
    #[tokio::test]
    async fn a_recursive_delete_gives_up_on_a_listing_that_never_ends() {
        super::LISTING_CAP.set(256 * 1024);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/big/".to_string(), Vec::new());
            files.insert(ENDLESS_LISTING_KEY.to_string(), Vec::new());
        }
        let (port, _c) = start_server(store).await;
        let mut transport = connect(port).await;

        let err = with_timeout(
            transport.delete_dir("/big", true),
            "the listing to be given up on",
        )
        .await
        .expect_err("a listing past the cap is refused");

        assert!(err.to_string().contains("too large"), "{err}");
    }

    /// The cap is on one listing, not on the connection: a folder is still
    /// listed after more than the cap has gone by in earlier ones.
    #[tokio::test]
    async fn the_listing_cap_is_counted_for_each_listing() {
        let store = wide_store(300).await;
        let (port, _c) = start_server(store).await;
        let mut transport = connect(port).await;
        let one = {
            let before = transport
                .received
                .load(std::sync::atomic::Ordering::Relaxed);
            transport.list("/wide").await.unwrap();
            transport
                .received
                .load(std::sync::atomic::Ordering::Relaxed)
                - before
        };
        super::LISTING_CAP.set(one + one / 2);

        for _ in 0..3 {
            let listing = transport.list("/wide").await.unwrap();
            assert_eq!(listing.entries.len(), 300);
        }
    }

    /// Folder operations had russh-sftp's 10 s limit while transfers had the
    /// idle deadline; now they share it. A 1 s deadline here, and a reply
    /// taking 3 s, fails in about a second rather than waiting ten.
    #[tokio::test]
    async fn folder_operations_share_the_transfers_deadline() {
        super::IDLE_TIMEOUT.set(std::time::Duration::from_secs(1));
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/a.txt".to_string(), b"x".to_vec());
            files.insert(IO_DELAY_KEY.to_string(), b"3000".to_vec());
        }
        let (port, _c) = start_server(store).await;
        let mut transport = connect(port).await;

        let started = std::time::Instant::now();
        let err = transport
            .read_to_bytes("/a.txt", crate::preview::IMAGE_VIEW_LIMIT)
            .await
            .expect_err("the server took too long");

        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "took {:?}: {err}",
            started.elapsed()
        );
    }

    /// The remote mirror: an upload of `x` opened `x.part` with TRUNCATE and
    /// removed it on failure, whoever it belonged to.
    #[tokio::test]
    async fn an_upload_leaves_a_remote_part_file_alone() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/data.csv.part".to_string(), b"theirs".to_vec());
        let (port, _c) = start_server(store.clone()).await;
        let mut transport = connect(port).await;

        let src = std::env::temp_dir().join(format!("blink-upload-src-{port}.csv"));
        std::fs::write(&src, b"a,b\n1,2\n").unwrap();
        transport.upload(&src, "/data.csv", None).await.unwrap();

        let files = store.lock().await;
        assert_eq!(
            files.get("/data.csv").map(Vec::as_slice),
            Some(&b"a,b\n1,2\n"[..])
        );
        assert_eq!(
            files.get("/data.csv.part").map(Vec::as_slice),
            Some(&b"theirs"[..]),
            "a remote file blink did not write must survive",
        );
        drop(files);
        let _ = std::fs::remove_file(&src);
        let _ = transport.close().await;
    }

    /// A `.blink-part` left behind by a download of a *different* remote file must
    /// never be resumed into the current one. Before the provenance check,
    /// this appended B's tail to A's head and renamed the result into place
    /// as a completed download of B.
    #[tokio::test]
    async fn a_partial_from_another_file_is_not_resumed_into_this_one() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let a_bytes = pseudo_random(40_000);
        let b_bytes = pseudo_random(52_000)
            .into_iter()
            .map(|b| b ^ 0xA5) // make B unmistakably different from A
            .collect::<Vec<u8>>();
        store
            .lock()
            .await
            .insert("/a.bin".to_string(), a_bytes.clone());
        store
            .lock()
            .await
            .insert("/b.bin".to_string(), b_bytes.clone());

        let (port, _c) = start_server(store).await;
        let mut transport = connect(port).await;

        let dst = std::env::temp_dir().join(format!("blink-prov-{port}.bin"));
        let part = crate::transport::part_path(&dst);
        let meta = crate::transport::part_meta_path(&dst);
        for f in [&dst, &part, &meta] {
            let _ = tokio::fs::remove_file(f).await;
        }

        // Simulate an interrupted download of /a.bin: a partial plus the
        // sidecar naming where those bytes came from.
        tokio::fs::write(&part, &a_bytes[..10_000]).await.unwrap();
        crate::transport::write_part_meta(
            &dst,
            "/a.bin",
            harness_stamp(a_bytes.len()),
            &crate::transport::origin_of(&test_session(port)),
        )
        .await;

        // Now download a different remote file to the same local name.
        transport
            .download("/b.bin", &dst, None)
            .await
            .expect("download should succeed");

        let got = tokio::fs::read(&dst).await.unwrap();
        assert_eq!(
            got.len(),
            b_bytes.len(),
            "the stale partial must not have been prepended",
        );
        assert!(got == b_bytes, "downloaded bytes must be exactly /b.bin");
        assert!(
            !tokio::fs::try_exists(&meta).await.unwrap_or(false),
            "the sidecar must be cleared once the download lands",
        );

        for f in [&dst, &part, &meta] {
            let _ = tokio::fs::remove_file(f).await;
        }
        let _ = transport.close().await;
    }

    /// The other half: a partial that *is* this file must still be resumed,
    /// or the provenance check would have turned resume off entirely.
    #[tokio::test]
    async fn a_partial_of_this_file_is_resumed_and_completes_correctly() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let bytes = pseudo_random(40_000);
        store
            .lock()
            .await
            .insert("/c.bin".to_string(), bytes.clone());

        let (port, _c) = start_server(store).await;
        let mut transport = connect(port).await;

        let dst = std::env::temp_dir().join(format!("blink-prov-ok-{port}.bin"));
        let part = crate::transport::part_path(&dst);
        let meta = crate::transport::part_meta_path(&dst);
        for f in [&dst, &part, &meta] {
            let _ = tokio::fs::remove_file(f).await;
        }

        // The partial's bytes are marked (inverted), so the result shows
        // whether they were kept: a download that restarted from zero would
        // land the source unchanged and pass a plain equality check.
        let head: Vec<u8> = bytes[..15_000].iter().map(|b| !b).collect();
        tokio::fs::write(&part, &head).await.unwrap();
        crate::transport::write_part_meta(
            &dst,
            "/c.bin",
            harness_stamp(bytes.len()),
            &crate::transport::origin_of(&test_session(port)),
        )
        .await;

        transport
            .download("/c.bin", &dst, None)
            .await
            .expect("download should succeed");

        let got = tokio::fs::read(&dst).await.unwrap();
        assert_eq!(got.len(), bytes.len(), "resumed file has the wrong length");
        assert!(
            got[..15_000] == head[..],
            "the partial must be continued, not restarted"
        );
        assert!(
            got[15_000..] == bytes[15_000..],
            "the tail must come from the source at the offset"
        );

        for f in [&dst, &part, &meta] {
            let _ = tokio::fs::remove_file(f).await;
        }
        let _ = transport.close().await;
    }

    /// The dispatcher's connection pool must reuse one connection across
    /// sequential jobs instead of opening a fresh SSH session per job.
    /// Two downloads at parallelism 1 run strictly back-to-back, so the
    /// server must see exactly one TCP connection.
    #[tokio::test]
    async fn dispatcher_reuses_pooled_connection_across_jobs() {
        use crate::transfer::{Dispatcher, TransferEvent, TransferManager, TransferState};
        use crate::tui::event::AppEvent;

        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/a.bin".to_string(), pseudo_random(100_000));
        store
            .lock()
            .await
            .insert("/b.bin".to_string(), pseudo_random(100_000));

        let (port, connects) = start_server(store).await;

        let session = Session {
            name: "disp".to_string(),
            protocol: Protocol::Sftp,
            host: "127.0.0.1".to_string(),
            port,
            username: "tester".to_string(),
            remote_dir: "/".to_string(),
            local_dir: None,
            auth: AuthMethod::Password,
            parallel_downloads: None,
            theme: None,
            accept_invalid_certs: false,
            cert_sha256: None,
            upload_mode: None,
            file: None,
        };

        let dir = std::env::temp_dir().join(format!("blink-disp-{port}"));
        let _ = tokio::fs::create_dir_all(&dir).await;
        let a_dst = dir.join("a.bin");
        let b_dst = dir.join("b.bin");
        for f in [&a_dst, &b_dst] {
            let _ = tokio::fs::remove_file(f).await;
            let _ = tokio::fs::remove_file(crate::transport::part_path(f)).await;
        }

        let (manager, mut events_rx) = TransferManager::new(1);
        manager
            .enqueue_download("/a.bin".to_string(), a_dst.clone())
            .expect("queue a");
        manager
            .enqueue_download("/b.bin".to_string(), b_dst.clone())
            .expect("queue b");

        let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<AppEvent>();
        let dispatcher = Dispatcher::spawn(
            manager.clone(),
            session,
            Some(zeroize::Zeroizing::new("pw".to_string())),
            ev_tx,
            crate::known_hosts::SessionTrust::new(),
            Default::default(),
        );

        // Drive both event streams: answer host-key prompts (the ephemeral
        // test host is always unknown) and count completed transfers.
        let mut completed = 0usize;
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                tokio::select! {
                    Some(ev) = ev_rx.recv() => {
                        if let AppEvent::HostKeyUnknown { decision_tx, .. } = ev {
                            let _ = decision_tx.send(HostKeyDecision::AcceptOnce);
                        }
                    }
                    Some(te) = events_rx.recv() => match te {
                        TransferEvent::Complete(_) => {
                            completed += 1;
                            if completed == 2 {
                                break;
                            }
                        }
                        TransferEvent::Failed { error, .. } => {
                            panic!("transfer failed: {error}");
                        }
                        _ => {}
                    },
                }
            }
        })
        .await
        .expect("both downloads should complete within 30s");

        dispatcher.shutdown().await;

        assert_eq!(
            connects.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "second job should reuse the pooled connection, not reconnect"
        );

        // Every dispatched job must land in a terminal state. A job left
        // Active after shutdown means its worker returned without marking it
        // — the symptom of the abort-handle registration race.
        for job in manager.snapshot() {
            assert!(
                matches!(job.state, TransferState::Complete),
                "job {} left in non-terminal state {:?}",
                job.id,
                job.state
            );
        }

        for f in [&a_dst, &b_dst] {
            let _ = tokio::fs::remove_file(f).await;
        }
    }

    /// Build a self-signed SSH *host* certificate. Nothing validates it — the
    /// point is only that the callback receives the `Certificate` variant.
    /// `Builder::sign` refuses an empty principal list ("golden ticket"), so
    /// `all_principals_valid` is set explicitly.
    fn host_certificate() -> russh::keys::ssh_key::Certificate {
        use russh::keys::ssh_key::certificate::{Builder, CertType};

        let ca = russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
            .unwrap();
        let subject =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
                .unwrap();

        let mut builder = Builder::new(
            [0u8; 16],
            subject.public_key().key_data().clone(),
            0,
            u64::MAX >> 1,
        )
        .unwrap();
        builder.cert_type(CertType::Host).unwrap();
        builder.all_principals_valid().unwrap();
        builder.key_id("blink-test").unwrap();
        builder.sign(&ca).unwrap()
    }

    /// A server presenting an SSH host *certificate* must be refused. blink's
    /// known_hosts stores host -> (key type, base64 key) and has no
    /// @cert-authority support, so it cannot validate a certificate's CA
    /// signature, principals, or validity window. TOFU-pinning one would look
    /// like verification while checking none of that; russh 0.60 could not
    /// surface a certificate here at all, so refusing preserves behaviour.
    #[tokio::test]
    async fn a_host_certificate_is_refused() {
        use russh::client::Handler as _;
        use russh::keys::PublicKeyOrCertificate;

        let (ev_tx, mut ev_rx) =
            tokio::sync::mpsc::unbounded_channel::<crate::tui::event::AppEvent>();
        let mut handler = super::KnownHostsHandler {
            host: "example.test".to_string(),
            port: 22,
            event_tx: Some(ev_tx),
            trust: crate::known_hosts::SessionTrust::new(),
            user_wait: crate::transport::UserWait::new().0,
        };

        let accepted = handler
            .check_server_key(&PublicKeyOrCertificate::Certificate(host_certificate()))
            .await
            .expect("the callback itself must not error");

        assert!(!accepted, "a host certificate must be refused");

        let ev = ev_rx
            .try_recv()
            .expect("the rejection must reach the TUI, not just the log");
        match ev {
            crate::tui::event::AppEvent::HostCertificateRejected { host } => {
                assert_eq!(host, "example.test");
            }
            // Naming the wrong variant matters more than counting events,
            // and `AppEvent` is deliberately not `Debug`, so spell out the
            // one variant that must never appear here.
            crate::tui::event::AppEvent::HostKeyUnknown { .. } => {
                panic!("a certificate must not raise the trust-on-first-use prompt")
            }
            _ => panic!("expected AppEvent::HostCertificateRejected"),
        }
    }

    /// An unknown key with nobody answering yet: the handler under test,
    /// the key it was shown, and the channels around it.
    fn prompting_handler() -> (
        super::KnownHostsHandler,
        russh::keys::PublicKeyOrCertificate,
        tokio::sync::mpsc::UnboundedReceiver<crate::tui::event::AppEvent>,
        tokio::sync::watch::Receiver<bool>,
    ) {
        let (ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel();
        let (user_wait, waiting) = crate::transport::UserWait::new();
        let handler = super::KnownHostsHandler {
            host: "example.test".to_string(),
            port: 22,
            event_tx: Some(ev_tx),
            trust: crate::known_hosts::SessionTrust::new(),
            user_wait,
        };
        let key = russh::keys::PrivateKey::from_openssh(super::super::sftp_test_keys::ED25519_KEY)
            .unwrap()
            .public_key()
            .clone();
        let presented = russh::keys::PublicKeyOrCertificate::PublicKey {
            key,
            hash_alg: None,
        };
        (handler, presented, ev_rx, waiting)
    }

    /// The connect deadline must not run while the user reads a fingerprint,
    /// so the handler says when it is waiting on them — and stops saying so
    /// once they answer.
    #[tokio::test]
    async fn the_handler_signals_while_the_prompt_waits() {
        use russh::client::Handler as _;
        let _home = crate::paths::test_home();
        let (mut handler, presented, mut ev_rx, mut waiting) = prompting_handler();

        let check = tokio::spawn(async move { handler.check_server_key(&presented).await });
        let Some(crate::tui::event::AppEvent::HostKeyUnknown { decision_tx, .. }) =
            ev_rx.recv().await
        else {
            panic!("an unknown key must raise the prompt");
        };
        assert!(
            *waiting.borrow_and_update(),
            "the prompt is open, so the deadline must be paused",
        );

        let _ = decision_tx.send(crate::transport::HostKeyDecision::AcceptOnce);
        assert!(check.await.unwrap().unwrap(), "accepted once");
        assert!(!*waiting.borrow(), "answered, so the deadline runs again");
    }

    /// The next event the handler sent, which must be a known_hosts
    /// problem: its message and whether it refused the connection.
    fn store_problem(
        ev_rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::tui::event::AppEvent>,
    ) -> (String, bool) {
        match ev_rx.try_recv() {
            Ok(crate::tui::event::AppEvent::HostKeyStoreProblem { message, refused }) => {
                (message, refused)
            }
            _ => panic!("expected AppEvent::HostKeyStoreProblem"),
        }
    }

    /// A known_hosts blink couldn't read refused every connection with the
    /// reason only in the debug log, a sink by default.
    #[tokio::test]
    async fn an_unreadable_known_hosts_refuses_and_says_why() {
        use russh::client::Handler as _;
        let _home = crate::paths::test_home();
        let path = crate::known_hosts::known_hosts_path().unwrap();
        std::fs::create_dir(&path).unwrap();
        let (mut handler, presented, mut ev_rx, _waiting) = prompting_handler();

        assert!(!handler.check_server_key(&presented).await.unwrap());

        let (message, refused) = store_problem(&mut ev_rx);
        assert!(refused);
        assert!(
            message.contains("could not check example.test"),
            "{message}"
        );
        assert!(message.contains(&path.display().to_string()), "{message}");
    }

    /// A save that failed was logged only to `tracing`, and the key wasn't
    /// trusted for the session either, so every transfer worker asked again.
    #[tokio::test]
    async fn a_failed_save_still_trusts_the_key_for_the_session() {
        use russh::client::Handler as _;
        let _home = crate::paths::test_home();
        // The store's lock can't be taken, so `append` fails; reading works.
        std::fs::create_dir(crate::paths::root_dir().unwrap().join("known_hosts.lock")).unwrap();
        let (mut handler, presented, mut ev_rx, _waiting) = prompting_handler();
        let trust = handler.trust.clone();
        let russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } = &presented else {
            unreachable!()
        };
        let key_b64 = super::host_key_b64(key.to_bytes()).unwrap();

        let check = tokio::spawn(async move { handler.check_server_key(&presented).await });
        let Some(crate::tui::event::AppEvent::HostKeyUnknown { decision_tx, .. }) =
            ev_rx.recv().await
        else {
            panic!("an unknown key must raise the prompt");
        };
        let _ = decision_tx.send(crate::transport::HostKeyDecision::AcceptAndSave);
        assert!(check.await.unwrap().unwrap(), "accepted, as the user chose");

        let (message, refused) = store_problem(&mut ev_rx);
        assert!(!refused);
        assert!(message.contains("could not save it"), "{message}");
        assert_eq!(
            trust.check("example.test", 22, "ssh-ed25519", &key_b64),
            crate::known_hosts::KeyStatus::Trusted,
            "the workers that follow don't ask again",
        );
    }

    /// Another blink saved a different key for the host while the prompt
    /// was open: saving this one too would leave both trusted.
    #[tokio::test]
    async fn a_key_saved_elsewhere_while_deciding_refuses_the_connection() {
        use russh::client::Handler as _;
        let _home = crate::paths::test_home();
        let (mut handler, presented, mut ev_rx, _waiting) = prompting_handler();
        let trust = handler.trust.clone();
        let russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } = &presented else {
            unreachable!()
        };
        let key_b64 = super::host_key_b64(key.to_bytes()).unwrap();

        let check = tokio::spawn(async move { handler.check_server_key(&presented).await });
        let Some(crate::tui::event::AppEvent::HostKeyUnknown { decision_tx, .. }) =
            ev_rx.recv().await
        else {
            panic!("an unknown key must raise the prompt");
        };
        let other = "AAAAC3NzaC1lZDI1NTE5AAAAIOtherkey";
        crate::known_hosts::append("example.test", 22, "ssh-ed25519", other).unwrap();
        let _ = decision_tx.send(crate::transport::HostKeyDecision::AcceptAndSave);

        assert!(!check.await.unwrap().unwrap(), "refused");
        let (message, refused) = store_problem(&mut ev_rx);
        assert!(refused);
        assert!(message.contains("while you were deciding"), "{message}");
        assert_eq!(
            trust.check("example.test", 22, "ssh-ed25519", &key_b64),
            crate::known_hosts::KeyStatus::Unknown,
            "and nothing was trusted for the session",
        );
    }

    /// Nobody answering is not an open-ended pause: the prompt expires on
    /// its own limit, rejects the key, and ends the pause.
    #[tokio::test(start_paused = true)]
    async fn an_unanswered_prompt_expires_and_ends_the_pause() {
        use russh::client::Handler as _;
        let _home = crate::paths::test_home();
        let (mut handler, presented, mut ev_rx, waiting) = prompting_handler();

        let started = tokio::time::Instant::now();
        let check = tokio::spawn(async move { handler.check_server_key(&presented).await });
        // Hold the decision sender unanswered: dropping it would read as an
        // immediate reject rather than as a user who never answers.
        let _unanswered = match ev_rx.recv().await {
            Some(crate::tui::event::AppEvent::HostKeyUnknown { decision_tx, .. }) => decision_tx,
            _ => panic!("an unknown key must raise the prompt"),
        };

        assert!(!check.await.unwrap().unwrap(), "an expired prompt rejects");
        assert_eq!(
            started.elapsed(),
            crate::transport::HOST_KEY_DECISION_TIMEOUT,
            "it waits the prompt's own limit, no less",
        );
        assert!(!*waiting.borrow(), "and ends the pause");
    }

    /// A key on a `@revoked` line is refused without a prompt, even when the
    /// user accepted it once this session, and the TUI is told why.
    #[tokio::test]
    async fn a_revoked_key_is_refused_without_a_prompt() {
        use base64::Engine as _;
        use russh::client::Handler as _;
        let _home = crate::paths::test_home();
        let (mut handler, presented, mut ev_rx, _waiting) = prompting_handler();
        let russh::keys::PublicKeyOrCertificate::PublicKey { key, .. } = &presented else {
            unreachable!()
        };
        let key_type = key.algorithm().as_str().to_string();
        let b64 = base64::engine::general_purpose::STANDARD.encode(key.to_bytes().unwrap());
        std::fs::write(
            crate::known_hosts::known_hosts_path().unwrap(),
            format!("@revoked * {key_type} {b64}\n"),
        )
        .unwrap();
        handler.trust.trust("example.test", 22, &key_type, &b64);

        assert!(!handler.check_server_key(&presented).await.unwrap());
        match ev_rx.try_recv() {
            Ok(crate::tui::event::AppEvent::HostKeyRevoked { host, .. }) => {
                assert_eq!(host, "example.test");
            }
            _ => panic!("expected AppEvent::HostKeyRevoked"),
        }
    }

    // ---- ssh-agent login --------------------------------------------------
    //
    // `try_agent_identities` is what every platform's agent branch runs, so
    // these pin how an agent login fails and succeeds without a real agent:
    // russh's own agent server, over an in-memory pipe.

    /// An agent holding `keys` (OpenSSH private keys).
    async fn agent_holding(
        keys: &[&str],
    ) -> russh::keys::agent::client::AgentClient<tokio::io::DuplexStream> {
        let (client_end, server_end) = tokio::io::duplex(64 * 1024);
        let listener = futures::stream::iter([Ok(server_end)]);
        tokio::spawn(russh::keys::agent::server::serve(listener, ()));
        let mut agent = russh::keys::agent::client::AgentClient::connect(client_end);
        for k in keys {
            let key = russh::keys::PrivateKey::from_openssh(k).unwrap();
            agent.add_identity(&key, &[]).await.unwrap();
        }
        agent
    }

    /// A client handle to the test server on `port`, host key verified (as
    /// trusted once) but not yet authenticated.
    async fn unauthenticated_handle(port: u16) -> russh::client::Handle<super::KnownHostsHandler> {
        use base64::Engine as _;
        let host_key =
            russh::keys::PrivateKey::from_openssh(super::super::sftp_test_keys::ED25519_KEY)
                .unwrap()
                .public_key()
                .clone();
        let trust = crate::known_hosts::SessionTrust::new();
        trust.trust(
            "127.0.0.1",
            port,
            host_key.algorithm().as_str(),
            &base64::engine::general_purpose::STANDARD.encode(host_key.to_bytes().unwrap()),
        );
        let handler = super::KnownHostsHandler {
            host: "127.0.0.1".to_string(),
            port,
            event_tx: None,
            trust,
            user_wait: crate::transport::UserWait::new().0,
        };
        let config = Arc::new(russh::client::Config::default());
        russh::client::connect(config, ("127.0.0.1", port), handler)
            .await
            .expect("connect to the test server")
    }

    #[tokio::test]
    async fn an_agent_login_succeeds_with_a_key_the_server_accepts() {
        let _home = crate::paths::test_home();
        let (port, _c) = start_server(Arc::new(Mutex::new(HashMap::new()))).await;
        let mut handle = unauthenticated_handle(port).await;
        let mut agent = agent_holding(&[super::super::sftp_test_keys::ED25519_KEY]).await;

        super::try_agent_identities(&mut handle, "tester", &mut agent)
            .await
            .expect("the agent's key is accepted");
    }

    #[tokio::test]
    async fn an_empty_agent_says_so_and_how_to_fix_it() {
        let _home = crate::paths::test_home();
        let (port, _c) = start_server(Arc::new(Mutex::new(HashMap::new()))).await;
        let mut handle = unauthenticated_handle(port).await;
        let mut agent = agent_holding(&[]).await;

        let err = super::try_agent_identities(&mut handle, "tester", &mut agent)
            .await
            .expect_err("nothing to offer");
        assert!(err.contains("no identities loaded"), "{err}");
        assert!(err.contains(super::AGENT_EMPTY_HINT), "{err}");
    }

    /// Every key is offered before giving up, and the failure says that it
    /// was the keys, not the agent, that didn't work.
    #[tokio::test]
    async fn an_agent_login_reports_when_every_key_is_refused() {
        let _home = crate::paths::test_home();
        let port = start_server_rejecting_keys(Arc::new(Mutex::new(HashMap::new()))).await;
        let mut handle = unauthenticated_handle(port).await;
        let mut agent = agent_holding(&[
            super::super::sftp_test_keys::ED25519_KEY,
            super::super::sftp_test_keys::ECDSA_KEY,
        ])
        .await;

        let err = super::try_agent_identities(&mut handle, "tester", &mut agent)
            .await
            .expect_err("the server refuses every key");
        assert!(err.starts_with("ssh-agent: no identity accepted"), "{err}");
    }
}
