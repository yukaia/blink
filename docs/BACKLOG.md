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
PKCS#1) and not yet reported. russh 0.67.1 is out since and not yet
checked. blink's load error now names the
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

## Backslashes in session, config and theme files

Found in the third audit (2026-12-31). The INI parser reads a backslash
as the start of an escape, so a hand-written `key_path =
C:\Users\me\.ssh\id_ed25519` loads as `C:Usersme.sshid_ed25519`, and
in `username = CORP\alice` the `\a` becomes a control character. Files blink writes are
fine: it doubles them. The README now says to write `\\`. Reading
backslashes literally instead would change what existing files mean (a
doubled backslash would load as two), so it is a format change to decide
on, not a fix to slip in.

## FTP names that start with a space

Found in the third audit (2026-12-31). suppaftp's listing parser takes
any run of spaces before the name as the separator, so a file named ` x`
is listed as `x`, and every operation then addresses `x`. Getting the
spaces back means assuming one space exactly sits between the date and
the name; a server that pads with two would have every name gain a
space. Upstream's parser to fix, or MLSD to use where a server has it.

## A paste on a Unix terminal without bracketed paste

Found in the third audit (2026-12-31). Where the terminal ignores
bracketed paste, a paste arrives as keys: a newline submits an open
prompt and the rest runs as commands. The Windows guard (`read_burst`)
can't be used as it is, because where bracketed paste works a burst of
keys with a newline in it is type-ahead delivered in a clump (`name`,
Enter, `j` over a slow link), and no rule on the keys tells the two
apart. The sound way is to ask the terminal whether mode 2004 is on
(DECRQM); crossterm 0.29 reads the reply as an unfinished sequence, so
it needs support there or a probe before crossterm starts.

## Small limits left by the third audit's fixes

- The password answered to a keyboard-interactive prompt is handed to
  russh by value and isn't wiped; nor is what russh copies while decoding
  a key.
- An SFTP listing stopped at the 64 MiB cap leaves its directory handle
  open on the server until the connection closes: the handle is
  russh-sftp's.
- Case folding is asked of the download folder, Unicode normalization is
  not: ext4 with casefold on Linux can still lose one of a composed and a
  decomposed spelling of a name.
- The replace step of an upload runs to its end through a cancel, and
  quitting gives it 5 seconds (`transport::EXIT_REPLACE_WAIT`). One that
  takes longer, on a server slow to answer, is still cut off where it
  stands, as is one under way when a second signal or a crash ends blink:
  the old file may then be left beside its name, ending `.blink-old`.
  blink says so when the wait runs out.
- Only a replace that moves the old file aside is tracked on SFTP. A
  single rename request on the wire when its upload is cancelled
  (`posix-rename`, or the plain rename tried first) is not, so the same
  file queued again doesn't wait for its answer. The request was sent
  before the cancel and nothing follows it, so it would take a server
  answering one connection's request after another's later ones to
  matter.
- A signal sent between the run loop ending and the terminal being
  restored (while the dispatcher shuts down and checkpoints are written,
  which is bounded) is still swallowed.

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
(still moves); type quickly in a text field and press Enter (submits);
paste more than 4,096 characters ending in a newline into the rename
prompt (should stay open: since 2026-12-31 a paste that fills one burst
carries on into the next).
The assumption to confirm is that a paste's key records are all queued
by the time the first is read. Were they delivered in pieces, a newline
in a later piece would still be Enter.

## Features with no tests

From `cargo llvm-cov` on 2027-01-01: 95.6% of lines, 94.3% of functions.
Re-run it before picking one up; `cargo llvm-cov report --text` marks each
line run zero times. Apart from test-only stubs, this is what no test
runs:

- A worker whose start signal never comes: a race the code closes;
  forcing it needs a pause point in the dispatcher.
- The "no image preview: <why>" line, which depends on the terminal's
  environment variables (`TMUX` and the like): a test would have to set
  them for the whole process.
- Five warnings for a checkpoint write that failed (two in `events.rs`,
  three in `checkpoint_glue.rs`), which go only to the log.
- `init_tracing`: the log file is never set up in a test, so nothing runs
  a dependency's log line through the real writer. The redaction of the
  FTP password is tested on the writer alone, and was checked once by
  hand against suppaftp's own trace.
- Giving the stop signals their default action back after the terminal
  is restored (`stop_signals_end_the_process`) runs only in a child
  process the test starts, which the signal kills before it can report
  coverage.
- **Things that need a real terminal.** `App::run`'s normal path (its
  cleanup after a terminal error is covered), `tui::run` and
  `run_with_session`, raw mode, the panic hook's UI-thread check,
  `viewer::after_draw` (writes to stdout) and `main`'s dispatch. The
  escape sequences for entering and leaving the screen are covered;
  the rest would need a pseudo-terminal harness.

## Performance: measured, not worth changing

Release build, 2026-12-22. The two items that mattered are fixed. A frame
is drawn at least every 100 ms, so these cost little:

- Scanning the queue for running jobs: a whole frame with the Transfers
  pane open takes 0.7 ms with 100,000 jobs queued, 0.3 ms with 100.
- A filter keystroke: 9 ms over 50,000 entries.
- A log line arriving while the log is scrolled back: 0.8 ms with 500 long
  entries.
