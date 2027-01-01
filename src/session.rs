//! Saved sessions: one `.ini` file per session in [`paths::sessions_dir`].
//!
//! ```ini
//! [session]
//! name = production
//! protocol = sftp
//! host = prod.example.com
//! port = 22
//! username = user
//! remote_dir = /var/www/html
//! local_dir = /home/me/dl/prod
//!
//! [auth]
//! ; password | key | agent
//! method = key
//! ; must be absolute: `~` is not expanded here
//! key_path = /home/me/.ssh/id_ed25519
//!
//! [transfer]
//! ; overrides the global setting
//! parallel_downloads = 4
//! ; FTP and FTPS only: auto | rename | direct (see `UploadMode`)
//! upload_mode = auto
//!
//! [appearance]
//! ; overrides the global setting
//! theme = tokyo-night
//!
//! [tls]
//! ; FTPS only: trust the certificate pinned below, whoever signed it
//! accept_invalid_certs = true
//! ; its SHA-256, written when the first connect accepts it
//! cert_sha256 = <64 hex digits>
//! ```
//!
//! Comments go on lines of their own: a `;` after a value is read as part
//! of the value.
//!
//! Passwords are NEVER persisted; they are prompted at connect time and held
//! only in memory.

use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use ini::Ini;

use crate::config;
use crate::error::{BlinkError, Result};
use crate::paths;

/// Maximum session file size accepted on load (64 KiB).
const MAX_SESSION_BYTES: u64 = 64 * 1024;

const EMPTY_HOST: &str = "session.host must not be empty";

/// What a port that can't be used is told.
const PORT_RANGE: &str = "session.port must be a number from 1 to 65535";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Protocol {
    Sftp,
    Scp,
    Ftp,
    Ftps,
}

impl Protocol {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Sftp => "sftp",
            Self::Scp => "scp",
            Self::Ftp => "ftp",
            Self::Ftps => "ftps",
        }
    }

    /// Whether this protocol carries credentials and file data over an
    /// unencrypted socket.
    ///
    /// The one place that fact is stated. The connect warning and the session
    /// selector's colouring both read it, so neither re-derives it — two
    /// sites disagreeing about the same security property is how
    /// `list`/`delete_dir` ended up in the backlog.
    ///
    /// FTPS is *explicit* TLS (RFC 4217): the control connection starts in
    /// the clear and is upgraded by `AUTH TLS` before any credential is sent,
    /// so it does not belong here.
    pub fn is_cleartext(&self) -> bool {
        matches!(self, Self::Ftp)
    }

    pub fn default_port(&self) -> u16 {
        match self {
            Self::Sftp | Self::Scp => 22,
            // FTPS defaults to 21, not the 990 you might expect: blink speaks
            // *explicit* FTPS (RFC 4217 `AUTH TLS` on a plaintext control
            // connection), which servers offer on the standard FTP port. Port
            // 990 is implicit FTPS, where TLS starts before any FTP command —
            // a mode blink does not implement, so defaulting to it made every
            // portless `ftps://` session hang until the connect timeout.
            Self::Ftp | Self::Ftps => 21,
        }
    }
}

impl FromStr for Protocol {
    type Err = BlinkError;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "sftp" => Ok(Self::Sftp),
            "scp" => Ok(Self::Scp),
            "ftp" => Ok(Self::Ftp),
            "ftps" => Ok(Self::Ftps),
            _ => Err(BlinkError::config(
                "protocol must be one of: sftp, scp, ftp, ftps",
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthMethod {
    /// Password is prompted at connect time and not stored.
    Password,
    /// SSH key on disk (only meaningful for sftp/scp).
    Key { path: PathBuf },
    /// Use ssh-agent (only meaningful for sftp/scp).
    Agent,
}

impl AuthMethod {
    pub fn label(&self) -> String {
        match self {
            Self::Password => "password".to_string(),
            Self::Key { path } => format!("key: {}", path.display()),
            Self::Agent => "ssh-agent".to_string(),
        }
    }
}

/// Result of enumerating the sessions directory: the sessions that loaded,
/// plus a `"<file>: <reason>"` line for each one that didn't.
#[derive(Debug, Clone)]
pub struct SessionListing {
    pub sessions: Vec<Session>,
    /// Files present in the sessions dir that failed to load. Non-empty
    /// means the user has a session on disk they cannot see in the UI.
    pub skipped: Vec<String>,
}

/// How an FTP or FTPS upload puts its file in place. `[transfer]
/// upload_mode` in a session file; SFTP and SCP always rename.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadMode {
    /// Store into a `.blink-part` partial and rename it onto the final name
    /// once complete, so an interrupted upload never leaves a truncated file
    /// under the real name.
    Rename,
    /// Store straight to the final name: for folders that take uploads but
    /// refuse renames (and deletes), as anonymous "incoming" folders often
    /// do. An interrupted upload leaves a truncated file there.
    Direct,
    /// Test the folder uploaded into first, with a small probe file stored,
    /// renamed and removed, and use `Direct` where the rename is refused,
    /// `Rename` elsewhere. Its subfolders are taken to behave the same.
    Auto,
}

impl UploadMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rename => "rename",
            Self::Direct => "direct",
            Self::Auto => "auto",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "rename" => Some(Self::Rename),
            "direct" => Some(Self::Direct),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Session {
    pub name: String,
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub remote_dir: String,
    pub local_dir: Option<PathBuf>,
    pub auth: AuthMethod,
    /// Per-session override of the global `parallel_downloads` setting.
    pub parallel_downloads: Option<u8>,
    /// Per-session theme override.
    pub theme: Option<String>,
    /// Skip TLS chain-of-trust validation when this is true.
    ///
    /// Consulted only by the FTPS transport; SFTP/SCP use the known-hosts
    /// file for host-key trust and do not use this flag. Defaults to false;
    /// the user has to opt in per session.
    ///
    /// When this is enabled, the certificate itself is the identity: blink
    /// asks the user to trust its SHA-256 on the first connect and pins it
    /// in [`Session::cert_sha256`], so future connections must present the
    /// same cert. The handshake signature is still verified, so the server
    /// must hold the cert's key; the CA chain and the names in the cert are
    /// not checked.
    pub accept_invalid_certs: bool,

    /// Pinned leaf-certificate SHA-256, hex-encoded (lowercase).
    ///
    /// Populated automatically on the first successful FTPS connect with
    /// [`Session::accept_invalid_certs`] enabled. Subsequent connects to the same
    /// session require this exact certificate; if the server's cert hash
    /// differs, the connection is rejected.
    ///
    /// Has no effect when [`Session::accept_invalid_certs`] is false (normal CA
    /// verification is used instead).
    pub cert_sha256: Option<String>,

    /// `[transfer] upload_mode`, when the file sets it. See
    /// [`Session::upload_mode`] for what applies when it doesn't.
    pub upload_mode: Option<UploadMode>,

    /// The file this session was loaded from, when it has a name of the
    /// user's choosing rather than the one blink gives a session it
    /// creates (`sessions/production.ini`, say, perhaps a symlink into
    /// their dotfiles). Saves go back to that file, whatever the session
    /// is called by then. `None` for a session blink named or one not
    /// loaded from a file: its file follows its name. See [`Self::path`].
    ///
    /// In memory only, never written to the file.
    pub file: Option<PathBuf>,
}

impl Session {
    /// `user@host:port` for messages, an IPv6 host in brackets. Not
    /// sanitized: the log does that, and views use `views::session_target`.
    pub fn target(&self) -> String {
        let at = crate::transport::ftp_impl::host_port(&self.host, self.port);
        format!("{}@{at}", self.username)
    }

    /// How this session's uploads put their files in place: `rename` for
    /// SFTP and SCP whatever the file says, the file's `upload_mode` for
    /// FTP and FTPS, and without one, `auto` for an anonymous login, whose
    /// upload folders are the ones that refuse renames, `rename` otherwise.
    pub fn upload_mode(&self) -> UploadMode {
        if !matches!(self.protocol, Protocol::Ftp | Protocol::Ftps) {
            return UploadMode::Rename;
        }
        self.upload_mode.unwrap_or(if self.is_anonymous_ftp() {
            UploadMode::Auto
        } else {
            UploadMode::Rename
        })
    }

    /// An FTP or FTPS session with no username: blink logs in as
    /// `anonymous`, and no password is asked for or sent.
    pub fn is_anonymous_ftp(&self) -> bool {
        matches!(self.protocol, Protocol::Ftp | Protocol::Ftps) && self.username.is_empty()
    }

    /// Whether connecting asks for a password first: password auth,
    /// except an anonymous FTP login, which would ignore it.
    pub fn needs_password(&self) -> bool {
        matches!(self.auth, AuthMethod::Password) && !self.is_anonymous_ftp()
    }

    /// Build the on-disk filename for this session, sanitizing characters that
    /// are unsafe in filesystem paths.
    fn filename(&self) -> String {
        Self::name_to_filename(&self.name)
    }

    /// Map the session's logical name to its on-disk filename.
    ///
    /// Path-unsafe characters collapse to `_` for filesystem hygiene, so two
    /// distinct names ("my prod" and "my_prod") would otherwise produce
    /// identical sanitized stems and silently clobber each other on save.
    /// Append the first eight hex chars of `sha256(name)` to disambiguate;
    /// the suffix is derived from the raw name (no sanitisation), so it's
    /// stable per logical name across sanitisation collisions.
    ///
    /// See [`paths::hashed_file_name`]: the stem is cut to keep the name
    /// within the 255-byte limit, and control characters map to `_`.
    fn name_to_filename(name: &str) -> String {
        use sha2::{Digest, Sha256};
        paths::hashed_file_name(name, &Sha256::digest(name.as_bytes()).into(), ".ini")
    }

    /// Whether a file is already saved under `name`'s filename, whether or
    /// not it loads. A session file that fails to parse is only logged as
    /// unreadable and kept out of the list, so checking the list alone let a
    /// save under its name replace it without a word.
    pub fn file_exists(name: &str) -> bool {
        paths::sessions_dir()
            .map(|dir| dir.join(Self::name_to_filename(name)))
            .is_ok_and(|path| path.symlink_metadata().is_ok())
    }

    /// Filename written by older blink versions (sanitized stem only, no
    /// hash suffix). Kept around so [`Self::save`] can clean up the legacy file
    /// the first time a pre-existing session is re-saved.
    fn legacy_name_to_filename(name: &str) -> String {
        let safe: String = name
            .chars()
            .map(|c| match c {
                '\0' | '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | ' ' => '_',
                c => c,
            })
            .collect();
        format!("{safe}.ini")
    }

    /// Where this session is saved: the file it was loaded from when the
    /// user named that file ([`Self::file`]), `<name>-<8 hex>.ini` in the
    /// sessions folder otherwise.
    ///
    /// It was always the second. So `t` over a session in `production.ini`
    /// failed with "No such file"; any save of a session in `work.ini`
    /// wrote a second file beside it, leaving two sessions of one name; and
    /// a symlinked `production.ini` was replaced by a plain file.
    pub fn path(&self) -> Result<PathBuf> {
        match &self.file {
            Some(file) => Ok(file.clone()),
            None => Ok(paths::sessions_dir()?.join(self.filename())),
        }
    }

    /// Check that this session satisfies every invariant [`Self::load_from`]
    /// enforces, so a saved session can always be read back.
    ///
    /// `save` calls this before writing anything. Without it the writers and
    /// the reader disagreed about what a valid session is: the edit-session
    /// form applies no validation of its own, so typing a *relative* path
    /// into the Local dir field wrote a file that `load_from` then rejected.
    /// The save reported success, and on the next launch `list_all` skipped
    /// the file — the session vanished from the selector with its `.ini`
    /// still on disk and no way to reach it from the UI. Enforcing the
    /// invariant here rather than in each form means a new writer cannot
    /// reintroduce that.
    ///
    /// The rules are deliberately the loader's rules and no stricter, with
    /// one addition: fields that would corrupt the INI itself (newlines,
    /// nulls) are rejected everywhere. A value carrying a newline can never
    /// survive a load anyway — the parser ends the value at the line break —
    /// so nothing that currently round-trips is refused here.
    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            return Err(BlinkError::config("session.name must not be empty"));
        }
        if self.host.trim().is_empty() {
            return Err(BlinkError::config(EMPTY_HOST));
        }
        if self.port == 0 {
            return Err(BlinkError::config(PORT_RANGE));
        }
        validate_network_field("session.name", &self.name)?;
        validate_network_field("session.host", &self.host)?;
        validate_network_field("session.username", &self.username)?;
        validate_network_field("session.remote_dir", &self.remote_dir)?;
        for (field, value) in [
            ("name", self.name.as_str()),
            ("host", &self.host),
            ("username", &self.username),
            ("remote_dir", &self.remote_dir),
        ] {
            validate_ini_round_trip("session", field, value)?;
        }
        if let Some(local) = &self.local_dir {
            validate_ini_round_trip("session", "local_dir", &local.to_string_lossy())?;
        }
        if let AuthMethod::Key { path } = &self.auth {
            validate_ini_round_trip("auth", "key_path", &path.to_string_lossy())?;
        }

        if let Some(local) = &self.local_dir {
            let raw = local.to_string_lossy();
            if !local.is_absolute() && !raw.starts_with("~/") && raw != "~" {
                return Err(BlinkError::config(
                    "session.local_dir must be an absolute path or start with ~/",
                ));
            }
        }

        if let AuthMethod::Key { path } = &self.auth
            && !path.is_absolute()
        {
            return Err(BlinkError::config("auth.key_path must be an absolute path"));
        }

        // Out of range here would reach `TransferManager::new` as the
        // session's concurrency cap. The manager clamps defensively, but a
        // value blink writes itself should already be in range. Slightly
        // stricter than the loader, which corrects rather than rejects —
        // safe in that direction, because a corrected value always lands
        // inside the range this accepts.
        if let Some(n) = self.parallel_downloads
            && !(1..=config::MAX_PARALLEL).contains(&n)
        {
            return Err(BlinkError::config(format!(
                "transfer.parallel_downloads must be between 1 and {}",
                config::MAX_PARALLEL
            )));
        }

        if let Some(theme) = &self.theme {
            config::validate_theme_name(theme)?;
            // A theme file may be named anything a file can be: `'90s.ini`
            // is a theme `t` cycles onto, and saved as is it opened a
            // quoted string that swallowed the lines after it.
            validate_ini_round_trip("appearance", "theme", theme)?;
        }

        if let Some(pin) = &self.cert_sha256
            && (pin.len() != 64 || !pin.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(BlinkError::config(
                "tls.cert_sha256 must be 64 hex characters",
            ));
        }

        Ok(())
    }

    /// Serialize and write the session file atomically. See [`paths::atomic_write`].
    ///
    /// Refuses to write a session that [`Self::validate`] rejects, so the
    /// file on disk is always one `load_from` can read back.
    pub fn save(&self) -> Result<()> {
        self.validate()?;

        let path = self.path()?;

        let mut ini = Ini::new();
        ini.with_section(Some("session"))
            .set("name", &self.name)
            .set("protocol", self.protocol.as_str())
            .set("host", &self.host)
            .set("port", self.port.to_string())
            .set("username", &self.username)
            .set("remote_dir", &self.remote_dir);
        if let Some(local) = &self.local_dir {
            ini.with_section(Some("session"))
                .set("local_dir", local.display().to_string());
        }

        {
            let mut auth = ini.with_section(Some("auth"));
            match &self.auth {
                AuthMethod::Password => {
                    auth.set("method", "password");
                }
                AuthMethod::Key { path } => {
                    auth.set("method", "key")
                        .set("key_path", path.display().to_string());
                }
                AuthMethod::Agent => {
                    auth.set("method", "agent");
                }
            }
        }

        if let Some(p) = self.parallel_downloads {
            ini.with_section(Some("transfer"))
                .set("parallel_downloads", p.to_string());
        }
        if let Some(mode) = self.upload_mode {
            ini.with_section(Some("transfer"))
                .set("upload_mode", mode.as_str());
        }
        if let Some(theme) = &self.theme {
            ini.with_section(Some("appearance")).set("theme", theme);
        }
        // Only persist a [tls] section when the user has opted in. Default
        // sessions don't get one, which keeps existing session files
        // unchanged on save.
        if self.accept_invalid_certs {
            let mut tls = ini.with_section(Some("tls"));
            tls.set("accept_invalid_certs", "true");
            if let Some(pin) = &self.cert_sha256 {
                tls.set("cert_sha256", pin);
            }
        }

        paths::atomic_write(&path, |f| ini.write_to(f))?;

        // Migration: older blink versions wrote at `<sanitized>.ini` with no
        // hash suffix. After a successful save under the new name, remove
        // the legacy file IF it exists AND it loads as a session with the
        // same logical name. We don't blow away an arbitrary file with the
        // same stem — only the one we previously wrote ourselves.
        //
        // Only for a file blink names. A save to a file of the user's own
        // moves nothing, so there is nothing of its to clean up, and the
        // file at the legacy name is then another of theirs.
        let legacy = paths::sessions_dir()?.join(Self::legacy_name_to_filename(&self.name));
        if self.file.is_none() && legacy != path && legacy.exists() {
            match Self::load_from(&legacy) {
                Ok(prev) if prev.name == self.name => {
                    if let Err(e) = fs::remove_file(&legacy) {
                        tracing::warn!(
                            path = %legacy.display(),
                            "could not remove legacy session file: {e}",
                        );
                    }
                }
                _ => {
                    // Either the legacy file doesn't parse as a session or
                    // its name field doesn't match — not ours, leave it.
                }
            }
        }

        Ok(())
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let raw = paths::read_capped(path, MAX_SESSION_BYTES, "session file")?;

        // A byte-order mark glues itself to the first header, as in
        // `config.rs`.
        let text = raw.strip_prefix('\u{FEFF}').unwrap_or(&raw);
        let ini = Ini::load_from_str(text)
            .map_err(|e| BlinkError::config(format!("{}: {e}", path.display())))?;

        let s = ini.section(Some("session")).ok_or_else(|| {
            BlinkError::config(format!("{}: missing [session] section", path.display()))
        })?;

        let name = s
            .get("name")
            .ok_or_else(|| BlinkError::config("missing session.name"))?
            .to_string();
        // Every field `save` checks, checked here too: rust-ini unescapes
        // `\r\n` and `\0` in values, so a file can carry them, and one that
        // loaded with them could never be saved again.
        validate_network_field("session.name", &name)?;
        // As `validate` refuses it: a session with no name loaded, showed
        // as a blank row, and could never be saved again.
        if name.trim().is_empty() {
            return Err(BlinkError::config("session.name must not be empty"));
        }
        let protocol: Protocol = s
            .get("protocol")
            .ok_or_else(|| BlinkError::config("missing session.protocol"))?
            .parse()?;

        let host = s
            .get("host")
            .ok_or_else(|| BlinkError::config("missing session.host"))?
            .to_string();
        validate_network_field("session.host", &host)?;
        // As `validate` refuses it: it loaded, and failed only at connect.
        if host.trim().is_empty() {
            return Err(BlinkError::config(EMPTY_HOST));
        }

        // A missing or empty port is the protocol's default. One that is
        // there and isn't a port is refused: falling back to the default
        // connected, and sent the password, somewhere the file doesn't name.
        let port: u16 = match s.get("port").map(str::trim).filter(|v| !v.is_empty()) {
            None => protocol.default_port(),
            Some(v) => v
                .parse()
                .ok()
                .filter(|p| *p != 0)
                .ok_or_else(|| BlinkError::config(PORT_RANGE))?,
        };

        let username = s.get("username").unwrap_or("").to_string();
        validate_network_field("session.username", &username)?;

        let remote_dir = s.get("remote_dir").unwrap_or("/").to_string();
        validate_network_field("session.remote_dir", &remote_dir)?;

        let local_dir = match s.get("local_dir") {
            Some(v) => {
                let p = PathBuf::from(v);
                // Accept absolute paths and `~/`-prefixed paths (expanded at
                // use time by resolve_local_dir). Reject relative paths that
                // would resolve against the unpredictable process CWD.
                if !p.is_absolute() && !v.starts_with("~/") && v != "~" {
                    return Err(BlinkError::config(
                        "session.local_dir must be an absolute path or start with ~/",
                    ));
                }
                Some(p)
            }
            None => None,
        };

        let auth = match ini.section(Some("auth")) {
            // Any case, as `protocol` is read.
            Some(a) => match a
                .get("method")
                .unwrap_or("password")
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "password" => AuthMethod::Password,
                "key" => {
                    let key_path = a.get("key_path").ok_or_else(|| {
                        BlinkError::config("auth.method=key but auth.key_path missing")
                    })?;
                    let p = PathBuf::from(key_path);
                    if !p.is_absolute() {
                        return Err(BlinkError::config("auth.key_path must be an absolute path"));
                    }
                    AuthMethod::Key { path: p }
                }
                "agent" => AuthMethod::Agent,
                _ => {
                    return Err(BlinkError::config(
                        "auth.method must be one of: password, key, agent",
                    ));
                }
            },
            None => AuthMethod::Password,
        };

        // Clamp rather than reject: an out-of-range value here is a tuning
        // knob, and refusing the file would make the whole session vanish
        // from the selector. Zero in particular used to reach the dispatcher
        // verbatim, where the `active >= parallelism` gate turned it into a
        // permanent stall. Mirrors how `Config::load_from` treats the global
        // setting of the same name.
        let parallel_downloads = ini
            .section(Some("transfer"))
            .and_then(|s| s.get("parallel_downloads"))
            // Parsed wider than the field it lands in: as a `u8`, anything
            // above 255 failed to parse and `.ok()` dropped it, so the
            // override silently did not apply and the global default was
            // used instead. Any integer now clamps into range.
            .and_then(|v| v.trim().parse::<u32>().ok())
            .map(|n| {
                let clamped = n.clamp(1, u32::from(config::MAX_PARALLEL)) as u8;
                if u32::from(clamped) != n {
                    tracing::warn!(
                        path = %path.display(),
                        requested = n,
                        used = clamped,
                        "session: parallel_downloads is out of range; clamped",
                    );
                }
                clamped
            });

        // Refused when unrecognised, not ignored: a misspelt `direct` would
        // otherwise quietly upload by rename (or the reverse), and the
        // refusal is reported where the session would have been listed.
        let upload_mode = match ini
            .section(Some("transfer"))
            .and_then(|s| s.get("upload_mode"))
        {
            Some(v) => Some(UploadMode::parse(v).ok_or_else(|| {
                BlinkError::config(format!(
                    "transfer.upload_mode must be auto, rename or direct, not `{}`",
                    crate::error::sanitize(v.to_string())
                ))
            })?),
            None => None,
        };

        let theme = match ini.section(Some("appearance")).and_then(|s| s.get("theme")) {
            Some(v) => {
                config::validate_theme_name(v)?;
                Some(v.to_string())
            }
            None => None,
        };

        let tls_section = ini.section(Some("tls"));
        // A value that is neither yes nor no is refused, as `config.ini`'s
        // are: read as `false`, a typo silently turned chain validation
        // back on, and the connect then failed on a certificate error that
        // didn't say why.
        let accept_invalid_certs = tls_section
            .and_then(|s| s.get("accept_invalid_certs"))
            .map(|v| config::parse_bool("tls.accept_invalid_certs", v))
            .transpose()?
            .unwrap_or(false);
        let cert_sha256 = tls_section
            .and_then(|s| s.get("cert_sha256"))
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(|v| {
                // Reject anything but 64 hex digits, in either case. Be
                // strict — garbage characters would slip through the
                // verifier's case-insensitive compare. Normalize to lowercase.
                let lower = v.to_ascii_lowercase();
                if lower.len() == 64 && lower.bytes().all(|b| b.is_ascii_hexdigit()) {
                    Ok(lower)
                } else {
                    Err(BlinkError::config(
                        "tls.cert_sha256 must be 64 hex characters",
                    ))
                }
            })
            .transpose()?;

        // Under any name but the one blink would give it, the file is the
        // user's, and the session stays in it. See `Session::file`.
        let named_by_blink = path
            .file_name()
            .is_some_and(|f| f.to_str() == Some(Self::name_to_filename(&name).as_str()));
        let file = (!named_by_blink).then(|| path.to_path_buf());

        Ok(Self {
            name,
            protocol,
            host,
            port,
            username,
            remote_dir,
            local_dir,
            auth,
            parallel_downloads,
            theme,
            accept_invalid_certs,
            cert_sha256,
            upload_mode,
            file,
        })
    }

    /// List all saved sessions, sorted by name. Files that fail to load are
    /// skipped rather than aborting the listing; use [`Self::list_all_detailed`]
    /// when the caller can tell the user about them.
    #[cfg(test)]
    pub fn list_all() -> Result<Vec<Self>> {
        Ok(Self::list_all_detailed()?.sessions)
    }

    /// List all saved sessions, sorted by name, with the files that were
    /// skipped because they failed to load.
    ///
    /// A skipped file is invisible to the user — the session simply isn't in
    /// the selector — and the `tracing::warn` this used to emit goes nowhere
    /// unless `BLINK_LOG_FILE` is set, because `init_tracing` sends logs to a
    /// sink otherwise. Handing the reasons back lets the TUI and the CLI say
    /// which file was dropped and why, instead of leaving the user to wonder
    /// where their session went.
    ///
    /// Only reads: a sessions folder that doesn't exist yet is an empty
    /// listing, and isn't created.
    pub fn list_all_detailed() -> Result<SessionListing> {
        let dir = paths::lookup("sessions")?;
        let mut sessions = Vec::new();
        let mut skipped = Vec::new();
        let read = match fs::read_dir(&dir) {
            Ok(read) => read,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(SessionListing { sessions, skipped });
            }
            Err(e) => return Err(e.into()),
        };
        for entry in read {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("ini") {
                continue;
            }
            match Self::load_from(&path) {
                Ok(s) => sessions.push(s),
                Err(e) => {
                    tracing::warn!(?path, "skipping bad session: {e}");
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    skipped.push(format!("{name}: {e}"));
                }
            }
        }
        sessions.sort_by(|a, b| a.name.cmp(&b.name));
        skipped.sort();
        Ok(SessionListing { sessions, skipped })
    }

    pub fn delete(name: &str) -> Result<()> {
        let dir = paths::sessions_dir()?;

        // Fast path: try the expected filename directly. This is O(1) for the
        // common case where the name maps uniquely to its sanitized filename.
        let candidate = dir.join(Self::name_to_filename(name));
        if let Ok(s) = Self::load_from(&candidate)
            && s.name == name
        {
            fs::remove_file(&candidate)?;
            return Ok(());
        }

        // Fallback scan: needed when two distinct names produce the same
        // sanitized filename (e.g. "my session" and "my_session").
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path == candidate {
                continue; // already tried above
            }
            if path.extension().and_then(|s| s.to_str()) != Some("ini") {
                continue;
            }
            if let Ok(s) = Self::load_from(&path)
                && s.name == name
            {
                fs::remove_file(&path)?;
                return Ok(());
            }
        }
        Err(BlinkError::session_not_found(name))
    }

    /// Build an ad-hoc session from a URL like `sftp://user@host:22/remote`.
    ///
    /// - protocol is required (`sftp` / `scp` / `ftp` / `ftps`)
    /// - user is optional (defaults to empty)
    /// - port is optional (defaults to the protocol's standard port)
    /// - path is optional (defaults to `/`)
    ///
    /// Auth defaults to [`AuthMethod::Password`] — the password is prompted at
    /// connect time. The session is not persisted; call [`Self::save`] to do that.
    pub fn from_url(url: &str) -> Result<Self> {
        // Reported as a bad URL, not a "config error": nothing here came
        // from a file. The checks shared with `validate` build `Config`
        // errors, so they're relabelled too.
        Self::parse_url(url).map_err(|e| match e {
            BlinkError::Config(msg) => BlinkError::InvalidUrl(msg),
            other => other,
        })
    }

    fn parse_url(url: &str) -> Result<Self> {
        let s = url.trim();
        if s.is_empty() {
            return Err(BlinkError::config("empty URL"));
        }

        let (proto_str, rest) = s
            .split_once("://")
            .ok_or_else(|| BlinkError::config("missing `://` (try sftp://user@host)"))?;
        let protocol: Protocol = proto_str.parse()?;

        // Split off the path (everything from the first '/') so the authority
        // portion contains only `[user@]host[:port]`. Decode the path here so
        // names like `path%20with%20spaces` survive into the remote_dir.
        let (authority, remote_dir) = match rest.find('/') {
            Some(i) => (&rest[..i], percent_decode(&rest[i..], "remote path")?),
            None => (rest, "/".to_string()),
        };

        // Split at the last `@`: a host cannot contain one, so everything
        // before it is the user, and email-address usernames — common on FTP
        // hosting — stay whole. `%40` also works, decoded below.
        let (username, hostport) = match authority.rsplit_once('@') {
            Some((u, h)) => (u.to_string(), h),
            None => (String::new(), authority),
        };

        // RFC 3986 §3.2.1 deprecates `user:password@` userinfo: passwords in
        // URLs end up in shell history, process listings, and well-meaning
        // tooling that prints "what you typed" without redacting. Reject the
        // form outright and point the user at the interactive prompt.
        if username.contains(':') {
            return Err(BlinkError::config(
                "password in URL is not supported — drop the `:password` and \
                 you'll be prompted for it at connect time",
            ));
        }

        // Percent-decode the username AFTER the password check so the check
        // sees the raw colon (an encoded `%3A` would still be a password).
        let username = percent_decode(&username, "username")?;

        let (host, port) = if hostport.starts_with('[') {
            // Bracketed IPv6 literal: [::1] or [::1]:22
            let close = hostport.find(']').ok_or_else(|| {
                BlinkError::config(
                    "unclosed '[' in host — IPv6 addresses must use [::1]:port notation",
                )
            })?;
            let ip = &hostport[1..close];
            let after = &hostport[close + 1..];
            let port = if after.is_empty() {
                protocol.default_port()
            } else if let Some(port_str) = after.strip_prefix(':') {
                url_port(port_str, &protocol)?
            } else {
                return Err(BlinkError::config(format!(
                    "unexpected text after ']': {after}"
                )));
            };
            (ip.to_string(), port)
        } else {
            match hostport.rsplit_once(':') {
                Some((h, p)) => {
                    // A colon inside `h` means this is a bare IPv6 address,
                    // which is ambiguous without brackets — reject it clearly.
                    if h.contains(':') {
                        return Err(BlinkError::config(
                            "bare IPv6 addresses are not valid in URLs — use [::1]:port notation",
                        ));
                    }
                    (h.to_string(), url_port(p, &protocol)?)
                }
                None => (hostport.to_string(), protocol.default_port()),
            }
        };

        if host.is_empty() {
            return Err(BlinkError::config("missing host"));
        }

        validate_network_field("host", &host)?;
        validate_network_field("username", &username)?;
        // `remote_dir` is percent-decoded above, so `%0D%0A` in the URL
        // arrives here as a real CRLF. On FTP/FTPS that path is interpolated
        // straight into a newline-terminated control command, making the tail
        // a second command the server executes — with the user's credentials,
        // from nothing more than a `blink connect ftp://…` line they were
        // handed. `check_ftp_path` also refuses such a path at the FTP
        // boundary; `load_from` applies this same check to the field read
        // from a session file.
        validate_network_field("path", &remote_dir)?;

        Ok(Self {
            name: host.clone(),
            protocol,
            host,
            port,
            username,
            remote_dir,
            local_dir: None,
            auth: AuthMethod::Password,
            parallel_downloads: None,
            theme: None,
            accept_invalid_certs: false,
            cert_sha256: None,
            upload_mode: None,
            file: None,
        })
    }
}

/// The port in a URL, read as a session file reads `port`: empty is the
/// protocol's default, and 0 is refused, since nothing listens there and a
/// session holding it can't be saved.
fn url_port(raw: &str, protocol: &Protocol) -> Result<u16> {
    if raw.is_empty() {
        return Ok(protocol.default_port());
    }
    raw.parse::<u16>()
        .ok()
        .filter(|p| *p != 0)
        .ok_or_else(|| BlinkError::config(format!("bad port: {raw}")))
}

/// Decode `%xx` percent-escapes in a URL component into a UTF-8 string.
///
/// Rejects malformed escapes (`%`, `%X`, `%XY` where X/Y aren't hex) and
/// escapes that don't form valid UTF-8 — silently passing through invalid
/// bytes would let a malicious URL inject names that look different
/// rendered in the TUI than they do as bytes on the wire.
fn percent_decode(s: &str, field: &str) -> Result<String> {
    // Common case: no `%`. Skip the byte walk.
    if !s.contains('%') {
        return Ok(s.to_string());
    }
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        if i + 2 >= bytes.len() {
            return Err(BlinkError::config(format!(
                "incomplete percent-escape in {field}"
            )));
        }
        let hi = hex_digit(bytes[i + 1])
            .ok_or_else(|| BlinkError::config(format!("invalid percent-escape in {field}")))?;
        let lo = hex_digit(bytes[i + 2])
            .ok_or_else(|| BlinkError::config(format!("invalid percent-escape in {field}")))?;
        out.push((hi << 4) | lo);
        i += 3;
    }
    String::from_utf8(out).map_err(|_| {
        BlinkError::config(format!(
            "percent-escape decodes to invalid UTF-8 in {field}"
        ))
    })
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Validate a field that is passed to the network/transport layer.
///
/// Null bytes cause hostname truncation in C-based SSH libraries, potentially
/// causing blink to connect to a different host than displayed. Newlines and
/// carriage returns could inject extra lines into known_hosts or log output.
/// `field` is what the error calls it: `session.host` in a file, `host` in a
/// URL.
fn validate_network_field(field: &str, value: &str) -> Result<()> {
    if value.bytes().any(|b| matches!(b, b'\0' | b'\n' | b'\r')) {
        return Err(BlinkError::config(format!(
            "{field} must not contain null bytes or newlines"
        )));
    }
    Ok(())
}

/// Refuse a value the INI parser would read back as something else.
///
/// rust-ini reads a value that opens with `"` or `'` as a quoted string,
/// dropping the quotes, and trims whitespace from both ends of an unquoted
/// one. No escape policy of its writer covers either, so such a value saved
/// as is loads changed — and a changed `name` no longer matches the file it
/// was saved under, so deleting or renaming the session misses that file.
/// Refusing it is what keeps [`Session::validate`]'s promise that a saved
/// session reads back as written. Only `save` checks this: files written by
/// hand load as they always did.
///
/// Those two are named in the error because they are the ones people type.
/// Whatever else the writer and the parser disagree about is found by
/// asking them: a form feed is written as `\f` and a vertical tab as `\v`,
/// escapes the parser doesn't know, so they came back as the letters `f`
/// and `v` (`blink connect 'ftp://host/a%0Cb'`, then saving the session).
fn validate_ini_round_trip(section: &str, field: &str, value: &str) -> Result<()> {
    if value.starts_with(['"', '\'']) {
        return Err(BlinkError::config(format!(
            "{section}.{field} must not start with a quote"
        )));
    }
    if value.trim() != value {
        return Err(BlinkError::config(format!(
            "{section}.{field} must not start or end with whitespace"
        )));
    }
    if !survives_the_ini_file(value) {
        return Err(BlinkError::config(format!(
            "{section}.{field} holds a character the session file can't keep \
             (a form feed or vertical tab, say)"
        )));
    }
    Ok(())
}

/// Whether `value`, written as [`Session::save`] writes a value, is what
/// [`Session::load_from`] reads back.
fn survives_the_ini_file(value: &str) -> bool {
    let mut ini = Ini::new();
    ini.with_section(Some("s")).set("k", value);
    let mut written = Vec::new();
    if ini.write_to(&mut written).is_err() {
        return false;
    }
    std::str::from_utf8(&written)
        .ok()
        .and_then(|text| Ini::load_from_str(text).ok())
        .is_some_and(|back| back.get_from(Some("s"), "k") == Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both the connect warning and the selector's colouring branch on this,
    /// so a protocol landing on the wrong side of it either warns about an
    /// encrypted connection or stays silent about a cleartext one.
    #[test]
    fn only_plain_ftp_is_cleartext() {
        assert!(Protocol::Ftp.is_cleartext());
        assert!(!Protocol::Ftps.is_cleartext(), "FTPS upgrades via AUTH TLS");
        assert!(!Protocol::Sftp.is_cleartext());
        assert!(!Protocol::Scp.is_cleartext());
    }

    // validate_network_field
    #[test]
    fn network_field_clean_passes() {
        assert!(validate_network_field("host", "example.com").is_ok());
    }

    #[test]
    fn network_field_null_byte_rejected() {
        assert!(validate_network_field("host", "evil\0host").is_err());
    }

    #[test]
    fn network_field_newline_rejected() {
        assert!(validate_network_field("host", "host\ninjection").is_err());
    }

    #[test]
    fn network_field_carriage_return_rejected() {
        assert!(validate_network_field("username", "user\rname").is_err());
    }

    // from_url
    #[test]
    fn from_url_sftp_full() {
        let s = Session::from_url("sftp://bob@example.com:2222/var/www").unwrap();
        assert_eq!(s.protocol, Protocol::Sftp);
        assert_eq!(s.host, "example.com");
        assert_eq!(s.port, 2222);
        assert_eq!(s.username, "bob");
        assert_eq!(s.remote_dir, "/var/www");
    }

    #[test]
    fn from_url_default_port_sftp() {
        let s = Session::from_url("sftp://host.example.com").unwrap();
        assert_eq!(s.port, 22);
    }

    #[test]
    fn from_url_ftp_default_port() {
        let s = Session::from_url("ftp://files.example.com").unwrap();
        assert_eq!(s.port, 21);
        assert_eq!(s.protocol, Protocol::Ftp);
    }

    #[test]
    fn from_url_ftps_defaults_to_explicit_port() {
        // blink implements explicit FTPS (AUTH TLS), which lives on 21.
        // Defaulting to the implicit-FTPS port 990 would hang every
        // portless ftps:// session until the connect timeout.
        let s = Session::from_url("ftps://files.example.com").unwrap();
        assert_eq!(s.port, 21);
        assert_eq!(s.protocol, Protocol::Ftps);
    }

    #[test]
    fn ftps_default_port_is_not_implicit() {
        assert_eq!(Protocol::Ftps.default_port(), 21);
        assert_ne!(Protocol::Ftps.default_port(), 990);
    }

    /// Port 0 is refused here as a session file refuses it; connecting
    /// there would fail, and the save offer then refused the session.
    #[test]
    fn from_url_refuses_port_zero() {
        for url in ["sftp://host:0", "sftp://[::1]:0"] {
            let err = Session::from_url(url).unwrap_err();
            assert!(err.to_string().contains("bad port"), "{url}: {err}");
        }
    }

    /// An empty port is the protocol's default, as in a session file.
    #[test]
    fn from_url_empty_port_is_the_default() {
        for url in ["sftp://host:", "sftp://[::1]:"] {
            assert_eq!(Session::from_url(url).unwrap().port, 22, "{url}");
        }
    }

    #[test]
    fn from_url_explicit_port_still_honoured() {
        // A user with an implicit-mode server can still name 990 explicitly;
        // the default just no longer picks it for them.
        let s = Session::from_url("ftps://files.example.com:990").unwrap();
        assert_eq!(s.port, 990);
    }

    #[test]
    fn from_url_missing_scheme_errors() {
        assert!(Session::from_url("example.com").is_err());
    }

    #[test]
    fn from_url_unknown_protocol_errors() {
        assert!(Session::from_url("ssh://example.com").is_err());
    }

    #[test]
    fn from_url_empty_host_errors() {
        assert!(Session::from_url("sftp://").is_err());
    }

    #[test]
    fn from_url_ipv6_bracketed() {
        let s = Session::from_url("sftp://user@[::1]:2022/data").unwrap();
        assert_eq!(s.host, "::1");
        assert_eq!(s.port, 2022);
    }

    // Email-address usernames are common on FTP hosting. The host cannot
    // contain `@`, so everything before the last one is the user; splitting
    // at the first gave user `user` and host `example.com@files.host.net`.

    #[test]
    fn from_url_takes_the_last_at_as_the_host_separator() {
        let s = Session::from_url("ftp://user@example.com@files.host.net/").unwrap();
        assert_eq!(s.username, "user@example.com");
        assert_eq!(s.host, "files.host.net");
    }

    #[test]
    fn from_url_email_username_with_port_and_path() {
        let s = Session::from_url("ftps://me@corp.example@ftp.example.net:2121/in/box").unwrap();
        assert_eq!(s.username, "me@corp.example");
        assert_eq!(s.host, "ftp.example.net");
        assert_eq!(s.port, 2121);
        assert_eq!(s.remote_dir, "/in/box");
    }

    #[test]
    fn from_url_still_rejects_a_password_beside_an_email_username() {
        let err = Session::from_url("ftp://user@example.com:secret@files.host.net/").unwrap_err();
        assert!(err.to_string().contains("password"), "{err}");
    }

    #[test]
    fn from_url_bare_ipv6_errors() {
        assert!(Session::from_url("sftp://::1/data").is_err());
    }

    #[test]
    fn from_url_null_in_host_rejected() {
        assert!(Session::from_url("sftp://evil\x00host/").is_err());
    }

    /// An anonymous FTP login sends `anonymous@`, so asking for a password
    /// asked for one that was then ignored.
    #[test]
    fn only_a_login_that_uses_a_password_asks_for_one() {
        let needs = |url: &str| Session::from_url(url).unwrap().needs_password();
        assert!(!needs("ftp://files.example"));
        assert!(!needs("ftps://files.example"));
        assert!(needs("ftp://alice@files.example"));
        assert!(needs("ftps://alice@files.example"));
        assert!(needs("sftp://alice@files.example"));
        assert!(
            Session::from_url("ftp://files.example")
                .unwrap()
                .is_anonymous_ftp()
        );
    }

    /// Nothing in a URL comes from a file: a bad one said "config error".
    #[test]
    fn a_bad_url_is_called_a_bad_url() {
        for url in [
            "",
            "host-only",
            "sftp://u:pw@h",
            "sftp://u@h:0",
            "gopher://h",
        ] {
            let e = Session::from_url(url).unwrap_err().to_string();
            assert!(e.starts_with("invalid URL: "), "{url}: {e}");
        }
    }

    #[test]
    fn from_url_rejects_password_in_url() {
        let err = Session::from_url("sftp://alice:hunter2@host/").unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains("password") || msg.contains("prompt"),
            "error should explain password is not allowed: {msg}"
        );
    }

    #[test]
    fn from_url_percent_decodes_path() {
        let s = Session::from_url("sftp://host/var/www%20html").unwrap();
        assert_eq!(s.remote_dir, "/var/www html");
    }

    #[test]
    fn from_url_percent_decodes_username() {
        // Common case: encoded `@` so the literal `alice@corp` becomes the user
        // without splitting the authority twice.
        let s = Session::from_url("sftp://alice%40corp@host/").unwrap();
        assert_eq!(s.username, "alice@corp");
    }

    #[test]
    fn from_url_rejects_invalid_percent_escape() {
        assert!(Session::from_url("sftp://host/path%XYZ").is_err());
        assert!(Session::from_url("sftp://host/path%").is_err());
        assert!(Session::from_url("sftp://host/path%2").is_err());
    }

    #[test]
    fn from_url_rejects_percent_escape_to_invalid_utf8() {
        // 0xC3 0x28 is invalid UTF-8 (start of multi-byte but bad continuation).
        assert!(Session::from_url("sftp://host/%C3%28").is_err());
    }

    #[test]
    fn from_url_rejects_crlf_in_the_remote_path() {
        // `%0D%0A` decodes to a real CRLF, and an FTP control command is
        // newline-terminated: `LIST /pub\r\nDELE /important.txt` is two
        // commands, the second of the attacker's choosing. `from_url` used to
        // validate `host` and `username` but not `remote_dir`, and never
        // called `validate()`, so this URL produced a usable session.
        let err = Session::from_url("ftp://user@host/pub%0D%0ADELE%20%2Fimportant.txt")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("path"),
            "expected remote_dir to be refused, got: {err}"
        );
    }

    #[test]
    fn from_url_rejects_bare_lf_and_cr_in_the_remote_path() {
        // Either half alone is enough on a server that terminates on one.
        for bad in ["ftp://host/pub%0Aevil", "ftp://host/pub%0Devil"] {
            assert!(Session::from_url(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn an_empty_host_neither_loads_nor_saves() {
        let home = crate::paths::test_home();
        let path = home.path().join("x.ini");
        for host in ["", "   "] {
            std::fs::write(
                &path,
                format!("[session]\nname = x\nprotocol = sftp\nhost ={host}\n"),
            )
            .unwrap();
            let err = Session::load_from(&path).unwrap_err().to_string();
            assert!(err.contains("host must not be empty"), "{err}");

            let mut s = Session::from_url("sftp://me@h.example").unwrap();
            s.host = host.into();
            let err = s.validate().unwrap_err().to_string();
            assert!(err.contains("host must not be empty"), "{err}");
        }
    }

    #[test]
    fn from_url_rejects_nul_in_the_remote_path() {
        assert!(Session::from_url("ftp://host/pub%00evil").is_err());
    }

    #[test]
    fn from_url_agrees_with_validate_on_every_network_field() {
        // The bug was a divergence, not a missing check: `validate()` already
        // rejected this path, but `from_url` neither ran it nor mirrored it.
        // Anything `from_url` accepts must survive `validate()`, or the same
        // gap reopens the next time a field is added.
        let s = Session::from_url("sftp://bob@example.com:2222/var/www").unwrap();
        assert!(
            s.validate().is_ok(),
            "from_url built a session validate() rejects"
        );
    }

    #[test]
    fn from_url_encoded_colon_decodes_into_username() {
        // The password-in-URL check runs against the literal bytes before
        // percent-decoding. An encoded `%3A` makes it into the username
        // verbatim. Safe: the colon is just an ordinary character in the
        // SSH username field; the server treats the whole string as the
        // user identity and either accepts it or returns auth-failed.
        let s = Session::from_url("sftp://alice%3Aworld@host/").unwrap();
        assert_eq!(s.username, "alice:world");
    }

    #[test]
    fn name_to_filename_disambiguates_sanitised_collisions() {
        // "my prod" and "my_prod" sanitise to the same stem; the hash
        // suffix must distinguish them so two saves don't clobber each
        // other.
        let a = Session::name_to_filename("my prod");
        let b = Session::name_to_filename("my_prod");
        assert_ne!(a, b, "{a} vs {b}");
        assert!(a.starts_with("my_prod-"));
        assert!(b.starts_with("my_prod-"));
    }

    #[test]
    fn name_to_filename_stable_per_logical_name() {
        // Hash is derived from the raw name (pre-sanitisation), so the
        // SAME logical name always produces the SAME filename.
        let a = Session::name_to_filename("production");
        let b = Session::name_to_filename("production");
        assert_eq!(a, b);
    }

    #[test]
    fn name_to_filename_fits_any_name_within_the_limit() {
        for name in [
            "x".repeat(300),
            "é".repeat(200),
            format!("{}é", "a".repeat(241)),
        ] {
            let file = Session::name_to_filename(&name);
            assert!(
                file.len() <= paths::MAX_FILE_NAME_BYTES,
                "{} bytes",
                file.len()
            );
            assert!(file.ends_with(".ini"));
        }
        // Cut names stay apart: the hash covers the whole name.
        let a = format!("{}a", "x".repeat(300));
        let b = format!("{}b", "x".repeat(300));
        assert_ne!(Session::name_to_filename(&a), Session::name_to_filename(&b));
    }

    /// Kept off Windows so existing files kept their names; a newline or
    /// escape in a file name only causes trouble, so they map everywhere.
    #[test]
    fn name_to_filename_maps_control_characters_everywhere() {
        let file = Session::name_to_filename("a\tb\nc\u{1b}d\u{7f}e\u{85}f");
        assert!(file.starts_with("a_b_c_d_e_f-"), "{file:?}");
    }

    #[test]
    fn a_session_with_a_long_name_saves_and_loads() {
        let _home = paths::test_home();
        let mut s = valid();
        s.name = "n".repeat(400);
        s.save().unwrap();
        let loaded = Session::list_all().unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, s.name);
    }

    // -- validate ----------------------------------------------------------
    //
    // `save` calls this, so anything rejected here can never reach disk and
    // become a session that `load_from` refuses to read back.

    fn valid() -> Session {
        Session {
            name: "prod".into(),
            protocol: Protocol::Sftp,
            host: "prod.example.com".into(),
            port: 22,
            username: "me".into(),
            remote_dir: "/var/www".into(),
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

    #[test]
    fn validate_accepts_a_plain_session() {
        assert!(valid().validate().is_ok());
    }

    #[test]
    fn validate_rejects_relative_local_dir() {
        // The regression this exists for: the edit-session form applies no
        // validation, so typing a relative path here used to save fine and
        // then make the session unloadable — it silently vanished from the
        // selector on the next launch.
        for bad in ["downloads", "./dl", "../shared"] {
            let mut s = valid();
            s.local_dir = Some(PathBuf::from(bad));
            let err = s.validate().unwrap_err().to_string();
            assert!(
                err.contains("local_dir"),
                "expected {bad:?} to be refused, got: {err}"
            );
        }
    }

    #[test]
    fn validate_accepts_absolute_and_tilde_local_dir() {
        for ok in ["/home/me/dl", "~/dl", "~"] {
            let mut s = valid();
            s.local_dir = Some(PathBuf::from(ok));
            assert!(s.validate().is_ok(), "{ok} should be accepted");
        }
    }

    #[test]
    fn validate_rejects_relative_key_path() {
        let mut s = valid();
        s.auth = AuthMethod::Key {
            path: PathBuf::from("id_ed25519"),
        };
        assert!(s.validate().is_err());
    }

    #[test]
    fn validate_rejects_empty_name() {
        let mut s = valid();
        s.name = "   ".into();
        assert!(s.validate().is_err());
    }

    #[test]
    fn validate_rejects_ini_breaking_fields() {
        // A newline ends the value when the INI is parsed back, so a field
        // carrying one can never round-trip.
        for mutate in [
            (|s: &mut Session| s.host = "a\nb".into()) as fn(&mut Session),
            |s: &mut Session| s.username = "a\nb".into(),
            |s: &mut Session| s.remote_dir = "/a\nb".into(),
            |s: &mut Session| s.name = "a\nb".into(),
        ] {
            let mut s = valid();
            mutate(&mut s);
            assert!(s.validate().is_err(), "newline field must be refused");
        }
    }

    // -- parallel_downloads bounds -----------------------------------------
    //
    // `parallel_downloads = 0` in a session file used to reach
    // `TransferManager::new` verbatim and livelock the dispatcher. The
    // manager now clamps, but the session layer should not be producing
    // out-of-range values in the first place: `validate` refuses to write
    // one, and `load_from` corrects one already on disk rather than making
    // the whole session unloadable over a tuning knob.

    #[test]
    fn validate_rejects_out_of_range_parallel_downloads() {
        for bad in [0, MAX_PARALLEL_FOR_TEST + 1] {
            let mut s = valid();
            s.parallel_downloads = Some(bad);
            let err = s.validate().unwrap_err().to_string();
            assert!(
                err.contains("parallel_downloads"),
                "expected {bad} to be refused, got: {err}"
            );
        }
    }

    #[test]
    fn validate_accepts_in_range_parallel_downloads() {
        for ok in [1, 2, MAX_PARALLEL_FOR_TEST] {
            let mut s = valid();
            s.parallel_downloads = Some(ok);
            assert!(s.validate().is_ok(), "{ok} should be accepted");
        }
    }

    /// The INI parser reads a value that opens with a quote as a quoted
    /// string, and trims whitespace at either end, so such values came back
    /// changed: a session named `"prod"` loaded as `prod`, whose file name no
    /// longer matched, so deleting or renaming it missed the real file.
    /// Every value `validate` accepts must load back exactly as saved; the
    /// rest must be refused before anything is written.
    #[test]
    fn every_value_validate_accepts_loads_back_as_saved() {
        type Set = fn(&mut Session, &str);
        let fields: [(&str, Set); 7] = [
            ("name", |s, v| s.name = v.into()),
            ("host", |s, v| s.host = v.into()),
            ("username", |s, v| s.username = v.into()),
            ("remote_dir", |s, v| s.remote_dir = format!("/srv/{v}")),
            ("local_dir", |s, v| {
                s.local_dir = Some(format!("/home/me/{v}").into())
            }),
            ("key_path", |s, v| {
                s.auth = AuthMethod::Key {
                    path: format!("/home/me/{v}").into(),
                }
            }),
            ("theme", |s, v| s.theme = Some(v.into())),
        ];
        let values = [
            "plain",
            "\"quoted\"",
            "'single'",
            "\"open",
            "a\"b",
            " lead",
            "trail ",
            "\ttab",
            "semi;colon",
            "#hash",
            "back\\slash",
            "it's",
            // Written as `\f` and `\v`, which read back as the letters.
            "form\x0cfeed",
            "vertical\x0btab",
            "bell\x07",
            "escape\x1b[0m",
            "delete\x7f",
        ];
        let mut refused = 0;
        for (field, set) in fields {
            for value in values {
                let _home = crate::paths::test_home();
                let mut s = valid();
                // `remote_dir` and the paths carry the value after a prefix,
                // so the leading cases are covered by `name` and friends.
                set(&mut s, value);
                if s.validate().is_err() {
                    refused += 1;
                    assert!(
                        s.save().is_err(),
                        "{field} = {value:?}: save must refuse too"
                    );
                    continue;
                }
                s.save()
                    .unwrap_or_else(|e| panic!("{field} = {value:?}: save failed: {e}"));
                let back = Session::load_from(&s.path().unwrap())
                    .unwrap_or_else(|e| panic!("{field} = {value:?}: load failed: {e}"));
                assert_eq!(
                    (
                        &back.name,
                        &back.host,
                        &back.username,
                        &back.remote_dir,
                        &back.local_dir,
                        &back.theme
                    ),
                    (
                        &s.name,
                        &s.host,
                        &s.username,
                        &s.remote_dir,
                        &s.local_dir,
                        &s.theme
                    ),
                    "{field} = {value:?}",
                );
                assert_eq!(
                    format!("{:?}", back.auth),
                    format!("{:?}", s.auth),
                    "{field} = {value:?}"
                );
            }
        }
        assert!(refused > 0, "the quoted and padded cases must be refused");
    }

    /// Pins compare case-insensitively and load normalized to lowercase, so
    /// uppercase is valid; the message used to say it was not.
    #[test]
    fn a_pin_may_be_uppercase_and_the_message_says_so() {
        let mut s = valid();
        s.accept_invalid_certs = true;
        s.cert_sha256 = Some("AB".repeat(32));
        assert!(s.validate().is_ok());
        s.cert_sha256 = Some("zz".repeat(32));
        let err = s.validate().unwrap_err().to_string();
        assert!(err.contains("64 hex characters"), "{err}");
        assert!(!err.contains("lowercase"), "{err}");
    }

    #[test]
    fn a_name_in_quotes_is_refused_with_the_reason() {
        let mut s = valid();
        s.name = "\"prod\"".into();
        let err = s.validate().unwrap_err().to_string();
        assert!(
            err.contains("session.name") && err.contains("quote"),
            "{err}"
        );
    }

    /// `theme='90s` opens a quoted string: the file stopped loading, or
    /// the quote closed further down and took the lines between with it.
    #[test]
    fn a_theme_whose_name_starts_with_a_quote_is_not_written_to_a_session() {
        let _home = crate::paths::test_home();
        let mut s = valid();
        s.save().unwrap();
        let before = fs::read_to_string(s.path().unwrap()).unwrap();

        s.theme = Some("'90s".into());
        let err = s.save().unwrap_err().to_string();

        assert!(
            err.contains("appearance.theme") && err.contains("quote"),
            "{err}"
        );
        assert_eq!(fs::read_to_string(s.path().unwrap()).unwrap(), before);
    }

    const MAX_PARALLEL_FOR_TEST: u8 = crate::config::MAX_PARALLEL;

    /// Write `body` as a session file and load it back.
    fn load_written(tag: &str, body: &str) -> Result<Session> {
        let dir = std::env::temp_dir().join(format!("blink-session-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.ini");
        std::fs::write(&path, body).unwrap();
        let loaded = Session::load_from(&path);
        let _ = std::fs::remove_dir_all(&dir);
        loaded
    }

    // --- upload_mode ---

    /// An anonymous FTP login probes; a named one renames, as before;
    /// SFTP and SCP always rename, whatever the file says.
    #[test]
    fn the_upload_mode_follows_the_protocol_and_the_login() {
        let mode = |url: &str, set: Option<UploadMode>| {
            let mut s = Session::from_url(url).unwrap();
            s.upload_mode = set;
            s.upload_mode()
        };
        assert_eq!(mode("ftp://h.example", None), UploadMode::Auto);
        assert_eq!(mode("ftps://h.example", None), UploadMode::Auto);
        assert_eq!(mode("ftp://me@h.example", None), UploadMode::Rename);
        assert_eq!(
            mode("ftp://me@h.example", Some(UploadMode::Direct)),
            UploadMode::Direct
        );
        assert_eq!(
            mode("ftp://h.example", Some(UploadMode::Rename)),
            UploadMode::Rename
        );
        assert_eq!(
            mode("sftp://me@h.example", Some(UploadMode::Direct)),
            UploadMode::Rename
        );
    }

    #[test]
    fn upload_mode_is_saved_and_loaded() {
        let _home = crate::paths::test_home();
        for mode in [UploadMode::Auto, UploadMode::Rename, UploadMode::Direct] {
            let mut s = Session::from_url("ftp://me@h.example").unwrap();
            s.name = "m".into();
            s.upload_mode = Some(mode);
            s.save().unwrap();
            let back = Session::load_from(&s.path().unwrap()).unwrap();
            assert_eq!(back.upload_mode, Some(mode));
        }
        let mut s = Session::from_url("ftp://me@h.example").unwrap();
        s.name = "unset".into();
        s.save().unwrap();
        let text = std::fs::read_to_string(s.path().unwrap()).unwrap();
        assert!(
            !text.contains("upload_mode"),
            "only written when set: {text}"
        );
    }

    /// A misspelt mode refuses the file, with the reason, rather than
    /// quietly uploading the other way.
    #[test]
    fn an_unknown_upload_mode_refuses_the_file() {
        let err = load_written(
            "bad-upload-mode",
            "[session]\nname = s\nprotocol = ftp\nhost = h\nport = 21\nusername = \n\
             remote_dir = /\n[transfer]\nupload_mode = drect\n",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("upload_mode must be auto, rename or direct"),
            "{err}"
        );
        assert!(err.contains("drect"), "{err}");
    }

    // --- delete ---

    fn saved(url: &str, name: &str) -> Session {
        let mut s = Session::from_url(url).unwrap();
        s.name = name.to_string();
        s.save().unwrap();
        s
    }

    #[test]
    fn deleting_a_session_removes_its_file_and_no_other() {
        let _home = paths::test_home();
        let a = saved("sftp://me@a.example", "a");
        let b = saved("sftp://me@b.example", "b");

        Session::delete("a").unwrap();

        assert!(!a.path().unwrap().exists());
        assert!(b.path().unwrap().exists());
        let names: Vec<_> = Session::list_all()
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["b"]);
    }

    #[test]
    fn deleting_a_session_that_isnt_saved_says_so() {
        let _home = paths::test_home();
        saved("sftp://me@a.example", "a");

        let err = Session::delete("missing").unwrap_err();

        assert!(matches!(err, BlinkError::SessionNotFound(_)), "{err}");
        assert_eq!(Session::list_all().unwrap().len(), 1);
    }

    /// Names that map to one file-name stem are told apart by what the
    /// files say, not by where they are.
    #[test]
    fn deleting_one_of_two_sessions_with_alike_names_takes_the_right_one() {
        let _home = paths::test_home();
        saved("sftp://me@a.example", "my prod");
        saved("sftp://me@b.example", "my_prod");

        Session::delete("my prod").unwrap();

        let left = Session::list_all().unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].name, "my_prod");
    }

    /// A file the user named themselves holds a session all the same.
    #[test]
    fn deleting_finds_a_session_under_a_file_name_blink_didnt_choose() {
        let _home = paths::test_home();
        let hand_named = paths::sessions_dir().unwrap().join("work.ini");
        std::fs::write(
            &hand_named,
            "[session]\nname = office\nprotocol = sftp\nhost = h\n",
        )
        .unwrap();

        Session::delete("office").unwrap();

        assert!(!hand_named.exists());
    }

    // --- files the user named ---
    //
    // The README documents `sessions/<name>.ini`, and the listing reads any
    // `*.ini`. Every save went to `<name>-<hash>.ini` all the same.

    /// A session file under a name blink didn't choose, and the one
    /// session listed from it.
    fn hand_named(file: &str, body: &str) -> (PathBuf, Session) {
        let path = paths::sessions_dir().unwrap().join(file);
        std::fs::write(&path, body).unwrap();
        let mut listed = Session::list_all().unwrap();
        assert_eq!(listed.len(), 1);
        (path, listed.remove(0))
    }

    const OFFICE: &str = "[session]\nname = office\nprotocol = ftps\nhost = h\n";

    fn session_files() -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(paths::sessions_dir().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// `work.ini` holding `name = office` got an `office-<hash>.ini` beside
    /// it on any save: two sessions called office, and the certificate pin
    /// accepted for one of them written only to the other.
    #[test]
    fn a_session_in_a_file_the_user_named_is_saved_back_to_that_file() {
        let _home = paths::test_home();
        let (path, mut s) = hand_named("work.ini", OFFICE);

        s.accept_invalid_certs = true;
        s.cert_sha256 = Some("ab".repeat(32));
        s.save().unwrap();

        assert_eq!(s.path().unwrap(), path);
        assert_eq!(session_files(), ["work.ini"]);
        let back = Session::load_from(&path).unwrap();
        assert_eq!(back.cert_sha256, Some("ab".repeat(32)));
    }

    /// `production.ini` holding `name = production` is also the name blink
    /// gave files before it added the hash. It is the user's now: saved in
    /// place, not moved to the hashed name.
    #[test]
    fn a_file_named_after_its_session_without_a_hash_is_saved_in_place() {
        let _home = paths::test_home();
        let (path, mut s) = hand_named(
            "production.ini",
            "[session]\nname = production\nprotocol = sftp\nhost = h\n",
        );

        s.port = 2222;
        s.save().unwrap();

        assert_eq!(session_files(), ["production.ini"]);
        assert_eq!(Session::load_from(&path).unwrap().port, 2222);
    }

    /// The README promises a symlinked session file is written through; a
    /// hand-named one was left alone and a plain file written beside it,
    /// or (named after its session) removed.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_file_the_user_named_is_written_through() {
        let home = paths::test_home();
        let real = home.path().join("dotfiles-production.ini");
        std::fs::write(
            &real,
            "[session]\nname = production\nprotocol = sftp\nhost = h\n",
        )
        .unwrap();
        let link = paths::sessions_dir().unwrap().join("production.ini");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut s = Session::list_all().unwrap().remove(0);

        s.port = 2222;
        s.save().unwrap();

        assert_eq!(session_files(), ["production.ini"]);
        assert!(link.symlink_metadata().unwrap().is_symlink());
        assert_eq!(Session::load_from(&real).unwrap().port, 2222);
    }

    /// Its file is the user's, so a new name for the session is a new
    /// `name =` in it: nothing is left behind under the old one.
    #[test]
    fn renaming_a_session_in_a_file_the_user_named_keeps_the_file() {
        let _home = paths::test_home();
        let (path, mut s) = hand_named("work.ini", OFFICE);

        s.name = "home".into();
        s.save().unwrap();

        assert_eq!(session_files(), ["work.ini"]);
        assert_eq!(Session::load_from(&path).unwrap().name, "home");
        assert_eq!(Session::list_all().unwrap()[0].path().unwrap(), path);
    }

    /// A file blink named still follows the session's name.
    #[test]
    fn a_session_in_a_file_blink_named_is_saved_under_its_new_name() {
        let _home = paths::test_home();
        saved("sftp://me@a.example", "a");
        let mut s = Session::list_all().unwrap().remove(0);
        let old = s.path().unwrap();

        s.name = "b".into();
        s.save().unwrap();

        let new = paths::sessions_dir()
            .unwrap()
            .join(Session::name_to_filename("b"));
        assert_eq!(s.path().unwrap(), new);
        assert!(new.exists());
        assert!(old.exists(), "removing the old file is the renamer's job");
    }

    /// The pre-hash file of the same name is removed when a session blink
    /// names is saved, as before, and never on a save to the user's file:
    /// `work.ini` and `office.ini` may both hold an `office`.
    #[test]
    fn saving_removes_a_pre_hash_file_only_for_a_file_blink_names() {
        let _home = paths::test_home();
        let dir = paths::sessions_dir().unwrap();
        std::fs::write(dir.join("office.ini"), OFFICE).unwrap();
        std::fs::write(dir.join("work.ini"), OFFICE).unwrap();
        let mut listed = Session::list_all().unwrap();
        let work = listed
            .iter()
            .position(|s| s.file.as_deref() == Some(&*dir.join("work.ini")))
            .unwrap();

        listed.remove(work).save().unwrap();
        assert_eq!(session_files(), ["office.ini", "work.ini"]);

        let mut fresh = Session::from_url("ftps://h").unwrap();
        fresh.name = "office".into();
        fresh.save().unwrap();
        let hashed = Session::name_to_filename("office");
        let mut expected = vec![hashed, "work.ini".to_string()];
        expected.sort();
        assert_eq!(session_files(), expected);
    }

    /// The file is named after the session; one holding another session
    /// under that name is not the one asked for.
    #[test]
    fn deleting_leaves_a_file_that_holds_another_session() {
        let _home = paths::test_home();
        let squatter = paths::sessions_dir()
            .unwrap()
            .join(Session::name_to_filename("a"));
        std::fs::write(
            &squatter,
            "[session]\nname = other\nprotocol = sftp\nhost = h\n",
        )
        .unwrap();

        assert!(Session::delete("a").is_err());

        assert!(squatter.exists());
    }

    /// A port that isn't a number used to fall back to the protocol's
    /// default, so `port = 2222x` connected to 22 without a word, and the
    /// password prompt went to another service than the file names.
    #[test]
    fn a_port_that_is_not_a_number_is_refused() {
        let body = "[session]\nname = s\nprotocol = sftp\nhost = h\nport = 2222x\n";
        let err = load_written("badport", body).unwrap_err();
        assert!(err.to_string().contains("port"), "{err}");
    }

    #[test]
    fn a_port_out_of_range_is_refused() {
        for port in ["0", "65536", "-1"] {
            let body = format!("[session]\nname = s\nprotocol = sftp\nhost = h\nport = {port}\n");
            assert!(load_written("rangeport", &body).is_err(), "port {port}");
        }
    }

    #[test]
    fn a_missing_or_empty_port_is_the_protocols_default() {
        for line in ["", "port =\n"] {
            let body = format!("[session]\nname = s\nprotocol = ftps\nhost = h\n{line}");
            assert_eq!(load_written("noport", &body).unwrap().port, 21, "{line:?}");
        }
    }

    #[test]
    fn a_session_with_port_zero_is_not_saved() {
        let mut s = Session::from_url("sftp://me@host").unwrap();
        s.port = 0;
        assert!(s.validate().is_err());
    }

    // `load_from` checked `host` and `username` for NUL, CR and LF, but not
    // `name` or `remote_dir`, which `save` refuses too. rust-ini turns an
    // escaped `\r\n` in a value into the real characters, so a file could
    // load with one — and then fail to save again.

    fn session_with(field: &str, value: &str) -> String {
        let mut fields = [
            ("name", "t".to_string()),
            ("protocol", "sftp".to_string()),
            ("host", "h".to_string()),
            ("username", "u".to_string()),
            ("remote_dir", "/srv".to_string()),
        ];
        for (k, v) in fields.iter_mut() {
            if *k == field {
                *v = value.to_string();
            }
        }
        let body: String = fields.iter().map(|(k, v)| format!("{k} = {v}\n")).collect();
        format!("[session]\n{body}")
    }

    #[test]
    fn an_escaped_newline_really_reaches_the_value() {
        // The premise of the two tests below: without it they would pass
        // for the wrong reason.
        let ini = ini::Ini::load_from_str("[s]\nk = a\\r\\nb\n").unwrap();
        assert_eq!(ini.section(Some("s")).unwrap().get("k"), Some("a\r\nb"));
    }

    #[test]
    fn load_rejects_a_newline_in_remote_dir() {
        let err = load_written("crlf-dir", &session_with("remote_dir", "/x\\r\\nDELE /y"))
            .expect_err("a remote_dir with CR/LF must not load");
        assert!(err.to_string().contains("remote_dir"), "{err}");
    }

    #[test]
    fn load_rejects_a_newline_in_the_name() {
        let err = load_written("crlf-name", &session_with("name", "a\\nb"))
            .expect_err("a name with a newline must not load");
        assert!(err.to_string().contains("name"), "{err}");
    }

    #[test]
    fn load_accepts_an_ordinary_session() {
        let s = load_written("plain", &session_with("remote_dir", "/srv/www")).unwrap();
        assert_eq!(s.remote_dir, "/srv/www");
    }

    /// The README's session example, copied as is, must load. See the same
    /// test for `config.ini`: inline `; notes` are read as part of values.
    #[test]
    fn the_readme_session_example_loads() {
        let body =
            crate::config::tests::readme_ini_block("### `sessions/<name>.ini` — per session");
        let s = load_written("readme", &body).expect("the documented example must load");
        assert_eq!(s.protocol, Protocol::Sftp);
        assert_eq!(s.port, 22);
    }

    /// A minimal session file carrying one `[transfer] parallel_downloads`
    /// value, loaded back.
    fn parallel_from(tag: &str, value: &str) -> Option<u8> {
        let body = format!(
            "[session]\nname = t\nprotocol = sftp\nhost = h\nusername = u\n\
             \n[transfer]\nparallel_downloads = {value}\n"
        );
        load_written(tag, &body)
            .expect("the session itself is valid")
            .parallel_downloads
    }

    #[test]
    fn an_override_above_the_maximum_is_clamped_to_it() {
        assert_eq!(parallel_from("high", "50"), Some(MAX_PARALLEL_FOR_TEST));
    }

    #[test]
    fn an_override_too_large_for_a_byte_is_clamped_rather_than_dropped() {
        // A `u8` parse failed here and `.ok()` swallowed it, so the override
        // silently did not apply and the global default was used instead —
        // with nothing to distinguish that from never setting it.
        assert_eq!(parallel_from("huge", "300"), Some(MAX_PARALLEL_FOR_TEST));
    }

    #[test]
    fn a_zero_override_is_clamped_up_to_one() {
        assert_eq!(parallel_from("zero", "0"), Some(1));
    }

    #[test]
    fn an_override_that_is_not_a_number_leaves_the_global_setting_in_place() {
        assert_eq!(parallel_from("word", "banana"), None);
    }

    const MINIMAL: &str = "[session]\nname = t\nprotocol = sftp\nhost = h\nusername = u\n";

    /// `validate` refuses a blank name, so one that loaded could never be
    /// saved again.
    #[test]
    fn a_blank_name_is_refused_on_load() {
        let err = load_written(
            "blank-name",
            "[session]\nname =   \nprotocol = sftp\nhost = h\n",
        )
        .unwrap_err();
        assert!(err.to_string().contains("session.name"), "{err}");
    }

    /// `protocol` was read in any case and `auth.method` only in lowercase.
    #[test]
    fn the_auth_method_is_read_in_any_case() {
        let s = load_written("auth-case", &format!("{MINIMAL}\n[auth]\nmethod = Agent\n")).unwrap();
        assert_eq!(s.auth, AuthMethod::Agent);
    }

    /// An unrecognised value read as `false`, turning certificate checks
    /// back on without a word.
    /// Renaming over a dotfiles symlink replaced it with a plain file.
    #[cfg(unix)]
    #[test]
    fn saving_writes_through_a_symlink() {
        let home = crate::paths::test_home();
        let mut s = Session::from_url("sftp://me@h.example").unwrap();
        s.save().unwrap();
        let path = s.path().unwrap();
        let real = home.path().join("dotfiles-session.ini");
        fs::rename(&path, &real).unwrap();
        std::os::unix::fs::symlink(&real, &path).unwrap();

        s.port = 2222;
        s.save().unwrap();

        assert!(path.symlink_metadata().unwrap().is_symlink());
        assert_eq!(Session::load_from(&real).unwrap().port, 2222);
    }

    /// `blink connect` has no session file, so no `session.` field to name.
    #[test]
    fn a_url_with_a_line_break_is_refused_in_the_urls_terms() {
        let err = Session::from_url("ftp://h.example/a%0d%0aDELE%20b")
            .unwrap_err()
            .to_string();
        assert!(err.contains("newlines"), "{err}");
        assert!(err.contains("path"), "{err}");
        assert!(!err.contains("session."), "{err}");
    }

    #[test]
    fn a_byte_order_mark_is_skipped() {
        let home = crate::paths::test_home();
        let path = home.path().join("bom.ini");
        fs::write(&path, format!("\u{FEFF}{MINIMAL}")).unwrap();
        Session::load_from(&path).unwrap();
    }

    #[test]
    fn accept_invalid_certs_must_be_yes_or_no() {
        let load = |v: &str| {
            load_written(
                "aic",
                &format!("{MINIMAL}\n[tls]\naccept_invalid_certs = {v}\n"),
            )
        };
        assert!(load("yes").unwrap().accept_invalid_certs);
        assert!(!load("off").unwrap().accept_invalid_certs);
        let err = load("ture").unwrap_err();
        assert!(err.to_string().contains("accept_invalid_certs"), "{err}");
    }

    #[test]
    fn load_clamps_zero_parallel_downloads_to_one() {
        // Zero is the value that livelocked the dispatcher. The session must
        // still load — losing a saved session over this would be worse than
        // the setting being quietly corrected — but it must not load as zero.
        let s = load_written(
            "pd-zero",
            &format!("{MINIMAL}\n[transfer]\nparallel_downloads = 0\n"),
        )
        .expect("session must still load");
        assert_eq!(s.parallel_downloads, Some(1));
    }

    #[test]
    fn load_clamps_parallel_downloads_above_the_maximum() {
        let s = load_written(
            "pd-huge",
            &format!("{MINIMAL}\n[transfer]\nparallel_downloads = 200\n"),
        )
        .expect("session must still load");
        assert_eq!(s.parallel_downloads, Some(MAX_PARALLEL_FOR_TEST));
    }

    #[test]
    fn load_keeps_in_range_parallel_downloads() {
        let s = load_written(
            "pd-ok",
            &format!("{MINIMAL}\n[transfer]\nparallel_downloads = 4\n"),
        )
        .expect("session must load");
        assert_eq!(s.parallel_downloads, Some(4));
    }

    /// Whatever `load_from` produces must satisfy `validate`, or a session
    /// read from disk could not be written back.
    #[test]
    fn loaded_parallel_downloads_always_validates() {
        for raw in ["0", "1", "4", "10", "200"] {
            let s = load_written(
                &format!("pd-rt-{raw}"),
                &format!("{MINIMAL}\n[transfer]\nparallel_downloads = {raw}\n"),
            )
            .expect("session must load");
            assert!(
                s.validate().is_ok(),
                "loaded parallel_downloads={raw:?} -> {:?} must validate",
                s.parallel_downloads,
            );
        }
    }

    #[test]
    fn validate_rejects_bad_cert_pin() {
        let mut s = valid();
        s.cert_sha256 = Some("nothex".into());
        assert!(s.validate().is_err());
    }

    #[test]
    fn validate_rejects_traversing_theme_name() {
        let mut s = valid();
        s.theme = Some("../../etc/passwd".into());
        assert!(s.validate().is_err());
    }

    /// Everything `validate` accepts must survive a round-trip through the
    /// INI writer and `load_from`. This is the invariant the two sides were
    /// disagreeing about; assert it directly rather than per-field.
    #[test]
    fn validated_sessions_round_trip_through_the_loader() {
        let mut s = valid();
        s.local_dir = Some(PathBuf::from("/home/me/dl"));
        s.remote_dir = "/var/www/html".into();
        s.parallel_downloads = Some(4);
        s.theme = Some("tokyo-night".into());
        s.validate().expect("fixture must be valid");

        // Serialise exactly as `save` does, then read it back.
        let mut ini = Ini::new();
        ini.with_section(Some("session"))
            .set("name", &s.name)
            .set("protocol", s.protocol.as_str())
            .set("host", &s.host)
            .set("port", s.port.to_string())
            .set("username", &s.username)
            .set("remote_dir", &s.remote_dir)
            .set(
                "local_dir",
                s.local_dir.as_ref().unwrap().display().to_string(),
            );
        ini.with_section(Some("auth")).set("method", "password");
        ini.with_section(Some("transfer"))
            .set("parallel_downloads", "4");
        ini.with_section(Some("appearance"))
            .set("theme", "tokyo-night");

        let mut buf: Vec<u8> = Vec::new();
        ini.write_to(&mut buf).unwrap();
        let raw = String::from_utf8(buf).unwrap();

        let dir = std::env::temp_dir().join(format!("blink-session-rt-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rt.ini");
        std::fs::write(&path, raw).unwrap();

        let loaded = Session::load_from(&path).expect("validated session must load");
        assert_eq!(loaded.name, s.name);
        assert_eq!(loaded.host, s.host);
        assert_eq!(loaded.remote_dir, s.remote_dir);
        assert_eq!(loaded.local_dir, s.local_dir);
        assert_eq!(loaded.parallel_downloads, Some(4));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
