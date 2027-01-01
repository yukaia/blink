//! FTP transport via `suppaftp::AsyncFtpStream` (tokio backend).
//!
//! Connecting and logging in are shared with FTPS: see
//! [`ftp_impl::open_control`] and [`ftp_impl::log_in`].

use suppaftp::tokio::AsyncFtpStream;
use zeroize::Zeroizing;

use crate::error::Result;
use crate::session::Session;

use super::ftp_impl;

pub struct FtpTransport {
    /// `None` once a call has kept the connection for itself. See
    /// `delegate_ftp_transport!`.
    stream: Option<AsyncFtpStream>,
    /// What [`Self::reopen`] connects with. See `delegate_ftp_transport!`.
    session: Session,
    password: Option<Zeroizing<String>>,
    /// Set while a call is in flight and after one ends in `Disconnected`;
    /// the next call reconnects first. See `delegate_ftp_transport!`.
    broken: bool,
}

impl FtpTransport {
    pub async fn connect(session: &Session, password: Option<&str>) -> Result<Self> {
        Ok(Self {
            stream: Some(Self::open(session, password).await?),
            session: session.clone(),
            password: password.map(|p| Zeroizing::new(p.to_string())),
            broken: false,
        })
    }

    /// The session this connects with, for a test that needs a second
    /// connection to the same server.
    #[cfg(test)]
    pub(super) fn session(&self) -> &Session {
        &self.session
    }

    /// Replace the stream with a fresh connection and login.
    async fn reopen(&mut self) -> Result<()> {
        let password = self.password.as_ref().map(|p| p.as_str());
        self.stream = Some(Self::open(&self.session, password).await?);
        Ok(())
    }

    async fn open(session: &Session, password: Option<&str>) -> Result<AsyncFtpStream> {
        let mut stream: AsyncFtpStream = ftp_impl::open_control(session, "ftp").await?;
        ftp_impl::log_in(&mut stream, session, password, "ftp").await?;
        Ok(stream)
    }
}

ftp_impl::delegate_ftp_transport!(FtpTransport, Ftp);
