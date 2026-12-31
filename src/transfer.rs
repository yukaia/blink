//! Parallel transfer manager.
//!
//! Owns a queue of pending transfers and exposes the slot count for the UI to
//! render. The [`dispatcher`] submodule pulls pending jobs and runs them
//! against the [`crate::transport`] layer.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

pub mod dispatcher;
pub use dispatcher::Dispatcher;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    Download,
    Upload,
    /// Create a remote directory. Used as a planned step within a recursive
    /// upload, ahead of the file transfers that land inside it.
    CreateDir,
}

#[derive(Debug, Clone)]
pub struct TransferJob {
    pub id: u64,
    pub direction: Direction,
    pub remote_path: String,
    pub local_path: PathBuf,
    pub bytes_total: u64,
    pub bytes_done: u64,
    /// Most recent transfer rate sample. Updated by the dispatcher's progress
    /// forwarder on a ~250ms cadence; the strip in the main view reads this
    /// directly from [`TransferManager::snapshot`].
    pub bytes_per_sec: u64,
    pub state: TransferState,
    /// Identifier shared by every job that came out of the same walk (one
    /// `Ctrl-D` / `Ctrl-U` of a directory). `None` for ad-hoc single-file
    /// enqueues. Used by the Transfers pane's "cancel whole batch" gesture.
    pub batch_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferState {
    Pending,
    Active,
    Complete,
    Failed(String),
    Cancelled,
}

impl TransferState {
    /// Whether the job has ended, however it did.
    fn is_final(&self) -> bool {
        matches!(self, Self::Complete | Self::Failed(_) | Self::Cancelled)
    }
}

/// What happened to the queue. A job's events carry the job as it was at
/// that moment, so a handler never has to ask the manager for it: the
/// manager drops old finished jobs (see [`RETAINED_JOBS`]), and an
/// interface that fell behind would find nothing there.
#[derive(Debug, Clone)]
pub enum TransferEvent {
    Started(TransferJob),
    /// Progress signal: a transfer made forward progress.
    /// The UI reads actual byte counts from [`TransferManager::listed_jobs`].
    Progress,
    Complete(TransferJob),
    Failed {
        job: TransferJob,
        error: String,
    },
    /// The user cancelled the job, running or queued. Its own event, not a
    /// `Failed` with a "cancelled" reason: a cancel is told apart by kind,
    /// not by matching an error string any transport error could share,
    /// and it isn't reported as a failure.
    Cancelled(TransferJob),
    Paused,
    Resumed,
}

/// Upper bound on the number of pending (not-yet-started) jobs the queue
/// will accept. Prevents a malicious server directory listing from causing
/// unbounded memory growth via recursive download planning.
///
/// Also consulted by the TUI walkers (`walk_remote` / `walk_local`) so the
/// out-of-memory check fires *before* the full plan is materialised, not
/// after.
pub(crate) const MAX_QUEUED_JOBS: usize = 100_000;

/// Finished jobs the manager keeps once it holds more than this many jobs.
/// They are dropped oldest first. Keeping every job ever queued grew memory
/// for the life of the session — a few hundred bytes a job, so tens of MB
/// per [`MAX_QUEUED_JOBS`] batch. A job's events are handled well before
/// this many newer jobs could finish, so nothing still asks about one gone.
const RETAINED_JOBS: usize = 4096;

/// Pending jobs [`TransferManager::take_next_pending`] looks past when the
/// ones ahead are waiting for a folder to be made. Bounds the scan, which
/// runs under the lock the renderer takes every frame. The first pending job
/// never waits on anything behind it, so a full window of waiting jobs only
/// lowers parallelism until a mkdir finishes; it never stalls the queue.
const CLAIM_LOOKAHEAD: usize = 256;

/// `path` as a key for [`Inner::unfinished_dirs`]: without a trailing
/// slash, and the root as `/`.
fn dir_key(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() && path.starts_with('/') {
        "/"
    } else {
        trimmed
    }
}

/// Why [`TransferManager`] refused to queue a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueError {
    /// [`MAX_QUEUED_JOBS`] jobs are already pending.
    QueueFull,
    /// A pending or running job already writes this job's destination. See
    /// [`destination_key`].
    Duplicate,
}

/// The destination a job writes, as the key two jobs must not share.
///
/// Two jobs writing one destination at once corrupt it. Both stream into
/// the same `.blink-part` — the second either deletes the first's or takes it for
/// its own partial and appends to it — and the first to finish renames the
/// file into place while the other is still writing, then reports success.
/// A download's destination is its local path; an upload's is its remote
/// path. A mkdir has none: creating a directory twice is harmless.
///
/// Local paths fold case where the folder they are in does, so `README`
/// and `readme` from one server directory count as one destination there.
/// The folder is asked ([`probe_folds_case`], once per folder), not
/// assumed from the OS: on Linux the download folder may be a vfat stick or
/// a CIFS share, and the two files used to pass as two destinations, both
/// run, and one overwrite the other with both reported complete. Where the
/// folder can't be asked, the OS's usual answer stands: folding on Windows
/// and macOS. On macOS local paths also fold Unicode normalization: APFS
/// treats the composed and decomposed spellings of `café` as one name,
/// which a Linux server keeps as two files. Remote paths never fold:
/// whether the server's filesystem does is unknowable from here.
///
/// May touch the disk for a download, so not for calling under a lock the
/// renderer takes.
pub(crate) fn destination_key(
    direction: Direction,
    remote_path: &str,
    local_path: &Path,
) -> Option<(Direction, String)> {
    match direction {
        Direction::Download => {
            let folder = local_path.parent().unwrap_or(Path::new(""));
            let names = LocalNames::decided(folds_case(folder));
            Some((direction, local_destination_key(local_path, names)))
        }
        Direction::Upload => Some((direction, remote_path.to_string())),
        Direction::CreateDir => None,
    }
}

/// Which spellings of a name the local filesystem treats as one file.
#[derive(Debug, Clone, Copy)]
struct LocalNames {
    fold_case: bool,
    /// Composed and decomposed Unicode name one file. APFS does; NTFS,
    /// though case-insensitive, keeps them apart.
    fold_normalization: bool,
}

impl LocalNames {
    const HERE: Self = Self {
        fold_case: cfg!(any(windows, target_os = "macos")),
        fold_normalization: cfg!(target_os = "macos"),
    };
}

impl LocalNames {
    /// The rules for a folder whose probe answered `folds_case`: see
    /// [`probe_folds_case`]. With no answer, the OS's usual ones.
    ///
    /// Normalization stays the OS default either way. The probe would need
    /// a second file, with a name outside ASCII that some volumes refuse,
    /// to settle it.
    fn decided(folds_case: Option<bool>) -> Self {
        Self {
            fold_case: folds_case.unwrap_or(Self::HERE.fold_case),
            ..Self::HERE
        }
    }
}

/// Folders [`CaseFolding`] remembers before it starts over. A bound on
/// memory, far past what a session downloads into; forgetting only costs
/// probes.
const MAX_KNOWN_FOLDERS: usize = 16_384;

/// Which local folders fold case, as [`probe_folds_case`] found, so each is
/// probed once however many files go into it.
#[derive(Default)]
struct CaseFolding {
    known: HashMap<PathBuf, bool>,
}

impl CaseFolding {
    /// Whether names in `folder` fold case; `None` when that can't be
    /// found out. `probe` is [`probe_folds_case`], or a test's stand-in.
    ///
    /// A folder that doesn't exist yet takes the answer of the nearest one
    /// above it that does: a folder download checks its whole plan before
    /// it makes any of its subfolders, and a new folder behaves as the one
    /// it is made in. Any other failure is no answer, and is not
    /// remembered: a folder that can't be written is one the download fails
    /// in too, and may be writable by the next try.
    fn of(
        &mut self,
        folder: &Path,
        probe: &dyn Fn(&Path) -> std::io::Result<bool>,
    ) -> Option<bool> {
        if let Some(folds) = self.known.get(folder) {
            return Some(*folds);
        }
        let folds = match probe(folder) {
            Ok(folds) => folds,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.of(folder.parent()?, probe)?
            }
            Err(_) => return None,
        };
        if self.known.len() >= MAX_KNOWN_FOLDERS {
            self.known.clear();
        }
        self.known.insert(folder.to_path_buf(), folds);
        Some(folds)
    }
}

static CASE_FOLDING: std::sync::LazyLock<Mutex<CaseFolding>> =
    std::sync::LazyLock::new(Default::default);

/// Whether names in `folder` fold case, probing it the first time.
fn folds_case(folder: &Path) -> Option<bool> {
    CASE_FOLDING.lock().of(folder, &probe_folds_case)
}

/// Ask the filesystem whether names in `folder` fold case, by making a file
/// there and looking for it under its name in the other case. The file is
/// empty, private to the user, and removed before this returns.
///
/// What the OS usually does is not an answer: a Linux download folder may
/// be vfat, exfat, NTFS, a CIFS share or an ext4 directory with casefold
/// set, and a macOS volume may be case-sensitive.
///
/// Fails, making nothing, where the folder doesn't exist or can't be
/// written. `create_new` neither follows a link planted under the name nor
/// touches a file already there.
fn probe_folds_case(folder: &Path) -> std::io::Result<bool> {
    static PROBES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    // Unique to this probe, so a file found under the other spelling is
    // this one and not a stranger's. The clock covers a file an earlier
    // run with this process id was killed before removing.
    let unique = format!(
        "{}-{}-{}",
        std::process::id(),
        PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos()),
    );
    let made = folder.join(format!(".blink-case-probe-{unique}"));
    let other_case = folder.join(format!(".BLINK-CASE-PROBE-{unique}"));

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    drop(opts.open(&made)?);
    let seen = std::fs::symlink_metadata(&other_case);
    let _ = std::fs::remove_file(&made);
    match seen {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// The local half of [`destination_key`], with the filesystem's rules
/// passed in so every branch is tested on any host. Lossy conversion is
/// fine for a key: a path with undecodable bytes still maps to one string
/// every time.
fn local_destination_key(path: &Path, names: LocalNames) -> String {
    use unicode_normalization::UnicodeNormalization as _;
    let mut s = path.to_string_lossy().into_owned();
    if names.fold_case {
        s = s.to_lowercase();
    }
    if names.fold_normalization {
        s = s.nfc().collect();
    }
    s
}

/// Manages a queue of jobs and a configurable concurrency cap.
///
/// We don't use Tokio's Semaphore directly because we want to expose the queue
/// snapshot to the UI for rendering, which requires our own bookkeeping.
pub struct TransferManager {
    inner: Arc<Mutex<Inner>>,
    events: mpsc::UnboundedSender<TransferEvent>,
    /// Wakes the dispatcher when there may be something for it to do: a job
    /// queued, a job ended, a worker slot freed, the queue resumed. It used
    /// to poll every 100 ms instead, so a slot sat idle for half that on
    /// average after each job, which capped batches of small files.
    wake: Arc<tokio::sync::Notify>,
}

struct Inner {
    next_id: u64,
    next_batch_id: u64,
    /// Jobs in id order, ids consecutive, so the job with id `id` sits at
    /// `id - first_id`. Finished jobs leave the front; see [`RETAINED_JOBS`].
    jobs: VecDeque<TransferJob>,
    /// Id of `jobs[0]`, or of the next job when `jobs` is empty.
    first_id: u64,
    /// Ids of the jobs in `Pending` state, in queue order. A claim looks
    /// only at these, so it never walks finished or Active jobs: scanning
    /// `jobs` instead passed every one of them on each claim, quadratic
    /// over a batch, under the lock the renderer takes every frame. Its
    /// length is also what `enqueue` checks the cap against.
    pending: std::collections::BTreeSet<u64>,
    /// Destinations of every Pending or Active job — see [`destination_key`].
    /// Kept in step with job states so an enqueue checks in O(1): a batch
    /// can be [`MAX_QUEUED_JOBS`] long, and scanning `jobs` per enqueue
    /// would make queuing it quadratic.
    in_flight: HashSet<Arc<(Direction, String)>>,
    /// The destination each Pending or Active job was queued under, by job
    /// id, for giving it back when the job ends. Not worked out again
    /// then: a download's key depends on what its folder answered when it
    /// was probed (see [`CaseFolding`]), which could differ by the time
    /// the job ends, and would mean a disk probe under this lock.
    destinations: HashMap<u64, Arc<(Direction, String)>>,
    parallelism: u8,
    /// Pending jobs accepted before [`EnqueueError::QueueFull`]:
    /// [`MAX_QUEUED_JOBS`], except in tests of what happens past it.
    cap: usize,
    paused: bool,
    /// Remote folders with a mkdir still Pending or Active, and the ids of
    /// those jobs. A job that writes under one of them waits for every such
    /// mkdir queued before it — see [`Inner::waits_on_mkdir`].
    unfinished_dirs: HashMap<String, std::collections::BTreeSet<u64>>,
    /// Abort handles for currently-running worker tasks, keyed by job id.
    /// Populated by [`TransferManager::register_active`] (called from the
    /// dispatcher), removed by [`TransferManager::finish`] or a cancel.
    active: HashMap<u64, AbortHandle>,
    /// Jobs the last [`TransferManager::take_next_pending`] looked at.
    #[cfg(test)]
    scanned: usize,
}

impl Inner {
    /// Where the job with id `id` sits in `jobs`, if it's still there.
    fn index_of(&self, id: u64) -> Option<usize> {
        let idx = usize::try_from(id.checked_sub(self.first_id)?).ok()?;
        (idx < self.jobs.len()).then_some(idx)
    }

    /// Whether `job` writes under a remote folder whose mkdir, queued before
    /// it, has not finished.
    ///
    /// A plan queues each folder's mkdir before what goes in it, but the
    /// dispatcher starts jobs the moment a worker is free, so queue order
    /// is only start order. An upload into a new folder ran alongside the
    /// folder's mkdir on another connection and could reach the server
    /// first; on SFTP it usually did, since mkdir takes two round trips to
    /// the upload's one. Only mkdirs queued earlier count: one queued later
    /// (another batch making the same folder) must not hold back work ahead
    /// of it in the queue.
    fn waits_on_mkdir(&self, job: &TransferJob) -> bool {
        if job.direction == Direction::Download || self.unfinished_dirs.is_empty() {
            return false;
        }
        let mut path = dir_key(&job.remote_path);
        while let Some((parent, _)) = path.rsplit_once('/') {
            let parent = if parent.is_empty() { "/" } else { parent };
            if self
                .unfinished_dirs
                .get(parent)
                .and_then(|ids| ids.first())
                .is_some_and(|&first| first < job.id)
            {
                return true;
            }
            if parent == "/" {
                break;
            }
            path = parent;
        }
        false
    }

    /// Move the job at `idx` to `state`, keeping the counts and sets that
    /// follow job states in step. Every state change goes through here.
    fn set_state(&mut self, idx: usize, state: TransferState) {
        let j = &mut self.jobs[idx];
        let was_pending = j.state == TransferState::Pending;
        let was_live = matches!(j.state, TransferState::Pending | TransferState::Active);
        let ends = state.is_final();
        j.state = state;
        let (id, direction) = (j.id, j.direction);
        let dir = dir_key(&j.remote_path).to_string();
        if was_pending {
            self.pending.remove(&id);
        }
        if was_live && ends {
            // The job has stopped writing its destination; another may.
            if let Some(key) = self.destinations.remove(&id) {
                self.in_flight.remove(&*key);
            }
            // The folder is made, or failed to be: what waited on it may go.
            if direction == Direction::CreateDir
                && let Some(ids) = self.unfinished_dirs.get_mut(&dir)
            {
                ids.remove(&id);
                if ids.is_empty() {
                    self.unfinished_dirs.remove(&dir);
                }
            }
        }
    }

    /// [`Self::set_state`] for the job at `idx`, returning the job as it
    /// then stands, for its event. The clone is taken before old finished
    /// jobs are dropped, which may include this one.
    fn transition(&mut self, idx: usize, state: TransferState) -> TransferJob {
        let ends = state.is_final();
        self.set_state(idx, state);
        let job = self.jobs[idx].clone();
        if ends {
            self.drop_old_finished();
        }
        job
    }

    /// Drop finished jobs from the front past [`RETAINED_JOBS`]. Stops at
    /// the first one still Pending or Active: ids must stay consecutive.
    fn drop_old_finished(&mut self) {
        while self.jobs.len() > RETAINED_JOBS
            && self.jobs.front().is_some_and(|j| j.state.is_final())
        {
            self.jobs.pop_front();
            self.first_id += 1;
        }
    }
}

impl TransferManager {
    /// Build a manager with a concurrency cap of `parallelism`.
    ///
    /// The value is clamped to `1..=MAX_PARALLEL` here rather than at the
    /// call sites. The dispatcher's gate is `active >= parallelism()`, so a
    /// zero means `0 >= 0` on every loop iteration: nothing is ever
    /// dispatched and every job sits Pending forever with no error and no
    /// log line. The session and config loaders clamp the setting too, but
    /// any future caller could reintroduce it. Clamping at the single
    /// constructor makes the livelock unrepresentable instead of relying on
    /// each caller to check.
    pub fn new(parallelism: u8) -> (Self, mpsc::UnboundedReceiver<TransferEvent>) {
        Self::with_cap(parallelism, MAX_QUEUED_JOBS)
    }

    /// A manager whose queue fills at `cap` pending jobs, so tests can reach
    /// a full queue without queuing [`MAX_QUEUED_JOBS`] of them.
    #[cfg(test)]
    pub fn with_queue_cap(parallelism: u8, cap: usize) -> Self {
        Self::with_cap(parallelism, cap).0
    }

    fn with_cap(parallelism: u8, cap: usize) -> (Self, mpsc::UnboundedReceiver<TransferEvent>) {
        let parallelism = parallelism.clamp(1, crate::config::MAX_PARALLEL);
        let (tx, rx) = mpsc::unbounded_channel();
        let inner = Arc::new(Mutex::new(Inner {
            next_id: 1,
            next_batch_id: 1,
            jobs: VecDeque::new(),
            first_id: 1,
            pending: std::collections::BTreeSet::new(),
            in_flight: HashSet::new(),
            destinations: HashMap::new(),
            parallelism,
            cap,
            paused: false,
            unfinished_dirs: HashMap::new(),
            active: HashMap::new(),
            #[cfg(test)]
            scanned: 0,
        }));
        let wake = Arc::new(tokio::sync::Notify::new());
        (
            Self {
                inner,
                events: tx,
                wake,
            },
            rx,
        )
    }

    /// Adjust concurrency at runtime, for tests. New jobs honour the new limit; running
    /// jobs are not interrupted.
    #[cfg(test)]
    pub fn set_parallelism(&self, n: u8) {
        let n = n.clamp(1, crate::config::MAX_PARALLEL);
        self.inner.lock().parallelism = n;
        self.wake();
    }

    /// Wake the dispatcher. A wake with no one waiting is kept for the next
    /// wait, so none is lost between its check and its wait.
    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    /// Wait for [`Self::wake`].
    pub(crate) async fn woken(&self) {
        self.wake.notified().await;
    }

    /// Snapshot of every job the manager still holds, terminal states
    /// included: all queued and running jobs, and finished ones up to
    /// [`RETAINED_JOBS`].
    ///
    /// Clones all of them, up to [`MAX_QUEUED_JOBS`] queued jobs and more.
    /// Render paths must NOT use this — see [`Self::listed_jobs`], which
    /// clones only the rows drawn. Only tests need the whole list.
    #[cfg(test)]
    pub fn snapshot(&self) -> Vec<TransferJob> {
        self.inner.lock().jobs.iter().cloned().collect()
    }

    /// Look up a single job by id, while the manager still holds it.
    /// Event handlers take the job from the event instead.
    #[cfg(test)]
    pub fn job(&self, id: u64) -> Option<TransferJob> {
        let inner = self.inner.lock();
        inner.index_of(id).map(|idx| inner.jobs[idx].clone())
    }

    pub fn pause(&self) {
        self.inner.lock().paused = true;
        let _ = self.events.send(TransferEvent::Paused);
    }

    pub fn resume(&self) {
        self.inner.lock().paused = false;
        self.wake();
        let _ = self.events.send(TransferEvent::Resumed);
    }

    pub fn is_paused(&self) -> bool {
        self.inner.lock().paused
    }

    /// Queue a new download. Returns the assigned job id, or why it was
    /// refused: the pending-job cap ([`MAX_QUEUED_JOBS`]) was reached, or a
    /// job already writes this destination ([`destination_key`]).
    pub fn enqueue_download(
        &self,
        remote_path: String,
        local_path: PathBuf,
    ) -> Result<u64, EnqueueError> {
        self.enqueue(Direction::Download, remote_path, local_path, None)
    }

    /// Queue a new upload. Refused as [`Self::enqueue_download`] is.
    pub fn enqueue_upload(
        &self,
        local_path: PathBuf,
        remote_path: String,
    ) -> Result<u64, EnqueueError> {
        self.enqueue(Direction::Upload, remote_path, local_path, None)
    }

    /// Queue a remote-side `mkdir`. The `local_path` field is unused for this
    /// direction; we pass an empty PathBuf to satisfy the shared shape.
    pub fn enqueue_mkdir(&self, remote_path: String) -> Result<u64, EnqueueError> {
        self.enqueue(Direction::CreateDir, remote_path, PathBuf::new(), None)
    }

    /// Reserve a fresh batch id. Subsequent calls to `enqueue_*_batched`
    /// using this id stamp every job with the same value, which lets the
    /// UI's "cancel whole batch" gesture find them by group.
    pub fn allocate_batch_id(&self) -> u64 {
        let mut inner = self.inner.lock();
        let id = inner.next_batch_id;
        inner.next_batch_id += 1;
        id
    }

    /// Queue a download as part of a batch. See [`Self::allocate_batch_id`].
    pub fn enqueue_download_batched(
        &self,
        remote_path: String,
        local_path: PathBuf,
        batch_id: u64,
    ) -> Result<u64, EnqueueError> {
        self.enqueue(Direction::Download, remote_path, local_path, Some(batch_id))
    }

    /// Queue an upload as part of a batch. See [`Self::allocate_batch_id`].
    pub fn enqueue_upload_batched(
        &self,
        local_path: PathBuf,
        remote_path: String,
        batch_id: u64,
    ) -> Result<u64, EnqueueError> {
        self.enqueue(Direction::Upload, remote_path, local_path, Some(batch_id))
    }

    /// Queue an mkdir as part of a batch. See [`Self::allocate_batch_id`].
    pub fn enqueue_mkdir_batched(
        &self,
        remote_path: String,
        batch_id: u64,
    ) -> Result<u64, EnqueueError> {
        self.enqueue(
            Direction::CreateDir,
            remote_path,
            PathBuf::new(),
            Some(batch_id),
        )
    }

    fn enqueue(
        &self,
        direction: Direction,
        remote_path: String,
        local_path: PathBuf,
        batch_id: Option<u64>,
    ) -> Result<u64, EnqueueError> {
        // Before the lock, which the renderer takes every frame: a
        // download's key may probe its folder on disk.
        let key = destination_key(direction, &remote_path, &local_path);
        let mut inner = self.inner.lock();
        // Cap the number of pending jobs so a large server directory listing
        // cannot grow the queue without bound and exhaust memory.
        if inner.pending.len() >= inner.cap {
            return Err(EnqueueError::QueueFull);
        }
        if let Some(key) = &key
            && inner.in_flight.contains(key)
        {
            return Err(EnqueueError::Duplicate);
        }
        let id = inner.next_id;
        inner.next_id += 1;
        if let Some(key) = key {
            let key = Arc::new(key);
            inner.in_flight.insert(Arc::clone(&key));
            inner.destinations.insert(id, key);
        }
        if direction == Direction::CreateDir {
            inner
                .unfinished_dirs
                .entry(dir_key(&remote_path).to_string())
                .or_default()
                .insert(id);
        }
        let job = TransferJob {
            id,
            direction,
            remote_path,
            local_path,
            bytes_total: 0,
            bytes_done: 0,
            bytes_per_sec: 0,
            state: TransferState::Pending,
            batch_id,
        };
        inner.jobs.push_back(job);
        inner.pending.insert(id);
        drop(inner);
        // No event per job: the plan that queued it says how many, and one
        // per job was a log line apiece that buried that summary.
        self.wake();
        Ok(id)
    }

    /// Whether a Pending or Active job writes this destination. Lets a
    /// caller drop duplicates from a plan before recording it anywhere.
    pub(crate) fn is_in_flight(&self, key: &(Direction, String)) -> bool {
        self.inner.lock().in_flight.contains(key)
    }

    /// Set a job's state and report it, whatever its worker is doing. For
    /// tests: a worker ends its own job through [`Self::finish`].
    ///
    /// An id the manager doesn't hold is ignored: there is no job to change
    /// or report.
    #[cfg(test)]
    pub fn mark(&self, id: u64, state: TransferState) {
        let job = {
            let mut inner = self.inner.lock();
            let Some(idx) = inner.index_of(id) else {
                return;
            };
            inner.transition(idx, state.clone())
        };
        self.report(job, state);
    }

    /// End a job whose worker has stopped: the job takes `state`, which is
    /// reported. Returns `false`, changing and reporting nothing, when a
    /// cancel got there first; the job is Cancelled and stays so.
    ///
    /// Giving up the worker's handle and setting the state happen under one
    /// hold of the lock. They used to be two calls, and a cancel between
    /// them found the job Active with no worker, marked it Cancelled and
    /// reported that; the worker's own mark then replaced the state and
    /// reported again. A job has one final state and one event for it.
    pub fn finish(&self, id: u64, state: TransferState) -> bool {
        debug_assert!(state.is_final());
        let job = {
            let mut inner = self.inner.lock();
            if inner.active.remove(&id).is_none() {
                return false;
            }
            // A registered job is Active, and only finished jobs are
            // dropped, so it is still held.
            let Some(idx) = inner.index_of(id) else {
                return false;
            };
            inner.transition(idx, state.clone())
        };
        self.report(job, state);
        true
    }

    /// Send the event for `job` having moved to `state`, and wake the
    /// dispatcher when that ended it.
    fn report(&self, job: TransferJob, state: TransferState) {
        match state {
            TransferState::Active => {
                let _ = self.events.send(TransferEvent::Started(job));
            }
            TransferState::Complete => {
                self.wake();
                let _ = self.events.send(TransferEvent::Complete(job));
            }
            TransferState::Failed(error) => {
                self.wake();
                let _ = self.events.send(TransferEvent::Failed { job, error });
            }
            TransferState::Cancelled => {
                self.wake();
                let _ = self.events.send(TransferEvent::Cancelled(job));
            }
            TransferState::Pending => {}
        }
    }

    pub fn update_progress(&self, id: u64, bytes_done: u64, bytes_total: u64, bytes_per_sec: u64) {
        // Clamp so a server reporting bytes_done > bytes_total cannot overflow
        // the progress bar. Only clamp when we actually know the total —
        // an FTP server that doesn't report SIZE leaves bytes_total at 0,
        // and clamping against that would peg the progress display at 0%
        // for the entire transfer.
        let bytes_done = if bytes_total > 0 {
            bytes_done.min(bytes_total)
        } else {
            bytes_done
        };
        {
            let mut inner = self.inner.lock();
            if let Some(idx) = inner.index_of(id) {
                let j = &mut inner.jobs[idx];
                j.bytes_done = bytes_done;
                j.bytes_total = bytes_total;
                j.bytes_per_sec = bytes_per_sec;
            }
        }
        let _ = self.events.send(TransferEvent::Progress);
    }

    /// Snapshot of only the jobs currently running, for tests. The
    /// Transfers pane lists queued jobs too, through [`Self::listed_jobs`].
    #[cfg(test)]
    pub fn active_jobs(&self) -> Vec<TransferJob> {
        self.inner
            .lock()
            .jobs
            .iter()
            .filter(|j| j.state == TransferState::Active)
            .cloned()
            .collect()
    }

    /// How many rows the Transfers pane lists: every running job and every
    /// queued one. See [`Self::listed_jobs`].
    pub fn listed_count(&self) -> usize {
        let inner = self.inner.lock();
        let active = inner
            .jobs
            .iter()
            .filter(|j| j.state == TransferState::Active)
            .count();
        active + inner.pending.len()
    }

    /// Rows `start..start + len` of the Transfers pane: the running jobs in
    /// id order, then the queued ones in the order they will be claimed.
    ///
    /// Only the window is cloned. The queue can hold [`MAX_QUEUED_JOBS`], and
    /// the pane asks every frame, so cloning all of it as `snapshot` does
    /// would copy 100k jobs to draw a dozen.
    pub fn listed_jobs(&self, start: usize, len: usize) -> Vec<TransferJob> {
        let inner = self.inner.lock();
        let active: Vec<&TransferJob> = inner
            .jobs
            .iter()
            .filter(|j| j.state == TransferState::Active)
            .collect();
        let mut out: Vec<TransferJob> = active
            .iter()
            .skip(start)
            .take(len)
            .map(|j| (*j).clone())
            .collect();
        let rest = len - out.len();
        let queued_start = start.saturating_sub(active.len());
        out.extend(
            inner
                .pending
                .iter()
                .skip(queued_start)
                .take(rest)
                .filter_map(|&id| inner.index_of(id).map(|i| inner.jobs[i].clone())),
        );
        out
    }

    /// Count every job that would be abandoned if the session ended now, as
    /// `(active, pending)`.
    ///
    /// Both endings drop queued work as well as running work — quit breaks the
    /// run loop and shuts the dispatcher down, disconnect additionally drops
    /// the manager — so a confirmation that counts only the running jobs
    /// understates what the user is about to lose. Scans without cloning
    /// because the confirmation modals ask on every frame they are open.
    pub fn queue_counts(&self) -> (usize, usize) {
        let inner = self.inner.lock();
        let mut active = 0;
        let mut pending = 0;
        for j in &inner.jobs {
            match j.state {
                TransferState::Active => active += 1,
                TransferState::Pending => pending += 1,
                _ => {}
            }
        }
        (active, pending)
    }

    /// Every job id belonging to `batch_id`, whatever its state.
    ///
    /// Used by the cancel path to find the checkpoint entries that belong to
    /// the batch being abandoned, so they can be marked without disturbing a
    /// batch running the other way.
    pub fn job_ids_in_batch(&self, batch_id: u64) -> Vec<u64> {
        self.inner
            .lock()
            .jobs
            .iter()
            .filter(|j| j.batch_id == Some(batch_id))
            .map(|j| j.id)
            .collect()
    }

    /// Count the Active and Pending jobs belonging to `batch_id`, as
    /// `(active, pending)`. Scans without cloning — this runs on the
    /// batch-cancel keypress, not per frame.
    pub fn batch_counts(&self, batch_id: u64) -> (usize, usize) {
        let inner = self.inner.lock();
        let mut active = 0;
        let mut pending = 0;
        for j in inner.jobs.iter().filter(|j| j.batch_id == Some(batch_id)) {
            match j.state {
                TransferState::Active => active += 1,
                TransferState::Pending => pending += 1,
                _ => {}
            }
        }
        (active, pending)
    }

    /// Atomically claim the first pending job for a worker: marks it `Active`,
    /// emits a `Started` event, and returns a clone. Returns `None` when the
    /// queue holds nothing pending, or nothing that can start yet: a job
    /// waits while a folder it writes under is still being made (see
    /// [`Inner::waits_on_mkdir`]).
    ///
    /// This is the single transition point from `Pending` → `Active`. Callers
    /// must NOT also call `mark(id, Active)` on the returned job — doing so
    /// would emit a duplicate `Started` event.
    pub fn take_next_pending(&self) -> Option<TransferJob> {
        let cloned = {
            let mut inner = self.inner.lock();
            let mut found = None;
            #[cfg(test)]
            let mut scanned = 0;
            for &id in inner.pending.iter().take(CLAIM_LOOKAHEAD) {
                #[cfg(test)]
                {
                    scanned += 1;
                }
                // A Pending job is never dropped: dropping stops at the
                // first job that hasn't finished.
                let Some(idx) = inner.index_of(id) else {
                    debug_assert!(false, "pending job {id} is not in the queue");
                    continue;
                };
                if !inner.waits_on_mkdir(&inner.jobs[idx]) {
                    found = Some(idx);
                    break;
                }
            }
            #[cfg(test)]
            {
                inner.scanned = scanned;
            }
            let idx = found?;
            inner.set_state(idx, TransferState::Active);
            inner.jobs[idx].clone()
        };
        let _ = self.events.send(TransferEvent::Started(cloned.clone()));
        Some(cloned)
    }

    /// Register an [`AbortHandle`] for a running worker so the manager can
    /// cancel it later. Called by the dispatcher immediately after spawning.
    ///
    /// A job cancelled between being claimed and this call has no worker
    /// to keep: the handle is aborted instead, and since the worker waits
    /// for registration before starting, it never runs.
    pub fn register_active(&self, id: u64, handle: AbortHandle) {
        let mut inner = self.inner.lock();
        let still_active = inner
            .index_of(id)
            .is_some_and(|idx| inner.jobs[idx].state == TransferState::Active);
        if still_active {
            inner.active.insert(id, handle);
        } else {
            drop(inner);
            handle.abort();
        }
    }

    /// Cancel a transfer by id, running or queued. A running one's worker is
    /// aborted at its next `.await` point; either is marked
    /// [`TransferState::Cancelled`]. No-op if the job has already ended.
    ///
    /// Cancellation may leave a partial file on disk for downloads in flight.
    ///
    /// Returns whether it cancelled anything: `false` when the job had
    /// already finished (the user may have confirmed after it did).
    ///
    /// Queued jobs are listed in the Transfers pane and can be picked; this
    /// used to reach running ones only, so a queued job outside a batch
    /// could not be cancelled at all.
    pub fn cancel(&self, id: u64) -> bool {
        let (active, pending) = self.cancel_matching(|j| j.id == id, true);
        active + pending > 0
    }

    /// Cancel every Active and Pending job sharing `batch_id`. Returns
    /// `(active_cancelled, pending_cancelled)`. Complete and previously-
    /// failed jobs are ignored.
    pub fn cancel_batch(&self, batch_id: u64) -> (usize, usize) {
        self.cancel_matching(|j| j.batch_id == Some(batch_id), true)
    }

    /// Cancel every Active and Pending job, as [`Self::cancel_batch`] does
    /// one batch's. Returns `(active_cancelled, pending_cancelled)`.
    ///
    /// For ending a connection: shutting the dispatcher down only stops new
    /// jobs from starting, and running workers hold their own connections,
    /// so without this they carried on after a disconnect the user was told
    /// would cancel them.
    pub fn cancel_all(&self) -> (usize, usize) {
        self.cancel_matching(|_| true, true)
    }

    /// Cancel the Active jobs `select` picks, and the Pending ones too when
    /// `pending_too`. Returns `(active_cancelled, pending_cancelled)`.
    ///
    /// Every pick is marked under one hold of the lock. Collecting them
    /// first and marking them afterwards, as this used to, let the
    /// dispatcher start a job in between: it was then marked cancelled but
    /// never stopped, its destination was freed for another job to write
    /// while it still did, and it was reported twice, cancelled and then
    /// finished. An Active job whose worker is not registered yet is marked
    /// too; [`Self::register_active`] stops that worker before it starts.
    fn cancel_matching(
        &self,
        select: impl Fn(&TransferJob) -> bool,
        pending_too: bool,
    ) -> (usize, usize) {
        let cancelled = TransferState::Cancelled;
        let mut handles = Vec::new();
        let mut ended = Vec::new();
        let (mut active_n, mut pending_n) = (0, 0);
        {
            let mut inner = self.inner.lock();
            let picked: Vec<usize> = inner
                .jobs
                .iter()
                .enumerate()
                .filter(|(_, j)| {
                    let live = match j.state {
                        TransferState::Active => true,
                        TransferState::Pending => pending_too,
                        _ => false,
                    };
                    live && select(j)
                })
                .map(|(idx, _)| idx)
                .collect();
            for idx in picked {
                let id = inner.jobs[idx].id;
                if inner.jobs[idx].state == TransferState::Active {
                    active_n += 1;
                    handles.extend(inner.active.remove(&id));
                } else {
                    pending_n += 1;
                }
                inner.set_state(idx, cancelled.clone());
                ended.push(inner.jobs[idx].clone());
            }
            inner.drop_old_finished();
        }
        for h in handles {
            h.abort();
        }
        if !ended.is_empty() {
            self.wake();
        }
        for job in ended {
            let _ = self.events.send(TransferEvent::Cancelled(job));
        }
        (active_n, pending_n)
    }

    pub fn parallelism(&self) -> u8 {
        self.inner.lock().parallelism
    }
}

impl Clone for TransferManager {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            events: self.events.clone(),
            wake: Arc::clone(&self.wake),
        }
    }
}

/// Format a byte rate for display (e.g. "3.2 MiB/s").
pub fn format_bytes_per_sec(bytes: u64) -> String {
    format_bytes(bytes) + "/s"
}

/// Format a byte size for display ("1.2 MiB", "234 KiB").
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * KB;
    const GB: f64 = 1024.0 * MB;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GiB", b / GB)
    } else if b >= MB {
        format!("{:.1} MiB", b / MB)
    } else if b >= KB {
        format!("{:.0} KiB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Time left at `bytes_per_sec`, as `m:ss`. Minutes don't roll over into
/// hours; "—" when nothing is moving.
pub fn format_eta(bytes_remaining: u64, bytes_per_sec: u64) -> String {
    if bytes_per_sec == 0 {
        return "—".into();
    }
    let total_secs = bytes_remaining.max(1) / bytes_per_sec.max(1);
    if total_secs == 0 {
        return "0:01".into();
    }
    let m = total_secs / 60;
    let s = total_secs % 60;
    format!("{m}:{s:02}")
}

/// Which folders on this connection take direct uploads, as probes found:
/// see [`crate::session::UploadMode::Auto`]. Shared by the walk that plans
/// a batch, which probes the folder uploaded into, and the dispatcher's
/// workers, which probe for a job no probe covers (a resumed batch: the
/// checkpoint doesn't say where its batch started). A folder takes the
/// answer of its nearest probed ancestor, itself included: its subfolders
/// are not tested, and are taken to behave as it does.
///
/// Lives as long as the connection, so each folder is probed once per
/// connection: in a folder that refuses renames the probe file usually
/// can't be removed either, and each probe would leave another.
#[derive(Clone, Default)]
pub struct UploadFolders(Arc<tokio::sync::Mutex<HashMap<String, crate::transport::UploadProbe>>>);

/// A folder [`UploadFolders::decide`] probed for the first time, and what
/// it found: for the log.
#[derive(Debug, Clone)]
pub struct NewProbe {
    pub folder: String,
    pub report: crate::transport::ProbeReport,
}

impl UploadFolders {
    /// Whether an upload into `folder` under `mode` goes straight to its
    /// name. For `Auto`, from the nearest probed ancestor, or else from a
    /// probe of `folder` itself through `transport`, which is returned
    /// for the log. An error is the probe's: nothing can be stored there.
    ///
    /// The lock is held over the probe, so two workers starting in one
    /// folder probe it once.
    pub async fn decide(
        &self,
        mode: crate::session::UploadMode,
        folder: &str,
        transport: &mut dyn crate::transport::Transport,
    ) -> crate::error::Result<(bool, Option<NewProbe>)> {
        use crate::session::UploadMode;
        use crate::transport::UploadProbe;
        match mode {
            UploadMode::Rename => return Ok((false, None)),
            UploadMode::Direct => return Ok((true, None)),
            UploadMode::Auto => {}
        }
        let mut known = self.0.lock().await;
        let folder = folder_key(folder);
        if let Some(found) = nearest(&known, &folder) {
            return Ok((found == UploadProbe::RefusesRenames, None));
        }
        let report = transport.probe_upload_folder(&folder).await?;
        known.insert(folder.clone(), report.outcome);
        Ok((
            report.outcome == UploadProbe::RefusesRenames,
            Some(NewProbe { folder, report }),
        ))
    }
}

impl UploadFolders {
    /// Whether uploads into `folder` under `mode` go straight to their
    /// names, as far as is known without a probe: `Auto` in a folder no
    /// probe covers is taken to rename.
    pub async fn known_direct(&self, mode: crate::session::UploadMode, folder: &str) -> bool {
        use crate::session::UploadMode;
        match mode {
            UploadMode::Rename => false,
            UploadMode::Direct => true,
            UploadMode::Auto => {
                let known = self.0.lock().await;
                nearest(&known, &folder_key(folder))
                    == Some(crate::transport::UploadProbe::RefusesRenames)
            }
        }
    }
}

/// The answer for `folder` (keyed) from it or its nearest probed ancestor.
fn nearest(
    known: &HashMap<String, crate::transport::UploadProbe>,
    folder: &str,
) -> Option<crate::transport::UploadProbe> {
    let mut at = folder.to_string();
    loop {
        if let Some(found) = known.get(&at) {
            return Some(*found);
        }
        if at == "/" {
            return None;
        }
        at = folder_key(&crate::transport::parent_remote(&at));
    }
}

/// `folder` as [`UploadFolders`] keys it: without a trailing slash, the
/// root as `/`.
fn folder_key(folder: &str) -> String {
    let trimmed = folder.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- UploadFolders ---------------------------------------------------

    /// A folder is probed once; its subfolders take its answer without a
    /// probe of their own; a folder elsewhere is probed for itself.
    #[tokio::test]
    async fn a_probed_folder_answers_for_its_subfolders() {
        use crate::session::UploadMode;
        let folders = UploadFolders::default();
        let mut t = crate::transport::mock::MockTransport::new().refusing_renames();
        let probes = t.probes();

        let (direct, new) = folders
            .decide(UploadMode::Auto, "/in/", &mut t)
            .await
            .unwrap();
        assert!(direct);
        assert_eq!(new.unwrap().folder, "/in");
        let (direct, new) = folders
            .decide(UploadMode::Auto, "/in/photos/2026", &mut t)
            .await
            .unwrap();
        assert!(direct, "inherited");
        assert!(new.is_none(), "not probed again");
        assert_eq!(*probes.lock().unwrap(), ["/in"]);

        let mut renaming = crate::transport::mock::MockTransport::new();
        let (direct, new) = folders
            .decide(UploadMode::Auto, "/pub", &mut renaming)
            .await
            .unwrap();
        assert!(!direct);
        assert!(new.is_some(), "a folder of its own");
    }

    /// What discarding a checkpoint goes by: known answers only, never a
    /// probe; `rename` and `direct` need none.
    #[tokio::test]
    async fn known_direct_never_probes() {
        use crate::session::UploadMode;
        let folders = UploadFolders::default();
        assert!(!folders.known_direct(UploadMode::Auto, "/in/sub").await);
        assert!(!folders.known_direct(UploadMode::Rename, "/in").await);
        assert!(folders.known_direct(UploadMode::Direct, "/in").await);
        let mut t = crate::transport::mock::MockTransport::new().refusing_renames();
        folders
            .decide(UploadMode::Auto, "/in", &mut t)
            .await
            .unwrap();
        assert!(folders.known_direct(UploadMode::Auto, "/in/sub").await);
        assert!(!folders.known_direct(UploadMode::Auto, "/pub").await);
        assert!(!folders.known_direct(UploadMode::Rename, "/in/sub").await);
    }

    /// The setting's other values decide without asking the server.
    #[tokio::test]
    async fn rename_and_direct_need_no_probe() {
        use crate::session::UploadMode;
        let folders = UploadFolders::default();
        let mut t = crate::transport::mock::MockTransport::new();
        let probes = t.probes();
        let rename = folders
            .decide(UploadMode::Rename, "/in", &mut t)
            .await
            .unwrap();
        let direct = folders
            .decide(UploadMode::Direct, "/in", &mut t)
            .await
            .unwrap();
        assert!(!rename.0 && rename.1.is_none());
        assert!(direct.0 && direct.1.is_none());
        assert!(probes.lock().unwrap().is_empty());
    }

    #[test]
    fn a_rate_reads_as_a_size_per_second() {
        assert_eq!(format_bytes_per_sec(0), "0 B/s");
        assert_eq!(format_bytes_per_sec(512), "512 B/s");
        assert_eq!(format_bytes_per_sec(1536), "2 KiB/s");
        assert_eq!(
            format_bytes_per_sec(3 * 1024 * 1024 + 200 * 1024),
            "3.2 MiB/s"
        );
        assert_eq!(format_bytes_per_sec(5 * 1024 * 1024 * 1024), "5.0 GiB/s");
    }

    #[test]
    fn an_eta_reads_as_minutes_and_seconds() {
        assert_eq!(format_eta(600, 10), "1:00");
        assert_eq!(format_eta(59, 10), "0:05");
        assert_eq!(format_eta(3 * 3600 * 10, 10), "180:00", "no hours");
    }

    #[test]
    fn an_eta_with_nothing_moving_is_a_dash() {
        assert_eq!(format_eta(1000, 0), "—");
    }

    #[test]
    fn an_eta_under_a_second_rounds_up_to_one() {
        assert_eq!(format_eta(5, 1000), "0:01");
        assert_eq!(format_eta(0, 1000), "0:01");
    }

    #[test]
    fn parallelism_can_be_changed_within_its_limits() {
        let (m, _events) = TransferManager::new(2);
        assert_eq!(m.parallelism(), 2);

        m.set_parallelism(5);
        assert_eq!(m.parallelism(), 5);
        m.set_parallelism(0);
        assert_eq!(m.parallelism(), 1, "never none at all");
        m.set_parallelism(u8::MAX);
        assert_eq!(m.parallelism(), crate::config::MAX_PARALLEL);
    }

    /// `take_next_pending` resumes its search where the last one stopped;
    /// it must still find every pending job, in order, and skip ones that
    /// left Pending some other way.
    /// Each job queued sent an event, logged as a line apiece after the
    /// plan's own summary, so a big batch pushed that summary out of the
    /// log. Queuing says nothing; the plan reports how many.
    #[test]
    fn queuing_a_job_sends_no_event() {
        let (m, mut rx) = TransferManager::new(1);
        for i in 0..5 {
            m.enqueue_mkdir(format!("/d{i}")).unwrap();
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn pending_jobs_are_claimed_in_order_past_cancelled_ones() {
        let (m, _rx) = TransferManager::new(1);
        let a = m.enqueue_mkdir("/a".into()).unwrap();
        let b = m.enqueue_mkdir("/b".into()).unwrap();
        let c = m.enqueue_mkdir("/c".into()).unwrap();
        assert_eq!(m.take_next_pending().unwrap().id, a);
        m.mark(b, TransferState::Cancelled);
        assert_eq!(m.take_next_pending().unwrap().id, c);
        assert!(m.take_next_pending().is_none());
        let d = m.enqueue_mkdir("/d".into()).unwrap();
        assert_eq!(m.take_next_pending().unwrap().id, d, "a job queued later");
        assert!(m.take_next_pending().is_none());
    }

    /// A recursive upload queues each folder's mkdir ahead of what goes in
    /// it, but queue order is only start order: with two or more workers,
    /// an upload into a folder ran alongside the folder's mkdir and could
    /// reach the server first, failing with "no such file". It now waits.
    #[test]
    fn an_upload_waits_for_its_folders_mkdir() {
        let (m, _rx) = TransferManager::new(2);
        let dir = m.enqueue_mkdir("/up/a".into()).unwrap();
        let file = m.enqueue_upload("/l/f".into(), "/up/a/f".into()).unwrap();
        assert_eq!(m.take_next_pending().unwrap().id, dir);
        assert!(
            m.take_next_pending().is_none(),
            "the upload must not start while its folder is being made"
        );
        m.mark(dir, TransferState::Complete);
        assert_eq!(m.take_next_pending().unwrap().id, file);
    }

    /// Deeper folders wait for every folder above them, queued or running.
    #[test]
    fn a_folder_waits_for_the_folders_above_it() {
        let (m, _rx) = TransferManager::new(3);
        let top = m.enqueue_mkdir("/up".into()).unwrap();
        let mid = m.enqueue_mkdir("/up/a".into()).unwrap();
        let deep = m.enqueue_upload("/l/f".into(), "/up/a/b/f".into()).unwrap();
        assert_eq!(m.take_next_pending().unwrap().id, top);
        assert!(m.take_next_pending().is_none());
        m.mark(top, TransferState::Complete);
        assert_eq!(m.take_next_pending().unwrap().id, mid);
        assert!(m.take_next_pending().is_none(), "/up/a is still being made");
        // A failed mkdir releases what waits on it: the job then fails on
        // its own, with the server's reason, rather than waiting forever.
        m.mark(mid, TransferState::Failed("denied".into()));
        assert_eq!(m.take_next_pending().unwrap().id, deep);
    }

    /// A second batch making the same folder queues its mkdir behind the
    /// first batch's remaining files. They must not wait for it: past the
    /// claim lookahead, nothing could reach that mkdir, and the queue would
    /// stall for good.
    #[test]
    fn a_later_mkdir_of_the_same_folder_holds_nothing_back() {
        let (m, _rx) = TransferManager::new(1);
        let first = m.enqueue_mkdir("/up".into()).unwrap();
        let files: Vec<u64> = (0..CLAIM_LOOKAHEAD + 1)
            .map(|i| {
                m.enqueue_upload(format!("/l/{i}").into(), format!("/up/{i}"))
                    .unwrap()
            })
            .collect();
        assert_eq!(m.take_next_pending().unwrap().id, first);
        m.mark(first, TransferState::Complete);
        let again = m.enqueue_mkdir("/up".into()).unwrap();
        for id in files {
            let j = m.take_next_pending().expect("the earlier files go first");
            assert_eq!(j.id, id);
            m.mark(id, TransferState::Complete);
        }
        assert_eq!(m.take_next_pending().unwrap().id, again);
    }

    /// A claim looks only at Pending jobs. With one waiting on a slow mkdir,
    /// the cursor stayed on it while the jobs behind it ran, and every claim
    /// walked past all of them again: quadratic over the batch, under the
    /// lock the renderer takes every frame.
    #[test]
    fn a_claim_does_not_walk_the_jobs_finished_behind_a_waiting_one() {
        let (m, _rx) = TransferManager::new(1);
        let dir = m.enqueue_mkdir("/up".into()).unwrap();
        assert_eq!(m.take_next_pending().unwrap().id, dir);
        let held = m
            .enqueue_upload("/l/held".into(), "/up/held".into())
            .unwrap();
        for i in 0..2000 {
            let id = m
                .enqueue_download(format!("/r/{i}"), format!("/l/{i}").into())
                .unwrap();
            assert_eq!(m.take_next_pending().unwrap().id, id);
            m.mark(id, TransferState::Complete);
        }
        assert!(m.take_next_pending().is_none(), "the upload still waits");
        let scanned = m.inner.lock().scanned;
        assert!(scanned <= 2, "looked at {scanned} jobs for one Pending");
        m.mark(dir, TransferState::Complete);
        assert_eq!(m.take_next_pending().unwrap().id, held);
    }

    /// Only jobs under an unfinished mkdir wait; the rest pass them, and
    /// the waiting ones are still claimed, in order, once free.
    #[test]
    fn jobs_elsewhere_pass_the_ones_that_wait() {
        let (m, _rx) = TransferManager::new(4);
        let dir = m.enqueue_mkdir("/up/a".into()).unwrap();
        let held = m.enqueue_upload("/l/1".into(), "/up/a/1".into()).unwrap();
        let other = m.enqueue_upload("/l/2".into(), "/up/b/2".into()).unwrap();
        let download = m.enqueue_download("/up/a/3".into(), "/l/3".into()).unwrap();
        assert_eq!(m.take_next_pending().unwrap().id, dir);
        assert_eq!(m.take_next_pending().unwrap().id, other);
        assert_eq!(
            m.take_next_pending().unwrap().id,
            download,
            "a download writes locally and waits for no remote mkdir",
        );
        assert!(m.take_next_pending().is_none());
        m.mark(dir, TransferState::Complete);
        assert_eq!(m.take_next_pending().unwrap().id, held);
        assert!(m.take_next_pending().is_none());
    }

    /// Finished jobs are dropped past `RETAINED_JOBS`, oldest first, and
    /// lookups by id keep working for the ones left.
    #[test]
    fn old_finished_jobs_are_dropped() {
        let (m, _rx) = TransferManager::new(1);
        let ids: Vec<u64> = (0..RETAINED_JOBS + 10)
            .map(|i| m.enqueue_mkdir(format!("/d{i}")).unwrap())
            .collect();
        // A live job at the front holds everything behind it.
        let first = m.take_next_pending().unwrap().id;
        for _ in 1..ids.len() {
            let j = m.take_next_pending().unwrap();
            m.mark(j.id, TransferState::Complete);
        }
        assert_eq!(m.snapshot().len(), ids.len(), "nothing passes a live job");

        m.mark(first, TransferState::Complete);
        assert_eq!(m.snapshot().len(), RETAINED_JOBS);
        assert!(m.job(ids[0]).is_none());
        assert!(m.job(ids[10]).is_some());
        assert_eq!(
            m.job(*ids.last().unwrap()).unwrap().id,
            *ids.last().unwrap()
        );

        let next = m.enqueue_mkdir("/later".into()).unwrap();
        assert_eq!(m.take_next_pending().unwrap().id, next);
        m.mark(next, TransferState::Complete);
        assert_eq!(m.job(next).unwrap().state, TransferState::Complete);
    }

    #[test]
    fn cancel_all_cancels_running_and_queued_jobs_only() {
        let (m, _rx) = TransferManager::new(1);
        let done = m.enqueue_mkdir("/done".into()).unwrap();
        let running = m.enqueue_mkdir("/running".into()).unwrap();
        let queued = m.enqueue_mkdir("/queued".into()).unwrap();
        m.take_next_pending();
        m.mark(done, TransferState::Complete);
        m.take_next_pending();
        assert_eq!(m.job(running).unwrap().state, TransferState::Active);
        assert_eq!(m.cancel_all(), (1, 1));
        assert_eq!(m.job(done).unwrap().state, TransferState::Complete);
        for id in [running, queued] {
            assert_eq!(m.job(id).unwrap().state, TransferState::Cancelled);
        }
    }

    /// The dispatcher marks a job Active, then spawns its worker and
    /// registers it. A cancel in between found no worker to stop: a single
    /// cancel said the job "had already finished", and a batch cancel or a
    /// disconnect left it running. It is now cancelled at once, and its
    /// worker is stopped as it registers, before it does anything.
    #[tokio::test]
    async fn a_job_cancelled_before_its_worker_registers_never_runs() {
        let (m, _rx) = TransferManager::new(1);
        let id = m.enqueue_mkdir("/a".into()).unwrap();
        m.take_next_pending();
        assert!(m.cancel(id), "a started job can be cancelled");
        assert_eq!(m.job(id).unwrap().state, TransferState::Cancelled);

        let worker = tokio::spawn(std::future::pending::<()>());
        m.register_active(id, worker.abort_handle());
        assert!(worker.await.unwrap_err().is_cancelled());
        assert!(
            !m.finish(id, TransferState::Complete),
            "nothing is left registered",
        );
    }

    /// A job with its worker running, as the dispatcher leaves it.
    fn running_job() -> (TransferManager, mpsc::UnboundedReceiver<TransferEvent>, u64) {
        let (m, rx) = TransferManager::new(1);
        let id = m.enqueue_mkdir("/a".into()).unwrap();
        m.take_next_pending();
        let worker = tokio::spawn(std::future::pending::<()>());
        m.register_active(id, worker.abort_handle());
        (m, rx, id)
    }

    /// How each job that ended was reported, in order.
    fn endings(rx: &mut mpsc::UnboundedReceiver<TransferEvent>) -> Vec<&'static str> {
        let mut seen = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                TransferEvent::Complete(_) => seen.push("complete"),
                TransferEvent::Failed { .. } => seen.push("failed"),
                TransferEvent::Cancelled(_) => seen.push("cancelled"),
                _ => {}
            }
        }
        seen
    }

    /// A worker used to end its job in two steps, each under its own hold
    /// of the lock: take its handle out, then mark the job. A cancel
    /// between the two found the job still Active, marked it cancelled and
    /// said so; the worker then marked it complete and said that too. The
    /// log read "cancelled" then "complete", and the checkpoint recorded a
    /// cancel for a file that had arrived. [`TransferManager::finish`] is
    /// both steps under one hold, so a cancel comes wholly before it or
    /// wholly after. These two tests are those two orders.
    #[tokio::test]
    async fn a_cancel_after_a_job_finished_finds_nothing_to_cancel() {
        let (m, mut rx, id) = running_job();

        assert!(m.finish(id, TransferState::Complete));
        assert!(!m.cancel(id), "it had already finished");

        assert_eq!(m.job(id).unwrap().state, TransferState::Complete);
        assert_eq!(endings(&mut rx), ["complete"]);
    }

    #[tokio::test]
    async fn a_job_cancelled_before_it_finished_stays_cancelled() {
        let (m, mut rx, id) = running_job();

        assert!(m.cancel(id));
        assert!(
            !m.finish(id, TransferState::Complete),
            "the worker's result came too late to count",
        );

        assert_eq!(m.job(id).unwrap().state, TransferState::Cancelled);
        assert_eq!(endings(&mut rx), ["cancelled"]);
    }

    /// A finished job frees its destination and reports its failure, as a
    /// marked one did.
    #[tokio::test]
    async fn finishing_a_job_frees_its_destination_and_reports_the_error() {
        let (m, mut rx) = TransferManager::new(1);
        let id = m.enqueue_download("/a".into(), "/tmp/x".into()).unwrap();
        m.take_next_pending();
        let worker = tokio::spawn(std::future::pending::<()>());
        m.register_active(id, worker.abort_handle());

        assert!(m.finish(id, TransferState::Failed("no such file".into())));

        m.enqueue_download("/a".into(), "/tmp/x".into())
            .expect("the destination is free again");
        let failure = std::iter::from_fn(|| rx.try_recv().ok()).find_map(|ev| match ev {
            TransferEvent::Failed { error, .. } => Some(error),
            _ => None,
        });
        assert_eq!(failure.as_deref(), Some("no such file"));
    }

    /// Each cancelled job is reported once. A job that the dispatcher
    /// claimed while a batch cancel was part way through used to be marked
    /// cancelled while it kept running, and then reported again when it
    /// finished.
    #[test]
    fn cancelling_reports_each_job_once() {
        let (m, mut rx) = TransferManager::new(1);
        for i in 0..3 {
            m.enqueue_mkdir(format!("/d{i}")).unwrap();
        }
        m.take_next_pending();
        while rx.try_recv().is_ok() {}
        assert_eq!(m.cancel_all(), (1, 2));
        let mut cancelled = 0;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, TransferEvent::Cancelled(_)) {
                cancelled += 1;
            }
        }
        assert_eq!(cancelled, 3);
        assert!(m.take_next_pending().is_none(), "nothing left to start");
    }

    fn manager() -> TransferManager {
        // The event receiver is dropped; every `send` then fails silently,
        // which is exactly what the production code already tolerates.
        TransferManager::new(4).0
    }

    // -- parallelism bounds ------------------------------------------------
    //
    // The dispatcher gates on `active >= manager.parallelism()`. A zero here
    // makes that `0 >= 0` on every iteration, so nothing is ever dispatched
    // and every transfer sits Pending forever with no error. The constructor
    // is the single point every caller goes through, so it — not the callers
    // — is where the range has to be enforced.

    #[test]
    fn new_clamps_zero_parallelism_to_one() {
        let (m, _rx) = TransferManager::new(0);
        assert_eq!(
            m.parallelism(),
            1,
            "zero would livelock the dispatcher rather than run serially",
        );
    }

    #[test]
    fn new_clamps_parallelism_to_the_documented_maximum() {
        let (m, _rx) = TransferManager::new(200);
        assert_eq!(m.parallelism(), crate::config::MAX_PARALLEL);
    }

    #[test]
    fn new_leaves_in_range_parallelism_alone() {
        let (m, _rx) = TransferManager::new(4);
        assert_eq!(m.parallelism(), 4);
    }

    // -- duplicate destinations ------------------------------------------------
    //
    // Two jobs writing one destination at once corrupt it: both stream into
    // the same `.blink-part`, and the first to finish renames it into place while
    // the other is still writing. So a destination is held from enqueue until
    // its job completes or fails, and a second job for it is refused.

    #[test]
    fn a_second_download_to_a_queued_destination_is_refused() {
        let m = manager();
        m.enqueue_download("/a".into(), "/tmp/x".into()).unwrap();
        assert_eq!(
            m.enqueue_download("/b".into(), "/tmp/x".into()),
            Err(EnqueueError::Duplicate),
        );
    }

    #[test]
    fn a_second_download_to_a_running_destination_is_refused() {
        let m = manager();
        m.enqueue_download("/a".into(), "/tmp/x".into()).unwrap();
        m.take_next_pending().expect("the first job starts");
        assert_eq!(
            m.enqueue_download("/a".into(), "/tmp/x".into()),
            Err(EnqueueError::Duplicate),
        );
    }

    #[test]
    fn a_destination_is_free_again_once_its_job_ends() {
        let m = manager();
        let done = m.enqueue_download("/a".into(), "/tmp/x".into()).unwrap();
        m.mark(done, TransferState::Complete);
        let failed = m
            .enqueue_download("/a".into(), "/tmp/x".into())
            .expect("a completed job no longer holds its destination");
        m.mark(failed, TransferState::Failed("boom".into()));
        m.enqueue_download("/a".into(), "/tmp/x".into())
            .expect("nor does a failed one");
    }

    #[test]
    fn a_cancelled_job_frees_its_destination() {
        let m = manager();
        let batch = m.allocate_batch_id();
        m.enqueue_download_batched("/a".into(), "/tmp/x".into(), batch)
            .unwrap();
        m.cancel_batch(batch);
        m.enqueue_download("/a".into(), "/tmp/x".into())
            .expect("a cancelled job no longer holds its destination");
    }

    #[test]
    fn uploads_are_held_by_their_remote_path() {
        let m = manager();
        m.enqueue_upload("/tmp/x".into(), "/r/x".into()).unwrap();
        assert_eq!(
            m.enqueue_upload("/tmp/y".into(), "/r/x".into()),
            Err(EnqueueError::Duplicate),
            "two uploads to one remote path write one `.blink-part` there",
        );
        m.enqueue_upload("/tmp/x".into(), "/r/other".into())
            .expect("one local source may go to two remote paths");
    }

    #[test]
    fn a_download_and_an_upload_do_not_hold_each_other() {
        let m = manager();
        m.enqueue_download("/r/x".into(), "/tmp/x".into()).unwrap();
        m.enqueue_upload("/tmp/x".into(), "/r/x".into())
            .expect("an upload's destination is remote, not local");
    }

    #[test]
    fn mkdirs_are_never_refused() {
        let m = manager();
        m.enqueue_mkdir("/r/d".into()).unwrap();
        m.enqueue_mkdir("/r/d".into())
            .expect("creating a directory twice is harmless");
    }

    #[test]
    fn is_in_flight_tracks_the_destination() {
        let m = manager();
        let key = destination_key(Direction::Download, "/a", Path::new("/tmp/x")).unwrap();
        assert!(!m.is_in_flight(&key));
        let id = m.enqueue_download("/a".into(), "/tmp/x".into()).unwrap();
        assert!(m.is_in_flight(&key));
        m.mark(id, TransferState::Complete);
        assert!(!m.is_in_flight(&key));
    }

    const LINUX: LocalNames = LocalNames {
        fold_case: false,
        fold_normalization: false,
    };
    const WINDOWS: LocalNames = LocalNames {
        fold_case: true,
        fold_normalization: false,
    };
    const MACOS: LocalNames = LocalNames {
        fold_case: true,
        fold_normalization: true,
    };

    #[test]
    fn local_destinations_fold_case_only_where_the_filesystem_does() {
        let upper = Path::new("/tmp/README");
        let lower = Path::new("/tmp/readme");
        assert_ne!(
            local_destination_key(upper, LINUX),
            local_destination_key(lower, LINUX),
            "a case-sensitive filesystem holds both",
        );
        assert_eq!(
            local_destination_key(upper, WINDOWS),
            local_destination_key(lower, WINDOWS),
            "a case-insensitive one holds one file under both names",
        );
    }

    /// `café` written composed (é as one code point) and decomposed (e plus
    /// a combining accent) are two names to a Linux server and one to APFS,
    /// so two downloads would land on one file and one would be lost.
    #[test]
    fn local_destinations_fold_unicode_normalization_only_on_macos() {
        let composed = Path::new("/tmp/caf\u{e9}");
        let decomposed = Path::new("/tmp/cafe\u{301}");
        assert_eq!(
            local_destination_key(composed, MACOS),
            local_destination_key(decomposed, MACOS),
        );
        assert_ne!(
            local_destination_key(composed, WINDOWS),
            local_destination_key(decomposed, WINDOWS),
            "NTFS keeps the two spellings apart",
        );
        assert_ne!(
            local_destination_key(composed, LINUX),
            local_destination_key(decomposed, LINUX),
        );
    }

    // -- which local folders fold case -----------------------------------
    //
    // Case folding was decided by the OS blink was built for: never on
    // Linux. But a Linux download folder can be vfat, exfat, NTFS, a CIFS
    // share or an ext4 directory with casefold set. `README` and `readme`
    // from one server folder then passed as two destinations, both ran,
    // the second rename landed on the first's file, both reported
    // complete, and one file was gone. The folder itself is now asked.

    #[test]
    fn a_folders_own_answer_decides_case_folding_over_the_os_default() {
        let upper = Path::new("/mnt/usb/README");
        let lower = Path::new("/mnt/usb/readme");
        let folding = LocalNames::decided(Some(true));
        assert_eq!(
            local_destination_key(upper, folding),
            local_destination_key(lower, folding),
            "one file under both names, whatever the OS",
        );
        let exact = LocalNames::decided(Some(false));
        assert_ne!(
            local_destination_key(upper, exact),
            local_destination_key(lower, exact),
            "a case-sensitive volume holds both, on macOS and Windows too",
        );
    }

    #[test]
    fn a_folder_with_no_answer_gets_the_os_default() {
        let names = LocalNames::decided(None);
        assert_eq!(names.fold_case, LocalNames::HERE.fold_case);
    }

    /// The probe decides case only: NTFS and exfat fold case and keep the
    /// two spellings of `café` apart.
    #[test]
    fn a_folders_answer_about_case_leaves_normalization_to_the_os_default() {
        for answer in [Some(true), Some(false), None] {
            assert_eq!(
                LocalNames::decided(answer).fold_normalization,
                LocalNames::HERE.fold_normalization,
            );
        }
    }

    /// A probe that answers from a table and counts how often it was asked.
    struct FakeFolders {
        answers: HashMap<&'static str, std::io::ErrorKind>,
        folding: &'static str,
        asked: std::cell::RefCell<Vec<PathBuf>>,
    }

    impl FakeFolders {
        /// `folding` folds case, every other folder doesn't, and the ones
        /// in `failing` can't be probed, for the reason given.
        fn new(folding: &'static str, failing: &[(&'static str, std::io::ErrorKind)]) -> Self {
            Self {
                answers: failing.iter().copied().collect(),
                folding,
                asked: Default::default(),
            }
        }

        fn probe(&self, folder: &Path) -> std::io::Result<bool> {
            self.asked.borrow_mut().push(folder.to_path_buf());
            let name = folder.to_str().unwrap();
            match self.answers.get(name) {
                Some(kind) => Err((*kind).into()),
                None => Ok(name == self.folding),
            }
        }
    }

    #[test]
    fn a_folder_is_probed_once_however_many_files_go_into_it() {
        let folders = FakeFolders::new("/mnt/usb", &[]);
        let mut known = CaseFolding::default();
        for _ in 0..3 {
            assert_eq!(
                known.of(Path::new("/mnt/usb"), &|f| folders.probe(f)),
                Some(true)
            );
            assert_eq!(
                known.of(Path::new("/home/u"), &|f| folders.probe(f)),
                Some(false)
            );
        }
        assert_eq!(folders.asked.borrow().len(), 2);
    }

    /// A folder download makes its subfolders as it goes, so most of a
    /// plan's destinations are in folders that don't exist when it is
    /// checked. A new folder behaves as the one it is made in.
    #[test]
    fn a_folder_not_made_yet_takes_the_answer_of_the_nearest_one_that_exists() {
        use std::io::ErrorKind::NotFound;
        let folders = FakeFolders::new(
            "/mnt/usb",
            &[
                ("/mnt/usb/new", NotFound),
                ("/mnt/usb/new/deeper", NotFound),
            ],
        );
        let mut known = CaseFolding::default();
        assert_eq!(
            known.of(Path::new("/mnt/usb/new/deeper"), &|f| folders.probe(f)),
            Some(true)
        );
        // The folders passed on the way up are known now too.
        assert_eq!(
            known.of(Path::new("/mnt/usb/new"), &|f| folders.probe(f)),
            Some(true)
        );
        assert_eq!(folders.asked.borrow().len(), 3, "{:?}", folders.asked);
    }

    /// A folder that exists and can't be written says nothing about its
    /// parent's volume either: it may be another one mounted there. It is
    /// asked again next time, when it may have been made writable.
    #[test]
    fn a_folder_that_cannot_be_written_has_no_answer_and_none_is_remembered() {
        use std::io::ErrorKind::PermissionDenied;
        let folders = FakeFolders::new("/mnt", &[("/mnt/ro", PermissionDenied)]);
        let mut known = CaseFolding::default();
        assert_eq!(known.of(Path::new("/mnt/ro"), &|f| folders.probe(f)), None);
        assert_eq!(known.of(Path::new("/mnt/ro"), &|f| folders.probe(f)), None);
        assert_eq!(
            *folders.asked.borrow(),
            [Path::new("/mnt/ro"), Path::new("/mnt/ro")],
            "the parent is not asked in its place",
        );
    }

    #[test]
    fn a_path_with_no_folder_that_exists_has_no_answer() {
        use std::io::ErrorKind::NotFound;
        let folders = FakeFolders::new(
            "/elsewhere",
            &[("gone/sub", NotFound), ("gone", NotFound), ("", NotFound)],
        );
        let mut known = CaseFolding::default();
        assert_eq!(known.of(Path::new("gone/sub"), &|f| folders.probe(f)), None);
        assert_eq!(known.of(Path::new(""), &|f| folders.probe(f)), None);
    }

    /// The probe on a real folder. A test can't mount a filesystem that
    /// folds case, so the folding answer is covered with the probe's answer
    /// passed in, above and below; here it is the true one for the temp
    /// folder, which on Linux is case-sensitive.
    #[test]
    fn the_probe_answers_for_a_real_folder_and_leaves_nothing_in_it() {
        let home = crate::paths::test_home();
        let folds = probe_folds_case(home.path()).expect("a writable folder can be probed");
        #[cfg(target_os = "linux")]
        assert!(!folds, "the temp folder keeps README and readme apart");
        let _ = folds;
        let left: Vec<_> = std::fs::read_dir(home.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn the_probe_fails_for_a_folder_that_does_not_exist_without_making_it() {
        let home = crate::paths::test_home();
        let missing = home.path().join("not-yet");
        let err = probe_folds_case(&missing).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(!missing.exists());
    }

    #[cfg(unix)]
    #[test]
    fn the_probe_fails_for_a_folder_that_cannot_be_written() {
        use std::os::unix::fs::PermissionsExt as _;
        if rustix::process::geteuid().is_root() {
            eprintln!("skipped: root can write anywhere");
            return;
        }
        let home = crate::paths::test_home();
        let dir = home.path().join("ro");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = probe_folds_case(&dir);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    /// The whole of it, with the folder's answer given: the second spelling
    /// is refused when queued, and the two are one destination to the check
    /// that names a batch's colliding files before any is queued.
    #[test]
    fn two_spellings_of_a_name_are_one_destination_in_a_folder_that_folds_case() {
        let home = crate::paths::test_home();
        assume_folds_case(home.path(), true);
        let (upper, lower) = (home.path().join("README"), home.path().join("readme"));
        assert_eq!(
            destination_key(Direction::Download, "/r/README", &upper),
            destination_key(Direction::Download, "/r/readme", &lower),
        );

        let m = manager();
        m.enqueue_download("/r/README".into(), upper).unwrap();
        assert_eq!(
            m.enqueue_download("/r/readme".into(), lower),
            Err(EnqueueError::Duplicate),
        );
    }

    /// Files bound for a subfolder the download has yet to make collide
    /// too, as do two spellings of that subfolder's own name.
    #[test]
    fn spellings_collide_under_a_folding_folder_before_their_subfolder_exists() {
        let home = crate::paths::test_home();
        assume_folds_case(home.path(), true);
        let key = |local: &str| {
            destination_key(Direction::Download, "/r", &home.path().join(local)).unwrap()
        };
        assert_eq!(key("docs/README"), key("docs/readme"));
        assert_eq!(key("docs/a"), key("Docs/a"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn two_spellings_of_a_name_both_download_into_a_case_sensitive_folder() {
        let home = crate::paths::test_home();
        let m = manager();
        m.enqueue_download("/r/README".into(), home.path().join("README"))
            .unwrap();
        m.enqueue_download("/r/readme".into(), home.path().join("readme"))
            .expect("the temp folder holds both");
    }

    /// A job gives back the destination it was queued under, not one worked
    /// out again when it ends: a folder made meanwhile, or one that became
    /// writable, could answer differently by then, and the destination
    /// would have stayed taken for good.
    #[test]
    fn a_finished_download_frees_the_destination_it_was_queued_under() {
        let home = crate::paths::test_home();
        let local = home.path().join("README");
        assume_folds_case(home.path(), true);
        let m = manager();
        let key = destination_key(Direction::Download, "/r/README", &local).unwrap();
        let id = m
            .enqueue_download("/r/README".into(), local.clone())
            .unwrap();

        assume_folds_case(home.path(), false);
        m.mark(id, TransferState::Complete);

        assert!(!m.is_in_flight(&key));
        assume_folds_case(home.path(), true);
        m.enqueue_download("/r/README".into(), local)
            .expect("the destination is free again");
    }

    /// Have every key made from here on take `folder` to fold case, or not.
    fn assume_folds_case(folder: &Path, folds: bool) {
        CASE_FOLDING
            .lock()
            .known
            .insert(folder.to_path_buf(), folds);
    }

    #[test]
    fn remote_destinations_never_fold_case() {
        assert_ne!(
            destination_key(Direction::Upload, "/r/README", Path::new("/l")),
            destination_key(Direction::Upload, "/r/readme", Path::new("/l")),
        );
    }

    #[test]
    fn the_queue_cap_refuses_past_its_limit_and_frees_as_jobs_start() {
        let m = TransferManager::with_queue_cap(1, 2);
        m.enqueue_download("/a".into(), "/tmp/a".into()).unwrap();
        m.enqueue_download("/b".into(), "/tmp/b".into()).unwrap();
        assert_eq!(
            m.enqueue_download("/c".into(), "/tmp/c".into()),
            Err(EnqueueError::QueueFull),
        );
        m.take_next_pending().unwrap();
        m.enqueue_download("/c".into(), "/tmp/c".into())
            .expect("the cap counts pending jobs, and one has started");
    }

    #[test]
    fn active_jobs_returns_only_running_ones() {
        let m = manager();
        let queued = m.enqueue_download("/a".into(), "/tmp/a".into()).unwrap();
        m.enqueue_download("/b".into(), "/tmp/b".into()).unwrap();
        let done = m.enqueue_download("/c".into(), "/tmp/c".into()).unwrap();

        m.mark(queued, TransferState::Active);
        m.mark(done, TransferState::Complete);

        let active = m.active_jobs();
        assert_eq!(active.len(), 1, "pending and complete must be excluded");
        assert_eq!(active[0].id, queued);
    }

    #[test]
    fn active_jobs_is_empty_when_nothing_runs() {
        let m = manager();
        m.enqueue_download("/a".into(), "/tmp/a".into()).unwrap();
        assert!(m.active_jobs().is_empty(), "a pending job is not active");
    }

    #[test]
    fn active_jobs_does_not_grow_with_finished_history() {
        // The whole point of filtering under the lock: a long tail of
        // completed jobs must not inflate what the render path clones.
        let m = manager();
        for i in 0..500 {
            let id = m
                .enqueue_download(format!("/f{i}"), format!("/tmp/f{i}").into())
                .unwrap();
            m.mark(id, TransferState::Complete);
        }
        let running = m
            .enqueue_download("/live".into(), "/tmp/live".into())
            .unwrap();
        m.mark(running, TransferState::Active);

        assert_eq!(m.active_jobs().len(), 1);
        assert_eq!(m.snapshot().len(), 501, "history itself is still retained");
    }

    #[test]
    fn batch_counts_splits_active_and_pending() {
        let m = manager();
        let batch = m.allocate_batch_id();
        let a = m
            .enqueue_download_batched("/a".into(), "/tmp/a".into(), batch)
            .unwrap();
        let b = m
            .enqueue_download_batched("/b".into(), "/tmp/b".into(), batch)
            .unwrap();
        m.enqueue_download_batched("/c".into(), "/tmp/c".into(), batch)
            .unwrap();

        m.mark(a, TransferState::Active);
        m.mark(b, TransferState::Complete);

        // a is Active, b is Complete (counted in neither), c is Pending.
        assert_eq!(m.batch_counts(batch), (1, 1));
    }

    #[test]
    fn batch_counts_ignores_other_batches_and_loose_jobs() {
        let m = manager();
        let mine = m.allocate_batch_id();
        let theirs = m.allocate_batch_id();
        m.enqueue_download_batched("/a".into(), "/tmp/a".into(), mine)
            .unwrap();
        m.enqueue_download_batched("/b".into(), "/tmp/b".into(), theirs)
            .unwrap();
        m.enqueue_download("/loose".into(), "/tmp/loose".into())
            .unwrap();

        assert_eq!(m.batch_counts(mine), (0, 1));
        assert_eq!(m.batch_counts(theirs), (0, 1));
    }

    #[test]
    fn queue_counts_splits_active_from_pending() {
        let m = manager();
        let a = m.enqueue_download("/a".into(), "/tmp/a".into()).unwrap();
        let b = m.enqueue_download("/b".into(), "/tmp/b".into()).unwrap();
        m.enqueue_download("/c".into(), "/tmp/c".into()).unwrap();
        m.mark(a, TransferState::Active);
        m.mark(b, TransferState::Complete);

        // a Active, b Complete (counted in neither), c Pending.
        assert_eq!(m.queue_counts(), (1, 1));
    }

    #[test]
    fn queue_counts_sees_queued_work_with_nothing_running() {
        // The case the confirmations used to miss entirely: a large batch sat
        // queued behind the concurrency limit still gets thrown away on quit.
        let m = manager();
        for i in 0..50 {
            m.enqueue_download(format!("/f{i}"), format!("/tmp/f{i}").into())
                .unwrap();
        }
        assert_eq!(m.queue_counts(), (0, 50));
    }

    #[test]
    fn queue_counts_ignores_finished_history() {
        let m = manager();
        for i in 0..20 {
            let id = m
                .enqueue_download(format!("/f{i}"), format!("/tmp/f{i}").into())
                .unwrap();
            m.mark(id, TransferState::Complete);
        }
        assert_eq!(m.queue_counts(), (0, 0), "nothing left to cancel");
    }

    #[test]
    fn batch_counts_unknown_batch_is_zero() {
        let m = manager();
        m.enqueue_download("/a".into(), "/tmp/a".into()).unwrap();
        assert_eq!(m.batch_counts(9999), (0, 0));
    }
}
