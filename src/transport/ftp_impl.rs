//! Shared FTP/FTPS transport logic.
//!
//! Both `FtpTransport` and `FtpsTransport` wrap `ImplAsyncFtpStream<T>` with
//! different `T` parameters (`AsyncNoTlsStream` vs `AsyncRustlsStream`).
//! Since the generic struct provides identical methods regardless of `T`,
//! this module provides a macro that generates a full [`Transport`] impl
//! for any wrapper type that has a `stream: Option<ImplAsyncFtpStream<T>>`
//! field, a `broken: bool` field, and an `async fn reopen(&mut self)` that
//! replaces `stream` with a fresh connection and login.
//!
//! [`Transport`]: crate::transport::Transport

macro_rules! delegate_ftp_transport {
    ($ty:ty, $proto_variant:ident) => {
        /// Reconnection. suppaftp's calls are not cancellation-safe: one cut
        /// short by `timed_ftp`'s deadline, or dropped by its caller, can
        /// leave the client out of step with the server — at worst still
        /// believing a data connection is open, so every later data command
        /// fails. And a call that ends in `Disconnected` has lost the
        /// connection outright. Either way the connection is not reused:
        /// the next call opens a fresh one, with the session and password
        /// the transport kept, before it runs. The call that broke it is not
        /// retried; it may have just waited out a minute-long deadline.
        ///
        /// A call can also keep the connection for itself, leaving `stream`
        /// empty: an upload does while it replaces a file, when a command
        /// went unanswered after the upload was already in place — the
        /// upload succeeded, so no error says the connection is spent — or
        /// when its caller was dropped and it is finishing alone. See
        /// `rename_into_place_to_the_end`.
        impl $ty {
            /// Reconnect if the last call left the connection broken, then
            /// count it broken until the call about to run settles, so a
            /// call that never finishes leaves it broken too.
            ///
            /// The reconnect gets the connect deadline. Without one, a
            /// server that accepted the connection and then went quiet held
            /// the call — and with it the browsing connection's lock, which
            /// every remote action waits on — until the OS gave up.
            async fn begin_call(&mut self) -> $crate::error::Result<()> {
                if self.broken {
                    let limit = $crate::transport::ftp_impl::reconnect_timeout();
                    match tokio::time::timeout(limit, self.reopen()).await {
                        Ok(reopened) => reopened?,
                        Err(_) => {
                            return Err($crate::error::BlinkError::disconnected(format!(
                                "reconnect: no answer in {}s",
                                limit.as_secs(),
                            )));
                        }
                    }
                }
                self.broken = true;
                Ok(())
            }

            fn settle<T>(&mut self, result: $crate::error::Result<T>) -> $crate::error::Result<T> {
                self.broken = self.stream.is_none()
                    || matches!(result, Err($crate::error::BlinkError::Disconnected(_)));
                result
            }
        }

        #[async_trait::async_trait]
        impl $crate::transport::Transport for $ty {
            fn protocol(&self) -> $crate::session::Protocol {
                $crate::session::Protocol::$proto_variant
            }

            async fn list(
                &mut self,
                remote_path: &str,
            ) -> $crate::error::Result<$crate::transport::Listing> {
                self.begin_call().await?;
                let stream = $crate::transport::ftp_impl::live(&mut self.stream)?;
                let result = $crate::transport::ftp_impl::ftp_list(stream, remote_path).await;
                self.settle(result)
            }

            async fn download(
                &mut self,
                remote_path: &str,
                local_path: &std::path::Path,
                progress: Option<
                    tokio::sync::mpsc::UnboundedSender<$crate::transport::ProgressUpdate>,
                >,
            ) -> $crate::error::Result<()> {
                self.begin_call().await?;
                let origin = $crate::transport::origin_of(&self.session);
                let stream = $crate::transport::ftp_impl::live(&mut self.stream)?;
                let result = $crate::transport::ftp_impl::ftp_download(
                    stream,
                    remote_path,
                    local_path,
                    progress,
                    &origin,
                )
                .await;
                self.settle(result)
            }

            async fn upload(
                &mut self,
                local_path: &std::path::Path,
                remote_path: &str,
                progress: Option<
                    tokio::sync::mpsc::UnboundedSender<$crate::transport::ProgressUpdate>,
                >,
            ) -> $crate::error::Result<()> {
                self.begin_call().await?;
                let origin = $crate::transport::origin_of(&self.session);
                let result = $crate::transport::ftp_impl::ftp_upload(
                    &mut self.stream,
                    local_path,
                    remote_path,
                    progress,
                    &origin,
                )
                .await;
                self.settle(result)
            }

            async fn upload_direct(
                &mut self,
                local_path: &std::path::Path,
                remote_path: &str,
                progress: Option<
                    tokio::sync::mpsc::UnboundedSender<$crate::transport::ProgressUpdate>,
                >,
            ) -> $crate::error::Result<()> {
                self.begin_call().await?;
                let origin = $crate::transport::origin_of(&self.session);
                let stream = $crate::transport::ftp_impl::live(&mut self.stream)?;
                let result = $crate::transport::ftp_impl::ftp_upload_direct(
                    stream,
                    local_path,
                    remote_path,
                    progress,
                    &origin,
                )
                .await;
                self.settle(result)
            }

            async fn probe_upload_folder(
                &mut self,
                dir: &str,
            ) -> $crate::error::Result<$crate::transport::ProbeReport> {
                self.begin_call().await?;
                let stream = $crate::transport::ftp_impl::live(&mut self.stream)?;
                let result =
                    $crate::transport::ftp_impl::ftp_probe_upload_folder(stream, dir).await;
                self.settle(result)
            }

            async fn rename(&mut self, from: &str, to: &str) -> $crate::error::Result<()> {
                // RNTO replaces an existing target where the server permits
                // overwriting (vsftpd does), but a plain rename is one the
                // user did not confirm as an overwrite: a target that turned
                // up since the listing must stop it, as SFTP's RENAME does.
                // FTP has no rename that refuses, so ask first. The window
                // between the two is a round trip, not the minutes since the
                // listing.
                $crate::transport::ftp_impl::check_ftp_path("rnto", to)?;
                self.begin_call().await?;
                let stream = $crate::transport::ftp_impl::live(&mut self.stream)?;
                let free =
                    $crate::transport::ftp_impl::ftp_rename_target_is_free(stream, from, to).await;
                self.settle(free)?;
                self.rename_over(from, to).await
            }

            async fn rename_over(&mut self, from: &str, to: &str) -> $crate::error::Result<()> {
                // RNTO onto an existing name replaces it where the server
                // permits overwriting (vsftpd does; ProFTPD only with
                // `AllowOverwrite on`) and is refused otherwise. FTP has no
                // replacing rename to fall back on, and deleting the target
                // first would lose it if the rename were then refused.
                $crate::transport::ftp_impl::check_ftp_path("rnfr", from)?;
                $crate::transport::ftp_impl::check_ftp_path("rnto", to)?;
                let label = format!("{from} -> {to}");
                self.begin_call().await?;
                let stream = $crate::transport::ftp_impl::live(&mut self.stream)?;
                let result = $crate::transport::ftp_impl::timed_ftp(
                    "rename",
                    &label,
                    stream.rename(from, to),
                )
                .await;
                self.settle(result)
            }

            async fn delete_file(&mut self, remote_path: &str) -> $crate::error::Result<()> {
                $crate::transport::ftp_impl::check_ftp_path("dele", remote_path)?;
                self.begin_call().await?;
                let stream = $crate::transport::ftp_impl::live(&mut self.stream)?;
                let result = $crate::transport::ftp_impl::timed_ftp(
                    "dele",
                    remote_path,
                    stream.rm(remote_path),
                )
                .await;
                self.settle(result)
            }

            async fn delete_dir(
                &mut self,
                remote_path: &str,
                recursive: bool,
            ) -> $crate::error::Result<()> {
                self.begin_call().await?;
                let stream = $crate::transport::ftp_impl::live(&mut self.stream)?;
                let result =
                    $crate::transport::ftp_impl::ftp_delete_dir(stream, remote_path, recursive)
                        .await;
                self.settle(result)
            }

            async fn mkdir(&mut self, remote_path: &str) -> $crate::error::Result<()> {
                self.begin_call().await?;
                let stream = $crate::transport::ftp_impl::live(&mut self.stream)?;
                let result = $crate::transport::ftp_impl::ftp_mkdir(stream, remote_path).await;
                self.settle(result)
            }

            async fn metadata(
                &mut self,
                remote_path: &str,
            ) -> $crate::error::Result<Option<$crate::transport::RemoteEntry>> {
                self.begin_call().await?;
                let stream = $crate::transport::ftp_impl::live(&mut self.stream)?;
                let result = $crate::transport::ftp_impl::ftp_metadata(stream, remote_path).await;
                self.settle(result)
            }

            async fn read_to_bytes(
                &mut self,
                remote_path: &str,
                limit: u64,
            ) -> $crate::error::Result<bytes::Bytes> {
                self.begin_call().await?;
                let stream = $crate::transport::ftp_impl::live(&mut self.stream)?;
                let result =
                    $crate::transport::ftp_impl::ftp_read_to_bytes(stream, remote_path, limit)
                        .await;
                self.settle(result)
            }

            async fn close(&mut self) -> $crate::error::Result<()> {
                // A server that stalled a call won't answer this either, so
                // it isn't asked; any other gets the usual deadline.
                if !self.broken
                    && let Some(stream) = self.stream.as_mut()
                {
                    let _ = $crate::transport::ftp_impl::timed_ftp("quit", "", stream.quit()).await;
                }
                Ok(())
            }
        }
    };
}

pub(crate) use delegate_ftp_transport;

// ---------------------------------------------------------------------------
// Shared helper functions
// ---------------------------------------------------------------------------

use std::path::Path;
use std::time::Duration;

use bytes::Bytes;
use suppaftp::list::ListParser;
use suppaftp::tokio::{ImplAsyncFtpStream, TokioTlsStream};
use suppaftp::{FtpError, Status};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::error::{BlinkError, Result};
use crate::session::{AuthMethod, Session};
use crate::transfer::MAX_QUEUED_JOBS;
use crate::transport::error_map::map_ftp;
use crate::transport::{EntryKind, ProgressUpdate, RemoteEntry};

/// `host:port` for messages, an IPv6 host in brackets: `::1:21` reads as
/// a host `::1:21` with no port.
pub(crate) fn host_port(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Open the control connection for `session` (`label` is `ftp` or `ftps`,
/// for messages), ready to log in.
///
/// The TCP connection is made here, rather than by suppaftp, to see which
/// address family it landed on: over IPv6, data connections use `EPSV`
/// (RFC 2428), since PASV's reply can only describe an IPv4 address and
/// IPv6 servers commonly refuse it. IPv4 keeps PASV, which older servers
/// need. Either way the data connection goes to this connection's peer,
/// not to an address the server names: a hostile one could otherwise aim
/// uploads at any host, such as a service on the user's own network, and
/// NAT'd servers advertising a private address need it anyway. (curl has
/// ignored the PASV address by default since 7.74.)
///
/// The server's greeting must come within [`GREETING_TIMEOUT`]. An implicit
/// FTPS server (usually port 990), which blink doesn't speak, says nothing
/// until a TLS handshake starts, and used to show only as the whole connect
/// timing out. See [`implicit_ftps_hint`].
pub(crate) async fn open_control<T: TokioTlsStream + Send>(
    session: &Session,
    label: &str,
) -> Result<ImplAsyncFtpStream<T>> {
    if !matches!(session.auth, AuthMethod::Password) {
        return Err(BlinkError::auth(format!(
            "{} only supports password (or anonymous) auth",
            label.to_ascii_uppercase()
        )));
    }
    let shown = host_port(&session.host, session.port);
    let failed =
        |e: &dyn std::fmt::Display| BlinkError::connect(format!("{label} connect to {shown}: {e}"));
    let tcp = tokio::net::TcpStream::connect((session.host.as_str(), session.port))
        .await
        .map_err(|e| failed(&e))?;
    let ipv6 = tcp.peer_addr().is_ok_and(|a| a.is_ipv6());
    let limit = greeting_timeout();
    let mut stream = match tokio::time::timeout(
        limit,
        ImplAsyncFtpStream::<T>::connect_with_stream(tcp),
    )
    .await
    {
        Ok(greeted) => {
            greeted.map_err(|e| failed(&format!("{e}{}", implicit_ftps_hint(session.port))))?
        }
        Err(_) => return Err(failed(&no_greeting(session.port, limit))),
    };
    stream.set_passive_nat_workaround(true);
    if ipv6 {
        stream.set_mode(suppaftp::types::Mode::ExtendedPassive);
    }
    Ok(stream)
}

/// Log in as `session`'s user (or `anonymous`, with no username) and
/// switch to binary transfers.
///
/// Failures go through [`map_ftp`]: only a refused login (`530`) is an
/// authentication failure. Reported as one whatever happened, `421 Too
/// many connections` or a reset during login read as a wrong password.
pub(crate) async fn log_in<T: TokioTlsStream + Send>(
    stream: &mut ImplAsyncFtpStream<T>,
    session: &Session,
    password: Option<&str>,
    label: &str,
) -> Result<()> {
    let (user, pw) = if session.is_anonymous_ftp() {
        ("anonymous", "anonymous@")
    } else {
        (session.username.as_str(), password.unwrap_or(""))
    };
    stream
        .login(user, pw)
        .await
        .map_err(|e| map_ftp(&format!("{label} login as"), user, e))?;
    stream
        .transfer_type(suppaftp::types::FileType::Binary)
        .await
        .map_err(|e| map_ftp(&format!("{label} binary mode on"), &session.host, e))
}

/// Per-operation timeout on the FTP / FTPS control channel.
///
/// suppaftp doesn't expose the underlying TCP socket, so we can't set
/// `SO_KEEPALIVE` the way the SFTP transport does — and an FTP control
/// channel that accepts a command but never responds will pin a worker
/// for whatever the OS keepalive interval is (often minutes). Wrap each
/// control-channel call in a 60 s deadline; a stalled server tears the
/// op down as [`BlinkError::Disconnected`] instead of holding the
/// transfer manager hostage.
///
/// Data-transfer loops (the read/write loops inside `ftp_download` and
/// `ftp_upload`) aren't held to it as a whole — a large file takes as long
/// as it takes — but each read and write is, as an idle deadline: see
/// [`data_io`]. A data channel that goes quiet fails after this long with
/// nothing moving.
pub(crate) const FTP_OP_TIMEOUT: Duration = Duration::from_secs(60);

/// [`FTP_OP_TIMEOUT`], except where a test has shortened it for its own
/// thread. A test that needs the deadline to pass cannot wait a minute,
/// and a paused tokio clock would advance while real loopback I/O is in
/// flight, firing deadlines that should not.
#[cfg(not(test))]
fn op_timeout() -> Duration {
    FTP_OP_TIMEOUT
}

#[cfg(test)]
thread_local! {
    pub(super) static OP_TIMEOUT: std::cell::Cell<Duration> =
        const { std::cell::Cell::new(FTP_OP_TIMEOUT) };
}

#[cfg(test)]
fn op_timeout() -> Duration {
    OP_TIMEOUT.get()
}

/// What to add to a failed connect to `port`: port 990 is implicit FTPS's,
/// where TLS starts before the server says anything, and blink speaks only
/// explicit FTPS (`AUTH TLS` after the greeting) and plain FTP.
fn implicit_ftps_hint(port: u16) -> &'static str {
    if port == 990 {
        "; port 990 is usually implicit FTPS, which blink doesn't support: \
         use the server's explicit FTPS (AUTH TLS) port instead, usually 21"
    } else {
        ""
    }
}

/// Why a connect to `port` failed when no greeting came within `limit`.
/// Whatever the port, implicit FTPS is the likeliest reason a server that
/// accepted the connection says nothing.
fn no_greeting(port: u16, limit: Duration) -> String {
    let hint = match implicit_ftps_hint(port) {
        "" => {
            "; if this is an implicit FTPS port, use the server's explicit \
             FTPS (AUTH TLS) port instead, usually 21: blink only speaks that"
        }
        hint => hint,
    };
    format!(
        "the server sent no greeting within {} s{hint}",
        limit.as_secs()
    )
}

/// How long a server may take to greet a new control connection, well inside
/// [`crate::transport::CONNECT_TIMEOUT`] so the reason gets reported.
pub(crate) const GREETING_TIMEOUT: Duration = Duration::from_secs(15);

#[cfg(not(test))]
fn greeting_timeout() -> Duration {
    GREETING_TIMEOUT
}

#[cfg(test)]
thread_local! {
    pub(super) static GREETING_TIMEOUT_FOR_TEST: std::cell::Cell<Duration> =
        const { std::cell::Cell::new(GREETING_TIMEOUT) };
}

#[cfg(test)]
fn greeting_timeout() -> Duration {
    GREETING_TIMEOUT_FOR_TEST.get()
}

/// How long [`delegate_ftp_transport!`]'s reconnect may take:
/// [`crate::transport::CONNECT_TIMEOUT`], as the first connect gets, except
/// where a test has shortened it for its own thread.
#[cfg(not(test))]
pub(crate) fn reconnect_timeout() -> Duration {
    crate::transport::CONNECT_TIMEOUT
}

#[cfg(test)]
thread_local! {
    pub(super) static RECONNECT_TIMEOUT: std::cell::Cell<Duration> =
        const { std::cell::Cell::new(crate::transport::CONNECT_TIMEOUT) };
}

#[cfg(test)]
pub(crate) fn reconnect_timeout() -> Duration {
    RECONNECT_TIMEOUT.get()
}

/// Refuse a remote path that would break out of one FTP command into another.
///
/// FTP commands are newline-terminated text — suppaftp builds them as
/// `format!("RETR {p}")` and appends `\r\n` with no escaping whatsoever — so a
/// path carrying CR or LF is not a path, it is a second command the server
/// will run under the user's credentials. On a shared server that is a
/// privilege escalation: another tenant names a file `x\r\nDELE //…`, and it
/// fires the moment the victim lists or downloads it. NUL goes with them
/// because no filesystem blink talks to accepts one, and a C-string server
/// would truncate the command there.
///
/// This lives at the FTP boundary rather than in
/// [`crate::transport::join_remote`] on purpose. SFTP's wire format is
/// length-prefixed, so a name containing a newline addresses exactly the file
/// it names and is safe to fetch; rejecting it there would cost SFTP users
/// access to legitimately-named files to fix a bug that is purely FTP's.
///
/// Every entry point that puts a path on the control channel calls this, so a
/// path is checked once, on the way in, rather than at each of the commands it
/// may fan out into.
///
/// suppaftp 10.0.2 also rejects CR/LF at the library boundary, so this is no
/// longer the only guard. It stays the primary one: it names the operation
/// and produces a sanitized `BlinkError::transport`, where suppaftp's would
/// arrive as an opaque `FtpError`. Do not remove it as redundant — and note
/// upstream's `validate_command_line` covers CR/LF only, so the NUL check
/// below has no backstop at all.
pub(crate) fn check_ftp_path(op: &str, path: &str) -> Result<()> {
    if path.bytes().any(|b| matches!(b, b'\r' | b'\n' | b'\0')) {
        // `BlinkError::transport` sanitizes, so the offending bytes render as
        // spaces rather than reaching the terminal on their way to the log.
        return Err(BlinkError::transport(format!(
            "{op}: refusing remote path containing a newline or null byte: {path}"
        )));
    }
    Ok(())
}

/// The connection a call runs on. `begin_call` has reopened it by now if it
/// was gone, so there is one; an error rather than a panic if not.
pub(crate) fn live<S>(slot: &mut Option<S>) -> Result<&mut S> {
    slot.as_mut()
        .ok_or_else(|| BlinkError::disconnected("the connection is closed"))
}

/// The most a LIST reply may hold. suppaftp's `list` reads until the server
/// closes the data connection, however much that is, so a server could
/// send a listing, or a single line of one, without end. At under 100
/// bytes a line this is some hundreds of thousands of entries, well past
/// [`MAX_QUEUED_JOBS`], the most a walk will take on anyway.
pub(crate) const MAX_LISTING_BYTES: usize = 64 * 1024 * 1024;

#[cfg(not(test))]
fn listing_limit() -> usize {
    MAX_LISTING_BYTES
}

#[cfg(test)]
thread_local! {
    /// As [`OP_TIMEOUT`]: a test of the limit can't serve 64 MiB.
    pub(super) static LISTING_LIMIT: std::cell::Cell<usize> =
        const { std::cell::Cell::new(MAX_LISTING_BYTES) };
}

#[cfg(test)]
fn listing_limit() -> usize {
    LISTING_LIMIT.get()
}

/// Run an FTP control-channel call with a deadline and classify the
/// result. On timeout: `Disconnected`. On underlying error:
/// [`map_ftp`]. Combines the timeout and the error-mapping that every
/// FTP call site previously had as separate `tokio::time::timeout` +
/// `.map_err(|e| map_ftp(...))` wrappers.
pub(crate) async fn timed_ftp<T, F>(op: &str, path: &str, fut: F) -> Result<T>
where
    F: std::future::Future<Output = std::result::Result<T, FtpError>>,
{
    let deadline = op_timeout();
    match tokio::time::timeout(deadline, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(map_ftp(op, path, e)),
        Err(_) => Err(BlinkError::disconnected(format!(
            "{op} {path}: no response in {}s",
            deadline.as_secs(),
        ))),
    }
}

/// Run one data-connection read or write under the idle deadline: it fails
/// only when nothing moves for [`op_timeout`], however long the whole
/// transfer takes. A stall reads as a disconnect, since the transfer's
/// state is then unknown; the dispatcher closes the connection after a
/// failed job, and the browsing connection reopens before its next use.
///
/// A data connection that breaks — reset, aborted, closed early — is a
/// dropped connection too, so a transfer gets the dispatcher's one retry:
/// as a plain error, a network blip mid-download failed the job. (`426`
/// covers only the servers that report the abort themselves.)
async fn data_io<T>(
    op: &str,
    path: &str,
    fut: impl std::future::Future<Output = std::io::Result<T>>,
) -> Result<T> {
    use std::io::ErrorKind::*;
    let idle = op_timeout();
    match tokio::time::timeout(idle, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e))
            if matches!(
                e.kind(),
                ConnectionReset
                    | ConnectionAborted
                    | BrokenPipe
                    | UnexpectedEof
                    | NotConnected
                    | TimedOut
            ) =>
        {
            Err(BlinkError::disconnected(format!("{op} {path}: {e}")))
        }
        Ok(Err(e)) => Err(BlinkError::transport(format!("{op} {path}: {e}"))),
        Err(_) => Err(BlinkError::disconnected(format!(
            "{op} {path}: no data for {}s",
            idle.as_secs(),
        ))),
    }
}

/// `LIST -a remote_path`, so dotfiles are listed: many servers (vsftpd by
/// default, ProFTPD) leave them out of a plain `LIST`. Browsing then hid
/// them, unlike SFTP, and a recursive delete removed what it could see and
/// failed at `RMD` with "directory not empty", the tree half gone.
///
/// `-a` isn't standard. A server that refuses it gets a plain `LIST`. One
/// that takes `-a` for part of the name lists nothing; so an empty answer
/// is checked with a plain `LIST` too, which costs a second listing only
/// for folders that really are empty.
async fn list_all<T: TokioTlsStream + Send>(
    stream: &mut ImplAsyncFtpStream<T>,
    op: &str,
    remote_path: &str,
) -> Result<Vec<String>> {
    let with_a = format!("-a {remote_path}");
    match read_listing(stream, op, remote_path, &with_a).await {
        Ok(Some(lines)) if lines.iter().any(|l| !l.starts_with("total ")) => return Ok(lines),
        // A plain LIST would be as large, and read to the limit again.
        Ok(None) => return Err(listing_too_large(op, remote_path)),
        // A dead connection won't answer a plain LIST either.
        Err(e @ BlinkError::Disconnected(_)) => return Err(e),
        _ => {}
    }
    read_listing(stream, op, remote_path, remote_path)
        .await?
        .ok_or_else(|| listing_too_large(op, remote_path))
}

fn listing_too_large(op: &str, remote_path: &str) -> BlinkError {
    BlinkError::transport(format!(
        "{op} {remote_path}: the listing is larger than {} MiB",
        listing_limit() / (1024 * 1024),
    ))
}

/// `LIST arg`, as its lines; `None` when it passes [`listing_limit`].
///
/// suppaftp's own `list` isn't used: it buffers the whole reply, and one
/// future covers it all, so the only deadline it can be given is one for
/// the whole listing. That failed a large folder over a slow link however
/// steadily it arrived, as it did a preview (see [`ftp_read_to_bytes`]).
/// Read here instead, the control-channel steps get the op deadline and the
/// data an idle one.
///
/// Past the limit the transfer is dropped unfinished, as an oversized
/// preview is, and the connection stays usable.
async fn read_listing<T: TokioTlsStream + Send>(
    stream: &mut ImplAsyncFtpStream<T>,
    op: &str,
    remote_path: &str,
    arg: &str,
) -> Result<Option<Vec<String>>> {
    // The replies suppaftp's `list` accepts.
    let opened = stream.custom_data_command(
        format!("LIST {arg}"),
        &[Status::AboutToSend, Status::AlreadyOpen],
    );
    let (_, mut reader) = timed_ftp(op, remote_path, opened).await?;
    let limit = listing_limit();
    let mut raw = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = data_io(op, remote_path, reader.read(&mut chunk)).await?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
        if raw.len() > limit {
            return Ok(None);
        }
    }
    timed_ftp(op, remote_path, reader.finish()).await?;
    // Lossy UTF-8, CRLF or bare LF, blank lines dropped: as suppaftp
    // decodes a listing.
    let lines = raw
        .split(|b| *b == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .filter(|line| !line.is_empty())
        .map(|line| String::from_utf8_lossy(line).into_owned())
        .collect();
    Ok(Some(lines))
}

pub async fn ftp_list<T: TokioTlsStream + Send>(
    stream: &mut ImplAsyncFtpStream<T>,
    remote_path: &str,
) -> Result<crate::transport::Listing> {
    check_ftp_path("list", remote_path)?;
    let lines = list_all(stream, "list", remote_path).await?;

    let mut out = Vec::with_capacity(lines.len());
    let mut considered = 0usize;
    let mut skipped = 0usize;
    for line in lines {
        if line.starts_with("total ") {
            continue;
        }
        considered += 1;
        // blink issues LIST, never MLSD or MLST, so only the LIST parsers
        // are the right ones for this input. `File::from_str` would fall
        // through to the MLSX parsers, which split on `;`, ignore unknown
        // facts and name the file the last token — so any non-empty line
        // parses as a file named after itself.
        let parsed = match ListParser::parse_posix(&line).or_else(|_| ListParser::parse_dos(&line))
        {
            Ok(f) => f,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        // The server's own bytes — see `RemoteEntry::new`. Sanitizing here
        // would produce a name that no longer addresses the file.
        let raw_name = parsed.name().to_string();
        if raw_name == "." || raw_name == ".." {
            continue;
        }
        let kind = if parsed.is_directory() {
            EntryKind::Directory
        } else if parsed.is_symlink() {
            EntryKind::Symlink
        } else if parsed.is_file() {
            EntryKind::File
        } else {
            EntryKind::Other
        };
        out.push(RemoteEntry::new(
            raw_name,
            kind,
            parsed.size() as u64,
            None,
            None,
        ));
    }
    // One line per call, not one per skipped line: against a server whose
    // LIST format neither parser accepts, *every* line is unparsable, and
    // this runs on every interactive navigation — a per-line warn would
    // bury the log under one keystroke. The count also goes back with the
    // listing, which is how the user hears of it; this line is for the
    // debug log.
    if skipped > 0 {
        tracing::warn!(
            path = %remote_path,
            skipped,
            considered,
            "skipped unparsable listing lines",
        );
    }
    Ok(crate::transport::Listing {
        entries: out,
        unreadable: skipped,
    })
}

pub async fn ftp_download<T: TokioTlsStream + Send + 'static>(
    stream: &mut ImplAsyncFtpStream<T>,
    remote_path: &str,
    local_path: &Path,
    progress: Option<mpsc::UnboundedSender<ProgressUpdate>>,
    origin: &str,
) -> Result<()> {
    check_ftp_path("retr", remote_path)?;

    // Stream into the partial and rename on success — see
    // [`crate::transport::part_path`] for the rationale.
    let part = super::part_path(local_path);
    // Before anything looks at the partial: see `transport::lease_part`.
    let lease = super::lease_part(&part).await;

    // SIZE and MDTM, each under the op deadline. An error reply (a server
    // without the command) just leaves the value unknown: the progress bar
    // can't show a percentage, and without MDTM the file never resumes. A
    // timeout ends the download as a dropped connection: the call was cut
    // short, so its late reply would be read as the next command's — SIZE's
    // as MDTM's, MDTM's as REST's refusal, which threw the partial away.
    let reported_size = optional_value(stream, "SIZE", remote_path, parse_size).await?;
    let total = reported_size.unwrap_or(0);
    let reported_mtime = optional_value(stream, "MDTM", remote_path, parse_mdtm).await?;
    let stamp = super::RemoteStamp {
        size: reported_size,
        mtime: reported_mtime,
    };

    // Before the partial is looked at, as on SFTP: resolving it reads the
    // sidecar and may remove both, which through a planted symlink above
    // the destination would reach wherever it points.
    super::refuse_foreign_symlinks_above(local_path).await?;

    // Resume only a partial identifiable as this file — see
    // `transport::decide_resume`. The previous guard here compared lengths
    // and was written `total > 0 && offset > total`, so a server that
    // doesn't answer SIZE skipped the staleness check entirely and resumed
    // whatever happened to be on disk. Now a server that doesn't answer
    // SIZE or MDTM restarts instead.
    let mut offset = super::resume_offset(local_path, remote_path, stamp, origin).await?;

    // A server that won't restart (REST refused) can't continue the
    // partial, so start over. Failing instead kept the partial, which the
    // next attempt identified and tried to continue the same way: the file
    // could not be downloaded until the partial was deleted by hand.
    let mut reader = match open_retr(stream, remote_path, offset).await {
        Ok(reader) => reader,
        Err(e) if offset > 0 && !matches!(e, BlinkError::Disconnected(_)) => {
            tracing::info!(remote = %remote_path, "could not resume, starting over: {e}");
            super::discard_partial(local_path).await;
            offset = 0;
            open_retr(stream, remote_path, 0).await?
        }
        Err(e) => return Err(e),
    };

    // Only now, with the transfer open: made first, a download that then
    // failed (no such file, refused) left an empty folder behind.
    if let Some(parent) = local_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| BlinkError::local_io("create folder", parent, &e))?;
    }
    let mut local = super::open_part(&lease, &part, offset)
        .await
        .map_err(|e| BlinkError::local_io("open", &part, &e))?;
    // Identify the partial before writing to it — see the SFTP path.
    super::write_part_meta(local_path, remote_path, stamp, origin).await;

    let mut buf = vec![0u8; 64 * 1024];
    let mut done: u64 = offset;
    loop {
        // Idle deadline, as the preview has: without it a data connection
        // that goes quiet without closing held this worker forever.
        let n = data_io("read", remote_path, reader.read(&mut buf)).await?;
        if n == 0 {
            break;
        }
        local
            .write_all(&buf[..n])
            .await
            .map_err(|e| BlinkError::transport(format!("write {}: {e}", part.display())))?;
        done += n as u64;
        if let Some(tx) = &progress {
            let _ = tx.send(ProgressUpdate {
                bytes_done: done,
                bytes_total: total,
            });
        }
    }
    local
        .flush()
        .await
        .map_err(|e| BlinkError::transport(format!("flush {}: {e}", part.display())))?;
    local
        .sync_all()
        .await
        .map_err(|e| BlinkError::transport(format!("sync {}: {e}", part.display())))?;
    let owner = local.owner();
    drop(local);

    // Every early `?` above drops `reader` unfinished, and that is safe: a
    // dropped transfer leaves its completion reply for the next command to
    // drain, and the dispatcher closes a connection after any failed job
    // rather than pooling it. The preview path, which runs on the reused
    // browsing connection, is where an unfinished transfer ever mattered.
    timed_ftp("finalize retr", remote_path, reader.finish()).await?;

    // `226` is the server's word that the transfer completed, not proof the
    // bytes add up. A short transfer it still confirms, or a REST it
    // acknowledged and then ignored — sending the whole file after the
    // partial, duplicating its start — both land here with the wrong
    // length. When SIZE answered, the length must match it exactly. Longer
    // fails too, though a file growing mid-transfer does the same: the two
    // cannot be told apart, and a retry of a growing file is harmless. The
    // partial goes with the failure, or a server that ignores REST would
    // fail every retry the same way.
    if let Some(expected) = reported_size
        && done != expected
    {
        super::discard_partial(local_path).await;
        return Err(BlinkError::transport(format!(
            "retr {remote_path}: received {done} bytes, but the server reported {expected}"
        )));
    }

    // Only rename once the server confirmed the transfer; otherwise a
    // truncated response could leave a corrupted "complete" file in place.
    super::finish_download(&lease, owner, &part, local_path, done).await?;

    Ok(())
}

/// The answer to a command the transfer can do without (`verb` is SIZE or
/// MDTM): `Ok(None)` for an error reply, but a timeout is a dropped
/// connection.
///
/// `Ok(None)` too for a `213` whose text `parse` can't read. suppaftp's
/// `size` and `mdtm` answer that with `BadResponse`, the error they also
/// give for a reply that isn't one at all, and that one does leave the
/// connection out of step: so the two can't be told apart afterwards, and
/// a server with an odd SIZE reply failed every download as a lost
/// connection. Sent as a custom command, a reply suppaftp has read whole is
/// parsed here, and only its text can be at fault.
async fn optional_value<T: TokioTlsStream + Send, V>(
    stream: &mut ImplAsyncFtpStream<T>,
    verb: &str,
    path: &str,
    parse: fn(&str) -> Option<V>,
) -> Result<Option<V>> {
    let op = verb.to_ascii_lowercase();
    let reply = stream.custom_command(format!("{verb} {path}"), &[Status::File]);
    match timed_ftp(&op, path, reply).await {
        Ok(reply) => Ok(parse(&String::from_utf8_lossy(&reply.body))),
        Err(e @ BlinkError::Disconnected(_)) => Err(e),
        Err(_) => Ok(None),
    }
}

/// The value of a `213` reply: what follows the code.
fn reply_value(reply: &str) -> Option<&str> {
    let (_, value) = reply.trim_end().rsplit_once(char::is_whitespace)?;
    Some(value)
}

/// The byte count in a SIZE reply, `213 1024`.
fn parse_size(reply: &str) -> Option<u64> {
    reply_value(reply)?.parse().ok()
}

/// The time in an MDTM reply, `213 20260101120000`, as Unix seconds. It is
/// UTC by RFC 3659, which also allows a fraction after the seconds.
fn parse_mdtm(reply: &str) -> Option<u64> {
    let value = reply_value(reply)?;
    let (digits, fraction) = value.split_once('.').unwrap_or((value, ""));
    let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if digits.len() != 14 || !all_digits(digits) || !all_digits(fraction) {
        return None;
    }
    let field = |range: std::ops::Range<usize>| digits[range].parse::<i8>().ok();
    let time = jiff::civil::DateTime::new(
        digits[..4].parse().ok()?,
        field(4..6)?,
        field(6..8)?,
        field(8..10)?,
        field(10..12)?,
        field(12..14)?,
        0,
    )
    .ok()?;
    let time = jiff::tz::TimeZone::UTC.to_timestamp(time).ok()?;
    u64::try_from(time.as_second()).ok()
}

/// Open `remote_path` for reading from byte `offset`: REST when it isn't 0,
/// then RETR.
async fn open_retr<T: TokioTlsStream + Send + 'static>(
    stream: &mut ImplAsyncFtpStream<T>,
    remote_path: &str,
    offset: u64,
) -> Result<suppaftp::tokio::TransferStream<T>> {
    if offset > 0 {
        timed_ftp("rest", remote_path, stream.resume_transfer(offset as usize)).await?;
    }
    timed_ftp("retr", remote_path, stream.retr_as_stream(remote_path)).await
}

pub async fn ftp_upload<T: TokioTlsStream + Send + 'static>(
    slot: &mut Option<ImplAsyncFtpStream<T>>,
    local_path: &Path,
    remote_path: &str,
    progress: Option<mpsc::UnboundedSender<ProgressUpdate>>,
    origin: &str,
) -> Result<()> {
    // Guards `part` too: it is `remote_path` plus a literal suffix.
    check_ftp_path("stor", remote_path)?;

    // Before the partial is stored: an earlier upload's replace may be
    // about to rename the one already there. See `Replaces::wait_for`.
    super::REPLACES
        .wait_for(origin, remote_path, op_timeout())
        .await?;

    // Stream into the remote partial (`remote_part_path`) and rename onto
    // the final name only on success, so an interrupted upload never leaves
    // a truncated file under the destination name. A failed upload may
    // leave the `.blink-part` behind: after a data-channel error the control
    // channel's state is uncertain, so we don't risk further commands to
    // clean it up.
    let part = super::remote_part_path(remote_path);
    ftp_store(live(slot)?, local_path, &part, remote_path, progress).await?;
    rename_into_place_to_the_end(slot, part, remote_path, origin).await
}

/// [`ftp_rename_into_place`], on a task of its own that owns the
/// connection, so it runs to its end even when the caller doesn't.
///
/// Cancelling a transfer aborts the worker's task, which drops whatever it
/// was awaiting. Replacing a file is up to three renames and a delete; cut
/// between moving the old file aside and renaming the upload into place,
/// it left nothing under the name at all. On its own task the sequence
/// finishes, or puts the old file back, whoever is still waiting for it.
///
/// The connection comes back into `slot` only if the caller is still there
/// and every command on it was answered. Otherwise `slot` stays empty, and
/// the transport reconnects before its next call.
///
/// `remote_path` on `origin` is recorded as being replaced from before the
/// task starts until it is gone, which the next upload to that file waits
/// for, and quitting does. See [`super::Replaces`].
async fn rename_into_place_to_the_end<T: TokioTlsStream + Send + 'static>(
    slot: &mut Option<ImplAsyncFtpStream<T>>,
    part: String,
    remote_path: &str,
    origin: &str,
) -> Result<()> {
    let mut stream = slot
        .take()
        .ok_or_else(|| BlinkError::disconnected("the connection is closed"))?;
    let remote = remote_path.to_string();
    let in_flight = super::REPLACES.enter(origin, remote_path);
    let sequence = tokio::spawn(async move {
        let mut steps = ReplaceSteps {
            stream: &mut stream,
            lost: false,
            in_flight,
        };
        let placed = ftp_rename_into_place(&mut steps, &part, &remote).await;
        let in_step = !steps.lost;
        (placed, in_step.then_some(stream))
    });
    match sequence.await {
        Ok((placed, stream)) => {
            *slot = stream;
            placed
        }
        // The task panicked, and the connection went with it.
        Err(e) => Err(BlinkError::disconnected(format!(
            "rename {remote_path}: {e}"
        ))),
    }
}

/// The connection [`ftp_rename_into_place`] works on, and whether a command
/// on it has gone unanswered. Once one has, no later step is sent: its
/// reply would be read as the next command's.
struct ReplaceSteps<'a, T: TokioTlsStream + Send> {
    stream: &'a mut ImplAsyncFtpStream<T>,
    lost: bool,
    /// Held for as long as the sequence's task lives.
    in_flight: super::ReplaceInFlight,
}

impl<T: TokioTlsStream + Send> ReplaceSteps<'_, T> {
    fn in_step(&self) -> Result<()> {
        if self.lost {
            return Err(BlinkError::disconnected("the connection was lost"));
        }
        Ok(())
    }

    fn note<V>(&mut self, result: Result<V>) -> Result<V> {
        self.lost |= matches!(result, Err(BlinkError::Disconnected(_)));
        result
    }

    async fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        self.in_step()?;
        let renamed = ftp_rename(self.stream, from, to).await;
        self.note(renamed)
    }

    async fn metadata(&mut self, path: &str) -> Result<Option<RemoteEntry>> {
        self.in_step()?;
        let entry = ftp_metadata(self.stream, path).await;
        self.note(entry)
    }

    async fn delete(&mut self, path: &str) -> Result<()> {
        self.in_step()?;
        let deleted = timed_ftp("dele", path, self.stream.rm(path)).await;
        self.note(deleted)
    }
}

/// Upload `local_path` straight to `remote_path`, for a folder that
/// refuses renames: see [`crate::session::UploadMode::Direct`]. An
/// interrupted upload leaves a truncated file under the name.
pub async fn ftp_upload_direct<T: TokioTlsStream + Send>(
    stream: &mut ImplAsyncFtpStream<T>,
    local_path: &Path,
    remote_path: &str,
    progress: Option<mpsc::UnboundedSender<ProgressUpdate>>,
    origin: &str,
) -> Result<()> {
    check_ftp_path("stor", remote_path)?;
    // A replace still running would rename its upload over this one, or
    // find this one in its way.
    super::REPLACES
        .wait_for(origin, remote_path, op_timeout())
        .await?;
    ftp_store(stream, local_path, remote_path, remote_path, progress).await
}

/// Store `local_path` at `store_to` and check the server kept all of it.
/// `remote_path` is the upload's own name, for its errors.
async fn ftp_store<T: TokioTlsStream + Send>(
    stream: &mut ImplAsyncFtpStream<T>,
    local_path: &Path,
    store_to: &str,
    remote_path: &str,
    progress: Option<mpsc::UnboundedSender<ProgressUpdate>>,
) -> Result<()> {
    let (mut local, total) = super::open_upload_source(local_path).await?;
    let part = store_to;
    let mut writer = timed_ftp("stor", part, stream.put_with_stream(part)).await?;

    let mut buf = vec![0u8; 64 * 1024];
    let mut done: u64 = 0;
    loop {
        let n = local
            .read(&mut buf)
            .await
            .map_err(|e| BlinkError::local_io("read", local_path, &e))?;
        if n == 0 {
            break;
        }
        // Idle deadline: a server that stops reading fills the socket
        // buffers, and the write then waits for as long as it keeps quiet.
        data_io("write", part, writer.write_all(&buf[..n])).await?;
        done += n as u64;
        if let Some(tx) = &progress {
            let _ = tx.send(ProgressUpdate {
                bytes_done: done,
                bytes_total: total,
            });
        }
    }
    data_io("flush", part, writer.flush()).await?;
    // As in `ftp_download`: early returns above drop `writer` unfinished,
    // which is safe because a failed job's connection is never reused.
    timed_ftp("finalize put", part, writer.finish()).await?;

    // `226` says the server took the transfer, not that it stored all of
    // it (a quota cut, a truncating proxy). Where SIZE answers, it must
    // match, as a download's must; the partial is left for the next
    // attempt to overwrite.
    if let Some(stored) = optional_value(stream, "SIZE", part, parse_size).await?
        && stored != done
    {
        return Err(BlinkError::transport(format!(
            "stor {remote_path}: sent {done} bytes, but the server stored {stored}"
        )));
    }
    Ok(())
}

/// Move the fully-stored `part` onto `remote_path`, making room for it
/// when a file is in the way.
async fn ftp_rename_into_place<T: TokioTlsStream + Send>(
    steps: &mut ReplaceSteps<'_, T>,
    part: &str,
    remote_path: &str,
) -> Result<()> {
    // Move the fully-stored `.blink-part` onto the final name. Whether RNTO
    // replaces an existing target is server-dependent: try the rename
    // first, and when it's refused, make room and retry once.
    let Err(refused) = steps.rename(part, remote_path).await else {
        return Ok(());
    };
    // A dead control channel won't recover by retrying.
    if matches!(refused, BlinkError::Disconnected(_)) {
        return Err(refused);
    }
    match steps.metadata(remote_path).await {
        // A folder is not this upload's to replace.
        Ok(Some(entry)) if entry.kind == EntryKind::Directory => Err(refused),
        // A file in the way: move it aside rather than delete it, so it
        // can be put back if the rename is refused again. See
        // `transport::remote_aside_path`.
        Ok(Some(_)) => {
            steps.in_flight.may_move_aside(remote_path)?;
            let aside = super::remote_aside_path(remote_path);
            let mut moved = steps.rename(remote_path, &aside).await;
            // The aside name is the same every time, so a file left under
            // it (by a lost connection, or a DELE that failed) refused
            // this move on every later attempt, and the file could never
            // be replaced again. The listing shows `remote_path` is there,
            // so what's aside is an older copy of a file being replaced
            // anyway: clear it and move again. Not after a move that went
            // unanswered: `steps` sends nothing more then.
            let leftover = match &moved {
                Ok(()) | Err(BlinkError::Disconnected(_)) => false,
                Err(_) => match steps.metadata(&aside).await {
                    Ok(entry) => entry.is_some(),
                    Err(e @ BlinkError::Disconnected(_)) => return Err(e),
                    Err(_) => false,
                },
            };
            if leftover {
                match steps.delete(&aside).await {
                    Ok(()) => moved = steps.rename(remote_path, &aside).await,
                    Err(e @ BlinkError::Disconnected(_)) => return Err(e),
                    // The name is one the user has never seen: say it.
                    Err(e) => {
                        return Err(BlinkError::transport(format!(
                            "{refused}; {aside}, left by an earlier upload, is in the \
                             way and can't be removed ({e})"
                        )));
                    }
                }
            }
            match moved {
                Ok(()) => {}
                // Not a refusal: there is no telling whether it moved.
                Err(e @ BlinkError::Disconnected(_)) => return Err(e),
                Err(_) => return Err(refused),
            }
            match steps.rename(part, remote_path).await {
                Ok(()) => {
                    // The upload is in place either way. After a DELE that
                    // went unanswered, `steps` keeps the connection from
                    // being used again.
                    if let Err(e) = steps.delete(&aside).await {
                        tracing::warn!(path = %aside, error = %e, "could not remove the replaced file");
                    }
                    Ok(())
                }
                Err(failed) => match steps.rename(&aside, remote_path).await {
                    Ok(()) => Err(failed),
                    Err(_) => Err(BlinkError::transport(format!(
                        "{failed}; the file it was replacing is now at {aside}"
                    ))),
                },
            }
        }
        // Lost while listing: that says nothing of what is there, and the
        // job is retried on a new connection.
        Err(e @ BlinkError::Disconnected(_)) => Err(e),
        // The listing can't say what is there: it lists nothing by that
        // name, or couldn't be read (a write-only upload folder). Nothing
        // is deleted on a guess. Whatever is there is moved aside, as a
        // known file is; if nothing could be moved, the rename is retried
        // once as it stands and its error says what is in the way.
        _ => {
            let aside = super::remote_aside_path(remote_path);
            // A leftover under the aside name is not cleared here, as it
            // is for a file the listing shows: with nothing known to be
            // at `remote_path`, what is aside may be the only copy.
            steps.in_flight.may_move_aside(remote_path)?;
            match steps.rename(remote_path, &aside).await {
                Ok(()) => {}
                Err(e @ BlinkError::Disconnected(_)) => return Err(e),
                Err(_) => return steps.rename(part, remote_path).await,
            }
            if let Err(failed) = steps.rename(part, remote_path).await {
                return match steps.rename(&aside, remote_path).await {
                    Ok(()) => Err(failed),
                    Err(_) => Err(BlinkError::transport(format!(
                        "{failed}; what was at {remote_path} is now at {aside}"
                    ))),
                };
            }
            // What was moved aside may be a folder the listing couldn't
            // show, which DELE refuses. It is not this upload's to replace:
            // undo both renames and leave everything as it was.
            match steps.delete(&aside).await {
                Ok(()) => return Ok(()),
                // No answer is not a refusal, and nothing can be undone on
                // a connection that's gone. The upload is in place, so it
                // succeeded; what it replaced stays where it was moved.
                Err(e @ BlinkError::Disconnected(_)) => {
                    tracing::warn!(path = %aside, error = %e, "could not remove what the upload replaced");
                    return Ok(());
                }
                Err(_) => {}
            }
            let undone = steps.rename(remote_path, part).await.is_ok()
                && steps.rename(&aside, remote_path).await.is_ok();
            Err(if undone {
                refused
            } else {
                BlinkError::transport(format!(
                    "{refused}; what was at {remote_path} could not be removed \
                     and is now at {aside}"
                ))
            })
        }
    }
}

/// What a probe file holds: what it is, for whoever finds one left behind.
const PROBE_BODY: &[u8] =
    b"blink upload probe: a test of whether this folder allows renames. Safe to delete.\n";

/// Find out whether uploads into `dir` can be renamed into place: store a
/// probe file as a partial, rename it, remove it. See
/// [`super::Transport::probe_upload_folder`].
///
/// FTP has no command that asks whether a rename would be allowed, so the
/// only test is one. In a folder that refuses renames it usually refuses
/// deletes too, and the probe is then left there: its name is reported, and
/// it says what it is.
pub async fn ftp_probe_upload_folder<T: TokioTlsStream + Send>(
    stream: &mut ImplAsyncFtpStream<T>,
    dir: &str,
) -> Result<super::ProbeReport> {
    use std::hash::{BuildHasher as _, Hasher as _};
    // Random, so two blinks probing one folder don't meet.
    let tag = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let name = format!(".blink-probe-{:08x}", tag as u32);
    let target = format!("{}/{name}", dir.trim_end_matches('/'));
    check_ftp_path("stor", &target)?;
    let part = super::remote_part_path(&target);

    let mut writer = timed_ftp("stor", &part, stream.put_with_stream(&part)).await?;
    data_io("write", &part, writer.write_all(PROBE_BODY)).await?;
    data_io("flush", &part, writer.flush()).await?;
    timed_ftp("finalize put", &part, writer.finish()).await?;

    let (outcome, left) = match ftp_rename(stream, &part, &target).await {
        Ok(()) => (super::UploadProbe::Renames, target),
        // Not left to the DELE below to find out: it would fail as lost
        // too (so no test tells the two apart), but only after sending a
        // command down a connection already known to be gone.
        Err(e @ BlinkError::Disconnected(_)) => return Err(e),
        Err(_) => (super::UploadProbe::RefusesRenames, part),
    };
    let stranded = match timed_ftp("dele", &left, stream.rm(&left)).await {
        Ok(()) => None,
        Err(e @ BlinkError::Disconnected(_)) => return Err(e),
        Err(_) => Some(left),
    };
    Ok(super::ProbeReport { outcome, stranded })
}

/// RNFR `from`, RNTO `to`, under the op deadline.
async fn ftp_rename<T: TokioTlsStream + Send>(
    stream: &mut ImplAsyncFtpStream<T>,
    from: &str,
    to: &str,
) -> Result<()> {
    timed_ftp("rename", to, stream.rename(from, to)).await
}

pub async fn ftp_delete_dir<T: TokioTlsStream + Send>(
    stream: &mut ImplAsyncFtpStream<T>,
    remote_path: &str,
    recursive: bool,
) -> Result<()> {
    ftp_delete_dir_capped(stream, remote_path, recursive, MAX_QUEUED_JOBS).await
}

/// `ftp_delete_dir` with the pending-work ceiling spelled out, so the guard
/// can be exercised without standing up a tree of `MAX_QUEUED_JOBS` entries.
pub async fn ftp_delete_dir_capped<T: TokioTlsStream + Send>(
    stream: &mut ImplAsyncFtpStream<T>,
    remote_path: &str,
    recursive: bool,
    limit: usize,
) -> Result<()> {
    check_ftp_path("rmd", remote_path)?;
    if !recursive {
        return timed_ftp("rmd", remote_path, stream.rmdir(remote_path)).await;
    }

    // Only descend into what is a directory now. The user picked it from a
    // listing that may be minutes old, and if it has since been swapped for
    // a symlink, LIST would follow it and this would empty wherever it
    // points. FTP has no lstat, so ask the parent's listing; doing that for
    // every subdirectory too would double the LISTs, for a window of
    // milliseconds between a directory's listing and its visit. A target
    // the parent's listing can't show (the root, an unparsable line) is
    // walked as before.
    if let Some(entry) = ftp_metadata(stream, remote_path).await?
        && entry.kind != EntryKind::Directory
    {
        return Err(BlinkError::transport(format!(
            "{remote_path} is no longer a directory — not deleted",
        )));
    }

    enum Op {
        Visit(String),
        /// The folder, and how many of its entries were left in it
        /// because the listing gave no usable name for them.
        Remove(String, usize),
    }
    let mut stack = vec![Op::Visit(remote_path.to_string())];
    while let Some(op) = stack.pop() {
        // Same ceiling, and the same reason, as `walk_remote`: a server is
        // free to serve a tree deeper or wider than this process can hold,
        // and the stack is what grows with it. Checked after the pop so the
        // count is the work still outstanding, matching the walk.
        if stack.len() > limit {
            return Err(BlinkError::transport(format!(
                "recursive delete exceeded {limit} entries — \
                 narrow the target or remove it in smaller parts",
            )));
        }
        match op {
            Op::Visit(path) => {
                let lines = list_all(stream, "list", &path).await?;
                let mut unreadable = 0;
                let mut subdirs: Vec<Op> = Vec::new();
                for line in lines {
                    if line.starts_with("total ") {
                        continue;
                    }
                    let parsed = match ListParser::parse_posix(&line)
                        .or_else(|_| ListParser::parse_dos(&line))
                    {
                        Ok(f) => f,
                        Err(_) => {
                            unreadable += 1;
                            continue;
                        }
                    };
                    let name = parsed.name();
                    if name == "." || name == ".." {
                        continue;
                    }
                    // See the SFTP path: an unjoinable name is skipped, not
                    // folded onto the directory being walked.
                    let Some(child) = crate::transport::join_remote(&path, name) else {
                        tracing::warn!(
                            dir = %path,
                            "skipping unusable entry name in recursive delete",
                        );
                        unreadable += 1;
                        continue;
                    };
                    // The name came off this server's own listing, so the
                    // path built from it is no more trustworthy than the
                    // bytes were. Skip it rather than failing the whole
                    // delete: one hostile entry should not strand the rest.
                    if check_ftp_path("dele", &child).is_err() {
                        tracing::warn!(
                            dir = %path,
                            "skipping entry whose name would break the control channel",
                        );
                        unreadable += 1;
                        continue;
                    }
                    if parsed.is_directory() {
                        subdirs.push(Op::Visit(child));
                    } else {
                        timed_ftp("dele", &child, stream.rm(&child)).await?;
                    }
                }
                stack.push(Op::Remove(path, unreadable));
                for op in subdirs.into_iter().rev() {
                    stack.push(op);
                }
            }
            Op::Remove(path, unreadable) => {
                match timed_ftp("rmd", &path, stream.rmdir(&path)).await {
                    // What was left in it is why it won't go.
                    Err(e) if unreadable > 0 && !matches!(e, BlinkError::Disconnected(_)) => {
                        let entries = if unreadable == 1 { "entry" } else { "entries" };
                        return Err(BlinkError::transport(format!(
                            "{e}; {unreadable} unreadable {entries} in its listing not deleted"
                        )));
                    }
                    done => done?,
                }
            }
        }
    }
    Ok(())
}

pub async fn ftp_mkdir<T: TokioTlsStream + Send>(
    stream: &mut ImplAsyncFtpStream<T>,
    remote_path: &str,
) -> Result<()> {
    check_ftp_path("mkd", remote_path)?;
    match ftp_metadata(stream, remote_path).await {
        Ok(Some(existing)) => {
            // A symlink counts: FTP can't say what it points at, and SFTP,
            // which can, accepts one to a folder. If it points elsewhere,
            // the uploads into it fail, saying so.
            if existing.is_dir() || existing.kind == EntryKind::Symlink {
                return Ok(());
            }
            return Err(BlinkError::transport(format!(
                "mkdir {remote_path}: path exists and is not a directory"
            )));
        }
        // The listing was cut short, so its reply may still arrive: MKD on
        // this connection would be answered with it.
        Err(e @ BlinkError::Disconnected(_)) => return Err(e),
        // A parent that can't be listed says nothing; MKD will.
        _ => {}
    }
    timed_ftp("mkd", remote_path, stream.mkdir(remote_path)).await
}

/// What the parent's listing says of a path.
enum Stat {
    Found(RemoteEntry),
    Absent,
    /// No line parsed with its name, but one that didn't parse could be
    /// its line.
    Unreadable,
}

/// Whether the unparsable listing `line` could be the one for `name`: it
/// ends with the name as a whole word, or with the name and a link target.
/// Whatever the format, the name comes last.
fn could_be_the_line_for(line: &str, name: &str) -> bool {
    let ends_a_field = |before: &str| before.is_empty() || before.ends_with(char::is_whitespace);
    line.strip_suffix(name).is_some_and(ends_a_field)
        || line
            .match_indices(&format!("{name} -> "))
            .any(|(at, _)| ends_a_field(&line[..at]))
}

/// Stop a plain rename whose target exists, or may: see the `rename` of
/// `delegate_ftp_transport!`.
///
/// "May" is a target whose own listing line couldn't be parsed. That read
/// as absent, so the rename went ahead and replaced the file. Only such a
/// line stops it, not any unparsable line in the folder: one odd entry
/// would otherwise end every rename beside it.
pub async fn ftp_rename_target_is_free<T: TokioTlsStream + Send>(
    stream: &mut ImplAsyncFtpStream<T>,
    from: &str,
    to: &str,
) -> Result<()> {
    match ftp_stat(stream, to).await? {
        Stat::Absent => Ok(()),
        Stat::Found(_) => Err(BlinkError::transport(format!(
            "rename {from} -> {to}: {to} already exists"
        ))),
        Stat::Unreadable => Err(BlinkError::transport(format!(
            "rename {from} -> {to}: {to} may already exist \
             (the server lists it in a form blink can't read)"
        ))),
    }
}

pub async fn ftp_metadata<T: TokioTlsStream + Send>(
    stream: &mut ImplAsyncFtpStream<T>,
    remote_path: &str,
) -> Result<Option<RemoteEntry>> {
    Ok(match ftp_stat(stream, remote_path).await? {
        Stat::Found(entry) => Some(entry),
        Stat::Absent | Stat::Unreadable => None,
    })
}

async fn ftp_stat<T: TokioTlsStream + Send>(
    stream: &mut ImplAsyncFtpStream<T>,
    remote_path: &str,
) -> Result<Stat> {
    // Guards `parent` too: it is a prefix of `remote_path`.
    check_ftp_path("metadata list", remote_path)?;
    let (parent, basename) = match remote_path.rsplit_once('/') {
        Some(("", b)) => ("/".to_string(), b.to_string()),
        Some((p, b)) => (p.to_string(), b.to_string()),
        None => (".".to_string(), remote_path.to_string()),
    };

    // Only treat NotFound as "file does not exist"; every other FtpError
    // (connection drop, secure-channel failure, unexpected response code)
    // is a real failure that needs to propagate. Without this, mid-walk
    // connection drops were being misreported as "the file disappeared".
    let lines = match list_all(stream, "metadata list", &parent).await {
        Ok(l) => l,
        Err(BlinkError::NotFound(_)) => return Ok(Stat::Absent),
        Err(e) => return Err(e),
    };
    let mut found = None;
    let mut considered = 0usize;
    let mut skipped = 0usize;
    let mut unreadable = false;
    for line in lines {
        if line.starts_with("total ") {
            continue;
        }
        considered += 1;
        let parsed = match ListParser::parse_posix(&line).or_else(|_| ListParser::parse_dos(&line))
        {
            Ok(f) => f,
            Err(_) => {
                skipped += 1;
                unreadable |= could_be_the_line_for(&line, &basename);
                continue;
            }
        };
        if parsed.name() != basename {
            continue;
        }
        let kind = if parsed.is_directory() {
            EntryKind::Directory
        } else if parsed.is_symlink() {
            EntryKind::Symlink
        } else if parsed.is_file() {
            EntryKind::File
        } else {
            EntryKind::Other
        };
        found = Some(RemoteEntry::new(
            basename.clone(),
            kind,
            parsed.size() as u64,
            None,
            None,
        ));
        break;
    }
    // Aggregated for the same reason as `ftp_list`, and reported against
    // `remote_path` rather than the parent that was actually listed: the
    // path the caller asked about is the one they can act on. A stat that
    // answers "absent" only because the parser rejected every line is
    // otherwise indistinguishable from a genuinely missing file.
    if skipped > 0 {
        tracing::warn!(
            path = %remote_path,
            skipped,
            considered,
            "skipped unparsable listing lines",
        );
    }
    Ok(match found {
        Some(entry) => Stat::Found(entry),
        None if unreadable => Stat::Unreadable,
        None => Stat::Absent,
    })
}

pub async fn ftp_read_to_bytes<T: TokioTlsStream + Send + 'static>(
    stream: &mut ImplAsyncFtpStream<T>,
    remote_path: &str,
    limit: u64,
) -> Result<Bytes> {
    check_ftp_path("retr", remote_path)?;
    // Only the control-channel steps get the op deadline: opening the
    // transfer here, finishing it below. It used to cover the whole `retr`,
    // data included, so a 25 MB image could never preview below about
    // 420 KB/s however steadily it arrived. The data gets an idle deadline
    // instead: it fails only after that long with nothing arriving, and a
    // stall reads as a disconnect, since the transfer's state is then
    // unknown and the connection is reopened before its next use.
    let mut reader = timed_ftp("retr", remote_path, stream.retr_as_stream(remote_path)).await?;
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = data_io("read", remote_path, reader.read(&mut chunk)).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() as u64 > limit {
            // Over the cap: stop reading and drop the transfer unfinished.
            // suppaftp leaves its completion reply — usually `426`, the
            // server having seen us stop — for the next command to drain,
            // so the browsing connection stays usable. The cap is not a
            // disconnect, so it is reported as a transport error.
            drop(reader);
            return Err(BlinkError::transport(format!(
                "retr {remote_path}: file exceeds preview size limit"
            )));
        }
    }
    timed_ftp("finalize retr", remote_path, reader.finish()).await?;
    Ok(Bytes::from(buf))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::{check_ftp_path, could_be_the_line_for, parse_mdtm, parse_size};

    #[test]
    fn an_ordinary_path_is_allowed() {
        assert!(check_ftp_path("list", "/var/www/html").is_ok());
    }

    #[test]
    fn spaces_and_unicode_stay_allowed() {
        // The check is about the control channel's line framing, not about
        // what makes a tidy filename. Narrowing it further would start
        // refusing files people legitimately have.
        assert!(check_ftp_path("retr", "/srv/my report (final).pdf").is_ok());
        assert!(check_ftp_path("retr", "/srv/résumé — 2026.txt").is_ok());
    }

    #[test]
    fn crlf_is_refused() {
        // The whole point: `LIST /pub\r\nDELE /important.txt` is two commands.
        let err = check_ftp_path("list", "/pub\r\nDELE /important.txt")
            .unwrap_err()
            .to_string();
        assert!(err.contains("newline"), "unhelpful message: {err}");
    }

    #[test]
    fn a_bare_lf_or_cr_is_refused_on_its_own() {
        // Servers disagree about which byte ends a command; refuse both
        // rather than betting on the peer being strict about CRLF.
        assert!(check_ftp_path("retr", "/srv/evil\nDELE /x").is_err());
        assert!(check_ftp_path("retr", "/srv/evil\rDELE /x").is_err());
    }

    #[test]
    fn a_nul_byte_is_refused() {
        assert!(check_ftp_path("retr", "/srv/evil\0truncated").is_err());
    }

    #[test]
    fn the_offending_bytes_do_not_reach_the_message_verbatim() {
        // The path is echoed back so the user can tell which entry was
        // refused, and it is the attacker's string — so it must arrive
        // sanitized, not raw, on its way to the log and the TUI.
        let err = check_ftp_path("list", "/pub\r\n\x1b[2JDELE /x")
            .unwrap_err()
            .to_string();
        assert!(!err.contains('\r'), "CR reached the message: {err:?}");
        assert!(!err.contains('\n'), "LF reached the message: {err:?}");
        assert!(!err.contains('\x1b'), "ESC reached the message: {err:?}");
    }

    #[test]
    fn a_size_reply_is_read_as_its_last_field() {
        assert_eq!(parse_size("213 1024"), Some(1024));
        assert_eq!(parse_size("213 1024  \r\n"), Some(1024));
        // The code alone is not a size of 213 bytes.
        assert_eq!(parse_size("213"), None);
        assert_eq!(parse_size("213 plenty"), None);
    }

    #[test]
    fn an_mdtm_reply_is_read_as_utc_with_or_without_a_fraction() {
        assert_eq!(parse_mdtm("213 20260101120000"), Some(1_767_268_800));
        assert_eq!(parse_mdtm("213 20260101120000.250"), Some(1_767_268_800));
        assert_eq!(parse_mdtm("213 20261301120000"), None, "month 13");
        assert_eq!(parse_mdtm("213 yesterday"), None);
    }

    #[test]
    fn an_unparsable_line_is_matched_to_a_name_only_as_a_whole_word() {
        let line = "-rw-r--r--+ 1 owner my group 1 Nov 01 12:00 b.txt";
        assert!(could_be_the_line_for(line, "b.txt"));
        assert!(!could_be_the_line_for(line, "txt"));
        assert!(!could_be_the_line_for(line, "a.txt"));
        // A link is listed with what it points at after its name.
        let link = "lrwxrwxrwx+ 1 owner my group 1 Nov 01 12:00 b.txt -> /elsewhere";
        assert!(could_be_the_line_for(link, "b.txt"));
    }
}

/// FTP integration tests against an in-process FTP server. No external
/// daemon is required. The server speaks only the commands blink issues and
/// serves data in short slices, so partial reads are exercised rather than
/// assumed away.
///
/// Written against suppaftp 8.0.5 deliberately: a harness written against a
/// new version cannot tell "encodes current behaviour" from "encodes the new
/// library's behaviour". Landed first, it is a differential test.
#[cfg(test)]
pub(crate) mod integration {
    use std::collections::HashMap;
    use std::net::Ipv4Addr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::Mutex;

    use crate::session::{AuthMethod, Protocol, Session};
    use crate::transport::Transport;
    use crate::transport::ftp::FtpTransport;

    /// Absolute path -> file contents. A key ending in `/` is a directory.
    pub(crate) type Store = Arc<Mutex<HashMap<String, Vec<u8>>>>;

    /// Every control-channel command the server received, verbatim and in
    /// order. Some behaviour is invisible from the result alone — a resume
    /// that silently restarts still lands the correct bytes — so tests assert
    /// on what was *issued*, not only on what came back.
    pub(crate) type Log = Arc<Mutex<Vec<String>>>;

    /// TEST-NET-1 (RFC 5737): reserved for documentation, never routed, so
    /// a client that dials it gets no answer.
    pub(super) const FOREIGN_PASV_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

    /// Protocol-level malformations the server emits on demand. suppaftp 10.0
    /// converted these from panic to `FtpError`; no off-the-shelf server will
    /// produce them on request, which is why this one is hand-rolled.
    ///
    /// Every field is read: `bad_pasv_octet`, `foreign_pasv_ip` and
    /// `unparsable_list_line` by PASV/LIST below, `abrupt_close` by the
    /// abrupt-close branch of LIST, RETR and STOR/APPE alike, `hostile_listing_names` by LIST,
    /// `reset_data_after`, `stall_next_retr` and `drop_on_next_retr` by
    /// RETR, as are `trickle` and `stall_next_data_after`, `report_size` by
    /// SIZE, `ignore_rest` by REST, `refuse_rnto_onto_existing` and
    /// `refuse_part_rnto` by RNTO, as is `slow_rnto`, `extra_list_lines`,
    /// `unending_list_line` and `trickle_list` by LIST, `stall_dele` and
    /// `refuse_dele` by DELE, `garbled_size` and `garbled_mdtm` by SIZE and MDTM, and
    /// `oversized_greeting` before any command.
    #[derive(Clone, Default)]
    pub(crate) struct Faults {
        /// PASV reply carrying an out-of-range octet.
        pub bad_pasv_octet: bool,
        /// PASV reply naming [`FOREIGN_PASV_IP`] rather than this server,
        /// with the port of the data listener it really bound.
        pub foreign_pasv_ip: bool,
        /// A LIST body no parser can turn into entries.
        pub unparsable_list_line: bool,
        /// Answer LIST with `550 Permission denied`: a folder this login
        /// may write to but not list.
        pub deny_list: bool,
        /// Answer DELE with `550 Permission denied`.
        pub deny_dele: bool,
        /// Answer PASS with `421 Too many connections`.
        pub busy_login: bool,
        /// Leave dotfiles out of a plain `LIST`, as vsftpd does; `LIST -a`
        /// still shows them.
        pub hide_dotfiles: bool,
        /// Refuse `LIST -a` with `501`, as a server without the option does.
        pub refuse_list_options: bool,
        /// Take `-a` for part of the name, as some servers do, so `LIST -a
        /// /dir` lists nothing.
        pub list_options_as_name: bool,
        /// Never answer SIZE.
        pub stall_size: bool,
        /// Never answer LIST.
        pub stall_list: bool,
        /// Keep only this many bytes of a STOR, and still answer `226`.
        pub truncate_stor: Option<usize>,
        /// Listen on IPv6 loopback, answer `EPSV`, and refuse PASV, as an
        /// RFC 2428 server on IPv6 does.
        pub ipv6: bool,
        /// Close control and data connections after `150`, sending no `226`.
        pub abrupt_close: bool,
        /// Extra LIST lines carrying names a walk must refuse to act on:
        /// `.` and `..`, a name that joins to nothing, and one holding a NUL.
        /// These cannot be injected through the store, because `listing_for`
        /// derives names from keys and drops any containing a separator.
        pub hostile_listing_names: bool,
        /// In RETR, send this many bytes, then reset the data connection
        /// (RST, not FIN), answer `426`, and keep serving control. A reset
        /// makes the client's read fail, where a clean close would read as a
        /// short EOF; only a failed read makes a `retr` callback return `Err`.
        pub reset_data_after: Option<usize>,
        /// Open with a greeting line of [`OVERSIZED_GREETING`] bytes and no
        /// line end, then wait for the client to hang up. Bounded rather
        /// than endless so that a client with no cap on reply size buffers
        /// it and hangs, instead of exhausting the test machine's memory.
        pub oversized_greeting: bool,
        /// While set, the next RETR is never answered: the data connection
        /// can be opened (its listener stays bound) but no `150` follows.
        /// The flag clears as the fault fires, and the control connection
        /// goes on serving later commands, so a test can see what the
        /// client does after its deadline. Shared across connections, so
        /// only one RETR on the whole server stalls.
        pub stall_next_retr: Arc<std::sync::atomic::AtomicBool>,
        /// While set, the next RETR closes the control connection without a
        /// reply. Clears as it fires and is shared across connections, like
        /// `stall_next_retr`, so a reconnect finds a working server.
        pub drop_on_next_retr: Arc<std::sync::atomic::AtomicBool>,
        /// Refuse RNTO onto a name that exists, as ProFTPD does without
        /// `AllowOverwrite on`.
        pub refuse_rnto_onto_existing: bool,
        /// Refuse every RNTO of a `.blink-part` file: a server on which an
        /// upload can be stored but never renamed into place.
        pub refuse_part_rnto: bool,
        /// Refuse every RNTO, as an anonymous "incoming" folder does.
        pub refuse_rnto: bool,
        /// Close the control connection, with no reply, on RNTO.
        pub drop_on_rnto: bool,
        /// Close the control connection, with no reply, on DELE.
        pub drop_on_dele: bool,
        /// Refuse every STOR with `553`: a folder this login can't write to.
        pub refuse_stor: bool,
        /// Answer SIZE with this instead of the stored file's length.
        pub report_size: Option<u64>,
        /// Answer REST with `350` but send RETR from byte 0 regardless: a
        /// server that acknowledges a restart marker and ignores it.
        pub ignore_rest: bool,
        /// Answer REST with `502`, as a server that can't restart does.
        pub refuse_rest: bool,
        /// In RETR, send the body in chunks of this many bytes with this
        /// pause between them: a slow link that never stalls.
        pub trickle: Option<(usize, std::time::Duration)>,
        /// The next RETR sends this many bytes, then holds the data
        /// connection open and sends nothing more, and no reply. Taken as it
        /// fires, so a reconnect finds a working server.
        pub stall_next_data_after: Arc<std::sync::Mutex<Option<usize>>>,
        /// In STOR, accept the data connection and never read from it, so
        /// the client's writes stall once the socket buffers fill.
        pub stall_stor: bool,
        /// While set to `n`, the `n`th connection and every later one is
        /// accepted and then never greeted.
        pub silent_from_connect: Arc<std::sync::Mutex<Option<usize>>>,
        /// Lines added, verbatim, to every LIST body: entries in a format
        /// `listing_for` doesn't produce.
        pub extra_list_lines: Vec<String>,
        /// Never answer DELE.
        pub stall_dele: bool,
        /// Refuse every DELE with `550`.
        pub refuse_dele: bool,
        /// Answer SIZE with a `213` that carries no number.
        pub garbled_size: bool,
        /// Answer MDTM with a `213` that carries no time.
        pub garbled_mdtm: bool,
        /// Answer LIST with this many bytes and no line end among them. Not
        /// endless, for the reason `oversized_greeting` isn't.
        pub unending_list_line: Option<usize>,
        /// Send a LIST body in chunks of this many bytes with this pause
        /// between them, as `trickle` does a RETR's.
        pub trickle_list: Option<(usize, std::time::Duration)>,
        /// Wait this long before answering an RNTO, so a test can act
        /// between two steps of a sequence of renames.
        pub slow_rnto: Option<std::time::Duration>,
    }

    /// Length of the `oversized_greeting` fault's greeting: 32 times the
    /// 256 KiB cap suppaftp 12.1 puts on a control-connection reply.
    const OVERSIZED_GREETING: usize = 8 * 1024 * 1024;

    /// What the harness answers MDTM with for every stored file, and the
    /// same instant in Unix seconds.
    const HARNESS_MDTM: &str = "20260101120000";
    const HARNESS_MTIME: u64 = 1_767_268_800;

    /// The sidecar an interrupted download of a `len`-byte harness file
    /// leaves.
    fn harness_stamp(len: usize) -> crate::transport::RemoteStamp {
        crate::transport::RemoteStamp {
            size: Some(len as u64),
            mtime: Some(HARNESS_MTIME),
        }
    }

    /// Bytes per data-connection write. Smaller than the transfer chunk so the
    /// client's read loop genuinely reassembles across reads.
    const DATA_SLICE: usize = 4096;

    /// Unix `ls -l` style listing of the immediate children of `dir`.
    /// suppaftp's parser expects this shape; a key ending in `/` is a
    /// directory and renders with a `d` mode prefix.
    fn listing_for(files: &HashMap<String, Vec<u8>>, dir: &str) -> String {
        let prefix = if dir.ends_with('/') {
            dir.to_string()
        } else {
            format!("{dir}/")
        };

        let mut out = String::new();
        for (path, bytes) in files {
            let Some(rest) = path.strip_prefix(&prefix) else {
                continue;
            };
            let trimmed = rest.trim_end_matches('/');
            // Immediate children only: no interior separator.
            if trimmed.is_empty() || trimmed.contains('/') {
                continue;
            }
            let (mode, size) = if path.ends_with('/') {
                ("drwxr-xr-x", 4096)
            } else {
                ("-rw-r--r--", bytes.len())
            };
            // A marked path lists as a link; LIST of it still finds what's
            // stored under it, as following a real link would.
            if files.contains_key(&symlink_key(path.trim_end_matches('/'))) {
                out.push_str(&format!(
                    "lrwxrwxrwx 1 owner group {:>12} Nov 01 12:00 {trimmed} -> /elsewhere\r\n",
                    10
                ));
                continue;
            }
            out.push_str(&format!(
                "{mode} 1 owner group {size:>12} Nov 01 12:00 {trimmed}\r\n"
            ));
        }
        out
    }

    /// Marks `path` as a symlink in the parent's listing. See `listing_for`.
    fn symlink_key(path: &str) -> String {
        format!("\0symlink:{path}")
    }

    pub(crate) fn test_session(port: u16) -> Session {
        Session {
            name: "it".to_string(),
            protocol: Protocol::Ftp,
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

    /// Binds :0, spawns the accept loop, returns the bound port and a count of
    /// accepted control connections. Only the connect test reads the counter,
    /// to assert a single connection; FTP has no equivalent of the SFTP
    /// harness's pool-reuse test, so nothing here asserts reuse.
    pub(crate) async fn start_server(store: Store, faults: Faults) -> (u16, Arc<AtomicUsize>, Log) {
        let listener = if faults.ipv6 {
            TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0))
                .await
                .unwrap()
        } else {
            TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
        };
        let port = listener.local_addr().unwrap().port();
        let connects = Arc::new(AtomicUsize::new(0));
        let connects_l = Arc::clone(&connects);
        let log: Log = Arc::new(Mutex::new(Vec::new()));
        let log_l = Arc::clone(&log);

        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                let n = connects_l.fetch_add(1, Ordering::SeqCst) + 1;
                let store = Arc::clone(&store);
                let faults = faults.clone();
                let log = Arc::clone(&log_l);
                tokio::spawn(async move {
                    let silent = faults
                        .silent_from_connect
                        .lock()
                        .unwrap()
                        .is_some_and(|from| n >= from);
                    if silent {
                        // Hold `sock` open, unanswered, for good.
                        std::future::pending::<()>().await;
                    }
                    let _ = handle_control(sock, store, faults, log).await;
                });
            }
        });

        (port, connects, log)
    }

    /// One control connection. Extended by later tasks; unknown commands get
    /// `502` so a blink change that starts issuing a new command fails loudly
    /// instead of hanging.
    async fn handle_control(
        mut sock: TcpStream,
        store: Store,
        faults: Faults,
        log: Log,
    ) -> std::io::Result<()> {
        let (read_half, mut w) = sock.split();
        let mut lines = BufReader::new(read_half).lines();

        if faults.oversized_greeting {
            let mut greeting = b"220 ".to_vec();
            greeting.resize(OVERSIZED_GREETING, b'a');
            w.write_all(&greeting).await?;
            while lines.next_line().await?.is_some() {}
            return Ok(());
        }
        w.write_all(b"220 blink test server\r\n").await?;

        // Bound by PASV, consumed by the next data command.
        let mut pasv: Option<TcpListener> = None;
        // Set by REST, consumed by the next RETR, then cleared.
        let mut rest: u64 = 0;
        // Set by RNFR, consumed by the next RNTO.
        let mut rename_from = String::new();
        // Data listeners of stalled commands, kept bound so the client's
        // data connection opens and then waits.
        let mut stalled: Vec<TcpListener> = Vec::new();
        // Data connections of stalled transfers, kept open.
        let mut stalled_data: Vec<TcpStream> = Vec::new();

        while let Some(line) = lines.next_line().await? {
            let line = line.trim_end();
            let (cmd, arg) = match line.split_once(' ') {
                Some((c, a)) => (c.to_ascii_uppercase(), a.to_string()),
                None => (line.to_ascii_uppercase(), String::new()),
            };
            // Every command verbatim, so a test can assert what was issued
            // rather than only what came back. Resume in particular is
            // invisible from the result alone: a download that silently
            // restarts still lands the correct bytes.
            log.lock().await.push(line.to_string());

            match cmd.as_str() {
                "USER" => w.write_all(b"331 password required\r\n").await?,
                "PASS" if faults.busy_login => {
                    w.write_all(b"421 Too many connections\r\n").await?;
                }
                "PASS" => w.write_all(b"230 logged in\r\n").await?,
                "PASV" if faults.ipv6 => {
                    w.write_all(b"500 PASV not supported over IPv6; use EPSV\r\n")
                        .await?;
                }
                "EPSV" => {
                    let data_listener = if faults.ipv6 {
                        TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)).await?
                    } else {
                        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?
                    };
                    let port = data_listener.local_addr()?.port();
                    pasv = Some(data_listener);
                    w.write_all(
                        format!("229 Entering Extended Passive Mode (|||{port}|)\r\n").as_bytes(),
                    )
                    .await?;
                }
                "TYPE" => w.write_all(b"200 type set\r\n").await?,
                "PASV" => {
                    let data_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
                    let port = data_listener.local_addr()?.port();
                    pasv = Some(data_listener);
                    let reply = if faults.bad_pasv_octet {
                        "227 Entering Passive Mode (127,0,0,1,999,0)\r\n".to_string()
                    } else if faults.foreign_pasv_ip {
                        let [a, b, c, d] = FOREIGN_PASV_IP.octets();
                        format!(
                            "227 Entering Passive Mode ({a},{b},{c},{d},{},{})\r\n",
                            port / 256,
                            port % 256
                        )
                    } else {
                        format!(
                            "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                            port / 256,
                            port % 256
                        )
                    };
                    w.write_all(reply.as_bytes()).await?;
                }
                "LIST" if faults.stall_list => {}
                "LIST" => {
                    let Some(data_listener) = pasv.take() else {
                        w.write_all(b"425 use PASV first\r\n").await?;
                        continue;
                    };
                    if faults.deny_list {
                        drop(data_listener);
                        w.write_all(b"550 Permission denied\r\n").await?;
                        continue;
                    }
                    let (all, arg) = match arg.strip_prefix("-a ") {
                        Some(rest) if !faults.list_options_as_name => (true, rest.to_string()),
                        _ => (false, arg.clone()),
                    };
                    if all && faults.refuse_list_options {
                        drop(data_listener);
                        w.write_all(b"501 options not supported\r\n").await?;
                        continue;
                    }
                    let mut body = if faults.unparsable_list_line {
                        "!! this is not a listing line !!\r\n".to_string()
                    } else {
                        let files = store.lock().await;
                        let dir = if arg.is_empty() { "/" } else { arg.as_str() };
                        listing_for(&files, dir)
                    };
                    if faults.hide_dotfiles && !all {
                        body = body
                            .lines()
                            .filter(|l| !l.rsplit(' ').next().is_some_and(|n| n.starts_with('.')))
                            .map(|l| format!("{l}\r\n"))
                            .collect();
                    }
                    if faults.hostile_listing_names {
                        // Regular files, so a walk that fails to skip one
                        // reaches DELE rather than recursing into it.
                        for name in ["..", ".", "/", "bad\0name.txt"] {
                            body.push_str(&format!(
                                "-rw-r--r-- 1 owner group {:>12} Nov 01 12:00 {name}\r\n",
                                0,
                            ));
                        }
                    }
                    for line in &faults.extra_list_lines {
                        body.push_str(&format!("{line}\r\n"));
                    }
                    if let Some(len) = faults.unending_list_line {
                        body = "a".repeat(len);
                    }
                    w.write_all(b"150 here comes the listing\r\n").await?;
                    let (mut data, _) = data_listener.accept().await?;
                    if faults.abrupt_close {
                        return Ok(());
                    }
                    // As in RETR: a client that stops reading gets `426`,
                    // and the control connection goes on.
                    let sent: std::io::Result<()> = async {
                        let (step, pause) = faults
                            .trickle_list
                            .unwrap_or((DATA_SLICE, Default::default()));
                        for chunk in body.as_bytes().chunks(step) {
                            data.write_all(chunk).await?;
                            if !pause.is_zero() {
                                tokio::time::sleep(pause).await;
                            }
                        }
                        data.shutdown().await
                    }
                    .await;
                    drop(data);
                    if sent.is_err() {
                        w.write_all(b"426 transfer aborted\r\n").await?;
                        continue;
                    }
                    w.write_all(b"226 transfer complete\r\n").await?;
                }
                "REST" if faults.refuse_rest => {
                    w.write_all(b"502 REST not implemented\r\n").await?;
                }
                "REST" => {
                    if !faults.ignore_rest {
                        rest = arg.trim().parse().unwrap_or(0);
                    }
                    w.write_all(b"350 restart position accepted\r\n").await?;
                }
                "MDTM" if faults.garbled_mdtm => {
                    w.write_all(b"213 yesterday\r\n").await?;
                }
                "MDTM" => {
                    let files = store.lock().await;
                    match files.get(&arg) {
                        Some(_) => {
                            w.write_all(format!("213 {HARNESS_MDTM}\r\n").as_bytes())
                                .await?
                        }
                        None => w.write_all(b"550 no such file\r\n").await?,
                    }
                }
                "SIZE" if faults.stall_size => {}
                "SIZE" if faults.garbled_size => {
                    w.write_all(b"213 plenty\r\n").await?;
                }
                "SIZE" => {
                    let files = store.lock().await;
                    match files.get(&arg) {
                        Some(bytes) => {
                            let size = faults.report_size.unwrap_or(bytes.len() as u64);
                            w.write_all(format!("213 {size}\r\n").as_bytes()).await?
                        }
                        None => w.write_all(b"550 no such file\r\n").await?,
                    }
                }
                "RETR" => {
                    // Consumed unconditionally, even if this RETR fails
                    // below: a real server clears the restart marker on the
                    // next transfer command regardless of outcome, so a
                    // failed RETR must not leave a stale offset for the one
                    // after it.
                    let start = std::mem::take(&mut rest) as usize;
                    let Some(data_listener) = pasv.take() else {
                        w.write_all(b"425 use PASV first\r\n").await?;
                        continue;
                    };
                    let body = {
                        let files = store.lock().await;
                        match files.get(&arg) {
                            Some(bytes) => bytes.clone(),
                            None => {
                                w.write_all(b"550 no such file\r\n").await?;
                                continue;
                            }
                        }
                    };
                    let slice = body.get(start..).unwrap_or(&[]).to_vec();

                    if faults.drop_on_next_retr.swap(false, Ordering::SeqCst) {
                        return Ok(());
                    }
                    if faults.stall_next_retr.swap(false, Ordering::SeqCst) {
                        stalled.push(data_listener);
                        continue;
                    }
                    w.write_all(b"150 opening data connection\r\n").await?;
                    let (mut data, _) = data_listener.accept().await?;
                    if faults.abrupt_close {
                        return Ok(());
                    }
                    if let Some(n) = faults.reset_data_after {
                        let _ = data.write_all(&slice[..n.min(slice.len())]).await;
                        data.set_zero_linger()?;
                        drop(data);
                        w.write_all(b"426 connection reset\r\n").await?;
                        continue;
                    }
                    // A client may close the data connection before the body
                    // is sent — a preview stops reading at its size cap. A
                    // real daemon answers 426 and keeps serving; letting the
                    // write error escape would end the whole control
                    // connection instead, and whether it did would depend on
                    // how much of the body fit in the socket buffer.
                    let stall_after = faults.stall_next_data_after.lock().unwrap().take();
                    if let Some(n) = stall_after {
                        let _ = data.write_all(&slice[..n.min(slice.len())]).await;
                        // Hold the data connection, and this control
                        // connection with it, until the client hangs up.
                        stalled_data.push(data);
                        while lines.next_line().await?.is_some() {}
                        return Ok(());
                    }
                    let sent: std::io::Result<()> = async {
                        let (step, pause) =
                            faults.trickle.unwrap_or((DATA_SLICE, Default::default()));
                        for chunk in slice.chunks(step) {
                            data.write_all(chunk).await?;
                            if !pause.is_zero() {
                                tokio::time::sleep(pause).await;
                            }
                        }
                        data.shutdown().await
                    }
                    .await;
                    drop(data);
                    if sent.is_err() {
                        w.write_all(b"426 transfer aborted\r\n").await?;
                        continue;
                    }
                    w.write_all(b"226 transfer complete\r\n").await?;
                }
                "STOR" if faults.refuse_stor => {
                    w.write_all(b"553 Could not create file\r\n").await?;
                }
                "STOR" | "APPE" => {
                    let Some(data_listener) = pasv.take() else {
                        w.write_all(b"425 use PASV first\r\n").await?;
                        continue;
                    };
                    w.write_all(b"150 ready for data\r\n").await?;
                    let (mut data, _) = data_listener.accept().await?;
                    if faults.abrupt_close {
                        return Ok(());
                    }
                    if faults.stall_stor {
                        // Hold `data` open, unread, for good.
                        std::future::pending::<()>().await;
                    }
                    let mut buf = Vec::new();
                    data.read_to_end(&mut buf).await?;
                    drop(data);
                    if let Some(keep) = faults.truncate_stor {
                        buf.truncate(keep);
                    }
                    {
                        let mut files = store.lock().await;
                        if cmd == "APPE" {
                            files
                                .entry(arg.clone())
                                .or_default()
                                .extend_from_slice(&buf);
                        } else {
                            files.insert(arg.clone(), buf);
                        }
                    }
                    w.write_all(b"226 transfer complete\r\n").await?;
                }
                "RNFR" => {
                    rename_from = arg.clone();
                    w.write_all(b"350 ready for RNTO\r\n").await?;
                }
                "RNTO" | "DELE"
                    if (cmd == "RNTO" && faults.drop_on_rnto)
                        || (cmd == "DELE" && faults.drop_on_dele) =>
                {
                    return Ok(());
                }
                "DELE" if faults.stall_dele => {}
                "DELE" if faults.refuse_dele => {
                    w.write_all(b"550 delete refused\r\n").await?;
                }
                "RNTO" => {
                    if let Some(pause) = faults.slow_rnto {
                        tokio::time::sleep(pause).await;
                    }
                    let mut files = store.lock().await;
                    // No server renames onto a folder.
                    let onto_folder = files.contains_key(&format!("{arg}/"));
                    if onto_folder
                        || faults.refuse_rnto
                        || (faults.refuse_rnto_onto_existing && files.contains_key(&arg))
                        || (faults.refuse_part_rnto && rename_from.ends_with(".blink-part"))
                    {
                        drop(files);
                        w.write_all(b"553 rename refused\r\n").await?;
                        continue;
                    }
                    // A folder moves with everything under it.
                    let from_dir = format!("{rename_from}/");
                    if files.contains_key(&from_dir) {
                        let under: Vec<String> = files
                            .keys()
                            .filter(|k| k.starts_with(&from_dir))
                            .cloned()
                            .collect();
                        for key in under {
                            let bytes = files.remove(&key).unwrap();
                            files.insert(format!("{arg}/{}", &key[from_dir.len()..]), bytes);
                        }
                        drop(files);
                        w.write_all(b"250 renamed\r\n").await?;
                        continue;
                    }
                    match files.remove(&rename_from) {
                        Some(bytes) => {
                            files.insert(arg.clone(), bytes);
                            drop(files);
                            w.write_all(b"250 renamed\r\n").await?;
                        }
                        None => {
                            drop(files);
                            w.write_all(b"550 no such file\r\n").await?;
                        }
                    }
                }
                // A directory is a key with a trailing slash, so both arms
                // normalise the argument the client sent.
                "MKD" => {
                    let key = format!("{}/", arg.trim_end_matches('/'));
                    store.lock().await.insert(key, Vec::new());
                    w.write_all(b"257 directory created\r\n").await?;
                }
                "RMD" => {
                    let key = format!("{}/", arg.trim_end_matches('/'));
                    let mut files = store.lock().await;
                    let empty = !files.keys().any(|k| *k != key && k.starts_with(&key));
                    if !empty {
                        w.write_all(b"550 directory not empty\r\n").await?;
                    } else if files.remove(&key).is_some() {
                        w.write_all(b"250 directory removed\r\n").await?;
                    } else {
                        w.write_all(b"550 no such directory\r\n").await?;
                    }
                }
                "DELE" if faults.deny_dele => {
                    w.write_all(b"550 Permission denied\r\n").await?;
                }
                "DELE" => {
                    let removed = store.lock().await.remove(&arg).is_some();
                    if removed {
                        w.write_all(b"250 file deleted\r\n").await?;
                    } else {
                        w.write_all(b"550 no such file\r\n").await?;
                    }
                }
                "QUIT" => {
                    w.write_all(b"221 goodbye\r\n").await?;
                    break;
                }
                _ => w.write_all(b"502 command not implemented\r\n").await?,
            }
        }

        Ok(())
    }

    #[tokio::test]
    async fn connecting_logs_in_and_sets_binary_mode() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let (port, connects, log) = start_server(Arc::clone(&store), Faults::default()).await;

        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw"))
            .await
            .expect("connect and login should succeed");

        assert_eq!(transport.protocol(), Protocol::Ftp);
        assert_eq!(connects.load(Ordering::SeqCst), 1);

        transport
            .close()
            .await
            .expect("close should report success");

        // `close` discards `quit`'s result and returns `Ok(())`, so the call
        // above asserts nothing on its own — only the log shows QUIT went out.
        // TYPE I matters more: FTP defaults to ASCII, and a server doing CRLF
        // translation corrupts every binary transfer if the mode is never set.
        // The harness answers `200` to any TYPE, so nothing else here can
        // notice its absence.
        let issued = log.lock().await.clone();
        assert_eq!(
            issued,
            vec![
                "USER tester".to_string(),
                "PASS pw".to_string(),
                "TYPE I".to_string(),
                "QUIT".to_string(),
            ],
            "connect should log in, set binary mode, then quit",
        );
    }

    #[tokio::test]
    async fn listing_a_directory_returns_its_entries() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/pub/one.txt".to_string(), b"hello".to_vec());
            files.insert("/pub/two.bin".to_string(), vec![0u8; 4096]);
            files.insert("/pub/sub/".to_string(), Vec::new());
            // Not an immediate child; must not appear.
            files.insert("/pub/sub/deep.txt".to_string(), b"x".to_vec());
        }
        let (port, _c, _log) = start_server(Arc::clone(&store), Faults::default()).await;

        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let mut entries = transport
            .list("/pub")
            .await
            .expect("list should succeed")
            .entries;
        entries.sort_by(|a, b| a.raw_name.cmp(&b.raw_name));

        let names: Vec<&str> = entries.iter().map(|e| e.raw_name.as_str()).collect();
        assert_eq!(names, vec!["one.txt", "sub", "two.bin"]);

        let one = &entries[0];
        assert_eq!(one.size, 5);
        assert_eq!(one.kind, crate::transport::EntryKind::File);

        let sub = &entries[1];
        assert_eq!(sub.kind, crate::transport::EntryKind::Directory);
    }

    /// Deterministic pseudo-random bytes (xorshift64), matching the SFTP
    /// harness's helper so payloads are reproducible across runs.
    fn pseudo_random(n: usize) -> Vec<u8> {
        let mut state: u64 = 0x2545_F491_4F6C_DD1D;
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            out.extend_from_slice(&state.to_le_bytes());
        }
        out.truncate(n);
        out
    }

    /// A unique scratch directory for one test, removed by the OS on
    /// reboot. Tests that write files use this rather than the repo tree.
    /// Each caller passes its own distinct tag so concurrent tests never
    /// collide on the same directory.
    fn tempdir_for_test(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("blink-ftp-it-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn downloading_preserves_every_byte() {
        let payload = pseudo_random(200_000);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/big.bin".to_string(), payload.clone());

        let (port, _c, log) = start_server(Arc::clone(&store), Faults::default()).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let dir = tempdir_for_test("download");
        let local = dir.join("big.bin");
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        transport
            .download("/big.bin", &local, Some(tx))
            .await
            .expect("download should succeed");

        let got = std::fs::read(&local).unwrap();
        assert_eq!(got.len(), payload.len());
        assert_eq!(got, payload);

        // Progress reporting depends on a real size, not a guess: the
        // download must consult SIZE before transfer.
        let issued = log.lock().await.clone();
        assert!(
            issued.iter().any(|c| c == "SIZE /big.bin"),
            "the download must consult SIZE for its progress total; commands issued: {issued:?}",
        );

        // Issuing SIZE is only half of it — its answer has to reach the
        // progress channel, or the bar has a real number it never shows.
        // The sender was moved into `download` and dropped when it
        // returned, so nothing is still in flight and `try_recv` drains
        // the queue without an await that could hang.
        let mut updates = Vec::new();
        while let Ok(u) = rx.try_recv() {
            updates.push(u);
        }
        assert!(
            !updates.is_empty(),
            "a download given a progress sender must report at least once",
        );
        // `bytes_total` is fixed for the whole transfer, so every update
        // must carry SIZE's answer. Asserting on all of them rather than on
        // how many arrived: the chunking that decides the count is not what
        // is under test, and would make this brittle for no gain.
        assert!(
            updates
                .iter()
                .all(|u| u.bytes_total == payload.len() as u64),
            "every update must carry SIZE's answer as the total; got {:?}",
            updates.iter().map(|u| u.bytes_total).collect::<Vec<_>>(),
        );
        assert_eq!(
            updates.last().unwrap().bytes_done,
            payload.len() as u64,
            "the last update must account for every byte written",
        );
    }

    #[tokio::test]
    async fn uploading_preserves_every_byte() {
        let payload = pseudo_random(150_000);
        let dir = tempdir_for_test("upload");
        let local = dir.join("up.bin");
        std::fs::write(&local, &payload).unwrap();

        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let (port, _c, _log) = start_server(Arc::clone(&store), Faults::default()).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        transport
            .upload(&local, "/up.bin", None)
            .await
            .expect("upload should succeed");

        let files = store.lock().await;
        assert_eq!(files.get("/up.bin").map(Vec::as_slice), Some(&payload[..]));
    }

    // -- upload modes -----------------------------------------------------

    /// Probe `/in` on a server with `faults`: the report, and the files
    /// left on the server.
    async fn probe_with(
        faults: Faults,
    ) -> (
        crate::error::Result<super::super::ProbeReport>,
        HashMap<String, Vec<u8>>,
    ) {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store.lock().await.insert("/in/".to_string(), Vec::new());
        let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();
        let report = transport.probe_upload_folder("/in").await;
        let mut files = store.lock().await.clone();
        files.remove("/in/");
        (report, files)
    }

    #[tokio::test]
    async fn a_folder_that_renames_is_probed_and_left_clean() {
        let (report, files) = probe_with(Faults::default()).await;
        assert_eq!(
            report.unwrap(),
            super::super::ProbeReport {
                outcome: super::super::UploadProbe::Renames,
                stranded: None,
            }
        );
        assert!(files.is_empty(), "the probe is removed: {:?}", files.keys());
    }

    /// An "incoming" folder: the probe is stored but neither renamed nor
    /// removed. It is reported, and says what it is.
    #[tokio::test]
    async fn a_folder_that_refuses_renames_and_deletes_strands_the_probe() {
        let (report, files) = probe_with(Faults {
            refuse_rnto: true,
            deny_dele: true,
            ..Faults::default()
        })
        .await;
        let report = report.unwrap();
        assert_eq!(report.outcome, super::super::UploadProbe::RefusesRenames);
        let stranded = report.stranded.expect("named");
        assert!(stranded.starts_with("/in/.blink-probe-"), "{stranded}");
        assert!(stranded.ends_with(".blink-part"), "{stranded}");
        assert_eq!(files.len(), 1, "{:?}", files.keys());
        assert_eq!(
            files.get(&stranded).map(Vec::as_slice),
            Some(super::super::ftp_impl::PROBE_BODY)
        );
    }

    #[tokio::test]
    async fn a_folder_that_refuses_renames_but_deletes_is_left_clean() {
        let (report, files) = probe_with(Faults {
            refuse_rnto: true,
            ..Faults::default()
        })
        .await;
        let report = report.unwrap();
        assert_eq!(report.outcome, super::super::UploadProbe::RefusesRenames);
        assert_eq!(report.stranded, None);
        assert!(files.is_empty(), "{:?}", files.keys());
    }

    /// A connection lost in the middle of a probe is reported as lost, not
    /// taken for a folder that refuses renames, which would send every
    /// upload into it on that connection straight to its name.
    #[tokio::test]
    async fn a_connection_lost_during_the_probe_is_not_a_refusal() {
        for faults in [
            Faults {
                drop_on_rnto: true,
                ..Faults::default()
            },
            Faults {
                drop_on_dele: true,
                ..Faults::default()
            },
            Faults {
                refuse_rnto: true,
                drop_on_dele: true,
                ..Faults::default()
            },
        ] {
            let (report, _) = probe_with(faults).await;
            assert!(
                matches!(report, Err(crate::error::BlinkError::Disconnected(_))),
                "{report:?}"
            );
        }
    }

    /// A probe of the root names its file without a doubled slash.
    #[tokio::test]
    async fn the_root_folder_can_be_probed() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let (port, _c, _log) = start_server(
            Arc::clone(&store),
            Faults {
                refuse_rnto: true,
                deny_dele: true,
                ..Faults::default()
            },
        )
        .await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();
        let report = transport.probe_upload_folder("/").await.unwrap();
        let stranded = report.stranded.unwrap();
        assert!(stranded.starts_with("/.blink-probe-"), "{stranded}");
    }

    /// Where not even the probe can be stored, nothing can be uploaded.
    #[tokio::test]
    async fn a_folder_that_refuses_uploads_fails_the_probe() {
        let (report, files) = probe_with(Faults {
            refuse_stor: true,
            ..Faults::default()
        })
        .await;
        assert!(report.is_err());
        assert!(files.is_empty(), "{:?}", files.keys());
    }

    /// A direct upload lands under its own name, on a server that would
    /// refuse a partial's rename.
    #[tokio::test]
    async fn a_direct_upload_goes_straight_to_its_name() {
        let dir = tempdir_for_test("direct");
        let local = dir.join("up.bin");
        std::fs::write(&local, b"payload").unwrap();
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let (port, _c, _log) = start_server(
            Arc::clone(&store),
            Faults {
                refuse_rnto: true,
                ..Faults::default()
            },
        )
        .await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();
        transport
            .upload_direct(&local, "/up.bin", None)
            .await
            .expect("no rename needed");
        let files = store.lock().await;
        assert_eq!(
            files.get("/up.bin").map(Vec::as_slice),
            Some(&b"payload"[..])
        );
        assert_eq!(files.len(), 1, "{:?}", files.keys());
    }

    /// The stored size is checked as for an upload by rename.
    #[tokio::test]
    async fn a_direct_upload_the_server_cut_short_fails() {
        let dir = tempdir_for_test("direct-short");
        let local = dir.join("up.bin");
        std::fs::write(&local, b"payload").unwrap();
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let (port, _c, _log) = start_server(
            Arc::clone(&store),
            Faults {
                truncate_stor: Some(3),
                ..Faults::default()
            },
        )
        .await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();
        let err = transport
            .upload_direct(&local, "/up.bin", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("server stored 3"), "{err}");
    }

    /// Upload `new` over a stored `/up.bin` holding `old`, on a server with
    /// `faults`. Returns the upload's result and the files left behind.
    async fn upload_over_existing(
        tag: &str,
        faults: Faults,
    ) -> (crate::error::Result<()>, HashMap<String, Vec<u8>>) {
        let dir = tempdir_for_test(tag);
        let local = dir.join("up.bin");
        std::fs::write(&local, b"new").unwrap();
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/up.bin".to_string(), b"old".to_vec());
        let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();

        let result = transport.upload(&local, "/up.bin", None).await;
        let files = store.lock().await.clone();
        (result, files)
    }

    #[tokio::test]
    async fn an_upload_replaces_a_file_the_server_wont_rename_over() {
        let faults = Faults {
            refuse_rnto_onto_existing: true,
            ..Faults::default()
        };
        let (result, files) = upload_over_existing("replace", faults).await;

        result.expect("upload should succeed");
        assert_eq!(files.get("/up.bin").map(Vec::as_slice), Some(&b"new"[..]));
        assert_eq!(files.len(), 1, "nothing else is left: {:?}", files.keys());
    }

    /// Replacing a file used to mean deleting it and renaming the upload
    /// into place. When that rename was refused too, the old file was gone.
    #[tokio::test]
    async fn an_upload_that_cant_be_renamed_into_place_keeps_the_old_file() {
        let faults = Faults {
            refuse_part_rnto: true,
            ..Faults::default()
        };
        let (result, files) = upload_over_existing("keepold", faults).await;

        assert!(result.is_err());
        assert_eq!(files.get("/up.bin").map(Vec::as_slice), Some(&b"old"[..]));
        assert!(
            !files.keys().any(|k| k.ends_with(".blink-old")),
            "the old file is put back, not left aside: {:?}",
            files.keys()
        );
    }

    /// A listing that never answers means the connection is gone, not that
    /// the folder can't be listed: moving the old file aside on it only
    /// waited out more deadlines, or left the file moved.
    #[tokio::test]
    async fn a_lost_connection_stops_an_upload_replacing_a_file() {
        let dir = tempdir_for_test("replace-stall-list");
        let local = dir.join("up.bin");
        std::fs::write(&local, b"new").unwrap();
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/up.bin".to_string(), b"old".to_vec());
        let faults = Faults {
            refuse_rnto_onto_existing: true,
            stall_list: true,
            ..Faults::default()
        };
        let (port, _c, log) = start_server(Arc::clone(&store), faults).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();

        super::OP_TIMEOUT.set(std::time::Duration::from_millis(300));
        let err = with_timeout(transport.upload(&local, "/up.bin", None), "upload")
            .await
            .expect_err("LIST never answers");
        super::OP_TIMEOUT.set(super::FTP_OP_TIMEOUT);

        assert!(
            matches!(err, crate::error::BlinkError::Disconnected(_)),
            "{err:?}"
        );
        let issued = log.lock().await.clone();
        let listed = issued.iter().position(|c| c.starts_with("LIST")).unwrap();
        assert!(
            !issued[listed..].iter().any(|c| c.starts_with("RNFR")),
            "{issued:?}"
        );
    }

    /// Entries the listing couldn't be read for aren't deleted, so their
    /// folder isn't empty: "directory not empty" alone didn't say why.
    #[tokio::test]
    async fn a_recursive_delete_says_what_it_could_not_read() {
        let store = tree_store().await;
        let faults = Faults {
            unparsable_list_line: true,
            ..Faults::default()
        };
        let (port, _c, _log) = start_server(store, faults).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();

        let err = transport.delete_dir("/tree", true).await.unwrap_err();
        assert!(err.to_string().contains("not empty"), "{err}");
        assert!(err.to_string().contains("1 unreadable"), "{err}");
    }

    /// With the listing unreadable, a refused rename still goes on to move
    /// the old file aside and retry, so the error is the rename's: a
    /// write-only upload folder can refuse deletes and still take files.
    #[tokio::test]
    async fn a_refused_delete_still_lets_the_rename_say_whats_wrong() {
        let faults = Faults {
            refuse_part_rnto: true,
            deny_list: true,
            deny_dele: true,
            ..Faults::default()
        };
        let (result, files) = upload_over_existing("deny-dele", faults).await;

        let err = result.expect_err("the rename is refused").to_string();
        assert!(err.contains("rename refused"), "{err}");
        assert_eq!(files.get("/up.bin").map(Vec::as_slice), Some(&b"old"[..]));
    }

    /// A folder where the upload is going is not the upload's to replace.
    /// Moved aside like a file, it would stay there, since the fallback
    /// removes what it moved aside with DELE.
    #[tokio::test]
    async fn an_upload_onto_a_folder_leaves_the_folder_alone() {
        let local = std::env::temp_dir().join("blink-ftp-upload-onto-folder.bin");
        std::fs::write(&local, b"new").unwrap();
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/up.bin/".to_string(), Vec::new());
            files.insert("/up.bin/inner.txt".to_string(), b"mine".to_vec());
        }
        let (port, _c, _log) = start_server(Arc::clone(&store), Faults::default()).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();

        let result = transport.upload(&local, "/up.bin", None).await;
        let _ = std::fs::remove_file(&local);

        assert!(result.is_err());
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
    }

    /// With the destination's listing unreadable there is no telling what
    /// is in the way. The fallback used to DELE the destination on that
    /// guess, and when the retried rename failed too the old file was gone.
    #[tokio::test]
    async fn an_unlistable_destination_keeps_the_old_file_when_the_rename_fails() {
        let faults = Faults {
            refuse_part_rnto: true,
            deny_list: true,
            ..Faults::default()
        };
        let (result, files) = upload_over_existing("unlistable-keep", faults).await;

        assert!(result.is_err());
        assert_eq!(files.get("/up.bin").map(Vec::as_slice), Some(&b"old"[..]));
        assert!(
            !files.keys().any(|k| k.ends_with(".blink-old")),
            "the old file is put back: {:?}",
            files.keys()
        );
    }

    /// The same, with a rename that works once the name is free: the old
    /// file is replaced and nothing is left behind.
    #[tokio::test]
    async fn an_unlistable_destination_is_still_replaced() {
        let faults = Faults {
            refuse_rnto_onto_existing: true,
            deny_list: true,
            ..Faults::default()
        };
        let (result, files) = upload_over_existing("unlistable-replace", faults).await;

        result.expect("upload should succeed");
        assert_eq!(files.get("/up.bin").map(Vec::as_slice), Some(&b"new"[..]));
        assert_eq!(files.len(), 1, "nothing else is left: {:?}", files.keys());
    }

    /// A folder the unreadable listing hid is moved aside like a file, but
    /// DELE can't remove it: both renames are undone, and the folder is
    /// back where it was with everything in it.
    #[tokio::test]
    async fn an_unlistable_folder_in_the_way_is_put_back() {
        let local = std::env::temp_dir().join("blink-ftp-upload-onto-hidden-folder.bin");
        std::fs::write(&local, b"new").unwrap();
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/up.bin/".to_string(), Vec::new());
            files.insert("/up.bin/inner.txt".to_string(), b"mine".to_vec());
        }
        let faults = Faults {
            deny_list: true,
            ..Faults::default()
        };
        let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();

        let result = transport.upload(&local, "/up.bin", None).await;
        let _ = std::fs::remove_file(&local);

        assert!(result.is_err());
        let files = store.lock().await;
        assert!(files.contains_key("/up.bin/"), "{:?}", files.keys());
        assert_eq!(
            files.get("/up.bin/inner.txt").map(Vec::as_slice),
            Some(&b"mine"[..])
        );
        assert!(
            !files.keys().any(|k| k.contains(".blink-old")),
            "nothing is left aside: {:?}",
            files.keys()
        );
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
        let (port, _c, _log) = start_server(Arc::clone(&store), Faults::default()).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();

        transport.rename("/a", "/b").await.unwrap();

        let files = store.lock().await;
        let mut keys: Vec<&String> = files.keys().collect();
        keys.sort();
        assert_eq!(keys, ["/b/", "/b/f.txt"]);
    }

    /// `ftp_metadata` resolves size from a LIST of the parent directory, not
    /// from a SIZE command, so this exercises LIST's size field, not SIZE.
    #[tokio::test]
    async fn metadata_reports_the_size_the_server_gave() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/a.txt".to_string(), b"twelve bytes".to_vec());

        let (port, _c, _log) = start_server(Arc::clone(&store), Faults::default()).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let meta = transport
            .metadata("/a.txt")
            .await
            .unwrap()
            .expect("present");
        assert_eq!(meta.size, 12);
    }

    /// A `.blink-part` file from an interrupted download must continue from its
    /// length via REST, not restart and not concatenate.
    #[tokio::test]
    async fn a_partial_download_resumes_from_its_offset() {
        let payload = pseudo_random(100_000);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/resume.bin".to_string(), payload.clone());

        let dir = tempdir_for_test("resume-download");
        let local = dir.join("resume.bin");

        // Seed the partial exactly as an interrupted download leaves it —
        // BOTH the bytes and the provenance sidecar. `decide_resume` refuses
        // to continue a partial it cannot identify, so without the sidecar
        // this test would silently exercise a fresh download instead, and
        // still pass: restarting from zero also lands the correct bytes.
        // That is why the REST assertion below is the real assertion.
        let (port, _c, log) = start_server(Arc::clone(&store), Faults::default()).await;
        let session = test_session(port);
        std::fs::write(crate::transport::part_path(&local), &payload[..30_000]).unwrap();
        crate::transport::write_part_meta(
            &local,
            "/resume.bin",
            harness_stamp(payload.len()),
            &crate::transport::origin_of(&session),
        )
        .await;
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        transport
            .download("/resume.bin", &local, None)
            .await
            .unwrap();

        let got = std::fs::read(&local).unwrap();
        assert_eq!(got.len(), payload.len(), "resumed file must be whole");
        assert_eq!(got, payload, "resumed bytes must match, not duplicate");

        let issued = log.lock().await.clone();
        assert!(
            issued.iter().any(|c| c == "REST 30000"),
            "the download must resume from the partial's length, not restart; \
             commands issued: {issued:?}",
        );
    }

    async fn serving_two_files() -> (Store, FtpTransport) {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/a.txt".to_string(), b"a".to_vec());
            files.insert("/b.txt".to_string(), b"b".to_vec());
        }
        let (port, _c, _log) = start_server(Arc::clone(&store), Faults::default()).await;
        let transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();
        (store, transport)
    }

    /// A plain rename is for a target the user didn't confirm replacing; one
    /// that turned up since the listing must stop it. RNTO replaces where
    /// the server allows it, as this harness does by default, so it used to
    /// go ahead and the file was lost.
    #[tokio::test]
    async fn a_plain_rename_onto_an_existing_file_fails_and_changes_nothing() {
        let (store, mut transport) = serving_two_files().await;

        let err = transport.rename("/a.txt", "/b.txt").await.unwrap_err();

        assert!(err.to_string().contains("/b.txt"), "{err}");
        let files = store.lock().await;
        assert_eq!(files.get("/a.txt").map(Vec::as_slice), Some(&b"a"[..]));
        assert_eq!(files.get("/b.txt").map(Vec::as_slice), Some(&b"b"[..]));
    }

    #[tokio::test]
    async fn a_confirmed_rename_replaces_the_existing_file() {
        let (store, mut transport) = serving_two_files().await;

        transport.rename_over("/a.txt", "/b.txt").await.unwrap();

        let files = store.lock().await;
        assert!(!files.contains_key("/a.txt"));
        assert_eq!(files.get("/b.txt").map(Vec::as_slice), Some(&b"a"[..]));
    }

    /// A server that refuses REST can't continue a partial, so the download
    /// starts over. It used to fail, keep the partial, and fail the same way
    /// on every retry: the file could not be downloaded at all until the
    /// partial was deleted by hand.
    #[tokio::test]
    async fn a_server_that_refuses_to_resume_gets_a_fresh_download() {
        let payload = pseudo_random(100_000);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/resume.bin".to_string(), payload.clone());
        let dir = tempdir_for_test("refused-rest");
        let local = dir.join("resume.bin");
        let faults = Faults {
            refuse_rest: true,
            ..Faults::default()
        };
        let (port, _c, log) = start_server(Arc::clone(&store), faults).await;
        let session = test_session(port);
        std::fs::write(crate::transport::part_path(&local), &payload[..30_000]).unwrap();
        crate::transport::write_part_meta(
            &local,
            "/resume.bin",
            harness_stamp(payload.len()),
            &crate::transport::origin_of(&session),
        )
        .await;
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let result = transport.download("/resume.bin", &local, None).await;

        let issued = log.lock().await.clone();
        result.unwrap_or_else(|e| panic!("{e}; commands: {issued:?}"));
        assert_eq!(std::fs::read(&local).unwrap(), payload);
        assert!(issued.iter().any(|c| c == "REST 30000"), "{issued:?}");
        assert!(!crate::transport::part_path(&local).exists());
    }

    /// A partial of a file since replaced by another of the same size: the
    /// sidecar's mtime is not the one MDTM reports now, so no REST, and the
    /// new file's bytes land whole.
    #[tokio::test]
    async fn a_partial_of_a_since_modified_file_is_not_resumed() {
        let payload = pseudo_random(50_000);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/resume.bin".to_string(), payload.clone());
        let (port, _c, log) = start_server(Arc::clone(&store), Faults::default()).await;
        let session = test_session(port);

        let dir = tempdir_for_test("modified-since");
        let local = dir.join("resume.bin");
        let _ = std::fs::remove_file(&local);
        std::fs::write(crate::transport::part_path(&local), vec![0u8; 20_000]).unwrap();
        let older = crate::transport::RemoteStamp {
            mtime: Some(HARNESS_MTIME - 3_600),
            ..harness_stamp(payload.len())
        };
        crate::transport::write_part_meta(
            &local,
            "/resume.bin",
            older,
            &crate::transport::origin_of(&session),
        )
        .await;

        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();
        transport
            .download("/resume.bin", &local, None)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&local).unwrap(), payload);
        let issued = log.lock().await.clone();
        assert!(
            issued.iter().any(|c| c == "MDTM /resume.bin"),
            "the download must ask for the mtime: {issued:?}",
        );
        assert!(
            !issued.iter().any(|c| c.starts_with("REST")),
            "a modified file's partial must not be resumed: {issued:?}",
        );
    }

    /// A partial recorded for another server — same path, same size — is not
    /// this download's to continue: no REST, and the right bytes land.
    #[tokio::test]
    async fn a_partial_from_another_server_is_not_resumed() {
        let payload = pseudo_random(50_000);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/resume.bin".to_string(), payload.clone());
        let (port, _c, log) = start_server(Arc::clone(&store), Faults::default()).await;
        let session = test_session(port);

        let dir = tempdir_for_test("other-origin");
        let local = dir.join("resume.bin");
        let _ = std::fs::remove_file(&local);
        std::fs::write(crate::transport::part_path(&local), vec![0u8; 20_000]).unwrap();
        crate::transport::write_part_meta(
            &local,
            "/resume.bin",
            harness_stamp(payload.len()),
            "tester@elsewhere.example:21",
        )
        .await;

        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();
        transport
            .download("/resume.bin", &local, None)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&local).unwrap(), payload);
        let issued = log.lock().await.clone();
        assert!(
            !issued.iter().any(|c| c.starts_with("REST")),
            "another server's partial must not be resumed: {issued:?}",
        );
    }

    /// See the SFTP test of the same name: another tool's `x.part` beside a
    /// download of `x` is not blink's to delete or truncate.
    #[tokio::test]
    async fn a_download_leaves_another_tools_part_file_alone() {
        let payload = pseudo_random(20_000);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/report.pdf".to_string(), payload.clone());
        let (port, _c, _log) = start_server(Arc::clone(&store), Faults::default()).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let dir = tempdir_for_test("foreign-part");
        let local = dir.join("report.pdf");
        let _ = std::fs::remove_file(&local);
        let theirs = dir.join("report.pdf.part");
        std::fs::write(&theirs, b"someone else's partial").unwrap();

        transport
            .download("/report.pdf", &local, None)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&local).unwrap(), payload);
        assert_eq!(std::fs::read(&theirs).unwrap(), b"someone else's partial");
    }

    #[tokio::test]
    async fn an_upload_leaves_a_remote_part_file_alone() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/data.csv.part".to_string(), b"theirs".to_vec());
        let (port, _c, _log) = start_server(Arc::clone(&store), Faults::default()).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let dir = tempdir_for_test("remote-part");
        let src = dir.join("data.csv");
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
        );
    }

    /// A transfer the server confirms with `226` that is shorter than the
    /// size SIZE reported must not land as a complete file. Nor may its
    /// partial stay behind to be resumed from.
    #[tokio::test]
    async fn a_download_shorter_than_its_reported_size_fails() {
        let payload = pseudo_random(40_000);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/short.bin".to_string(), payload.clone());
        let faults = Faults {
            report_size: Some(50_000),
            ..Faults::default()
        };
        let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let dir = tempdir_for_test("short-download");
        let local = dir.join("short.bin");
        let _ = std::fs::remove_file(&local);

        let err = with_timeout(transport.download("/short.bin", &local, None), "download")
            .await
            .expect_err("a short transfer must fail");
        assert!(
            err.to_string().contains("40000") && err.to_string().contains("50000"),
            "the error says what arrived and what was expected: {err}",
        );
        assert!(!local.exists(), "no final file");
        assert!(
            !crate::transport::part_path(&local).exists(),
            "and no partial to resume a mismatched transfer from",
        );
    }

    /// A server that answers REST with `350` and then sends the whole file
    /// anyway: blink appended it after the partial, duplicating the start.
    /// The size check catches it, the partial goes, and the next attempt
    /// starts from scratch and lands the right bytes.
    #[tokio::test]
    async fn a_resume_the_server_ignores_fails_and_the_retry_starts_over() {
        let payload = pseudo_random(100_000);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/resume.bin".to_string(), payload.clone());

        let dir = tempdir_for_test("ignored-rest");
        let local = dir.join("resume.bin");
        let _ = std::fs::remove_file(&local);
        let faults = Faults {
            ignore_rest: true,
            ..Faults::default()
        };
        let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
        let session = test_session(port);
        std::fs::write(crate::transport::part_path(&local), &payload[..30_000]).unwrap();
        crate::transport::write_part_meta(
            &local,
            "/resume.bin",
            harness_stamp(payload.len()),
            &crate::transport::origin_of(&session),
        )
        .await;
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        with_timeout(transport.download("/resume.bin", &local, None), "resume")
            .await
            .expect_err("130000 bytes for a 100000-byte file must fail");
        assert!(!local.exists(), "the duplicated file must not land");
        assert!(
            !crate::transport::part_path(&local).exists(),
            "the partial must go, or every retry resumes into the same fault",
        );

        with_timeout(transport.download("/resume.bin", &local, None), "retry")
            .await
            .expect("with no partial, the retry downloads from scratch");
        assert_eq!(std::fs::read(&local).unwrap(), payload);
    }

    /// The four mutating commands, driven through the transport API. Each
    /// assertion reads the server's own store rather than the client's return
    /// value: a command that answered success without touching anything —
    /// an `MKD` arm that replies `257` and creates no key — must not pass.
    #[tokio::test]
    async fn rename_mkdir_rmdir_and_delete_reach_the_server() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/old.txt".to_string(), b"body".to_vec());
            files.insert("/doomed.txt".to_string(), b"x".to_vec());
            files.insert("/emptydir/".to_string(), Vec::new());
        }

        let (port, _c, log) = start_server(Arc::clone(&store), Faults::default()).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        transport.rename("/old.txt", "/new.txt").await.unwrap();
        transport.mkdir("/fresh").await.unwrap();
        transport.delete_file("/doomed.txt").await.unwrap();
        transport.delete_dir("/emptydir", false).await.unwrap();

        let files = store.lock().await;
        assert!(files.contains_key("/new.txt"), "rename should move the key");
        assert!(!files.contains_key("/old.txt"), "old name should be gone");
        assert_eq!(files.get("/new.txt").unwrap().as_slice(), b"body");
        assert!(
            files.contains_key("/fresh/"),
            "mkdir should create a dir key"
        );
        assert!(!files.contains_key("/doomed.txt"), "delete should remove");
        assert!(!files.contains_key("/emptydir/"), "rmdir should remove");
        drop(files);

        // The store alone cannot distinguish `RMD /emptydir` from a `DELE`
        // that happened to remove the same key, so pin the verbs too.
        let issued = log.lock().await.clone();
        for expected in [
            "RNFR /old.txt",
            "RNTO /new.txt",
            "MKD /fresh",
            "DELE /doomed.txt",
            "RMD /emptydir",
        ] {
            assert!(
                issued.iter().any(|c| c == expected),
                "{expected} should have been issued; commands issued: {issued:?}",
            );
        }
    }

    /// The same verbs against paths that are not there. The harness answers
    /// `550` whenever the key is absent, and `map_ftp` reads 550 as
    /// [`crate::error::BlinkError::NotFound`] — so what is pinned here is the
    /// *variant*, not merely that something failed. A 550 misfiled as
    /// `Transport` or `Disconnected` would send the TUI down the "the link
    /// broke" path instead of telling the user the file isn't there.
    #[tokio::test]
    async fn renaming_removing_and_deleting_a_missing_path_each_report_not_found() {
        // Deliberately empty: every key the operations below name is absent.
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let (port, _c, log) = start_server(Arc::clone(&store), Faults::default()).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let renamed = transport.rename("/absent.txt", "/wherever.txt").await;
        assert!(
            matches!(renamed, Err(crate::error::BlinkError::NotFound(_))),
            "renaming a file that is not there should be NotFound; got {renamed:?}",
        );

        let removed = transport.delete_dir("/absentdir", false).await;
        assert!(
            matches!(removed, Err(crate::error::BlinkError::NotFound(_))),
            "removing a directory that is not there should be NotFound; got {removed:?}",
        );

        let deleted = transport.delete_file("/absent.txt").await;
        assert!(
            matches!(deleted, Err(crate::error::BlinkError::NotFound(_))),
            "deleting a file that is not there should be NotFound; got {deleted:?}",
        );

        // Each error has to be the server's `550` coming back, not a
        // client-side guard that refused before issuing anything — those
        // produce a different variant for a different reason.
        let issued = log.lock().await.clone();
        for expected in ["RNTO /wherever.txt", "RMD /absentdir", "DELE /absent.txt"] {
            assert!(
                issued.iter().any(|c| c == expected),
                "{expected} should have been issued; commands issued: {issued:?}",
            );
        }
    }

    /// Fixture for the two recursive-delete tests. `/sibling.txt` sits
    /// outside the tree on purpose: a walk that over-reaches takes it too.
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

    /// A store holding `n` sibling directories under `/wide`, and nothing
    /// else. Only directories accumulate on the delete walk's stack — files
    /// are unlinked inline — so width is what drives it towards the ceiling.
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

    /// A logged-in control connection, for the paths that take a raw stream
    /// rather than a `FtpTransport`.
    async fn raw_stream(port: u16) -> suppaftp::tokio::AsyncFtpStream {
        let mut stream = suppaftp::tokio::AsyncFtpStream::connect(&format!("127.0.0.1:{port}"))
            .await
            .expect("connect");
        stream.login("tester", "pw").await.expect("login");
        stream
    }

    /// The guard itself: a listing wider than the ceiling must stop the walk
    /// rather than let the stack grow with it. Run at a small limit so the
    /// behaviour is visible without a tree of `MAX_QUEUED_JOBS` entries;
    /// `a_recursive_delete_refuses_a_tree_wider_than_the_real_cap` pins that
    /// the production entry point supplies the real one.
    #[tokio::test]
    async fn a_recursive_delete_stops_once_pending_work_passes_the_cap() {
        let store = wide_store(4).await;
        let (port, _c, log) = start_server(Arc::clone(&store), Faults::default()).await;
        let mut stream = raw_stream(port).await;

        let err = super::ftp_delete_dir_capped(&mut stream, "/wide", true, 2)
            .await
            .expect_err("a listing wider than the ceiling must be refused");

        assert!(
            err.to_string().contains("exceeded") && err.to_string().contains('2'),
            "expected the delete budget error naming the limit, got: {err}",
        );

        // The guard has to fire before the walk acts, not after: a partially
        // deleted tree would be worse than a refused one.
        let issued = log.lock().await.clone();
        assert!(
            !issued.iter().any(|c| c.starts_with("RMD")),
            "nothing should have been removed; commands issued: {issued:?}",
        );
    }

    /// The production entry point must supply the *real* ceiling, not merely
    /// have one. Cheap despite its size: with the guard in place the walk
    /// stops on the iteration after the first listing, so this issues one
    /// LIST and removes nothing.
    #[tokio::test]
    async fn a_recursive_delete_refuses_a_tree_wider_than_the_real_cap() {
        let store = wide_store(crate::transfer::MAX_QUEUED_JOBS + 1).await;
        let (port, _c, log) = start_server(Arc::clone(&store), Faults::default()).await;
        let mut stream = raw_stream(port).await;

        let err = super::ftp_delete_dir(&mut stream, "/wide", true)
            .await
            .expect_err("a tree this wide must not be walked");

        assert!(
            err.to_string()
                .contains(&crate::transfer::MAX_QUEUED_JOBS.to_string()),
            "the error must name the real ceiling, got: {err}",
        );

        let issued = log.lock().await.clone();
        assert!(
            !issued.iter().any(|c| c.starts_with("RMD")),
            "nothing should have been removed; commands issued: {issued:?}",
        );
    }

    /// Index of `cmd` in the issued log, or a failure naming what was issued.
    fn issued_at(issued: &[String], cmd: &str) -> usize {
        issued
            .iter()
            .position(|c| c == cmd)
            .unwrap_or_else(|| panic!("{cmd} was never issued; commands issued: {issued:?}"))
    }

    /// `delete_dir(.., true)` — the tree walk Task 6 left uncovered, having
    /// exercised only `recursive: false`. The store shows *what* survived;
    /// only the log shows the order, and the order is the contract: `RMD` on
    /// a directory still holding entries draws a 550 from a real server.
    #[tokio::test]
    async fn a_recursive_delete_does_not_follow_a_directory_swapped_for_a_symlink() {
        let store = tree_store().await;
        store.lock().await.insert(symlink_key("/tree"), Vec::new());
        let (port, _c, _log) = start_server(Arc::clone(&store), Faults::default()).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let err = transport.delete_dir("/tree", true).await.unwrap_err();
        assert!(err.to_string().contains("no longer a directory"), "{err}");
        assert!(store.lock().await.contains_key("/tree/sub/b.txt"));
    }

    #[tokio::test]
    async fn a_recursive_delete_removes_a_nested_tree_bottom_up() {
        let store = tree_store().await;
        let (port, _c, log) = start_server(Arc::clone(&store), Faults::default()).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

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

        let issued = log.lock().await.clone();
        assert!(
            issued_at(&issued, "DELE /tree/sub/b.txt") < issued_at(&issued, "RMD /tree/sub"),
            "a directory must be emptied before it is removed; commands issued: {issued:?}",
        );
        assert!(
            issued_at(&issued, "RMD /tree/sub") < issued_at(&issued, "RMD /tree"),
            "the child directory must go before its parent; commands issued: {issued:?}",
        );
    }

    /// The walk's two skip-and-warn guards, whose comments claim one hostile
    /// entry should not strand the rest. The server appends names the store
    /// cannot hold: `.` and `..`, a `/` that `join_remote` refuses to join,
    /// and a NUL-bearing name that `check_ftp_path` refuses to send. Acting
    /// on any of them is a command the log will show; failing on any of them
    /// leaves the tree half-deleted.
    #[tokio::test]
    async fn a_recursive_delete_skips_hostile_entries_and_finishes() {
        let store = tree_store().await;
        let faults = Faults {
            hostile_listing_names: true,
            ..Faults::default()
        };
        let (port, _c, log) = start_server(Arc::clone(&store), faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        transport
            .delete_dir("/tree", true)
            .await
            .expect("a hostile entry should be skipped, not fail the whole delete");

        let mut remaining: Vec<String> = store.lock().await.keys().cloned().collect();
        remaining.sort();
        assert_eq!(
            remaining,
            vec!["/sibling.txt".to_string()],
            "the hostile entries must not stop the tree from being removed",
        );

        let issued = log.lock().await.clone();
        assert!(
            !issued.iter().any(|c| c.contains('\0')),
            "a NUL must never reach the control channel; commands issued: {issued:?}",
        );
        // Bare `/tree` is in the list because it is what the historical bug
        // produced: an unjoinable name folded onto the directory being
        // walked, so the walk acted on its own parent instead of skipping.
        for forbidden in [
            "DELE /tree/..",
            "RMD /tree/..",
            "DELE /tree/.",
            "RMD /tree/.",
            "DELE /",
            "RMD /",
            "DELE /tree",
        ] {
            assert!(
                !issued.iter().any(|c| c == forbidden),
                "{forbidden} should never be issued; commands issued: {issued:?}",
            );
        }
    }

    /// Bounds a raw-socket protocol exchange so a test that drives `handle_control`
    /// by hand fails loudly instead of hanging CI forever when the expected reply
    /// never comes (e.g. because the command under test isn't implemented yet).
    async fn with_timeout<F: std::future::Future>(fut: F, what: &str) -> F::Output {
        tokio::time::timeout(std::time::Duration::from_secs(5), fut)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    /// APPE must extend the remote file, not truncate it.
    #[tokio::test]
    async fn appending_extends_rather_than_truncating() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/app.bin".to_string(), b"first-".to_vec());

        let (port, _c, _log) = start_server(Arc::clone(&store), Faults::default()).await;

        // Drive APPE directly: the client-side resume policy is not what is
        // under test here, the server contract is.
        let mut sock = with_timeout(TcpStream::connect(("127.0.0.1", port)), "control connect")
            .await
            .unwrap();
        let (r, mut w) = sock.split();
        let mut lines = BufReader::new(r).lines();
        with_timeout(lines.next_line(), "220 banner").await.unwrap(); // 220

        w.write_all(b"PASV\r\n").await.unwrap();
        let pasv_line = with_timeout(lines.next_line(), "227 PASV reply")
            .await
            .unwrap()
            .unwrap();
        let data_port = parse_pasv_port(&pasv_line);

        w.write_all(b"APPE /app.bin\r\n").await.unwrap();
        with_timeout(lines.next_line(), "150 for APPE")
            .await
            .unwrap(); // 150
        let mut data = with_timeout(TcpStream::connect(("127.0.0.1", data_port)), "data connect")
            .await
            .unwrap();
        data.write_all(b"second").await.unwrap();
        data.shutdown().await.unwrap();
        drop(data);
        with_timeout(lines.next_line(), "226 after APPE")
            .await
            .unwrap(); // 226

        let files = store.lock().await;
        assert_eq!(files.get("/app.bin").unwrap().as_slice(), b"first-second");
    }

    /// A failed `RETR` (no such file) must still consume the restart marker,
    /// the same as a successful one — otherwise a `REST` left over from an
    /// aborted transfer silently offsets the next, unrelated `RETR`. Task 3
    /// originally consumed `rest` only on RETR's success path, after the
    /// early `550`/`425` returns; this drives the raw protocol to prove the
    /// marker does not survive a failure.
    #[tokio::test]
    async fn a_failed_retr_still_consumes_the_restart_marker() {
        let payload = pseudo_random(500);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/whole.bin".to_string(), payload.clone());

        let (port, _c, _log) = start_server(Arc::clone(&store), Faults::default()).await;

        let mut sock = with_timeout(TcpStream::connect(("127.0.0.1", port)), "control connect")
            .await
            .unwrap();
        let (r, mut w) = sock.split();
        let mut lines = BufReader::new(r).lines();
        with_timeout(lines.next_line(), "220 banner").await.unwrap(); // 220

        // Set a restart marker, then fail the transfer it would have applied to.
        w.write_all(b"REST 100\r\n").await.unwrap();
        with_timeout(lines.next_line(), "350 after REST")
            .await
            .unwrap(); // 350

        w.write_all(b"PASV\r\n").await.unwrap();
        let pasv_line = with_timeout(lines.next_line(), "227 PASV reply (first)")
            .await
            .unwrap()
            .unwrap();
        let _unused_data_port = parse_pasv_port(&pasv_line);

        w.write_all(b"RETR /does-not-exist.bin\r\n").await.unwrap();
        let reply = with_timeout(lines.next_line(), "550 for missing file")
            .await
            .unwrap()
            .unwrap();
        assert!(reply.starts_with("550"), "expected 550, got {reply:?}");

        // A fresh, unrelated RETR must not be offset by the stale marker.
        w.write_all(b"PASV\r\n").await.unwrap();
        let pasv_line = with_timeout(lines.next_line(), "227 PASV reply (second)")
            .await
            .unwrap()
            .unwrap();
        let data_port = parse_pasv_port(&pasv_line);

        w.write_all(b"RETR /whole.bin\r\n").await.unwrap();
        with_timeout(lines.next_line(), "150 for the good RETR")
            .await
            .unwrap(); // 150

        let mut data = with_timeout(TcpStream::connect(("127.0.0.1", data_port)), "data connect")
            .await
            .unwrap();
        let mut got = Vec::new();
        with_timeout(data.read_to_end(&mut got), "RETR body")
            .await
            .unwrap();
        drop(data);
        with_timeout(lines.next_line(), "226 after the good RETR")
            .await
            .unwrap(); // 226

        assert_eq!(
            got, payload,
            "a failed RETR must not leave a stale REST offsetting the next RETR"
        );
    }

    /// An out-of-range PASV octet must surface as an error, not a panic and
    /// not a hang. suppaftp 10.0 changed this from a panic; these tests pin
    /// the behaviour on both sides of that bump.
    /// A server can answer with a reply that never ends, before any login.
    /// suppaftp before 12.1 read a reply line with no bound, buffering it for
    /// as long as the server kept sending; the caller's connect deadline was
    /// the only limit, and memory grew for all of it. 12.1 refuses a reply
    /// over 256 KiB, so connecting fails once the cap is passed.
    #[tokio::test]
    async fn an_oversized_greeting_is_refused_not_buffered() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let faults = Faults {
            oversized_greeting: true,
            ..Faults::default()
        };
        let (port, _c, log) = start_server(Arc::clone(&store), faults).await;
        let session = test_session(port);

        let result = with_timeout(
            FtpTransport::connect(&session, Some("pw")),
            "connect to refuse the oversized greeting",
        )
        .await;

        let Err(err) = result else {
            panic!("an oversized greeting must fail the connect");
        };
        assert!(
            matches!(&err, crate::error::BlinkError::Connect(m) if m.contains("larger than")),
            "expected the reply-size error at connect, got {err:?}",
        );
        let issued = log.lock().await.clone();
        assert!(
            issued.is_empty(),
            "nothing should be sent after the greeting; commands issued: {issued:?}",
        );
    }

    #[tokio::test]
    async fn a_malformed_pasv_reply_is_an_error_not_a_panic() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/a.txt".to_string(), b"x".to_vec());

        let faults = Faults {
            bad_pasv_octet: true,
            ..Faults::default()
        };
        let (port, _c, log) = start_server(Arc::clone(&store), faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let result = transport.list("/").await;
        assert!(result.is_err(), "a 999 octet must not be accepted");

        // Without the fault the store's one entry would come back and the
        // assertion above would fail, so this cannot pass with the injection
        // switched off; the log pins that it got as far as PASV.
        let issued = log.lock().await.clone();
        assert!(
            issued.iter().any(|c| c == "PASV"),
            "PASV should have been issued; commands issued: {issued:?}",
        );
    }

    /// The address in a PASV reply is the server's to choose, and a hostile
    /// one could name any host — a service on the user's own network, which
    /// an upload would then send its bytes to. blink connects to the control
    /// connection's peer instead, on the port the reply gives, as curl does.
    /// Here the reply names an unrouted address while the data listener is
    /// on the server itself, so following the reply would time out.
    #[tokio::test]
    async fn a_pasv_reply_cannot_point_the_data_connection_elsewhere() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/a.txt".to_string(), b"x".to_vec());

        let faults = Faults {
            foreign_pasv_ip: true,
            ..Faults::default()
        };
        let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let listing = with_timeout(transport.list("/"), "a listing over PASV")
            .await
            .expect("the data connection should reach the server itself");
        assert_eq!(listing.entries.len(), 1, "{:?}", listing.entries);
    }

    // -- ftp_impl audit -----------------------------------------------------

    fn dotted_store() -> Store {
        let mut files = HashMap::new();
        files.insert("/d/".to_string(), Vec::new());
        files.insert("/d/.hidden".to_string(), b"h".to_vec());
        files.insert("/d/shown.txt".to_string(), b"s".to_vec());
        Arc::new(Mutex::new(files))
    }

    /// A plain LIST hid dotfiles on servers like vsftpd: browsing missed
    /// them, and a recursive delete failed at RMD with the tree half gone.
    #[tokio::test]
    async fn dotfiles_are_listed_and_deleted() {
        let store = dotted_store();
        let faults = Faults {
            hide_dotfiles: true,
            ..Faults::default()
        };
        let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();

        let names: Vec<String> = transport
            .list("/d")
            .await
            .unwrap()
            .entries
            .iter()
            .map(|e| e.raw_name.clone())
            .collect();
        assert!(names.contains(&".hidden".to_string()), "{names:?}");

        transport
            .delete_dir("/d", true)
            .await
            .expect("the whole tree goes");
        assert!(
            store.lock().await.is_empty(),
            "{:?}",
            store.lock().await.keys()
        );
    }

    /// `-a` isn't standard: refused, or taken for part of the name, the
    /// listing falls back to a plain LIST.
    #[tokio::test]
    async fn a_server_without_list_a_still_lists() {
        for faults in [
            Faults {
                refuse_list_options: true,
                ..Faults::default()
            },
            Faults {
                list_options_as_name: true,
                ..Faults::default()
            },
        ] {
            let store = dotted_store();
            let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
            let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
                .await
                .unwrap();
            assert_eq!(transport.list("/d").await.unwrap().entries.len(), 2);
            assert!(transport.metadata("/d/shown.txt").await.unwrap().is_some());
        }
    }

    /// A SIZE cut short by its deadline left its reply to be read as the
    /// next command's: as REST's refusal, which threw the partial away.
    #[tokio::test]
    async fn a_size_that_never_answers_drops_the_connection_and_keeps_the_partial() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/f.bin".to_string(), b"0123456789".to_vec());
        let faults = Faults {
            stall_size: true,
            ..Faults::default()
        };
        let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();
        let dir = tempdir_for_test("stall-size");
        let local = dir.join("f.bin");
        let part = crate::transport::part_path(&local);
        std::fs::write(&part, b"01234").unwrap();

        super::OP_TIMEOUT.set(std::time::Duration::from_millis(300));
        let err = with_timeout(transport.download("/f.bin", &local, None), "download")
            .await
            .expect_err("SIZE never answers");
        super::OP_TIMEOUT.set(super::FTP_OP_TIMEOUT);

        assert!(
            matches!(err, crate::error::BlinkError::Disconnected(_)),
            "{err:?}"
        );
        assert_eq!(
            std::fs::read(&part).unwrap(),
            b"01234",
            "the partial is kept"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A data connection reset mid-download failed the job as a plain
    /// error; as a dropped connection it gets the dispatcher's retry.
    #[tokio::test]
    async fn a_data_reset_mid_download_is_a_dropped_connection() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/cut.bin".to_string(), pseudo_random(64 * 1024));
        let faults = Faults {
            reset_data_after: Some(8192),
            ..Faults::default()
        };
        let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();
        let dir = tempdir_for_test("data-reset");

        let err = with_timeout(
            transport.download("/cut.bin", &dir.join("cut.bin"), None),
            "download",
        )
        .await
        .expect_err("the data connection is reset");
        assert!(
            matches!(err, crate::error::BlinkError::Disconnected(_)),
            "{err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FTP lists a symlink as a symlink, and `mkdir` refused one pointing
    /// at a folder, which SFTP (following it) accepts.
    #[tokio::test]
    async fn mkdir_onto_a_symlinked_folder_is_fine() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/www/".to_string(), Vec::new());
            files.insert(symlink_key("/www"), Vec::new());
        }
        let (port, _c, log) = start_server(Arc::clone(&store), Faults::default()).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();

        transport
            .mkdir("/www")
            .await
            .expect("the link stands for the folder");
        assert!(!log.lock().await.iter().any(|c| c.starts_with("MKD")));
    }

    /// `226` was taken as proof the whole file was stored.
    #[tokio::test]
    async fn an_upload_the_server_stored_short_is_not_put_in_place() {
        let local =
            std::env::temp_dir().join(format!("blink-ftp-short-{}.bin", std::process::id()));
        std::fs::write(&local, b"0123456789").unwrap();
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/up.bin".to_string(), b"old".to_vec());
        let faults = Faults {
            truncate_stor: Some(4),
            ..Faults::default()
        };
        let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();

        let err = transport
            .upload(&local, "/up.bin", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("sent 10 bytes, but the server stored 4"),
            "{err}"
        );
        assert_eq!(
            store.lock().await.get("/up.bin").map(Vec::as_slice),
            Some(&b"old"[..])
        );
        let _ = std::fs::remove_file(&local);
    }

    /// The local folder was made before the server was asked anything, so
    /// a download that failed left it behind, empty.
    #[tokio::test]
    async fn a_failed_download_leaves_no_folder_behind() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let (port, _c, _log) = start_server(Arc::clone(&store), Faults::default()).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();
        let dir = tempdir_for_test("no-folder");
        let local = dir.join("new").join("deeper").join("gone.bin");

        transport
            .download("/gone.bin", &local, None)
            .await
            .unwrap_err();
        assert!(!dir.join("new").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Over IPv6, PASV can't describe the data address and strict servers
    /// refuse it: every listing and transfer failed after a good login.
    #[tokio::test]
    async fn over_ipv6_data_connections_use_epsv() {
        if TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0))
            .await
            .is_err()
        {
            eprintln!("skipped: no IPv6 loopback here");
            return;
        }
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/a.txt".to_string(), b"x".to_vec());
        let faults = Faults {
            ipv6: true,
            ..Faults::default()
        };
        let (port, _c, log) = start_server(Arc::clone(&store), faults).await;
        let mut session = test_session(port);
        session.host = "::1".into();
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let listing = transport.list("/").await.expect("listed over EPSV");
        assert_eq!(listing.entries.len(), 1);
        let log = log.lock().await;
        assert!(log.iter().any(|l| l == "EPSV"), "{log:?}");
        assert!(!log.iter().any(|l| l == "PASV"), "{log:?}");
    }

    /// As over SFTP: a folder above the download swapped for a planted
    /// symlink since the walk checked it is refused before anything is made.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_download_refuses_a_symlink_planted_above_it_since_the_walk() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/a.txt".to_string(), b"data".to_vec());
        let (port, _c, _log) = start_server(Arc::clone(&store), Faults::default()).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();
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

    /// Over IPv4, PASV stays: older servers don't know EPSV.
    #[tokio::test]
    async fn over_ipv4_data_connections_keep_pasv() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let (port, _c, log) = start_server(Arc::clone(&store), Faults::default()).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();
        transport.list("/").await.unwrap();
        let log = log.lock().await;
        assert!(
            log.iter().any(|l| l == "PASV") && !log.iter().any(|l| l == "EPSV"),
            "{log:?}"
        );
    }

    /// `421 Too many connections` at login read as "authentication failed",
    /// a wrong password; it is the server being busy.
    #[tokio::test]
    async fn a_busy_server_at_login_is_not_a_wrong_password() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let faults = Faults {
            busy_login: true,
            ..Faults::default()
        };
        let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
        let err = match FtpTransport::connect(&test_session(port), Some("pw")).await {
            Err(e) => e,
            Ok(_) => panic!("the login is refused"),
        };
        assert!(
            matches!(err, crate::error::BlinkError::Disconnected(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("Too many connections"), "{err}");
        assert!(err.to_string().contains("ftp login as tester"), "{err}");
    }

    /// An implicit FTPS server waits for a TLS handshake and never greets.
    /// That used to show only as the whole connect timing out.
    #[tokio::test]
    async fn a_server_that_never_greets_says_why() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            // Accept and hold each connection, saying nothing.
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        super::GREETING_TIMEOUT_FOR_TEST.set(std::time::Duration::from_millis(200));

        let err = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .err()
            .expect("no greeting, no connection");

        let msg = err.to_string();
        assert!(msg.contains("no greeting"), "{msg}");
        assert!(msg.contains("implicit FTPS"), "{msg}");
    }

    #[test]
    fn port_990_failures_mention_implicit_ftps() {
        assert!(super::implicit_ftps_hint(990).contains("port 990 is usually implicit FTPS"));
        assert_eq!(super::implicit_ftps_hint(21), "");

        let at_990 = super::no_greeting(990, std::time::Duration::from_secs(15));
        assert!(at_990.contains("within 15 s"), "{at_990}");
        assert!(
            at_990.contains("port 990 is usually implicit FTPS"),
            "{at_990}"
        );
        let at_2121 = super::no_greeting(2121, std::time::Duration::from_secs(15));
        assert!(
            at_2121.contains("if this is an implicit FTPS port"),
            "{at_2121}"
        );
    }

    #[test]
    fn host_port_brackets_ipv6() {
        assert_eq!(crate::transport::ftp_impl::host_port("::1", 21), "[::1]:21");
        assert_eq!(
            crate::transport::ftp_impl::host_port("ftp.example", 21),
            "ftp.example:21"
        );
    }

    /// A 550 that says "permission denied" read as "no such file", so a
    /// file in a folder blink couldn't list was reported absent — and the
    /// upload overwrite check let it be replaced without asking.
    #[tokio::test]
    async fn a_folder_that_cant_be_listed_is_not_taken_for_empty() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/in/a.txt".to_string(), b"x".to_vec());
        let faults = Faults {
            deny_list: true,
            ..Faults::default()
        };
        let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let err = transport
            .metadata("/in/a.txt")
            .await
            .expect_err("not knowing is not \"absent\"");
        assert!(
            matches!(err, crate::error::BlinkError::Permission(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("Permission denied"), "{err}");
    }

    /// A garbage body must not become an entry. `File::from_str` would let it:
    /// it falls through to the MLSX parsers, which split on `;` and name the
    /// file the last token, so any non-empty line parses. `ftp_list` calls the
    /// LIST parsers directly instead, and an unparsable line is skipped.
    /// Skipping a line it cannot parse is right; saying nothing about it was
    /// not. The listing carries the count so the caller can tell the user.
    #[tokio::test]
    async fn an_unparsable_listing_line_is_counted() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/a.txt".to_string(), b"x".to_vec());
        let faults = Faults {
            unparsable_list_line: true,
            ..Faults::default()
        };
        let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let listing = transport
            .list("/")
            .await
            .expect("the listing itself succeeds");
        assert!(listing.entries.is_empty());
        assert_eq!(listing.unreadable, 1, "the garbage line is counted");
    }

    #[tokio::test]
    async fn an_unparsable_listing_line_becomes_no_entry_at_all() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/a.txt".to_string(), b"x".to_vec());

        let faults = Faults {
            unparsable_list_line: true,
            ..Faults::default()
        };
        let (port, _c, log) = start_server(Arc::clone(&store), faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        // Either an error or an empty listing is acceptable — a panic is not,
        // and neither is a garbage entry addressed at a nonexistent path.
        match transport.list("/").await.map(|l| l.entries) {
            Err(_) => {}
            Ok(entries) => assert!(
                entries.is_empty(),
                "an unparsable line must not become an entry: {entries:?}"
            ),
        }

        // An empty listing only means anything if the garbage body is what
        // emptied it: the store holds `/a.txt`, which an unfaulted server
        // would list, so this pins that LIST was reached and asked for the
        // directory holding it rather than the exchange failing earlier.
        let issued = log.lock().await.clone();
        assert!(
            issued.iter().any(|c| c == "LIST -a /" || c == "LIST /"),
            "LIST / should have been issued; commands issued: {issued:?}",
        );
    }

    #[tokio::test]
    async fn a_connection_dropped_mid_transfer_is_reported_not_hung() {
        let payload = pseudo_random(50_000);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store.lock().await.insert("/gone.bin".to_string(), payload);

        let faults = Faults {
            abrupt_close: true,
            ..Faults::default()
        };
        let (port, _c, log) = start_server(Arc::clone(&store), faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let dir = tempdir_for_test("abrupt-close");
        let local = dir.join("gone.bin");

        // Must not hang: FTP_OP_TIMEOUT is 60s, so a 10s bound proves the
        // failure comes from the closed socket rather than the deadline.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            transport.download("/gone.bin", &local, None),
        )
        .await;

        let inner = result.expect("must fail fast, not wait out the timeout");
        assert!(inner.is_err(), "a dropped connection must be an error");

        // The store holds the file, so without the fault this download would
        // succeed and the assertion above would fail; the log pins that the
        // server dropped the socket at RETR rather than never being asked.
        let issued = log.lock().await.clone();
        assert!(
            issued.iter().any(|c| c == "RETR /gone.bin"),
            "RETR should have been issued; commands issued: {issued:?}",
        );
        assert!(
            !local.exists(),
            "a failed download must not land under the final name",
        );
    }

    /// The limit is the caller's: a file one byte over the limit given is
    /// refused, and one at it is read whole.
    #[tokio::test]
    async fn a_preview_obeys_the_limit_it_is_given() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/five.txt".to_string(), b"hello".to_vec());
        let (port, _c, _log) = start_server(Arc::clone(&store), Faults::default()).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let err = with_timeout(transport.read_to_bytes("/five.txt", 4), "over the limit")
            .await
            .expect_err("five bytes are over a limit of four");
        assert!(err.to_string().contains("preview size limit"), "{err}");
        let got = with_timeout(transport.read_to_bytes("/five.txt", 5), "at the limit")
            .await
            .expect("five bytes fit a limit of five");
        assert_eq!(&got[..], b"hello");
    }

    /// Hitting the preview cap is not a dropped connection. It used to be
    /// reported as one — the cap was raised as `FtpError::ConnectionError`,
    /// which `map_ftp` classifies as `Disconnected` — and raising it from the
    /// `retr` callback also skipped finalisation, so on suppaftp 10 the
    /// connection refused every later data command. The preview runs on the
    /// browsing connection, so the next listing has to work.
    ///
    /// The body overshoots the cap by far more than loopback socket buffering
    /// holds, so the server's writes fail once the client stops reading and it
    /// answers `426`, not `226` — the case where checking `retr`'s result
    /// before the cap flag would report the wrong error.
    #[tokio::test]
    async fn an_oversized_preview_is_a_transport_error_and_the_connection_survives() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert(
                "/big.bin".to_string(),
                vec![7u8; crate::preview::IMAGE_VIEW_LIMIT as usize + 16 * 1024 * 1024],
            );
            files.insert("/small.txt".to_string(), b"hello".to_vec());
        }
        let (port, _c, _log) = start_server(Arc::clone(&store), Faults::default()).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let err = with_timeout(
            transport.read_to_bytes("/big.bin", crate::preview::IMAGE_VIEW_LIMIT),
            "oversized preview",
        )
        .await
        .expect_err("a file over the cap must not preview");
        assert!(
            matches!(err, crate::error::BlinkError::Transport(_)),
            "the cap is not a disconnect: {err:?}",
        );
        assert!(err.to_string().contains("preview size limit"), "{err}");

        let entries = with_timeout(transport.list("/"), "list after the preview")
            .await
            .expect("the connection must still serve a listing")
            .entries;
        assert_eq!(entries.len(), 2);
        let small = with_timeout(
            transport.read_to_bytes("/small.txt", crate::preview::IMAGE_VIEW_LIMIT),
            "second preview",
        )
        .await
        .expect("and a preview under the cap");
        assert_eq!(&small[..], b"hello");
    }

    /// The preview's deadline used to cover the whole transfer, data
    /// included, so a large image never previewed over a slow link however
    /// steadily it arrived. Now only silence counts: here the transfer takes
    /// three times the (shortened) deadline, but no gap reaches it.
    #[tokio::test]
    async fn a_slow_preview_that_keeps_arriving_succeeds() {
        super::OP_TIMEOUT.set(std::time::Duration::from_millis(400));
        let payload = pseudo_random(16 * 1024);
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/slow.png".to_string(), payload.clone());
        let faults = Faults {
            trickle: Some((2048, std::time::Duration::from_millis(150))),
            ..Faults::default()
        };
        let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let started = std::time::Instant::now();
        let got = with_timeout(
            transport.read_to_bytes("/slow.png", crate::preview::IMAGE_VIEW_LIMIT),
            "slow preview",
        )
        .await
        .expect("steady data must not time out");
        assert_eq!(&got[..], &payload[..]);
        assert!(
            started.elapsed() > std::time::Duration::from_millis(1000),
            "the transfer really did outlast the deadline",
        );
    }

    /// Data that stops arriving still fails, one deadline after the last
    /// byte, and the connection reconnects for what comes next.
    #[tokio::test]
    async fn a_download_whose_data_stalls_fails_instead_of_hanging() {
        super::OP_TIMEOUT.set(std::time::Duration::from_millis(400));
        let faults = Faults::default();
        *faults.stall_next_data_after.lock().unwrap() = Some(8);
        let (port, _connects, _log) = start_server(reconnect_store().await, faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();
        let local = tempdir_for_test("stalled-download").join("stall.bin");

        let err = with_timeout(
            transport.download("/stall.bin", &local, None),
            "stalled data",
        )
        .await
        .expect_err("data that stops must fail the download");
        assert!(
            matches!(err, crate::error::BlinkError::Disconnected(_)),
            "{err:?}"
        );
        assert!(!local.exists());
    }

    #[tokio::test]
    async fn an_upload_the_server_stops_reading_fails_instead_of_hanging() {
        super::OP_TIMEOUT.set(std::time::Duration::from_millis(400));
        let faults = Faults {
            stall_stor: true,
            ..Faults::default()
        };
        let (port, _connects, _log) = start_server(reconnect_store().await, faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();
        // Well past what loopback socket buffers absorb, so writes block.
        let local = tempdir_for_test("stalled-upload").join("big.bin");
        std::fs::write(&local, vec![7u8; 32 << 20]).unwrap();

        let err = with_timeout(transport.upload(&local, "/big.bin", None), "stalled upload")
            .await
            .expect_err("a server that stops reading must fail the upload");
        assert!(
            matches!(err, crate::error::BlinkError::Disconnected(_)),
            "{err:?}"
        );
    }

    /// The reconnect a broken connection makes before its next call gets a
    /// deadline, as the first connect does.
    #[tokio::test]
    async fn a_reconnect_to_a_silent_server_fails_instead_of_hanging() {
        super::RECONNECT_TIMEOUT.set(std::time::Duration::from_millis(400));
        let faults = Faults::default();
        let silent = Arc::clone(&faults.silent_from_connect);
        faults
            .drop_on_next_retr
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (port, connects, _log) = start_server(reconnect_store().await, faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();
        // Break the connection, then make the server go quiet.
        assert!(
            transport
                .read_to_bytes("/small.txt", crate::preview::IMAGE_VIEW_LIMIT)
                .await
                .is_err()
        );
        *silent.lock().unwrap() = Some(2);

        let err = with_timeout(transport.list("/"), "the reconnect")
            .await
            .expect_err("a server that never greets must fail the call");
        assert!(
            matches!(err, crate::error::BlinkError::Disconnected(_)),
            "{err:?}"
        );
        assert_eq!(connects.load(std::sync::atomic::Ordering::SeqCst), 2);

        // Still broken: the next call tries again, and succeeds once the
        // server answers.
        *silent.lock().unwrap() = None;
        assert!(transport.list("/").await.is_ok());
    }

    #[tokio::test]
    async fn a_preview_whose_data_stalls_fails_and_the_connection_recovers() {
        super::OP_TIMEOUT.set(std::time::Duration::from_millis(400));
        let faults = Faults::default();
        *faults.stall_next_data_after.lock().unwrap() = Some(8);
        let (port, connects, log) = start_server(reconnect_store().await, faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let err = with_timeout(
            transport.read_to_bytes("/stall.bin", crate::preview::IMAGE_VIEW_LIMIT),
            "stalled data",
        )
        .await
        .expect_err("data that stops must fail the preview");
        assert!(
            matches!(err, crate::error::BlinkError::Disconnected(_)),
            "a stall leaves the transfer's state unknown: {err:?}",
        );

        assert_recovers_on_a_fresh_login(&mut transport, &connects, &log).await;
    }

    /// A preview whose data connection is reset mid-read fails — that part is
    /// right — but on suppaftp 10 it also left the browsing connection
    /// refusing every later data command ("Data connection is already open"):
    /// the `retr` callback returned `Err`, so the transfer was never finalised
    /// and its reply never read. suppaftp 12's transfer streams leave that
    /// reply for the next command to drain, so the connection recovers.
    #[tokio::test]
    async fn a_preview_cut_by_a_data_reset_leaves_the_connection_usable() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/cut.bin".to_string(), pseudo_random(64 * 1024));
            files.insert("/small.txt".to_string(), b"hello".to_vec());
        }
        let faults = Faults {
            reset_data_after: Some(8192),
            ..Faults::default()
        };
        let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        with_timeout(
            transport.read_to_bytes("/cut.bin", crate::preview::IMAGE_VIEW_LIMIT),
            "reset preview",
        )
        .await
        .expect_err("a reset data connection must fail the preview");

        let entries = with_timeout(transport.list("/"), "list after the reset")
            .await
            .expect("the connection must still serve a listing")
            .entries;
        assert_eq!(entries.len(), 2);
    }

    /// Store for the reconnect tests: a file the faulted RETR asks for, and
    /// one the connection serves once it has recovered.
    async fn reconnect_store() -> Store {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut files = store.lock().await;
            files.insert("/stall.bin".to_string(), b"never sent".to_vec());
            files.insert("/small.txt".to_string(), b"hello".to_vec());
        }
        store
    }

    /// After a broken call, the connection must serve the next one, on a
    /// fresh login: the browsing connection is the only one the TUI has.
    async fn assert_recovers_on_a_fresh_login(
        transport: &mut FtpTransport,
        connects: &AtomicUsize,
        log: &Log,
    ) {
        let entries = with_timeout(transport.list("/"), "list after the break")
            .await
            .expect("the connection must serve the next listing")
            .entries;
        assert_eq!(entries.len(), 2);
        let small = with_timeout(
            transport.read_to_bytes("/small.txt", crate::preview::IMAGE_VIEW_LIMIT),
            "next preview",
        )
        .await
        .expect("and the next preview");
        assert_eq!(&small[..], b"hello");
        assert_eq!(connects.load(Ordering::SeqCst), 2, "one reconnect");
        let logins = log
            .lock()
            .await
            .iter()
            .filter(|c| *c == "USER tester")
            .count();
        assert_eq!(logins, 2, "the reconnect logs in again");
    }

    /// A preview whose deadline passes while suppaftp is opening its data
    /// connection. The data socket is open and the client marked as having
    /// one, but no `TransferStream` exists yet to leave a pending reply, so
    /// nothing clears the mark when the deadline cancels `retr`; on the same
    /// connection the next listing failed with "Data connection is already
    /// open". The transport now reconnects before its next call instead.
    #[tokio::test]
    async fn a_preview_past_its_deadline_is_followed_by_a_reconnect() {
        super::OP_TIMEOUT.set(std::time::Duration::from_millis(500));
        let faults = Faults::default();
        faults.stall_next_retr.store(true, Ordering::SeqCst);
        let (port, connects, log) = start_server(reconnect_store().await, faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let err = with_timeout(
            transport.read_to_bytes("/stall.bin", crate::preview::IMAGE_VIEW_LIMIT),
            "stalled preview",
        )
        .await
        .expect_err("a preview past its deadline must fail");
        assert!(
            matches!(err, crate::error::BlinkError::Disconnected(_)),
            "a deadline reads as a disconnect: {err:?}",
        );

        assert_recovers_on_a_fresh_login(&mut transport, &connects, &log).await;
    }

    /// A control connection the server closed is gone for good; the next
    /// call reconnects rather than failing on the dead socket. suppaftp
    /// reports the close as `ConnectionError(UnexpectedEof)` (12.1.1 on;
    /// before that, `BadResponse`).
    #[tokio::test]
    async fn a_dropped_control_connection_is_followed_by_a_reconnect() {
        let faults = Faults::default();
        faults.drop_on_next_retr.store(true, Ordering::SeqCst);
        let (port, connects, log) = start_server(reconnect_store().await, faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let err = with_timeout(
            transport.read_to_bytes("/stall.bin", crate::preview::IMAGE_VIEW_LIMIT),
            "dropped preview",
        )
        .await
        .expect_err("a preview on a closed connection must fail");
        assert!(
            matches!(err, crate::error::BlinkError::Disconnected(_)),
            "a closed control connection is a disconnect: {err:?}",
        );

        assert_recovers_on_a_fresh_login(&mut transport, &connects, &log).await;
    }

    /// A call whose future is dropped before it finishes returns nothing,
    /// so no error can mark the connection; suppaftp's calls are not
    /// cancellation-safe, so it must be treated as broken all the same.
    /// The deadline here is the caller's, well inside blink's own.
    #[tokio::test]
    async fn a_preview_dropped_mid_call_is_followed_by_a_reconnect() {
        let faults = Faults::default();
        faults.stall_next_retr.store(true, Ordering::SeqCst);
        let (port, connects, log) = start_server(reconnect_store().await, faults).await;
        let session = test_session(port);
        let mut transport = FtpTransport::connect(&session, Some("pw")).await.unwrap();

        let dropped = tokio::time::timeout(
            std::time::Duration::from_millis(300),
            transport.read_to_bytes("/stall.bin", crate::preview::IMAGE_VIEW_LIMIT),
        )
        .await;
        assert!(
            dropped.is_err(),
            "the stalled preview must still be pending"
        );

        assert_recovers_on_a_fresh_login(&mut transport, &connects, &log).await;
    }

    /// A line the parsers reject, for a file named `name`: a group with a
    /// space in it, which shifts every later column.
    fn unreadable_line_for(name: &str) -> String {
        format!("-rw-r--r-- 1 owner my group {:>12} Nov 01 12:00 {name}", 1)
    }

    async fn renaming_beside_an_unreadable_line(name: &str) -> (Store, Log, FtpTransport) {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/a.txt".to_string(), b"a".to_vec());
        let faults = Faults {
            extra_list_lines: vec![unreadable_line_for(name)],
            ..Faults::default()
        };
        let (port, _c, log) = start_server(Arc::clone(&store), faults).await;
        let transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();
        (store, log, transport)
    }

    /// "No line parsed with that name" is not "nothing by that name": the
    /// target's own line may be one the parser skipped. The rename used to
    /// take it for absent and go ahead, and RNTO replaced the file.
    #[tokio::test]
    async fn a_plain_rename_stops_when_the_targets_listing_line_cant_be_read() {
        let (store, log, mut transport) = renaming_beside_an_unreadable_line("b.txt").await;

        let err = transport.rename("/a.txt", "/b.txt").await.unwrap_err();

        assert!(
            matches!(err, crate::error::BlinkError::Transport(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("/b.txt"), "{err}");
        assert!(store.lock().await.contains_key("/a.txt"));
        let issued = log.lock().await.clone();
        assert!(!issued.iter().any(|c| c.starts_with("RNFR")), "{issued:?}");
    }

    /// Only a line that could be the target's stops the rename: one such
    /// line elsewhere in the folder must not make every rename in it fail.
    #[tokio::test]
    async fn an_unreadable_listing_line_for_another_name_does_not_stop_a_rename() {
        // `ab.txt` ends with the target's name without being it.
        let (store, _log, mut transport) = renaming_beside_an_unreadable_line("ab.txt").await;

        transport.rename("/a.txt", "/b.txt").await.unwrap();

        let files = store.lock().await;
        assert!(!files.contains_key("/a.txt"));
        assert_eq!(files.get("/b.txt").map(Vec::as_slice), Some(&b"a"[..]));
    }

    /// The check before MKD is a LIST. When that timed out, its error was
    /// dropped and MKD went down the same connection, where the LIST's late
    /// reply was then read as the answer to something else.
    #[tokio::test]
    async fn a_listing_lost_before_mkdir_sends_no_mkd() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let faults = Faults {
            stall_list: true,
            ..Faults::default()
        };
        let (port, _c, log) = start_server(Arc::clone(&store), faults).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();

        super::OP_TIMEOUT.set(std::time::Duration::from_millis(300));
        let err = with_timeout(transport.mkdir("/new"), "mkdir")
            .await
            .expect_err("LIST never answers");
        super::OP_TIMEOUT.set(super::FTP_OP_TIMEOUT);

        assert!(
            matches!(err, crate::error::BlinkError::Disconnected(_)),
            "{err:?}"
        );
        let issued = log.lock().await.clone();
        assert!(!issued.iter().any(|c| c.starts_with("MKD")), "{issued:?}");
    }

    /// An upload onto `/up.bin`, holding `old`, with what the server ends
    /// up holding left for the test to read.
    async fn replacing_up_bin(
        tag: &str,
        faults: Faults,
    ) -> (
        std::path::PathBuf,
        Store,
        Arc<AtomicUsize>,
        Log,
        FtpTransport,
    ) {
        let dir = tempdir_for_test(tag);
        let local = dir.join("up.bin");
        std::fs::write(&local, b"new").unwrap();
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/up.bin".to_string(), b"old".to_vec());
        let (port, connects, log) = start_server(Arc::clone(&store), faults).await;
        let transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();
        (local, store, connects, log, transport)
    }

    /// The upload is in place by the time the old file's copy is deleted,
    /// so a DELE that never answers doesn't fail it. But the connection now
    /// has a command outstanding: it used to go back into use as it was.
    #[tokio::test]
    async fn an_aside_delete_that_never_answers_lands_the_upload_and_drops_the_connection() {
        let faults = Faults {
            refuse_rnto_onto_existing: true,
            stall_dele: true,
            ..Faults::default()
        };
        let (local, store, connects, _log, mut transport) =
            replacing_up_bin("aside-dele-stall", faults).await;

        super::OP_TIMEOUT.set(std::time::Duration::from_millis(300));
        let uploaded = with_timeout(transport.upload(&local, "/up.bin", None), "upload").await;
        super::OP_TIMEOUT.set(super::FTP_OP_TIMEOUT);

        uploaded.expect("the upload did land");
        assert_eq!(
            store.lock().await.get("/up.bin").map(Vec::as_slice),
            Some(&b"new"[..])
        );
        assert_eq!(connects.load(Ordering::SeqCst), 1);
        transport.list("/").await.expect("list on a new connection");
        assert_eq!(
            connects.load(Ordering::SeqCst),
            2,
            "the connection with an unanswered DELE is not used again"
        );
    }

    /// With the listing unreadable, a refused DELE of what was moved aside
    /// means a folder, and both renames are undone. A lost connection is
    /// not a refusal: the undo used to be sent down the dead connection,
    /// and the upload, in place all along, was reported as failed.
    #[tokio::test]
    async fn a_connection_lost_removing_the_aside_file_still_lands_the_upload() {
        let faults = Faults {
            refuse_rnto_onto_existing: true,
            deny_list: true,
            drop_on_dele: true,
            ..Faults::default()
        };
        let (local, store, _connects, log, mut transport) =
            replacing_up_bin("aside-dele-drop", faults).await;

        let uploaded = with_timeout(transport.upload(&local, "/up.bin", None), "upload").await;

        uploaded.expect("the upload did land");
        let files = store.lock().await.clone();
        assert_eq!(files.get("/up.bin").map(Vec::as_slice), Some(&b"new"[..]));
        let aside = crate::transport::remote_aside_path("/up.bin");
        assert_eq!(files.get(&aside).map(Vec::as_slice), Some(&b"old"[..]));
        let issued = log.lock().await.clone();
        let dele = issued.iter().position(|c| c.starts_with("DELE")).unwrap();
        assert_eq!(
            issued.len(),
            dele + 1,
            "nothing follows the DELE: {issued:?}"
        );
    }

    /// Cancelling aborts the worker's task. Between moving the old file
    /// aside and renaming the upload into place, that left nothing under
    /// the name at all, with no word of where the old file had gone.
    #[tokio::test]
    async fn a_cancelled_upload_finishes_replacing_the_file() {
        let faults = Faults {
            refuse_rnto_onto_existing: true,
            slow_rnto: Some(std::time::Duration::from_millis(150)),
            ..Faults::default()
        };
        let (local, store, _connects, log, mut transport) =
            replacing_up_bin("cancel-replace", faults).await;
        let aside = crate::transport::remote_aside_path("/up.bin");

        let upload = tokio::spawn(async move { transport.upload(&local, "/up.bin", None).await });
        // The server has the rename that moves the old file aside, and has
        // not answered it yet.
        let moving_aside = format!("RNTO {aside}");
        with_timeout(
            async {
                while !log.lock().await.contains(&moving_aside) {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            },
            "the old file to be moved aside",
        )
        .await;
        upload.abort();
        assert!(upload.await.unwrap_err().is_cancelled());

        with_timeout(
            async {
                loop {
                    {
                        let files = store.lock().await;
                        if files.get("/up.bin").map(Vec::as_slice) == Some(&b"new"[..])
                            && !files.contains_key(&aside)
                        {
                            break;
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            },
            "the replace to run to its end",
        )
        .await;
    }

    /// A cancelled upload's destination is free at once, but its replace
    /// carries on over its own connection. The same file queued again used
    /// to store its partial over the one that replace was about to rename,
    /// and the two sequences of renames ran into each other: here the
    /// first then found the second's upload in its place and couldn't put
    /// the old file back, so it stayed aside.
    #[tokio::test]
    async fn an_upload_requeued_after_a_cancel_waits_for_the_replace_still_running() {
        let faults = Faults {
            refuse_rnto_onto_existing: true,
            slow_rnto: Some(std::time::Duration::from_millis(150)),
            ..Faults::default()
        };
        let (local, store, _connects, log, mut first) =
            replacing_up_bin("requeue-replace", faults).await;
        let mut second = FtpTransport::connect(&first.session().clone(), Some("pw"))
            .await
            .unwrap();
        let again = local.with_file_name("again.bin");
        std::fs::write(&again, b"newer").unwrap();
        let aside = crate::transport::remote_aside_path("/up.bin");

        let upload = tokio::spawn(async move { first.upload(&local, "/up.bin", None).await });
        let moving_aside = format!("RNTO {aside}");
        with_timeout(
            async {
                while !log.lock().await.contains(&moving_aside) {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            },
            "the old file to be moved aside",
        )
        .await;
        upload.abort();
        assert!(upload.await.unwrap_err().is_cancelled());

        with_timeout(second.upload(&again, "/up.bin", None), "the second upload")
            .await
            .unwrap();

        let files = store.lock().await;
        assert_eq!(files.get("/up.bin").map(Vec::as_slice), Some(&b"newer"[..]));
        let left: Vec<&String> = files.keys().filter(|k| k.contains(".blink-")).collect();
        assert!(left.is_empty(), "both replaces ran to their end: {left:?}");
    }

    /// The wait has the deadline every command has. Past it the upload
    /// fails before it has stored anything over the partial the replace is
    /// using.
    #[tokio::test]
    async fn an_upload_gives_up_on_a_replace_that_never_ends() {
        let (local, _store, _connects, log, mut transport) =
            replacing_up_bin("replace-never-ends", Faults::default()).await;
        let origin = crate::transport::origin_of(transport.session());
        let _replacing = crate::transport::REPLACES.enter(&origin, "/up.bin");

        super::OP_TIMEOUT.set(std::time::Duration::from_millis(300));
        let uploaded = with_timeout(transport.upload(&local, "/up.bin", None), "upload").await;
        let direct = with_timeout(
            transport.upload_direct(&local, "/up.bin", None),
            "direct upload",
        )
        .await;
        super::OP_TIMEOUT.set(super::FTP_OP_TIMEOUT);

        for err in [uploaded, direct].map(|r| r.expect_err("the file is still being replaced")) {
            assert!(err.to_string().contains("still being replaced"), "{err}");
        }
        let issued = log.lock().await.clone();
        assert!(
            !issued.iter().any(|c| c.starts_with("STOR")),
            "nothing is stored: {issued:?}"
        );
    }

    /// The aside name is the same every time. One left behind (by a lost
    /// connection, or a DELE that failed) refused the move aside, so on a
    /// server whose RNTO won't overwrite that file could never be replaced
    /// again, and the error didn't say what was in the way.
    #[tokio::test]
    async fn a_leftover_aside_file_doesnt_stop_a_file_being_replaced() {
        let faults = Faults {
            refuse_rnto_onto_existing: true,
            ..Faults::default()
        };
        let (local, store, _connects, _log, mut transport) =
            replacing_up_bin("aside-leftover", faults).await;
        let aside = crate::transport::remote_aside_path("/up.bin");
        store.lock().await.insert(aside.clone(), b"older".to_vec());

        with_timeout(transport.upload(&local, "/up.bin", None), "upload")
            .await
            .unwrap();

        let files = store.lock().await;
        assert_eq!(files.get("/up.bin").map(Vec::as_slice), Some(&b"new"[..]));
        assert!(!files.contains_key(&aside), "nothing is left aside");
    }

    /// Where it can't be cleared, the error says which file is in the way:
    /// the name is one the user has never seen.
    #[tokio::test]
    async fn a_leftover_aside_file_that_cant_be_removed_is_named() {
        let faults = Faults {
            refuse_rnto_onto_existing: true,
            refuse_dele: true,
            ..Faults::default()
        };
        let (local, store, connects, _log, mut transport) =
            replacing_up_bin("aside-leftover-stuck", faults).await;
        let aside = crate::transport::remote_aside_path("/up.bin");
        store.lock().await.insert(aside.clone(), b"older".to_vec());

        let err = with_timeout(transport.upload(&local, "/up.bin", None), "upload")
            .await
            .expect_err("the aside name is taken");

        assert!(err.to_string().contains(&aside), "{err}");
        {
            let files = store.lock().await;
            assert_eq!(files.get("/up.bin").map(Vec::as_slice), Some(&b"old"[..]));
            assert_eq!(files.get(&aside).map(Vec::as_slice), Some(&b"older"[..]));
        }
        transport.list("/").await.unwrap();
        assert_eq!(
            connects.load(Ordering::SeqCst),
            1,
            "every command was answered, so the connection is kept"
        );
    }

    /// A DELE of the leftover that gets no answer leaves the connection a
    /// reply behind: nothing more is sent on it, least of all a rename.
    #[tokio::test]
    async fn nothing_follows_an_unanswered_delete_of_a_leftover_aside_file() {
        let faults = Faults {
            refuse_rnto_onto_existing: true,
            stall_dele: true,
            ..Faults::default()
        };
        let (local, store, _connects, log, mut transport) =
            replacing_up_bin("aside-leftover-stall", faults).await;
        let aside = crate::transport::remote_aside_path("/up.bin");
        store.lock().await.insert(aside.clone(), b"older".to_vec());

        super::OP_TIMEOUT.set(std::time::Duration::from_millis(300));
        let uploaded = with_timeout(transport.upload(&local, "/up.bin", None), "upload").await;
        super::OP_TIMEOUT.set(super::FTP_OP_TIMEOUT);

        let err = uploaded.expect_err("the leftover could not be cleared");
        assert!(
            matches!(err, crate::error::BlinkError::Disconnected(_)),
            "{err:?}"
        );
        let issued = log.lock().await.clone();
        let dele = issued.iter().position(|c| c.starts_with("DELE")).unwrap();
        assert_eq!(
            issued.len(),
            dele + 1,
            "nothing follows the DELE: {issued:?}"
        );
        assert_eq!(
            store.lock().await.get("/up.bin").map(Vec::as_slice),
            Some(&b"old"[..])
        );
    }

    /// The leftover is cleared only when the listing shows the file it was
    /// a copy of is there. Where the listing can't be read, what is aside
    /// may be the only copy.
    #[tokio::test]
    async fn a_leftover_aside_file_is_kept_when_the_listing_cant_show_the_file() {
        let faults = Faults {
            refuse_rnto_onto_existing: true,
            deny_list: true,
            ..Faults::default()
        };
        let (local, store, _connects, log, mut transport) =
            replacing_up_bin("aside-leftover-unlisted", faults).await;
        let aside = crate::transport::remote_aside_path("/up.bin");
        store.lock().await.insert(aside.clone(), b"older".to_vec());

        with_timeout(transport.upload(&local, "/up.bin", None), "upload")
            .await
            .expect_err("the rename is refused");

        let issued = log.lock().await.clone();
        assert!(
            !issued.iter().any(|c| c.starts_with("DELE")),
            "nothing is deleted on a guess: {issued:?}"
        );
        let files = store.lock().await;
        assert_eq!(files.get("/up.bin").map(Vec::as_slice), Some(&b"old"[..]));
        assert_eq!(files.get(&aside).map(Vec::as_slice), Some(&b"older"[..]));
    }

    /// A listing was read whole into memory whatever its size, so a server
    /// could send one without end. Past the limit it fails, and as with an
    /// oversized preview the connection is still good afterwards.
    #[tokio::test]
    async fn a_listing_past_the_size_limit_fails_and_the_connection_survives() {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        let faults = Faults {
            unending_list_line: Some(1024 * 1024),
            ..Faults::default()
        };
        let (port, connects, log) = start_server(Arc::clone(&store), faults).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();

        super::LISTING_LIMIT.set(64 * 1024);
        let err = with_timeout(transport.list("/"), "list")
            .await
            .expect_err("the listing is over the limit");
        super::LISTING_LIMIT.set(super::MAX_LISTING_BYTES);

        assert!(
            matches!(err, crate::error::BlinkError::Transport(_)),
            "{err:?}"
        );
        assert!(err.to_string().contains("listing is larger than"), "{err}");
        let issued = log.lock().await.clone();
        assert_eq!(
            issued.iter().filter(|c| c.starts_with("LIST")).count(),
            1,
            "an oversized listing is not asked for again: {issued:?}"
        );
        // Answered in step, on the same connection.
        let missing = transport.delete_file("/nope").await.unwrap_err();
        assert!(
            matches!(missing, crate::error::BlinkError::NotFound(_)),
            "{missing:?}"
        );
        assert_eq!(connects.load(Ordering::SeqCst), 1);
    }

    /// The deadline used to cover the whole listing, so a large folder
    /// over a slow link failed however steadily it arrived. Now only
    /// silence counts, as for a preview: this one takes three times the
    /// (shortened) deadline.
    #[tokio::test]
    async fn a_slow_listing_that_keeps_arriving_succeeds() {
        super::OP_TIMEOUT.set(std::time::Duration::from_millis(400));
        let store = wide_store(100).await;
        let faults = Faults {
            trickle_list: Some((512, std::time::Duration::from_millis(100))),
            ..Faults::default()
        };
        let (port, _c, _log) = start_server(Arc::clone(&store), faults).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();

        let started = std::time::Instant::now();
        let listing = with_timeout(transport.list("/wide"), "slow listing")
            .await
            .expect("steady data must not time out");
        super::OP_TIMEOUT.set(super::FTP_OP_TIMEOUT);

        assert_eq!(listing.entries.len(), 100);
        assert!(
            started.elapsed() > std::time::Duration::from_millis(1000),
            "the listing really did outlast the deadline",
        );
    }

    async fn downloading_ten_bytes(tag: &str, faults: Faults) -> (Arc<AtomicUsize>, FtpTransport) {
        let store: Store = Arc::new(Mutex::new(HashMap::new()));
        store
            .lock()
            .await
            .insert("/f.bin".to_string(), b"0123456789".to_vec());
        let (port, connects, _log) = start_server(Arc::clone(&store), faults).await;
        let mut transport = FtpTransport::connect(&test_session(port), Some("pw"))
            .await
            .unwrap();
        let dir = tempdir_for_test(tag);
        let local = dir.join("f.bin");

        let downloaded = transport.download("/f.bin", &local, None).await;

        downloaded.expect("a size or time the server won't give is just unknown");
        assert_eq!(std::fs::read(&local).unwrap(), b"0123456789");
        let _ = std::fs::remove_dir_all(&dir);
        (connects, transport)
    }

    /// A `213` whose text isn't a number was read to its end like any
    /// other reply, so nothing is out of step. It used to count as a lost
    /// connection, and the file could not be downloaded from that server.
    #[tokio::test]
    async fn a_size_reply_without_a_number_leaves_the_size_unknown() {
        let faults = Faults {
            garbled_size: true,
            ..Faults::default()
        };
        let (connects, mut transport) = downloading_ten_bytes("garbled-size", faults).await;

        transport.list("/").await.unwrap();
        assert_eq!(connects.load(Ordering::SeqCst), 1, "and no reconnect");
    }

    #[tokio::test]
    async fn an_mdtm_reply_without_a_time_leaves_the_time_unknown() {
        let faults = Faults {
            garbled_mdtm: true,
            ..Faults::default()
        };
        downloading_ten_bytes("garbled-mdtm", faults).await;
    }

    /// `227 Entering Passive Mode (h1,h2,h3,h4,p1,p2)` -> port.
    fn parse_pasv_port(line: &str) -> u16 {
        let inner = line
            .split_once('(')
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(inner, _)| inner)
            .expect("PASV reply should carry a tuple");
        let parts: Vec<u16> = inner
            .split(',')
            .map(|p| p.trim().parse().unwrap())
            .collect();
        parts[4] * 256 + parts[5]
    }
}
