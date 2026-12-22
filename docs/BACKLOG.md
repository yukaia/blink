# Backlog

Things worth doing that nothing is currently blocked on. Each entry should say
enough to restart cold, and no more — if an item grows past that, it wants a
spec in `docs/superpowers/specs/` instead.

---

## russh can't load an encrypted legacy-PEM ECDSA key

Found while pinning the passphrase errors (`key_needs_passphrase` in
`sftp.rs`): an ECDSA key written by `ssh-keygen -t ecdsa -m PEM` with a
passphrase (`BEGIN EC PRIVATE KEY`, `Proc-Type: 4,ENCRYPTED`) fails to
load even with the right passphrase. russh 0.64.1 decrypts it, then
parses the result as PKCS#1 and reports "unexpected ASN.1 DER tag:
expected INTEGER, got OCTET STRING". The user sees a load error, not a
passphrase prompt. The same key in OpenSSH or PKCS#8 format loads fine,
and `ssh-keygen -p -f <key>` converts it to OpenSSH. The unencrypted
form of the same key loads. Upstream's bug, still there in russh 0.66.2
(checked 2026-12-19: `decode_pkcs5` parses every decrypted key as RSA
PKCS#1) and not yet reported. blink's load error now names the
workaround (`load_key`, pinned by `ECDSA_PEM_KEY_ENCRYPTED`); drop that,
and the README's caveat under Connectivity, once a russh release loads
the key. What's left is reporting it upstream.

Legacy-PEM keys under any cipher but AES-128-CBC (`openssl genrsa
-traditional -aes256`, say) don't load either: russh's
`decode_secret_key` knows only that header and parses the rest as plain
keys. blink names the same workaround (`unsupported_pem_cipher`); drop
that too once russh reads them, and report it with the other.

## Remote names that aren't UTF-8

Found in the full audit (2026-12-10). russh-sftp is built without its
`raw-string` feature, so `SftpString` is `String` and a remote name that
isn't valid UTF-8 arrives lossily decoded. The listing shows it, but every
operation on it addresses the decoded name, which isn't the file's, and
fails as not found. FTP has the same limit. Fixing it means turning
`raw-string` on and carrying raw bytes through every remote path: the
`Transport` trait, `join_remote`, transfer jobs, checkpoints. That's large
for names that are rare on servers in use.

## Check pasting on a real Windows console

The Windows console has no bracketed paste in crossterm, so a paste
arrives as keys, a newline as Enter: a two-line paste into the rename
prompt submitted it and ran the rest as commands on the main view (`D`
then `y` deleted the file just renamed). Since 2026-12-10, on Windows,
`tui::event::read_burst` reads the keys already waiting behind each one,
and a burst of text keys (`burst_as_paste`) becomes one `Event::Paste`:
put into the open text field, newlines dropped, or ignored on the main
view. Tested on Linux with a scripted stream only.

To check on Windows, in Windows Terminal and the old console host: paste
two lines into the rename prompt (should stay open, holding both lines'
text); paste on the main view (nothing should happen); hold an arrow key
(still moves); type quickly in a text field and press Enter (submits).
The assumption to confirm is that a paste's key records are all queued
by the time the first is read. Were they delivered in pieces, a newline
in a later piece would still be Enter.

## Features with no tests

From `cargo llvm-cov` on 2026-12-10: 95.3% of lines, 94.2% of functions.
Re-run it before picking one up; `cargo llvm-cov report --text` marks each
line run zero times. Apart from test-only stubs, this is what no test
runs:

- `run_one`'s return when a cancel lands between a job finishing and it
  being marked, and a worker whose start signal never comes. Both are
  races the code closes; forcing either needs a pause point in the
  dispatcher.
- The "no image preview: <why>" line, which depends on the terminal's
  environment variables (`TMUX` and the like): a test would have to set
  them for the whole process.
- Two checkpoint-flush failures that go only to the debug log.
- **Things that need a real terminal.** `App::run`'s normal path (its
  cleanup after a terminal error is covered), `tui::run` and
  `run_with_session`, raw mode, the panic hook's UI-thread check,
  `viewer::after_draw` (writes to stdout) and `main`'s dispatch. The
  escape sequences for entering and leaving the screen are covered;
  the rest would need a pseudo-terminal harness.

## Findings from the code audit of 2026-12-21

Every `.rs` file was read on its own. Nothing critical turned up. Line
numbers are as of `eb034bd`. Rechecked on 2026-12-22, and the bugs fixed
then. The sections below were mostly, not wholly, rechecked, and no
performance item has been measured.

### Duplication

- The size-capped read: `config::read_capped`, a copy in `session.rs`,
  and `theme.rs`.
- The six-arm enqueue match in `dispatch_plan` and
  `enqueue_checkpoint_job`. `dispatch_plan` could call the latter with
  its `ck_jobs`. The destination-key match in
  `drop_duplicate_destinations` and `checkpoint_job_destination`.
- `WalkComplete`'s unencodable message repeats `report_lossy_names`.
- The basename idiom `.rsplit('/').find(|s| !s.is_empty())` is written
  out about 7 times in `tui/app/events.rs` and `actions.rs`.
- The `Progress` match pattern in `event.rs`, in both
  `EventStream::next` and `drain_progress`. The `tokio::select!` body
  there is mis-indented, and rustfmt skips macros.

### Performance

- `transfer.rs`: `listed_count`, `listed_jobs` and `queue_counts` scan
  every job each frame to find the active ones (up to 100k pending).
  The `pending` set was meant to stop exactly this. Keep an active set.
- `state.rs` `set_entries`: `selected.retain(any(..))` is
  O(selected × entries) per refresh. `passes_filter` lowercases the query
  for every row.
- `plan.rs` `find_upload_conflicts`: O(files × listing) per folder.
- `push_log` re-wraps all 500 entries per line while the log is
  scrolled back.

### Nits

- `checkpoint.rs`: `#[derive(Default)]` on its own line; a test module
  named `audit2_tests`.
