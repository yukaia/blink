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

Legacy-PEM RSA keys encrypted with AES-256 (`openssl genrsa -traditional
-aes256`, `DEK-Info: AES-256-CBC`) don't load either. russh's
`decode_secret_key` recognises only the `AES-128-CBC` header, so it parses
the ciphertext as a plain key. blink never asks for the passphrase and
shows a PKCS#1 ASN.1 error, with or without one (reproduced 2026-12-22;
the AES-128 form works). Until russh reads them, `load_key` could name the
`ssh-keygen -p` workaround as it does for ECDSA, and the README's caveat
should cover them.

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
numbers are as of `eb034bd`. Rechecked on 2026-12-22: the bugs marked
"reproduced" were run in a throwaway test, the other bugs confirmed by
reading. The later sections were mostly, not wholly, rechecked, and no
performance item has been measured.

### Bugs

- **A failed checkpoint move can mark another batch's jobs done**
  (`move_checkpoints`, `tui/app/checkpoint_glue.rs:117`; reproduced).
  After `rename_session` it loads the checkpoint under the new name and
  takes it for the moved one. If the move failed (a full disk, say) and
  the new name already had a checkpoint for the same server, that is
  another batch's, and this batch's job indexes then mark its entries: a
  resume of that batch skips files never transferred. Rare. Fix: load the
  new name only for a direction whose move succeeded, which means
  `rename_session` reporting success per kind.
- **`..` sorts below some local folders** (reproduced). `read_local_entries`
  (`tui/app/panes.rs`) pushes the parent row before the dirs-first /
  `display_name` sort. A folder whose name starts with a byte below `.`
  (space `! # $ % & ' ( ) + , -`) lands above it. The remote pane does
  it right: `build_remote_pane_entries` (`tui/app/mod.rs`) sorts, then
  prepends. The sort closure is written out in both places, which is how
  they drifted. A shared helper that sorts and then prepends fixes both.
- **Ctrl+S under a new name moves the checkpoints but keeps the old
  file** (`handle_save_session`, `tui/app/handlers.rs`). It's a "save
  as" (no delete of the old session), yet `move_checkpoints(old, new)`
  takes the old session's unfinished batches. Fine for an ad-hoc
  session, whose old name has no file. The move is deliberate, so that `r`
  still finds the running batch; what to do for a saved session is a
  decision to make, not a plain fix. The edit-form rename is consistent:
  it deletes the old file and moves the checkpoints.
- **An empty `host` passes `Session::validate` / `load_from`**
  (`session.rs`; reproduced). `from_url` and the form (`actions.rs:109`)
  refuse it, but validate's doc says invariants live there, not in each
  form.
- **`App::new` swallows an unreadable sessions directory**
  (`Session::list_all_detailed().ok()`, `tui/app/mod.rs`). The selector
  says "no saved sessions". `reload_sessions` logs the same error, so
  this belongs in `startup_warnings`.
- **`read_to_bytes` maps an SFTP failure mid-read to `Io`**
  (`transport/sftp.rs`). It uses `read_to_end(..)?` rather than
  `map_sftp`, so a dropped connection during a preview isn't
  `Disconnected` and loses the op and path. Its over-limit error doesn't
  name the file, while FTP's says `retr {path}: …`.

### Hardening, no live bug

- **FTP `close()` has no QUIT deadline of its own**
  (`transport/ftp_impl.rs`). Every production caller goes through the
  dispatcher's `close_within`, so nothing hangs today; a new caller could.
  `timed_ftp("quit", "", self.stream.quit())` would cover it.
- **`remove_orphan_parts` deletes the sidecar even when the partial's
  removal failed** (`checkpoint.rs`; reproduced). Harmless: that partial
  was due for deletion, and a later sweep still may delete it.
- **`rename_one` leaves jobs in two checkpoints** if the write under the
  new name works and the remove of the old file, in the same folder, then
  fails (`checkpoint.rs`). Very unlikely. The failure is reported, but not
  that the jobs are now in both.

### Errors with no path

`BlinkError::Io(#[from])` carries no path, so a bare `?` on local I/O
shows "io error: Permission denied (os error 13)". The code next to it
usually names the file (FTP's "write {part}: …", known_hosts'
`read_error`). Bare sites:
- `sftp.rs` download: `create_dir_all`, `open_part`, `flush`,
  `sync_all`, `pipelined_download`'s `write_all`; upload:
  `read_local_full`.
- `ftp_impl.rs`: `create_dir_all`, `open_part`, `ftp_store`'s
  `local.read`.
- `transport/mod.rs`: `finish_download`'s `symlink_metadata`.
- `known_hosts.rs` `append`: open, write, sync, `sync_parent_dir`. This
  one reaches the user through the host-key prompt.
- `checkpoint.rs` `load_from` and `remove`: neither the size-limit nor
  the parse error names the file.
- `theme.rs` `load_from`.

### Stale or wrong docs

- `plan.rs:349-351`: `walk_local`'s doc sits on top of `upload_source`'s
  doc, and `walk_local` has none.
- `tui/app/transfers.rs`: `start_selected_uploads` says it checks the
  "cached remote listing", but it lists afresh. The download walk's phase-1
  comment says local mkdirs are "handled inside walk_remote", but they
  come from `local_dirs` and `create_local_dirs`. Phase 2 says "sync I/O",
  but `find_download_conflicts` is async.
- `config.rs` `validate_theme_name`: the doc describes an allowlist, but
  the code is a denylist (spaces, unicode and `+` pass).
- `sftp.rs` `load_key` (~802): says "still so in 0.66.1", but it's 0.66.2.
- `RemoteEntry.modified` (`transport/mod.rs`): says FTP's LIST has no
  date. It does; blink just doesn't use it.
- `App::disconnect`: the doc's steps 1-4 don't match the body's 1-5.
- `session.rs` module doc: the example INI has no `[tls]` section.
- `views.rs:1146-1149`: an orphaned "Save current session" header, and
  `save_session` has none.
- Unwrapped long doc lines: `CONNECT_TIMEOUT` (`transport/mod.rs`),
  `PreviewError::TooLarge` (`preview.rs`), `checkpoint.rs` `append` and
  module doc line 40.

### Inconsistencies

- **Symlinks.** `config::save_setting` follows a symlinked `config.ini`
  (`write_target`). `Session::save` and known_hosts' `remove_host` call
  `atomic_write` on the link path and replace it with a plain file.
- **Leftover `.lock` files.** `settle_checkpoint`, `resume_walk`'s
  "already complete" path and `discard` remove the json but not the lock
  beside it. `list_and_clean` removes both. Don't just delete it in the
  other places: unlinking a lock file another blink has open lets two
  each hold "the" lock. Leaving it may be right, and `list_and_clean` the
  one to change.
- **Host formats.** The FTPS cert prompt shows `host:port`. SSH's prompt
  shows the known_hosts form (`host`, or `[host]:port`). The
  "connecting to" and "disconnected from" log lines build
  `user@host:port` by hand. `blink sessions` brackets IPv6;
  `views::session_target` doesn't.
- **FTPS prompt timeout is silent.** SFTP logs "host-key decision timed
  out — rejecting".
- **Cancelled state.** `TransferEvent::Cancelled` exists to avoid
  matching strings, but the job state is still `Failed("cancelled")`. A
  `TransferState::Cancelled` would fix it.
- **Test-only helpers** in `transfer.rs` are split between
  `#[cfg(test)]` and `#[allow(dead_code)]` (`snapshot`, `pending_jobs`,
  `set_parallelism`).
- **`HostKeyDecision` and `HOST_KEY_DECISION_TIMEOUT`** live in
  `transport::sftp` but FTPS uses them too. They belong in
  `transport/mod.rs`.
- **`ftp_rename_into_place`'s `_ =>`** catches `Disconnected` and keeps
  renaming on a dead connection.
- **FTP recursive delete** skips unparsable LIST lines silently. List
  and metadata count them and warn.
- **`validate_network_field`** labels errors `session.remote_dir …` even
  for `blink connect` URLs.
- **The browsing connection** is dropped on disconnect, while workers
  get `close_within`. A spawn with a deadline would close it politely
  without holding the UI loop.
- **`leave_screen`** (`tui/mod.rs`) stops at its first `?`, leaving paste
  on and the cursor hidden. The restore-failure message uses a
  `blink:` prefix where main uses `error:`/`warning:`.
- **`views.rs`:**
  - The mismatch modal's `blink known-hosts remove {host}` isn't
    shell-quoted.
  - `render_modal` measures the title with `chars().count()`, not
    display width.
  - `protocol_style` hard-codes `Ftp` instead of calling `is_cleartext()`.
  - edit_session's `parallel` field skips `shown()`.
  - `visible_count` is computed for every pane but used in one arm.
- **`viewer.rs`:** `image_area` duplicates `views::viewer`'s layout
  math. `after_draw` writes to the real stdout, not through backend `B`.
- **`controls.rs` `save_session_theme`** sets `current.theme` before the
  save, so a failed save leaves memory and disk apart. The failure is
  logged.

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
