# Backlog

Things worth doing that nothing is currently blocked on. Each entry should say
enough to restart cold, and no more — if an item grows past that, it wants a
spec in `docs/superpowers/specs/` instead.

---

## `ssh-key` reaches a release

Watch `russh` rather than `ssh-key` directly: it pins it with an exact `=`
requirement, so it moves when russh moves. blink is on a pre-release
(`ssh-key 0.7.0-rc.13`).

`rsa` is done: russh 0.65.2 relaxed its pin to `rsa 0.10`, the lockfile is on
`rsa 0.10.0`, and the RUSTSEC-2023-0071 ignore and README caveat are gone.

Last checked 2026-12-10: russh 0.66.1, the latest and what blink is on, pins
`ssh-key =0.7.0-rc.13`. `ssh-key 0.7.0` is out, but no russh release uses it
yet.

## russh can't load an encrypted legacy-PEM ECDSA key

Found while pinning the passphrase errors (`key_needs_passphrase` in
`sftp.rs`): an ECDSA key written by `ssh-keygen -t ecdsa -m PEM` with a
passphrase (`BEGIN EC PRIVATE KEY`, `Proc-Type: 4,ENCRYPTED`) fails to
load even with the right passphrase. russh 0.64.1 decrypts it, then
parses the result as PKCS#1 and reports "unexpected ASN.1 DER tag:
expected INTEGER, got OCTET STRING". The user sees a load error, not a
passphrase prompt. The same key in OpenSSH or PKCS#8 format loads fine,
and `ssh-keygen -p -f <key>` converts it to OpenSSH. The unencrypted
form of the same key loads. Upstream's bug, still there in russh 0.66.1
(checked 2026-12-10: `decode_pkcs5` parses every decrypted key as RSA
PKCS#1) and not yet reported. There's nothing for blink to do
beyond, at most, naming the workaround in the error.

## Remote names that aren't UTF-8

Found in the full audit (2026-12-10). russh-sftp is built without its
`raw-string` feature, so `SftpString` is `String` and a remote name that
isn't valid UTF-8 arrives lossily decoded. The listing shows it, but every
operation on it addresses the decoded name, which isn't the file's, and
fails as not found. FTP has the same limit. Fixing it means turning
`raw-string` on and carrying raw bytes through every remote path: the
`Transport` trait, `join_remote`, transfer jobs, checkpoints. That's large
for names that are rare on servers in use.

## FTP uploads into folders that don't allow renaming

Found in the `ftp_impl.rs` audit (2026-11-19); left as it is for now.
Every FTP/FTPS upload is stored as `<name>.<hash>.blink-part` and renamed
into place (`ftp_upload` → `ftp_rename`), so an interrupted upload never
leaves a truncated file under the real name. Anonymous "incoming" folders
typically allow `STOR` but refuse `RNFR`/`RNTO` and `DELE`: there every
upload fails at the rename, and leaves a `.blink-part` the login can't
remove either.

Options weighed so far:

- **Upload again straight to the final name** when the rename is refused
  for permission reasons and nothing is in the way. Works, but costs a
  second full transfer and the truncation protection, and only on servers
  that leave no other way.
- **Upload straight to the final name from the start** for a folder known
  to refuse renames: needs a way to know (a per-connection memory after the
  first refusal, or a session setting).
- **Keep refusing**, with an error that says why and names the stranded
  partial.

Whatever is chosen, the stranded `.blink-part` needs a story too: the
checkpoint discard tries to delete it, and that `DELE` is refused as well.

## Pasted text is typed as keystrokes

Found in the `tui/event.rs` audit (2026-11-20). blink never enables
bracketed paste, and `EventStream::next` drops `Event::Paste` anyway, so a
terminal delivers a paste as one key event per character, a newline as
Enter. A two-line paste into the rename prompt submits it with the first
line, and the rest lands on the main view as commands: on the remote pane,
`D` opens the delete prompt and `y` confirms it, so `report⏎Daily summary`
renames the file and then deletes it. `q`, `c`, `C` and the rest act too.

Plan: `EnableBracketedPaste` in `tui/mod.rs` beside `EnableMouseCapture`
(and its `Disable` on every exit path); pass `Event::Paste` through
`event.rs`; in the App, insert it into whichever text field is open with
newlines and control characters stripped, and ignore it when none is.
crossterm has no bracketed paste for the Windows console, so a paste there
still arrives as keys; Windows Terminal delivers it that way regardless.

## A terminal error skips the run loop's cleanup

Found in the `tui/event.rs` audit (2026-11-20). `events.next().await?` in
`App::run` (`tui/app/mod.rs`), like `terminal.clear()?`, `terminal.draw()?`
and `self.after_draw(terminal)?` beside it, returns straight out of `run`, past the dispatcher shutdown and
`flush_checkpoints()` after the loop. crossterm reports a failed terminal
read (the terminal going away) as an error. Checkpoint marks are batched,
so the jobs finished since the last flush are lost and transferred again on
resume: repeated work, not corruption. Fix: break out of the loop with the
error, run the cleanup, then return it.

## Uploads read through a symlink planted after the walk

Found in the `tui/plan.rs` audit (2026-11-20). `walk_local` skips symlinks,
but only when it looks. Each upload later opens its source with a plain
`tokio::fs::File::open` (`sftp.rs` `upload`, `ftp_impl.rs` `ftp_upload`),
which follows one. In a folder other users can write to (`/tmp`, a shared
project folder), someone can swap a planned file for a symlink to, say,
`~/.ssh/id_ed25519` between the walk and the upload, a window that includes
however long the overwrite prompt stays open. blink then uploads the key's
contents under the planned name, to a server that person may be able to
read. The download side already refuses other users' symlinks.

Plan: open upload sources with `O_NOFOLLOW` on Unix, as `open_part` opens a
download's partial, and check the open file is a regular file. Decide what a
single-file upload of a symlink the user picked does: it is followed today,
which is reasonable for one they chose. Windows needs privilege to make
symlinks, so it gets no equivalent.

## Features with no tests

From `cargo llvm-cov` on 2026-12-10 (94.6% of lines, 94.2% of functions;
up from 93% and 92% on 2026-11-17). Re-run it before picking one up;
`cargo llvm-cov report --text` marks each line run zero times. The
app-driven transfer starts (`start_upload_walk`, `start_download_walk`,
`confirm_overwrite_proceed`) are covered now, bar their "not connected" and
"nothing selected" guards. In rough order of value:

- **App events.** `tui/app/events.rs` is at 74%. Unrun:
  - `TransferEvent::Started` marking the job `in_progress` in its
    checkpoint, which resume relies on;
  - the plain-FTP warning logged on every `ftp://` connect, which the
    README's Security section promises;
  - most of `Connected`: the session's `local_dir` (and the log line when
    it's missing), the failed FTPS pin save;
  - `ConnectKeyNeedsPassphrase` after a wrong passphrase;
  - `LocalListFailed`, `Renamed`, `WalkFailed`, and `WalkComplete`'s
    skipped-symlink and non-UTF-8 lines;
  - `ViewLoaded` for an image (choosing the protocol, or why there is
    none) and for an NFO;
  - `RemotePartsRemoved`.
- **Things that need a real terminal.** `App::run`, `tui::run` and
  `run_with_session`, raw mode, the panic hook's UI-thread check,
  `viewer::after_draw` (writes to stdout) and `main`'s dispatch. The
  escape sequences for entering and leaving the screen are covered;
  the rest would need a pseudo-terminal harness.
