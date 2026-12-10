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
PKCS#1) and not yet reported. blink's load error now names the
workaround (`load_key`, pinned by `ECDSA_PEM_KEY_ENCRYPTED`); drop that,
and the README's caveat under Connectivity, once a russh release loads
the key. What's left is reporting it upstream.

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
