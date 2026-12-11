//! Child processes that can't outlive CodexBar: started suspended, put in a kill-on-close Windows job, then resumed,
//! so the process and anything it starts end when the job closes — when the handle is dropped, or when CodexBar
//! exits or crashes and Windows closes its handles. Used for the provider CLIs CodexBar drives (Codex, GitHub CLI).

use std::process::{Child, Command};

#[cfg(any(windows, test))]
mod drain;
#[cfg(windows)]
mod job_drain;

/// Console and child-process policy chosen before a suspended Windows process is resumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Launch {
    Hidden,
    Console,
    Probe,
}

impl Launch {
    #[cfg(any(windows, test))]
    fn windows_flags(self) -> u32 {
        const CREATE_SUSPENDED: u32 = 0x0000_0004;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        let console = match self {
            Self::Hidden => CREATE_NO_WINDOW,
            Self::Console => CREATE_NEW_CONSOLE,
            Self::Probe => DETACHED_PROCESS,
        };
        console | CREATE_SUSPENDED
    }

    #[cfg(any(windows, test))]
    fn windows_job_limits(self) -> (u32, u32) {
        const KILL_ON_JOB_CLOSE: u32 = 0x2000;
        const ACTIVE_PROCESS: u32 = 0x0008;
        match self {
            Self::Probe => (KILL_ON_JOB_CLOSE | ACTIVE_PROCESS, 1),
            _ => (KILL_ON_JOB_CLOSE, 0),
        }
    }
}

/// A started child in its job.
pub(crate) struct Contained {
    pub child: Child,
    #[cfg(windows)]
    _job: Option<job::Job>,
    /// The terminal's script folder (macOS and Linux), which the waiter deletes when the CLI finishes. A waiter that
    /// was stopped (a timeout, a cancel) never gets to, so the folder goes once the waiter has ended (#341).
    #[cfg(not(windows))]
    folder: Option<std::path::PathBuf>,
}

#[cfg(not(windows))]
impl Drop for Contained {
    fn drop(&mut self) {
        // Only once the waiter is gone: a running one still waits for the status file in it.
        if let Some(folder) = &self.folder
            && matches!(self.child.try_wait(), Ok(Some(_)))
        {
            terminal::leave(folder);
        }
    }
}

impl Contained {
    /// Ends the job's descendants and reaps the root. Unix callers stop their owned group before this call.
    pub(crate) fn stop(&mut self) -> std::io::Result<std::process::ExitStatus> {
        #[cfg(windows)]
        let job_result = self._job.as_ref().map_or(Ok(()), job::Job::terminate);
        let _ = self.child.kill();
        let status = self.child.wait();
        #[cfg(windows)]
        job_result?;
        status
    }

    /// Stops a console's sign-in (`spawn_console`) and returns once its CLI has stopped. On Windows ending the child
    /// ends the CLI, and the job ends what it started. On macOS and Linux the child is only the terminal's waiter: the
    /// script's watchdog notices it is gone at its next one-second check and stops the CLI, and the script writes its
    /// status file once the CLI and what it started have ended. Until then a retry would start a second CLI on the
    /// same profile, so this waits for the script to end (#345): up to `CLI_STOP` for the watchdog to start stopping the
    /// CLI, then for as long as it is still stopping it (#349, `terminal::await_status`). A script folder already gone
    /// means the waiter read the status and deleted it: the CLI had finished. The script folder is marked cancelled
    /// first, so a CLI that ends just as the waiter is stopped is settled too (SFL round 1 on #352).
    pub(crate) fn close_console(&mut self) {
        #[cfg(not(windows))]
        terminal::mark_cancelled(self.folder.as_deref());
        let _ = self.child.kill();
        let _ = self.child.wait();
        #[cfg(not(windows))]
        if let Some(folder) = &self.folder {
            terminal::await_status(folder, CLI_STOP);
        }
    }
}

/// How long `close_console` waits on macOS and Linux for a stopped sign-in's watchdog to show it is stopping the CLI:
/// its one-second check, with room to spare. A script that never ran (no terminal opened) has no CLI to wait for.
#[cfg(not(windows))]
const CLI_STOP: std::time::Duration = std::time::Duration::from_secs(6);

/// How recently a stopping watchdog must have renewed its `stopping` mark to count as still stopping: a helper renews it
/// every half second however long a look at what runs takes (`terminal::SETTLE`, #354), up to 10 s once the CLI is
/// killed (#359), and a file system that keeps whole seconds still shows a change every second (SFL round 5 on #352). A
/// mark that stopped changing is a script that was ended before it could report, or a watchdog stuck in a look after
/// the CLI was killed.
#[cfg(not(windows))]
const STOPPING: std::time::Duration = std::time::Duration::from_secs(5);

/// Spawns `command` with no console window, inside a kill-on-close job.
pub(crate) fn spawn(command: &mut Command) -> std::io::Result<Contained> {
    spawn_with(command, Launch::Hidden)
}

/// Spawns `command` in a console window of its own, for a CLI the user signs in through, inside a kill-on-close
/// job. On macOS and Linux it runs in a terminal window instead (`terminal`).
pub(crate) fn spawn_console(command: &mut Command) -> std::io::Result<Contained> {
    spawn_with(command, Launch::Console)
}

/// Start without a Windows console input device and deny child creation, including agy browser helpers.
pub(crate) fn spawn_detached(command: &mut Command) -> std::io::Result<Contained> {
    spawn_with(command, Launch::Probe)
}

fn spawn_with(command: &mut Command, launch: Launch) -> std::io::Result<Contained> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Suspended until it is in its job, so nothing it starts can run outside the job.
        command.creation_flags(launch.windows_flags());
    }
    #[cfg(not(windows))]
    {
        if launch == Launch::Console {
            return terminal::spawn(command);
        }
        let child = command.spawn()?;
        Ok(Contained { child, folder: None })
    }
    #[cfg(windows)]
    {
        let mut child = command.spawn()?;
        // Without its job the process could outlive CodexBar (and a GitHub sign-in finish unseen), so it doesn't run.
        let job = job::Job::kill_on_close(&child, launch);
        if job.is_none() || !job::resume(child.id()) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(std::io::Error::other("the process couldn't be started"));
        }
        Ok(Contained { child, _job: job })
    }
}

/// A CLI the user signs in through, in a terminal window of its own on macOS and Linux (#161). The command is written
/// to a script that the terminal runs and that records the CLI's exit code in a file; the returned child waits for
/// that file and exits with that code, so callers watch it as they would the CLI itself. Ending the child doesn't
/// close the terminal window.
#[cfg(not(windows))]
mod terminal {
    use std::ffi::OsStr;
    use std::io::Write as _;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::process::{Command, Stdio};

    /// `text` in single quotes for `sh`, byte for byte: a Unix path need not be UTF-8.
    pub(super) fn quote(text: &OsStr) -> Vec<u8> {
        let mut quoted = vec![b'\''];
        for &byte in text.as_bytes() {
            if byte == b'\'' {
                quoted.extend_from_slice(br"'\''");
            } else {
                quoted.push(byte);
            }
        }
        quoted.push(b'\'');
        quoted
    }

    /// The script that runs `command` as configured (environment, folder, arguments) and records its exit code.
    pub(super) fn script(command: &Command, dir: &Path) -> Vec<u8> {
        let file = |name: &str| quote(dir.join(name).as_os_str());
        // The folder is the script's while it runs (`leave`, #363): one `Contained` already gave up on runs nothing.
        // Recording `$$` right after claiming lets `leave` still delete the folder if the script is killed outright
        // before it can run `end` (#366).
        let mut script = b"#!/bin/sh\nmkdir ".to_vec();
        script.extend(file("claim"));
        // The waiter's process id and CodexBar's (tests may write only the waiter's).
        script.extend_from_slice(b" 2>/dev/null || exit 1\nread -r waiter app < ");
        script.extend(file("waiter"));
        // The code is written beside the status file and renamed onto it, so the waiter never reads it half written.
        script.extend_from_slice(b"\npublish() { echo \"$1\" > ");
        script.extend(file("status.tmp"));
        script.extend_from_slice(b" && mv ");
        script.extend(file("status.tmp"));
        script.push(b' ');
        script.extend(file("status"));
        // The last thing the script does, once its status is out and what a cancelled CLI started has ended: what
        // `close_console` waits for.
        // A folder `Contained` left to the script as it was dropped (`dropped`) goes with it.
        script.extend_from_slice(b"; }\nend() { touch ");
        script.extend(file("ended"));
        script.extend_from_slice(b" 2>/dev/null; [ ! -f ");
        script.extend(file("dropped"));
        script.extend_from_slice(b" ] || rm -rf ");
        script.extend(quote(dir.as_os_str()));
        // Closing the terminal hangs the script up: that is a sign-in that didn't finish, reported once what the CLI
        // started has ended too (`settle`, SFL round 5 on #347). An interrupt (Ctrl+C) or terminate signal leaves the
        // terminal open, so what the CLI started is waited for as for a stopped sign-in, not for 3 s only (SFL round 2 on
        // #352). The CLI ends with CodexBar's sign-in: once the waiter is
        // gone (cancelled, timed out, or CodexBar quit), the watchdog stops the CLI before it can finish a sign-in
        // nobody is waiting for (`SETTLE`). A CLI that ended on its own as the waiter went, before the watchdog saw it
        // go, is settled by the script itself (`stopped`, #349): what it started may still be signing in. So is one that
        // ended just before the sign-in was cancelled, while its waiter still ran: `close_console` marks the folder
        // `cancel` before it stops the waiter, and the script looks for that mark once it has published (SFL round 1 on
        // #352).
        let settle_args = |script: &mut Vec<u8>, waiter: &[u8]| {
            script.extend_from_slice(b"' sh $$ ");
            script.extend_from_slice(waiter);
            script.push(b' ');
            script.extend(file("stopping"));
            script.extend_from_slice(b" \"$app\"");
        };
        script.extend_from_slice(b"; }\nsettle() { /bin/sh -c '");
        script.extend_from_slice(SETTLE);
        settle_args(&mut script, b"\"$1\"");
        script.extend_from_slice(b"; }\nstopped() { /bin/sh -c '");
        script.extend_from_slice(SETTLE);
        settle_args(&mut script, b"\"$waiter\"");
        script.extend_from_slice(b"; }\nwatchdog=\n");
        script.extend_from_slice(CALM);
        script.extend_from_slice(
            b"trap 'calm; settle -; publish 129; end; exit 129' HUP\ntrap 'calm; settle +; publish 130; end; exit 130' INT TERM\n\
              /bin/sh -c '",
        );
        script.extend_from_slice(WAIT_FOR_WAITER);
        script.extend_from_slice(SETTLE);
        settle_args(&mut script, b"\"$waiter\"");
        script.extend_from_slice(b" &\nwatchdog=$!\n{ echo $$ > ");
        script.extend(file("script.tmp"));
        script.extend_from_slice(b" && mv ");
        script.extend(file("script.tmp"));
        script.push(b' ');
        script.extend(file("script"));
        script.extend_from_slice(b"; } 2>/dev/null\n");
        for (name, value) in command.get_envs() {
            match value {
                Some(value) => {
                    script.extend_from_slice(b"export ");
                    script.extend_from_slice(name.as_bytes());
                    script.push(b'=');
                    script.extend(quote(value));
                }
                None => {
                    script.extend_from_slice(b"unset ");
                    script.extend_from_slice(name.as_bytes());
                }
            }
            script.push(b'\n');
        }
        if let Some(dir) = command.get_current_dir() {
            script.extend_from_slice(b"cd ");
            script.extend(quote(dir.as_os_str()));
            // A folder that can't be entered is a sign-in that failed: reported, and the script ends as any does, so a
            // folder left to it still goes (SFL round 1 on #365).
            script.extend_from_slice(b" || { publish 1; end; exit 1; }\n");
        }
        // The CLI writes its own process id before it starts (`cli`), so the watchdog can stop it without looking for
        // it (#359); `exec` keeps the id.
        script.extend_from_slice(
            b"/bin/sh -c '{ echo $$ > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"; } 2>/dev/null; shift; exec \"$@\"' sh ",
        );
        script.extend(file("cli"));
        script.push(b' ');
        script.extend(quote(command.get_program()));
        for arg in command.get_args() {
            script.push(b' ');
            script.extend(quote(arg));
        }
        // A CLI the watchdog stopped is published once the watchdog has seen what it started end; one that ended as
        // its waiter went, once the script has. One that ended as the sign-in was cancelled is settled once it is
        // published.
        script.extend_from_slice(b"\ncode=$?\nif [ -f ");
        script.extend(file("stopping"));
        script.extend_from_slice(
            b" ]; then wait \"$watchdog\"; else calm; kill -0 \"$waiter\" 2>/dev/null || stopped; fi\npublish \"$code\"\n[ -f ",
        );
        script.extend(file("stopping"));
        script.extend_from_slice(b" ] || [ ! -f ");
        script.extend(file("cancel"));
        script.extend_from_slice(b" ] || stopped\nend\n");
        script
    }

    /// Stops and reaps the script's watchdog (`$watchdog`) before a trap or the script settles: running beside it, the
    /// settle would be the script's child when the watchdog kills the script's children (SFL round 7 on #352, #354).
    /// The lookup runs in a process of the script's own, which the watchdog's last signals can end before it answers
    /// (SFL round 1 on #357): a lookup ended so (an exit status over 128) still signals. One that answers stops the
    /// signal when it reports another parent, or no such process (`ps` exits 1): a watchdog that ended may have left its
    /// id to another process (#359). The only window left is a watchdog the script reaps while that `ps` runs, its id
    /// taken before the `kill` that follows, which needs the system to hand out every other id in between (Linux and
    /// macOS give ids out in turn).
    pub(super) const CALM: &[u8] = b"calm() {
  [ -n \"$watchdog\" ] || return 0
  parent=$(ps -o ppid= -p \"$watchdog\" 2>/dev/null)
  found=$?
  set -- $parent
  { [ \"$found\" = 1 ] && [ $# = 0 ]; } || { [ $# = 1 ] && [ \"$1\" != \"$$\" ]; } || { kill \"$watchdog\" 2>/dev/null; wait \"$watchdog\" 2>/dev/null; }
}
";

    /// The script's watchdog, run by `sh -c` with the script's process id, the waiter's, the `stopping` file and
    /// CodexBar's process id, so `$$` is its own: it waits for the waiter to go, then settles (`SETTLE`). It outlives a
    /// closed terminal, so a CLI that ignores the hang-up is still stopped once CodexBar stops waiting for it (#349). It
    /// stops waiting once the script is no longer its parent: a script ended without its trap leaves its process id free
    /// for another process, whose children the watchdog must never signal (SFL round 2 on #352).
    const WAIT_FOR_WAITER: &[u8] = b"trap \"\" HUP
while sleep 1; [ \"$(ps -o ppid= -p $$ 2>/dev/null | tr -d \" \")\" = \"$1\" ] && kill -0 \"$2\" 2>/dev/null; do :; done
";

    /// What the watchdog does once the waiter is gone: it marks `stopping` and sends the CLI the terminate signal. Then
    /// it waits until nothing the CLI started still runs (SFL on #347): a wrapper the CLI was found as may exit on the
    /// signal without passing it on, while the CLI it started signs in. On Linux it follows the script's session, which
    /// the terminal starts it in: a process the CLI starts stays in it when the wrapper's exit leaves it to another
    /// parent, however late the wrapper started it (SFL round 4 on #347). The script's own ancestors in that session, a
    /// shell the terminal ran it through, aren't waited for. On macOS it follows the script's process group, which
    /// Terminal starts it as the leader of, the same way (#349). Where the script leads neither, it follows the script's
    /// process tree and remembers what it saw. It always follows that tree as well, so a process the CLI started in a
    /// session or group of its own while still its descendant is waited for too (SFL round 4 on #352). What it saw is
    /// kept beside the mark (`stopping.seen`), so the interrupt trap's settle, which runs once the watchdog is stopped,
    /// still waits for a process only the watchdog saw (SFL round 5 on #352). The file is written beside itself and
    /// renamed into place, so a watchdog stopped as it writes leaves the whole list (#354), and written again as the
    /// watchdog stops, so a process it saw since its last write isn't lost to the settle that follows (SFL round 1 on
    /// #357). Each process it saw is kept
    /// with the time it started, and counts as running only while the process with that id started then: an id an
    /// ended process left free, taken by another, doesn't keep the sign-in busy (#354). That time is the kernel's count
    /// since boot on Linux (`/proc/<pid>/stat`), which a change of the system clock leaves alone, unlike `ps`'s start
    /// time there, and the whole file is read, since a process's name can hold a line break (SFL round 3 on #357).
    /// macOS keeps each process's start time as it was, which `ps` is asked for in UTC and the C locale, so a change of
    /// time zone doesn't change it (SFL rounds 2 and 3 on #357); it is kept as seconds since 1970, so it compares as a
    /// number. A look lists the tree's ids, each with the parent it was found under and when the `pgrep` that found it
    /// ended (`tree`, the same count), then reads each start: a process is taken while it still has that parent, or, when
    /// its parent ended since and left it to another, if it started no later than that `pgrep` ended. Everything a `pgrep`
    /// listed existed when it ended, however late in the scan (Codex on #357); a process that took a listed id after that
    /// started after it, so it isn't taken for the one listed (SFL rounds 4 and 5 on #357), even while the scan goes on
    /// (#359). Ids and times are one assignment, so a stop that interrupts a look never pairs one look's ids with another's
    /// times (SFL round 6 on #357). What is left is an id taken while the `pgrep` that listed it runs, or between the
    /// `pgrep` that listed a process and the one that lists its children, which comes after the scan of the subtrees of the
    /// siblings listed before it, and whose children are then taken for its own (SFL round 1 on #361). Ids are handed out in
    /// turn (Linux and macOS), so another process takes it then only when the next id to hand out has come round to it, and
    /// a test can't make that happen. Its error is to wait longer, for processes that aren't the CLI's, which Return ends;
    /// checking each process before walking its children would instead risk the other error, a helper of a wrapper that
    /// ended dropped while it signs in (SFL round 2 on #361). Before
    /// the CLI's terminate signal only the tree's ids are listed, with no start read, as before #354: the starts are
    /// read once the signal is sent, and a process the signal left to another parent is still taken (SFL round 5 on
    /// #357). A stop that interrupts a look reads the starts of what it listed the same way. No
    /// process's
    /// environment is read (SFL round 7 on #347: PRIVACY.md says a
    /// cancelled sign-in never inspects the user's browser). Nothing running counts only when a second look agrees: a
    /// process can start just after one look lists what runs and before the last process it found ends, and the next
    /// look sees it. A process that leaves the script's tree and starts a session or group of its own before any look
    /// sees it leaves the wait; the script's own child, the CLI, is always in the tree, so it is still killed (SFL round
    /// 3 on #352). A zombie has ended. The mark
    /// is written by `touch`, not `:`: a special built-in's failed redirection ends a POSIX shell, and the folder may
    /// already be gone (SFL round 3 on #347).
    ///
    /// The CLI gets 3 s to end on the signal; one that ignores it is then killed (#349). Nothing else is signalled: it
    /// can be the browser the CLI opened, whose windows are the user's (SFL round 2 on #347). What the CLI started is
    /// waited for as long as it runs, renewing the mark that keeps `close_console` waiting, since a retry would overlap a
    /// sign-in still running (#349). The terminal then says so, and pressing Return there ends the wait: a browser the
    /// CLI opened holds the sign-in only until the user does. Closing the window would end it too, but a terminal sends
    /// its hang-up to everything in its foreground group, a browser the CLI started there among them, so the note
    /// doesn't suggest it (SFL round 1 on #352). The process reading Return isn't waited for, and is ended with the wait,
    /// or when the watchdog is stopped (an interrupt's trap stops it), but only while it is still the watchdog's child:
    /// one that already ended has left its process id free (SFL round 4 on #352). An empty end of input (Ctrl+D) doesn't
    /// end it, so a later Return still works (SFL round 5 on #352). Without a terminal to read,
    /// as in the tests, the wait goes on. The wait also ends once CodexBar (`$4`) or the script folder is gone: nothing
    /// then waits for the status.
    ///
    /// The script's hang-up trap runs the same, without waiting for the waiter (`$2` is `-`), before it reports a closed
    /// terminal: a process the CLI started that survives the hang-up is waited for as well, for the 3 s only. A kill
    /// that didn't go out then, as when the terminate signal went late, is tried for up to 10 s more while the CLI runs
    /// (Codex on #365), as it is when a stop's wait ends for CodexBar being gone (SFL round 2 on #365). Its
    /// interrupt trap (`$2` is `+`) waits as long as a stop does: the terminal is still open.
    ///
    /// It settles, and signals, only while the script (`$1`, kept as `script`: inside a function `$1` is the function's
    /// own argument) is its parent (`WAIT_FOR_WAITER`, SFL round 2 on #352).
    ///
    /// A helper process renews the mark every half second, so `close_console` waits while one look at what runs is slow
    /// (#354). It also stops the CLI by the id the CLI wrote as it started (`direct`, `cli`), whatever the looks are
    /// doing, so a `pgrep` that never answers can't keep the CLI running (SFL rounds 1 to 3 on #361). The CLI gets the
    /// terminate signal once (#363): whoever is about to send it claims it first (`mark.term`, a folder made in one
    /// step), only once its own lookup has answered, with nothing left between the claim and the `kill` that could
    /// stall. So two senders due together send it once (SFL round 2 on #365), and a sender stuck in a lookup holds no
    /// claim (SFL round 1 on #365). The claim is also what says the signal went out, so no later write it needs can
    /// fail and leave the kill waiting for it (SFL round 3 on #365). A claim that can't be made with `mkdir`, with no
    /// `mark.term` there, isn't another sender's: `claim_term` falls back to POSIX atomic exclusive creation on the
    /// same path (`set -C; : > mark.term`) when writable so directory and file claims share one kernel entry and racing
    /// senders still send `TERM` once, and each sender also notes from its worker's exit status that `TERM` went out
    /// (#366). The settle's signals all go
    /// through `kill_cli`, which looks nothing up itself (`done_job` uses only `kill -0`, never `ps`): each try runs
    /// beside the settle, one at a time (`mark.finishing`), with its own answer file (`mark.row.<pid>.<n>`), so
    /// concurrent tries when no lock can be made never overwrite each other's lookup (#366). If `mark.finishing` stays
    /// held for 2 s before a settle `TERM` claim (or 6 s after a `TERM` claim without `mark.term/sent`, so a delayed
    /// sweep keeps its grace period while a permanently stalled claim still recovers before `finish` quits), `kill_cli`
    /// verifies `child "$fin_pid"` (bounded `parent_is`, never signalling a reused PID), stops the stuck sweep, releases
    /// an empty `mark.term` with `rmdir` only once that sweep is confirmed stopped (or takes over atomically via
    /// `mark.term/hb` when `child` cannot confirm it stopped, without counting `TERM` as sent until delivery), and
    /// falls back to a by-id try (`direct`, guarded by `mark.directing`) (#366). When the folder is gone, `USR1`/`USR2`
    /// coordinate `TERM` ownership and delivery between the settle and helper so only one sends `TERM` (#366). Lookups run through `asked`, whose answer goes to a
    /// file of the caller's own (`mark.row.*`), so the `ps` or `pgrep` is the caller's own child and is stopped with a
    /// try, on macOS too, whose `sh` forks a subshell for `$(...)` (SFL round 5 on #365). A file that can't be written
    /// isn't read, so no earlier answer left in it is taken for this one (SFL round 4 on #365): the lookup is then read
    /// as it answers through `$(...)`, so the CLI can still be signalled by its id once the script folder has gone
    /// (Codex on #365). The settle sends it once the first look has listed what runs, as before #354, so a helper a
    /// wrapper leaves on its way out is listed first, with the script's other children, the CLI among them; by its id
    /// only when that `pgrep`, or the check that the settle is still the script's, failed (SFL round 1 on #365). If no
    /// terminate signal went in 20 s, the first look is taken as stuck and the helper sends it by the id, even once the
    /// folder is gone and `mark.trying` can't be written (#366). The CLI is killed at least 3 s after the terminate
    /// signal by the settle, timed from the first of its checks that saw the signal had gone out with every later
    /// `kill_cli` call preceded by its 0.5 s sleep (#366), 5 s after it by the helper, and never before it: until it went
    /// out, the settle sends it again instead. The helper tries again each half second until the id is out (SFL round 4
    /// on #361). Each try runs beside the helper, one at a time (`mark.trying` or the helper's tracked worker id), its id
    /// kept (`mark.worker`) so that what it runs isn't taken for what the CLI started; `quit` stops the helper first
    /// (`SIGSTOP`), bounds both its `ps -A` child scan (`kids_of`, 1 s) and its parent-pid checks (`parent_is`, 2 s) so
    /// a stalled `ps` can never hang `quit` or leave the helper suspended, still cleans any verified `mark.worker` child
    /// even after a `ps -A` timeout so its lookup isn't orphaned, kills the helper, and clears `mark.trying` (#366). Its
    /// lookup writes to a per-try file
    /// (`mark.row.try.<pid>.<n>`) rather than being read through `$(...)`, so the `ps` is the try's own child, not a
    /// subshell's, on macOS too, whose `sh` forks one for it. So does the settle's last kill try once its wait has ended
    /// (`finish`): its 36-tick limit bounds its scheduled 0.5 s sleeps (18 s) while any fallback parent check
    /// (`parent_is`, 2 s) and teardown scan (`kids_of`, 1 s) are each individually bounded, so `finish` still ends
    /// within a bounded time even when `ps` stalls (SFL round 3 on #365, #366). So a
    /// `ps` that never answers holds the try, not the mark (#363). The id is read as the settle starts (SFL round 5 on
    /// #361), and the folder stays until the script ends (`leave`, #363). It is signalled only while `ps` shows it as the
    /// script's child and not a zombie (`cli_runs`): the script is then alive and still waiting for it, so the id can't
    /// have gone to another process, even when the script was killed outright and never marked anything (SFL round 5 on
    /// #361). Between that look and the signal are microseconds in which the CLI would have to end, be reaped and its id
    /// be handed to another process. A `ps` that fails without a row while the id still answers `kill -0` tells nothing:
    /// the CLI isn't taken for ended, so neither signalled nor counted as killed (#363, SFL round 2 on #365); once
    /// `kill -0` fails, the id is gone whatever `ps` exited (#366). If `ps` keeps failing after `mark.killed` is set and
    /// nothing else of the CLI's runs, `busy` stops holding the stop after 20 unknown passes (~10 s) and stops renewing
    /// `mark.look` meanwhile (#366). If the script was killed outright after `leave` wrote `dropped`, the watchdog deletes
    /// the folder once it confirms the script is dead or a zombie (#366).
    /// While it is the script's child, or may be, the CLI counts as running, so two looks that find nothing else, a CLI
    /// in a session of its own and `pgrep` failing, can't end the stop before the kill (SFL round 5 on #361). The helper
    /// starts before anything else that could stall: what an earlier watchdog saw is read after it, with a built-in (SFL
    /// round 5 on #361). Once the CLI is killed (`mark.killed`) the helper renews the mark only for 10 s after the last
    /// look ended (`mark.look`), so a look that never answers no longer keeps the sign-in busy, waiting only on what the
    /// CLI started (#359), and then ends (#363). The kill counts when the `pgrep` that found what to kill answered (exit
    /// 0 or 1), or, when it or the check before it failed, the CLI's own id was signalled or had already ended, and is
    /// tried again with each later look until it does (SFL round 2 on #361). Return, which ends the wait, is read only
    /// once the kill is marked, as before #359, so it never takes input the CLI would read (SFL rounds 3 and 4 on #361);
    /// the helper then stops renewing the mark (`mark.done`). It stops once the settle is no longer its parent, isn't
    /// waited for, and neither are the processes it starts.
    const SETTLE: &[u8] = b"script=$1
rows=$3.row
asked() {
  said=
  answered=
  if { \"$@\" 2>/dev/null; echo \"= $?\"; } > \"$rows\" 2>/dev/null; then
    while read -r line; do
      case \"$line\" in \"= \"*) answered=${line#= } ;; *) said=\"$said $line\" ;; esac
    done 2>/dev/null < \"$rows\"
  else
    said=$(exec \"$@\" 2>/dev/null)
    answered=$?
  fi
}
done_job() { ! kill -0 \"$1\" 2>/dev/null; }
script_dead() {
  ! kill -0 \"$script\" 2>/dev/null && return 0
  if [ -r \"/proc/$script/stat\" ]; then
    sline=$(cat \"/proc/$script/stat\" 2>/dev/null)
    set -- ${sline##*\") \"}
    case \"${1:-}\" in Z*) return 0 ;; esac
    return 1
  fi
  ( case \"$(exec ps -o stat= -p \"$script\" 2>/dev/null)\" in *Z*) exit 0 ;; *) exit 1 ;; esac ) 2>/dev/null &
  spid_job=$!
  st=0
  while ! done_job \"$spid_job\" && [ \"$st\" -lt 10 ]; do
    sleep 0.1
    st=$((st + 1))
  done
  if done_job \"$spid_job\"; then
    wait \"$spid_job\" 2>/dev/null
    return $?
  fi
  pkill -KILL -P \"$spid_job\" 2>/dev/null
  kill -KILL \"$spid_job\" 2>/dev/null
  return 1
}
mine() { asked ps -o ppid= -p $$; set -- $said; [ \"${1:-}\" = \"$script\" ]; }
mine || { [ -f \"${3%/*}/dropped\" ] && script_dead && rm -rf \"${3%/*}\" 2>/dev/null; exit 0; }
touch \"$3\" 2>/dev/null
mark=$3
stamp() {
  want=$2
  since=$3
  if [ -r \"/proc/$1/stat\" ]; then
    line=$(cat \"/proc/$1/stat\" 2>/dev/null)
    [ -n \"$line\" ] || return 1
    set -- ${line##*\") \"}
    [ $# -ge 20 ] || return 1
    parent=$2
    born=${20}
  else
    set -- $(LC_ALL=C TZ=UTC0 ps -o ppid= -o lstart= -p \"$1\" 2>/dev/null)
    [ $# -gt 1 ] || return 1
    parent=$1
    shift
    born=$(LC_ALL=C TZ=UTC0 date -j -f \"%a %b %d %T %Y\" \"$*\" +%s 2>/dev/null) || return 1
  fi
  { [ -z \"$want\" ] || [ \"$parent\" = \"$want\" ] || { [ -n \"$since\" ] && [ \"$born\" -le \"$since\" ]; }; } && echo \"$born\"
}
now() {
  if [ -r /proc/self/stat ]; then
    line=$(cat /proc/self/stat)
    set -- ${line##*\") \"}
    echo \"${20}\"
  else
    date +%s
  fi
}
tree() {
  kids=$(pgrep -P \"$1\")
  at=$(now)
  for child in $kids; do [ \"$child\" = \"$$\" ] || echo \"$child:$1@$at\"; done
  for child in $kids; do [ \"$child\" = \"$$\" ] || tree \"$child\"; done
}
running() {
  case \" $finishers \" in *\" $1 \"*) return 1 ;; esac
  set -- \"$1\" \"$2\" $(ps -o stat= -o ppid= -p \"$1\" 2>/dev/null)
  [ $# -gt 3 ] || return 1
  case \"$3\" in *Z*) return 1 ;; esac
  [ \"$4\" != \"$beat\" ] || return 1
  [ -z \"$worker\" ] || [ \"$4\" != \"$worker\" ] || return 1
  case \" $finishers \" in *\" $4 \"*) return 1 ;; esac
  [ -z \"$2\" ] || [ \"$(stamp \"$1\")\" = \"$2\" ]
}
claim_term() {
  if mkdir \"$mark.term\" 2>/dev/null; then return 0; fi
  [ ! -e \"$mark.term\" ] || return 1
  if ( set -C; : > \"$mark.term\" ) 2>/dev/null; then return 0; fi
  [ ! -e \"$mark.term\" ]
}
signal() {
  mine || return 2
  asked pgrep -P \"$2\"
  kids=$said
  found=${answered:-2}
  spare=
  if [ \"$1\" = TERM ]; then
    [ \"$found\" -le 1 ] || return 1
    claim_term || ! known || spare=$cli
  fi
  for child in $kids; do
    [ \"$child\" = \"$$\" ] || [ \"$child\" = \"$spare\" ] || { [ \"$1\" = TERM ] && { [ -f \"$mark.term/hb\" ] || [ -f \"$mark.term/sent\" ]; }; } || kill \"-$1\" \"$child\" 2>/dev/null
  done
  [ \"$1\" != TERM ] || [ -n \"$spare\" ] || [ -f \"$mark.term/hb\" ] || ( : > \"$mark.term/sent\" ) 2>/dev/null
  [ \"$found\" -le 1 ]
}
cli=
read -r cli 2>/dev/null < \"${mark%/*}/cli\"
known() { [ -n \"$cli\" ] || read -r cli 2>/dev/null < \"${mark%/*}/cli\"; [ -n \"$cli\" ]; }
cli_runs() {
  asked ps -o ppid= -o stat= -p \"$cli\"
  found=$answered
  set -- $said
  if [ $# -lt 2 ]; then ! kill -0 \"$cli\" 2>/dev/null && return 1; return 2; fi
  [ -n \"$found\" ] || return 2
  [ \"$1\" = \"$script\" ] || return 1
  case \"$2\" in *Z*) return 1 ;; esac
}
hb_me=
hb_takeover=
direct() {
  known || return 1
  cli_runs
  case $? in
    0)
      if [ \"$1\" = TERM ]; then
        if [ -n \"$hb_takeover\" ]; then
          if ! ( set -C; : > \"$mark.term/hb\" ) 2>/dev/null; then
            [ -f \"$mark.term/sent\" ] && return 0
            return 1
          fi
          [ ! -f \"$mark.term/sent\" ] || return 0
        else
          if ! claim_term; then
            [ -f \"$mark.term/sent\" ] || [ -f \"$mark.term/hb\" ] || [ -f \"$mark.term\" ] && return 0
            return 1
          fi
        fi
      fi
      kill \"-$1\" \"$cli\" 2>/dev/null || return 1
      if [ \"$1\" = TERM ]; then
        ( : > \"$mark.term/sent\" ) 2>/dev/null
        [ -z \"$hb_me\" ] || ( : > \"$mark.term/hb\" ) 2>/dev/null
      fi
      ;;
    1)
      if [ \"$1\" = TERM ]; then
        claim_term >/dev/null 2>&1
        ( : > \"$mark.term/sent\" ) 2>/dev/null
        [ -z \"$hb_me\" ] || ( : > \"$mark.term/hb\" ) 2>/dev/null
      fi
      ;;
    *) return 1 ;;
  esac
  return 0
}
calls=0
loose=0
try_n=0
held=0
due=
term_sent=
term_pids=
fin_pid=
fin_act=
dir_pid=
term_done() {
  [ -z \"$term_sent\" ] || return 0
  keep_tp=
  for tp in $term_pids; do
    if done_job \"$tp\"; then
      if wait \"$tp\" 2>/dev/null; then term_sent=1; fi
    else
      keep_tp=\"$keep_tp $tp\"
    fi
  done
  term_pids=$keep_tp
  if [ -z \"$term_sent\" ] && { [ -f \"$mark.term/sent\" ] || [ -f \"$mark.term/hb\" ] || [ -f \"$mark.term\" ] || { [ -d \"$mark.term\" ] && [ -z \"$term_pids\" ]; }; }; then
    term_sent=1
  fi
  [ -n \"$term_sent\" ]
}
kill_cli() {
  [ ! -f \"$mark.killed\" ] || return 0
  act=
  if ! term_done; then
    due=
    act=TERM
  else
    [ -n \"$due\" ] || due=$((calls + 7))
    calls=$((calls + 1))
    [ \"$calls\" -le \"$due\" ] || act=KILL
  fi
  if [ -n \"$term_sent\" ] && [ ! -d \"${mark%/*}\" ] && [ -n \"$beat\" ]; then
    kill -USR2 \"$beat\" 2>/dev/null
  fi
  [ -n \"$act\" ] || return 0
  if [ \"$act\" = TERM ] && [ ! -d \"${mark%/*}\" ]; then
    if [ -n \"$hb_claimed\" ]; then
      return 0
    fi
    if [ -z \"$settle_owns_term\" ]; then
      if [ -n \"$beat\" ]; then
        kill -STOP \"$beat\" 2>/dev/null
        sleep 0.05
        if [ -n \"$hb_claimed\" ]; then
          kill -CONT \"$beat\" 2>/dev/null
          return 0
        fi
        kill -USR1 \"$beat\" 2>/dev/null
        kill -CONT \"$beat\" 2>/dev/null
      fi
      settle_owns_term=1
    else
      [ -z \"$beat\" ] || kill -USR1 \"$beat\" 2>/dev/null
    fi
  fi
  mode=both
  takeover=
  if [ -f \"$mark.finishing\" ] || { [ \"$act\" = TERM ] && [ -n \"$term_pids\" ]; }; then
    held=$((held + 1))
    need=4
    if [ \"$fin_act\" = TERM ] && [ -d \"$mark.term\" ] && [ ! -f \"$mark.term/sent\" ] && [ ! -f \"$mark.term/hb\" ]; then
      need=12
    fi
    [ \"$held\" -ge \"$need\" ] || return 0
    fin_gone=
    if [ -z \"$fin_pid\" ] || done_job \"$fin_pid\"; then
      fin_gone=1
    elif child \"$fin_pid\"; then
      ps_hung=
      stop_tree \"$fin_pid\"
      if wait \"$fin_pid\" 2>/dev/null && [ \"$fin_act\" = TERM ]; then
        term_sent=1
      fi
      fin_gone=1
    fi
    if [ \"$need\" = 12 ] && [ -z \"$term_sent\" ] && [ ! -f \"$mark.term/sent\" ] && [ ! -f \"$mark.term/hb\" ]; then
      if [ -n \"$fin_gone\" ]; then
        rmdir \"$mark.term\" 2>/dev/null
      else
        takeover=1
      fi
    fi
    rm -f \"$mark.finishing\"
    if [ -n \"$fin_pid\" ] && [ -n \"$fin_gone\" ]; then
      keep_tp=
      for tp in $term_pids; do [ \"$tp\" = \"$fin_pid\" ] || keep_tp=\"$keep_tp $tp\"; done
      term_pids=$keep_tp
    fi
    if [ -n \"$fin_gone\" ]; then
      fin_pid=
      fin_act=
    fi
    held=0
    [ \"$act\" != TERM ] || [ -z \"$term_sent\" ] || return 0
    [ ! -f \"$mark.directing\" ] && { [ -z \"$dir_pid\" ] || done_job \"$dir_pid\"; } || return 0
    mode=direct
  else
    held=0
  fi
  if [ \"$mode\" = both ]; then
    if touch \"$mark.finishing\" 2>/dev/null; then
      lock=$mark.finishing
    else
      [ \"$loose\" -lt 6 ] || return 0
      loose=$((loose + 1))
      lock=
    fi
  else
    if touch \"$mark.directing\" 2>/dev/null; then
      lock=$mark.directing
    else
      [ \"$loose\" -lt 6 ] || return 0
      loose=$((loose + 1))
      lock=
    fi
  fi
  try_n=$((try_n + 1))
  ( rows=$mark.row.$$.$try_n
    rc=1
    if [ \"$mode\" = direct ]; then
      hb_takeover=$takeover
      if direct \"$act\"; then
        rc=0
        [ \"$act\" != KILL ] || touch \"$mark.killed\" 2>/dev/null
      fi
    elif try_signal \"$act\"; then
      rc=0
    fi
    rm -f \"$rows\"
    [ -z \"$lock\" ] || rm -f \"$lock\"
    exit \"$rc\" ) 2>/dev/null &
  wpid=$!
  finishers=\"$finishers $wpid\"
  if [ \"$mode\" = both ]; then
    fin_pid=$wpid
    fin_act=$act
  else
    dir_pid=$wpid
  fi
  if [ \"$act\" = TERM ]; then
    term_pids=\"$term_pids $wpid\"
  fi
}
try_signal() {
  if signal \"$1\" \"$script\" || direct \"$1\"; then
    [ \"$1\" != KILL ] || touch \"$mark.killed\" 2>/dev/null
    return 0
  fi
  return 1
}
ps_hung=
kids_of() {
  kout=
  [ -z \"$ps_hung\" ] || return 0
  kfile=$mark.kids.${me:-$$}
  ( exec ps -A -o pid= -o ppid= > \"$kfile\" ) 2>/dev/null &
  kpid=$!
  kt=0
  while ! done_job \"$kpid\" && [ \"$kt\" -lt 10 ]; do
    sleep 0.1
    kt=$((kt + 1))
  done
  if done_job \"$kpid\"; then
    while read -r kp kpp; do
      [ \"$kpp\" != \"$1\" ] || kout=\"$kout $kp\"
    done 2>/dev/null < \"$kfile\"
  else
    kill -KILL \"$kpid\" 2>/dev/null
    ps_hung=1
  fi
  rm -f \"$kfile\" 2>/dev/null
}
parent_is() {
  [ -n \"$1\" ] && ! done_job \"$1\" || return 1
  pwant=$2
  ( p=$(exec ps -o ppid= -p \"$1\" 2>/dev/null); set -- $p; [ \"${1:-}\" = \"$pwant\" ] ) 2>/dev/null &
  ppid_job=$!
  pt=0
  while ! done_job \"$ppid_job\" && [ \"$pt\" -lt 20 ]; do
    sleep 0.1
    pt=$((pt + 1))
  done
  if done_job \"$ppid_job\"; then
    wait \"$ppid_job\" 2>/dev/null
    return $?
  fi
  pkill -KILL -P \"$ppid_job\" 2>/dev/null
  kill -KILL \"$ppid_job\" 2>/dev/null
  return 1
}
kill_kids() {
  kkp=$1
  ( for kp in $(exec pgrep -P \"$kkp\" 2>/dev/null); do
      p=$(exec ps -o ppid= -p \"$kp\" 2>/dev/null)
      set -- $p
      [ \"${1:-}\" = \"$kkp\" ] || continue
      kill -STOP \"$kp\" 2>/dev/null
      pkill -KILL -P \"$kp\" 2>/dev/null
      kill -KILL \"$kp\" 2>/dev/null
    done ) 2>/dev/null &
  kk_job=$!
  kkt=0
  while ! done_job \"$kk_job\" && [ \"$kkt\" -lt 10 ]; do
    sleep 0.1
    kkt=$((kkt + 1))
  done
  if ! done_job \"$kk_job\"; then
    pkill -KILL -P \"$kk_job\" 2>/dev/null
    kill -KILL \"$kk_job\" 2>/dev/null
  fi
}
child() { parent_is \"$1\" \"$$\"; }
stop_tree() {
  kill -STOP \"$1\" 2>/dev/null
  if [ -d \"${mark%/*}\" ]; then
    kids_of \"$1\"
    subs=$kout
    for sub in $subs; do
      parent_is \"$sub\" \"$1\" || continue
      kill -STOP \"$sub\" 2>/dev/null
      pkill -KILL -P \"$sub\" 2>/dev/null
      kill -KILL \"$sub\" 2>/dev/null
    done
  else
    kill_kids \"$1\"
  fi
  pkill -KILL -P \"$1\" 2>/dev/null
  kill -KILL \"$1\" 2>/dev/null
}
reader=
beat=
worker=
finishers=
seen=
listed=
note() {
  for item in $listed; do
    pid=${item%%:*}
    under=${item%@*}
    started=$(stamp \"$pid\" \"${under#*:}\" \"${item##*@}\") || continue
    case \" $seen \" in *\" $pid=$started \"*) ;; *) seen=\"$seen $pid=$started\" ;; esac
  done
}
list() { listed=$(tree \"$script\"); }
keep() { echo \"$seen\" > \"$mark.seen.$$\" 2>/dev/null && mv -f \"$mark.seen.$$\" \"$mark.seen\" 2>/dev/null; }
quit() {
  note
  keep
  ps_hung=
  if [ -n \"$beat\" ] && child \"$beat\"; then
    kill -STOP \"$beat\" 2>/dev/null
    if [ -d \"${mark%/*}\" ]; then
      kids_of \"$beat\"
      bw=$kout
      for w in $bw; do
        parent_is \"$w\" \"$beat\" || continue
        stop_tree \"$w\"
      done
      read -r worker 2>/dev/null < \"$mark.worker\"
      if [ -n \"$worker\" ] && parent_is \"$worker\" \"$beat\"; then
        stop_tree \"$worker\"
      fi
    else
      kill_kids \"$beat\"
    fi
    pkill -KILL -P \"$beat\" 2>/dev/null
    kill -KILL \"$beat\" 2>/dev/null
  fi
  rm -f \"$mark.trying\"
  for finisher in $finishers; do
    child \"$finisher\" || continue
    stop_tree \"$finisher\"
  done
  rm -f \"$mark.finishing\" \"$mark.directing\" \"$mark.row.$$.\"* \"$mark.row.try.$beat.\"* \"$mark.kids.\"*
  [ -z \"$reader\" ] || ! child \"$reader\" || kill -KILL \"$reader\" 2>/dev/null
  if [ -f \"${mark%/*}/dropped\" ] && script_dead; then
    rm -rf \"${mark%/*}\" 2>/dev/null
  fi
  exit 0
}
parent=$$
hb_claimed=
settle_owns_term=
on_usr1() { hb_claimed=1; }
on_usr2() { term_sent=1; }
on_hb_usr1() { hb_skip_term=1; }
on_hb_usr2() { hb_term_sent=1; [ -n \"$termed\" ] || termed=$beats; }
trap \"\" USR1 USR2
( trap on_hb_usr1 USR1
  trap on_hb_usr2 USR2
  me=$(exec /bin/sh -c \"echo \\$PPID\")
  hb_me=1
  beats=0
  termed=
  hb_skip_term=
  hb_term_sent=
  hb_killed=
  hb_worker=
  hb_act=
  hb_n=0
  idle=0
  while [ \"$(ps -o ppid= -p \"$me\" 2>/dev/null | tr -d \" \")\" = \"$parent\" ] && [ ! -f \"$mark.done\" ]; do
    beats=$((beats + 1))
    if [ -n \"$hb_worker\" ] && done_job \"$hb_worker\"; then
      if wait \"$hb_worker\" 2>/dev/null; then
        if [ \"$hb_act\" = TERM ]; then
          hb_term_sent=1
          [ -n \"$termed\" ] || termed=$beats
          kill -USR2 \"$parent\" 2>/dev/null
        else
          hb_killed=1
        fi
      fi
      hb_worker=
      hb_act=
    fi
    if [ -f \"$mark.look\" ]; then rm -f \"$mark.look\"; idle=0; elif [ -f \"$mark.killed\" ] || [ -n \"$hb_killed\" ]; then idle=$((idle + 1)); fi
    [ \"$idle\" -lt 20 ] || break
    touch \"$mark\" 2>/dev/null
    if [ -z \"$termed\" ]; then
      if [ -f \"$mark.term/sent\" ] || [ -f \"$mark.term\" ]; then
        termed=$beats
      elif [ -d \"$mark.term\" ] && [ ! -f \"$mark.finishing\" ] && [ ! -f \"$mark.directing\" ] && [ -z \"$hb_worker\" ]; then
        termed=$beats
      fi
    fi
    act=
    hb_takeover=
    if [ ! -f \"$mark.killed\" ] && [ -z \"$hb_killed\" ] && [ -z \"$hb_worker\" ] && [ ! -f \"$mark.trying\" ]; then
      if [ -z \"$termed\" ] && [ -z \"$hb_term_sent\" ] && [ -z \"$hb_skip_term\" ]; then
        if [ \"$beats\" -ge 40 ]; then
          act=TERM
          if [ -d \"$mark.term\" ] && [ ! -f \"$mark.term/sent\" ]; then
            hb_takeover=1
          fi
        fi
      elif [ -n \"$termed\" ] && [ $((beats - termed)) -ge 10 ]; then
        act=KILL
      fi
    fi
    if [ \"$act\" = TERM ]; then
      kill -USR1 \"$parent\" 2>/dev/null
      if [ -n \"$hb_skip_term\" ] || [ -n \"$hb_term_sent\" ]; then
        act=
      fi
    fi
    if [ -n \"$act\" ]; then
      if touch \"$mark.trying\" 2>/dev/null; then hlock=1; else hlock=; fi
      hb_n=$((hb_n + 1))
      ( rows=$mark.row.try.$me.$hb_n
        rc=1
        if direct \"$act\"; then
          rc=0
          [ \"$act\" = TERM ] || touch \"$mark.killed\" 2>/dev/null
        fi
        rm -f \"$rows\"
        [ -z \"$hlock\" ] || rm -f \"$mark.trying\"
        exit \"$rc\" ) 2>/dev/null &
      hb_worker=$!
      hb_act=$act
      echo \"$hb_worker\" > \"$mark.worker\" 2>/dev/null
    fi
    sleep 0.5
  done
  if [ -n \"$hb_worker\" ] && parent_is \"$hb_worker\" \"$me\"; then
    ps_hung=
    stop_tree \"$hb_worker\"
  fi
  rm -f \"$mark.trying\" \"$mark.row.try.$me.\"* \"$mark.kids.$me\" ) &
beat=$!
trap on_usr1 USR1
trap on_usr2 USR2
read -r seen 2>/dev/null < \"$mark.seen\"
trap quit TERM
skip=\" $1 $$ $beat \"
sid=
group=
if [ -d /proc/self ]; then
  sid=$(ps -o sid= -p \"$1\" 2>/dev/null | tr -d \" \")
  up=$1
  while up=$(ps -o ppid= -p \"$up\" 2>/dev/null | tr -d \" \") && [ -n \"$up\" ] && [ \"$up\" -gt 1 ]; do skip=\"$skip$up \"; done
else
  group=$(ps -o pgid= -p \"$1\" 2>/dev/null | tr -d \" \")
  [ \"$group\" = \"$1\" ] || group=
fi
look() {
  list
  note
  keep
  pids=$seen
  if [ -n \"$sid\" ]; then
    pids=\"$pids $(ps -o pid= -s \"$sid\" 2>/dev/null)\"
  elif [ -n \"$group\" ]; then
    pids=\"$pids $(ps -A -o pid= -o pgid= 2>/dev/null | while read -r pid pg; do [ \"$pg\" != \"$group\" ] || echo \"$pid\"; done)\"
  fi
}
unk=0
busy() {
  look
  read -r worker 2>/dev/null < \"$mark.worker\"
  cli_st=1
  if known; then cli_runs; cli_st=$?; fi
  if [ \"$cli_st\" = 0 ]; then
    unk=0
    touch \"$mark\" \"$mark.look\" 2>/dev/null
    return 0
  fi
  for entry in $pids; do
    pid=${entry%%=*}
    case \"$skip\" in *\" $pid \"*) continue ;; esac
    case \"$entry\" in *=*) started=${entry#*=} ;; *) started= ;; esac
    if running \"$pid\" \"$started\"; then
      unk=0
      touch \"$mark\" \"$mark.look\" 2>/dev/null
      return 0
    fi
  done
  if [ \"$cli_st\" != 1 ]; then
    if [ -f \"$mark.killed\" ]; then
      unk=$((unk + 1))
      [ \"$unk\" -lt 20 ] || return 1
    else
      touch \"$mark\" \"$mark.look\" 2>/dev/null
    fi
    touch \"$mark\" 2>/dev/null
    return 0
  fi
  unk=0
  touch \"$mark\" \"$mark.look\" 2>/dev/null
  return 1
}
quiet=0
settled() { if busy; then quiet=0; else quiet=$((quiet + 1)); fi; [ \"$quiet\" -ge 2 ]; }
finish() {
  hold=0
  while [ ! -f \"$mark.killed\" ] && [ \"$hold\" -lt 36 ]; do
    if known && ! kill -0 \"$cli\" 2>/dev/null; then break; fi
    touch \"$mark\" 2>/dev/null
    sleep 0.5
    kill_cli
    hold=$((hold + 1))
  done
  quit
}
list
kill_cli
note
keep
tries=0
term_try=
while [ \"$tries\" -lt 30 ]; do
  touch \"$3\" 2>/dev/null
  [ -n \"$term_try\" ] || ! term_done || term_try=$tries
  settled && quit
  sleep 0.1
  tries=$((tries + 1))
done
if [ -n \"$term_try\" ]; then
  if [ \"$term_try\" = 0 ]; then due=0; else due=$(((term_try + 5) / 5)); fi
fi
kill_cli
[ \"$2\" != - ] || finish
told=
while [ -d \"${3%/*}\" ] && [ ! -f \"$3.done\" ] && { [ -z \"$4\" ] || kill -0 \"$4\" 2>/dev/null; }; do
  touch \"$3\" 2>/dev/null
  settled && break
  if [ \"$quiet\" = 0 ] && [ -z \"$told\" ] && [ -f \"$3.killed\" ]; then
    told=1
    if [ -f \"$3.killed\" ] && true 2>/dev/null < /dev/tty; then
      echo \"CodexBar stopped this sign-in and is waiting for what it started to end. Press Return to stop waiting.\" > /dev/tty
      ( while true 2>/dev/null < /dev/tty; do read -r line < /dev/tty && touch \"$3.done\" 2>/dev/null && break; done ) &
      reader=$!
      skip=\"$skip$reader \"
    fi
  fi
  sleep 0.5
  kill_cli
done
finish
";

    /// Opens the script in Terminal (macOS) or the first terminal emulator found (Linux).
    fn launcher() -> &'static str {
        if cfg!(target_os = "macos") {
            r#"/usr/bin/open -a Terminal "$1""#
        } else {
            r#"if command -v x-terminal-emulator >/dev/null; then x-terminal-emulator -e "$1" &
elif command -v gnome-terminal >/dev/null; then gnome-terminal -- "$1" &
elif command -v konsole >/dev/null; then konsole -e "$1" &
elif command -v xfce4-terminal >/dev/null; then xfce4-terminal -e "$1" &
elif command -v kitty >/dev/null; then kitty "$1" &
elif command -v alacritty >/dev/null; then alacritty -e "$1" &
elif command -v xterm >/dev/null; then xterm -e "$1" &
else exit 127; fi"#
        }
    }

    /// Waits until the script in `folder` has ended (its `ended` mark: its CLI and what a cancelled CLI started have
    /// ended, and its status is out), or the folder is gone (the waiter read the status and deleted it). It waits up to
    /// `bound` for the watchdog to start stopping the CLI, then for as long as the watchdog keeps renewing its
    /// `stopping` mark (#349, `Stopping`): a CLI that outlasts the terminate signal, or what it started, is still
    /// stopping, however long that takes. The terminal then says the user can press Return to stop waiting.
    pub(super) fn await_status(folder: &Path, bound: std::time::Duration) {
        let ended = folder.join("ended");
        let mut stopping = Stopping::new(folder.join("stopping"), bound);
        while folder.exists() && !ended.exists() && stopping.goes_on() {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// Whether a stopped sign-in's watchdog is still stopping its CLI: within the bound it gets to start, or its mark
    /// changed in the last `STOPPING`. Changes are timed by this process's own clock, not the mark's time, so a change
    /// of the system clock neither ends the wait early nor holds it (SFL round 1 on #352).
    pub(super) struct Stopping {
        mark: std::path::PathBuf,
        deadline: std::time::Instant,
        seen: Option<std::time::SystemTime>,
        changed: std::time::Instant,
    }

    impl Stopping {
        pub(super) fn new(mark: std::path::PathBuf, bound: std::time::Duration) -> Self {
            let now = std::time::Instant::now();
            Self {
                mark,
                deadline: now + bound,
                seen: None,
                changed: now,
            }
        }

        /// Looks at the mark again: whether the wait goes on.
        pub(super) fn goes_on(&mut self) -> bool {
            let modified = self.mark.metadata().and_then(|meta| meta.modified()).ok();
            if modified != self.seen {
                self.seen = modified;
                self.changed = std::time::Instant::now();
            }
            std::time::Instant::now() < self.deadline
                || (self.seen.is_some() && self.changed.elapsed() < super::STOPPING)
        }
    }

    /// Marks the script folder `cancel`, if there is one, before its waiter is stopped (`Contained::close_console`).
    pub(super) fn mark_cancelled(folder: Option<&Path>) {
        if let Some(folder) = folder {
            let _ = std::fs::write(folder.join("cancel"), "");
        }
    }

    /// Deletes a sign-in's script folder once its waiter has ended (`Contained`'s drop), unless its script still runs:
    /// the watchdog reads the CLI's id from it, which a sign-in dropped without `close_console`, as Antigravity's dialog
    /// is when cancelled, would take away before the watchdog's one-second check had seen the waiter go (#363). The
    /// script then deletes it as it ends. Each side marks first and looks for the other's mark after (`dropped` here,
    /// `ended` there), so at least one of them deletes it. A script the terminal starts only now finds its `claim` taken,
    /// and runs nothing.
    pub(super) fn leave(folder: &Path) {
        if let Some(doomed) = given_up(folder) {
            let _ = std::fs::remove_dir_all(doomed);
        }
    }

    /// The folder `leave` deletes, if it deletes one: moved aside first, so a script the terminal starts while it goes
    /// finds no folder to claim. Deleted in place, the `claim` taken for it would go before the folder, and such a
    /// script could claim the folder again and start the CLI after the sign-in was given up (SFL round 1 on #365).
    ///
    /// A folder the script runs in, but `dropped` can't be written in, is left as it is: deleting it could take the
    /// CLI's id from the watchdog (SFL round 2 on #365). So is a folder claimed here that can't be moved aside, under
    /// any of a few fresh names: it stays claimed, so no script runs in it. Only an ended script's folder is ever
    /// deleted where it is.
    pub(super) fn given_up(folder: &Path) -> Option<std::path::PathBuf> {
        // Without randomness the name is all zeros: a name like any other, tried and passed over if taken.
        let fresh = || {
            let mut name = [0u8; 8];
            let _ = getrandom::fill(&mut name);
            Some(name.iter().map(|byte| format!("{byte:02x}")).collect::<String>())
        };
        given_up_naming(folder, std::iter::repeat_with(fresh).take(4))
    }

    /// Whether `pid` is an unreaped zombie process, queried directly from the kernel with no subprocess.
    pub(super) fn is_zombie(pid: libc::pid_t) -> bool {
        #[cfg(target_os = "linux")]
        {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|stat| stat.rsplit_once(") ").is_some_and(|(_, rest)| rest.starts_with('Z')))
        }
        #[cfg(target_os = "macos")]
        {
            // XNU's `proc_pidinfo` skips zombies, whereas `sysctl(CTL_KERN, KERN_PROC, KERN_PROC_PID, pid)` returns
            // `kinfo_proc` (648 bytes on 64-bit Darwin) whose leading `extern_proc` holds `p_stat` at byte offset 36
            // (`p_un` 16 + `p_vmspace` 8 + `p_sigacts` 8 + `p_flag` 4).
            #[repr(C, align(8))]
            struct KinfoBuf([u8; 648]);
            const P_STAT_OFFSET: usize = 36;
            let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
            let mut buf = KinfoBuf([0u8; 648]);
            let mut len = std::mem::size_of::<KinfoBuf>();
            // SAFETY: `mib` has 4 elements and `buf` is an 8-byte-aligned 648-byte buffer for `KERN_PROC_PID`.
            let rc = unsafe {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    mib.len() as libc::c_uint,
                    std::ptr::from_mut(&mut buf).cast::<libc::c_void>(),
                    &mut len,
                    std::ptr::null_mut(),
                    0,
                )
            };
            rc == 0 && len == std::mem::size_of::<KinfoBuf>() && u32::from(buf.0[P_STAT_OFFSET]) == libc::SZOMB
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            false
        }
    }

    /// Whether the script that recorded its pid in `folder/script` (once its watchdog started) is already gone or a
    /// zombie. A script killed with `SIGKILL` between `mkdir claim` and starting its watchdog / writing `script` (or
    /// whose pid was recycled before this runs) can't be distinguished from a live script, so its `0700` folder stays
    /// in the OS temp directory rather than risking deleting a live watchdog's `cli` id (#363, #366).
    fn script_gone(folder: &Path) -> bool {
        let Ok(text) = std::fs::read_to_string(folder.join("script")) else {
            return false;
        };
        let Ok(pid) = text.trim().parse::<libc::pid_t>() else {
            return false;
        };
        if pid <= 0 {
            return false;
        }
        // SAFETY: signal 0 only probes whether `pid` exists; it delivers no signal.
        let gone = unsafe { libc::kill(pid, 0) } != 0;
        gone || is_zombie(pid)
    }

    /// Whether a folder already claimed by a script must stay in place because the script may still be running (or
    /// `dropped` could not be written for it to clean up).
    fn should_keep_claimed(folder: &Path, ended: &Path) -> bool {
        if ended.exists() {
            return false;
        }
        std::fs::write(folder.join("dropped"), "").is_err() || (!ended.exists() && !script_gone(folder))
    }

    /// `given_up`, moving the folder aside under the first of `names` it can (`<folder>.gone-<name>`); a `None` name
    /// ends the tries.
    pub(super) fn given_up_naming(
        folder: &Path,
        names: impl IntoIterator<Item = Option<String>>,
    ) -> Option<std::path::PathBuf> {
        let ended = folder.join("ended");
        let claimed_here = !ended.exists() && std::fs::create_dir(folder.join("claim")).is_ok();
        if !claimed_here && should_keep_claimed(folder, &ended) {
            return None;
        }
        for name in names {
            let Some(name) = name else {
                break;
            };
            let mut aside = folder.as_os_str().to_owned();
            aside.push(".gone-");
            aside.push(name);
            let aside = std::path::PathBuf::from(aside);
            if std::fs::rename(folder, &aside).is_ok() {
                return Some(aside);
            }
        }
        (!claimed_here).then(|| folder.to_path_buf())
    }

    /// Starts `command` in a terminal: the waiting child, with the script folder `Contained` deletes once it has ended.
    pub(super) fn spawn(command: &Command) -> std::io::Result<super::Contained> {
        spawn_with(command, launcher())
    }

    /// The waiter's shell code, run with the script (`$1`), its status file (`$2`), its folder (`$3`) and CodexBar's process
    /// id (`$4`); `launch` starts the script without waiting for it. The waiter leaves its process id, and CodexBar's,
    /// for the script's watchdog, gives up when CodexBar is gone, and exits with the code it read. It leaves the folder:
    /// `Contained` deletes it once the waiter has ended. A waiter deleting it could race a cancel, and take the `cancel`
    /// mark away before the script settled what a CLI that ended at that moment started (SFL rounds 2 and 3 on #352).
    pub(super) fn waiter(launch: &str) -> String {
        format!(
            "echo \"$$ $4\" > \"$3/waiter\"\n{launch}\nwhile [ ! -f \"$2\" ]; do kill -0 \"$4\" 2>/dev/null || exit 1; sleep \
             0.5; done\ncode=$(cat \"$2\")\nexit \"${{code:-1}}\""
        )
    }

    /// The watchdog's shell code, for the tests.
    #[cfg(test)]
    pub(super) fn watchdog() -> Vec<u8> {
        [WAIT_FOR_WAITER, SETTLE].concat()
    }

    /// The settle alone, as the script's traps run it, for the tests.
    #[cfg(test)]
    pub(super) fn settle() -> &'static [u8] {
        SETTLE
    }

    /// `spawn`, with `launch` the shell code that starts the script (`$1`) without waiting for it.
    pub(super) fn spawn_with(command: &Command, launch: &str) -> std::io::Result<super::Contained> {
        let mut name = [0u8; 8];
        getrandom::fill(&mut name).map_err(|_| std::io::Error::other("no random name for the script folder"))?;
        let suffix: String = name.iter().map(|byte| format!("{byte:02x}")).collect();
        let dir = std::env::temp_dir().join(format!("codexbar-terminal-{suffix}"));
        std::fs::create_dir(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        // Terminal opens `.command` files; other terminals run any executable.
        let path = dir.join("sign-in.command");
        let status = dir.join("status");
        let mut file = std::fs::File::create(&path)?;
        file.write_all(&script(command, &dir))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
        Command::new("/bin/sh")
            .args(["-c", &waiter(launch), "sh"])
            .arg(&path)
            .arg(&status)
            .arg(&dir)
            .arg(std::process::id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|child| super::Contained {
                child,
                folder: Some(dir.clone()),
            })
    }
}

/// `spawn_console` with the script run by `sh` in the background rather than in a terminal window, for tests on macOS
/// and Linux: no window opens.
#[cfg(all(test, not(windows)))]
pub(crate) fn spawn_console_without_terminal(command: &mut Command) -> std::io::Result<Contained> {
    // A session of its own, as a terminal gives the script (`terminal::SETTLE`), where `setsid` is found (Linux), or
    // else a process group of its own, as Terminal gives it (macOS).
    terminal::spawn_with(
        command,
        r#"if command -v setsid >/dev/null; then setsid /bin/sh "$1" </dev/null >/dev/null 2>&1 &
elif command -v perl >/dev/null; then perl -e 'setpgrp(0, 0); exec @ARGV or die' /bin/sh "$1" </dev/null >/dev/null 2>&1 &
else /bin/sh "$1" </dev/null >/dev/null 2>&1 &
fi"#,
    )
}

#[cfg(all(test, not(windows)))]
mod tests {
    use std::ffi::OsStr;
    use std::path::Path;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::terminal::{quote, script};

    // SFL on #340: a timed-out sign-in killed its waiter before the waiter deleted the script folder.
    #[test]
    fn a_stopped_waiter_s_script_folder_goes_once_the_waiter_has_ended() {
        let root = std::env::temp_dir().join(format!("codexbar-terminal-drop-{}", std::process::id()));
        let (running, stopped) = (root.join("running"), root.join("stopped"));
        std::fs::create_dir_all(&running).unwrap();
        std::fs::create_dir_all(&stopped).unwrap();
        let sleeper = || Command::new("/bin/sh").args(["-c", "sleep 30"]).spawn().unwrap();

        let mut ended = super::Contained {
            child: sleeper(),
            folder: Some(stopped.clone()),
        };
        let _ = ended.child.kill();
        let _ = ended.child.wait();
        drop(ended);
        assert!(!stopped.exists(), "the stopped waiter's folder is deleted");

        let waiting = super::Contained {
            child: sleeper(),
            folder: Some(running.clone()),
        };
        let pid = waiting.child.id().to_string();
        drop(waiting);
        assert!(running.exists(), "a waiter still running keeps its folder");
        let _ = Command::new("kill").arg(&pid).status();
        let _ = std::fs::remove_dir_all(&root);
    }

    // SFL on #347: a waiter that read the status and deleted its folder just before the sign-in was stopped had a
    // finished CLI; the wait for its status file ends at once rather than after `CLI_STOP`.
    #[test]
    fn a_consumed_status_ends_the_wait_at_once() {
        // A folder of the test's own, gone as the waiter leaves it (SFL round 7 on #347).
        let gone = folder("consumed");
        std::fs::remove_dir(&gone).unwrap();
        let started = Instant::now();
        super::terminal::await_status(&gone, Duration::from_secs(5));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    // A console with no script folder (a CLI not started through a terminal) stops at once. A folder whose script never
    // writes its status, as when no terminal ran it, is waited for only up to the bound.
    #[test]
    fn closing_a_console_waits_only_as_long_as_its_script_can_report() {
        let mut plain = super::Contained {
            child: Command::new("sleep").arg("30").spawn().unwrap(),
            folder: None,
        };
        let started = Instant::now();
        plain.close_console();
        assert!(started.elapsed() < Duration::from_secs(1), "nothing to wait for");
        let silent = folder("silent");
        let started = Instant::now();
        super::terminal::await_status(&silent, Duration::from_millis(200));
        assert!(started.elapsed() >= Duration::from_millis(200), "waited the bound");
        let _ = std::fs::remove_dir_all(&silent);
    }

    #[test]
    fn the_terminal_script_runs_the_command_as_configured() {
        let mut command = Command::new("/opt/it's/claude");
        command
            .args(["auth", "login", "--claudeai"])
            .env("CLAUDE_CONFIG_DIR", "/tmp/a b")
            .env_remove("ANTHROPIC_API_KEY")
            .current_dir("/tmp");
        let text = String::from_utf8(script(&command, Path::new("/tmp/x"))).unwrap();
        assert!(text.starts_with(
            "#!/bin/sh\nmkdir '/tmp/x/claim' 2>/dev/null || exit 1\nread -r waiter app < '/tmp/x/waiter'\n"
        ));
        assert!(text.contains(
            "watchdog=$!\n{ echo $$ > '/tmp/x/script.tmp' && mv '/tmp/x/script.tmp' '/tmp/x/script'; } 2>/dev/null\n"
        ));
        assert!(text.contains("export CLAUDE_CONFIG_DIR='/tmp/a b'\n"));
        assert!(text.contains("unset ANTHROPIC_API_KEY\n"));
        assert!(text.contains("cd '/tmp' || { publish 1; end; exit 1; }\n"));
        assert!(text.contains(r"'/opt/it'\''s/claude' 'auth' 'login' '--claudeai'"));
        assert!(
            text.contains(
                "publish() { echo \"$1\" > '/tmp/x/status.tmp' && mv '/tmp/x/status.tmp' '/tmp/x/status'; }\n"
            )
        );
        assert!(text.ends_with("] || stopped\nend\n"));
        assert!(text.contains("\npublish \"$code\"\n"));
        // The watchdog reads no process's environment (SFL round 7 on #347).
        assert!(!text.contains("environ"));
        assert_eq!(quote(OsStr::new("a'b")), br"'a'\''b'");
        // A path that isn't UTF-8 keeps its bytes.
        use std::os::unix::ffi::OsStrExt as _;
        assert_eq!(quote(OsStr::from_bytes(b"/tmp/\xff")), b"'/tmp/\xff'");
    }

    /// A new folder of the test's own, which the scripts the tests run live in: one already there, which another user
    /// could have made and filled, fails the test rather than being used (SFL round 6 on #347).
    fn folder(name: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let dir = std::env::temp_dir().join(format!("codexbar-terminal-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    /// `sh` running the script at `path` in a session and process group of its own, as a terminal runs it: with `setsid`
    /// on Linux, where the watchdog follows the session; in a process group on macOS.
    fn run_script(path: &Path) -> Command {
        use std::os::unix::process::CommandExt as _;
        let mut shell = if cfg!(target_os = "linux") {
            let mut shell = Command::new("setsid");
            shell.arg("sh");
            shell
        } else {
            let mut shell = Command::new("sh");
            shell.process_group(0);
            shell
        };
        shell.arg(path);
        shell
    }

    #[test]
    fn the_script_reports_the_command_exit_code_through_sh() {
        let dir = folder("code");
        // A waiter that is alive for the whole run: this test process.
        std::fs::write(dir.join("waiter"), std::process::id().to_string()).unwrap();
        let mut command = Command::new("sh");
        command.args(["-c", "exit 3"]);
        let path = dir.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        assert!(Command::new("sh").arg(&path).status().unwrap().success());
        assert_eq!(std::fs::read_to_string(dir.join("status")).unwrap().trim(), "3");
        assert!(!dir.join("status.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_the_terminal_reports_a_failed_sign_in() {
        let dir = folder("hangup");
        std::fs::write(dir.join("waiter"), std::process::id().to_string()).unwrap();
        let started_file = dir.join("started");
        let mut command = Command::new("sh");
        command
            .args(["-c", r#"echo > "$STARTED"; exec sleep 30"#])
            .env("STARTED", &started_file);
        let path = dir.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        // A process group of its own, like the foreground job of a terminal.
        let mut shell = run_script(&path).spawn().unwrap();
        // Only once the CLI runs: a hang-up sent while the script is still starting it misses the CLI, and the script
        // then waits out the CLI's 30 s before its trap runs (seen on a loaded Linux machine).
        let waiting = Instant::now();
        while !started_file.exists() && waiting.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        // What a terminal sends its foreground job when its window closes.
        let group = format!("-{}", shell.id());
        assert!(
            Command::new("kill")
                .args(["-HUP", "--", &group])
                .status()
                .unwrap()
                .success()
        );
        let started = Instant::now();
        shell.wait().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the hang-up ended the script"
        );
        assert_eq!(std::fs::read_to_string(dir.join("status")).unwrap().trim(), "129");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // SFL round 5 on #347: a process the CLI started that survives the terminal's hang-up (it ignores it, or left the
    // terminal) is waited for before the closed terminal is reported, as for a cancelled sign-in: in the script's session
    // on Linux, its process group on macOS (#349), once the CLI's exit has handed it to another parent. The survivor
    // ends when the test says, so the wait is timed from that rather than from when the survivor started (#349).
    #[test]
    fn closing_the_terminal_waits_for_what_the_cli_started() {
        let dir = folder("hangup-survivor");
        let holder = folder("hangup-survivor-pid");
        std::fs::write(dir.join("waiter"), std::process::id().to_string()).unwrap();
        let (pid_file, release) = (holder.join("survivor"), holder.join("release"));
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                r#"( trap '' HUP; n=0; while [ ! -f "$RELEASE" ] && [ "$n" -lt 400 ]; do sleep 0.05; n=$((n + 1)); done ) & echo $! > "$PID_FILE.tmp" && mv "$PID_FILE.tmp" "$PID_FILE"; exec sleep 30"#,
            ])
            .env("PID_FILE", &pid_file)
            .env("RELEASE", &release);
        let path = holder.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        let mut shell = run_script(&path).spawn().unwrap();
        let waiting = Instant::now();
        while !pid_file.exists() && waiting.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let survivor = std::fs::read_to_string(&pid_file).unwrap().trim().to_owned();
        assert!(
            Command::new("kill")
                .args(["-HUP", "--", &format!("-{}", shell.id())])
                .status()
                .unwrap()
                .success()
        );
        // Longer than the watchdog's one-second sleep, which ends with it: only the survivor can still hold the script.
        // Watched rather than sampled once, so a test thread scheduled late, past the 3 s, doesn't fail it (SFL round 2
        // on #352).
        let hung_up = Instant::now();
        let mut waited = true;
        while hung_up.elapsed() < Duration::from_millis(1500) {
            if shell.try_wait().unwrap().is_some() {
                waited = hung_up.elapsed() >= Duration::from_millis(2500);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::write(&release, "").unwrap();
        shell.wait().unwrap();
        // It ended with the survivor rather than after the 30-try cap (SFL round 6 on #347): timed between the release
        // file and the script's `ended` mark, so a test thread scheduled late doesn't count (SFL round 4 on #352). A
        // script that ended before the release didn't wait for the survivor, however late this thread ran (#354). Two
        // quiet `busy()` scans plus `quit()`'s heartbeat teardown take ~0.75 s idle and ~1.4-1.5 s under loaded 3-vCPU
        // macOS CI, while running out the 30-try cap takes >3.8 s after the 1.5 s release even on idle hardware.
        let written = |path: &Path| path.metadata().and_then(|meta| meta.modified()).unwrap();
        let ended = written(&dir.join("ended")).duration_since(written(&release));
        let running = runs(&survivor);
        let status = std::fs::read_to_string(dir.join("status")).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&holder);
        assert!(waited, "the closed terminal waited for the survivor");
        let Ok(ended) = ended else {
            panic!("the script ended before the survivor was released");
        };
        assert!(
            ended < Duration::from_millis(2500),
            "ended with the survivor: {ended:?}"
        );
        assert!(!running, "the survivor ended before the closed terminal was reported");
        assert_eq!(status.trim(), "129");
    }

    /// Whether the process `pid` still runs (a zombie has ended).
    fn runs(pid: &str) -> bool {
        let state = Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .expect("ps runs");
        let state = String::from_utf8_lossy(&state.stdout);
        !state.trim().is_empty() && !state.contains('Z')
    }

    // SFL round 2 on #352: an interrupt (Ctrl+C) leaves the terminal open, so a process the CLI started that survives
    // it is waited for as for a stopped sign-in, past the 3 s a closed terminal gets, until it ends.
    #[test]
    fn an_interrupted_sign_in_waits_for_what_the_cli_started_until_it_ends() {
        let dir = folder("interrupt-survivor");
        let holder = folder("interrupt-survivor-pid");
        std::fs::write(dir.join("waiter"), std::process::id().to_string()).unwrap();
        let (pid_file, release) = (holder.join("survivor"), holder.join("release"));
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                r#"( trap '' HUP INT; n=0; while [ ! -f "$RELEASE" ] && [ "$n" -lt 400 ]; do sleep 0.05; n=$((n + 1)); done ) & echo $! > "$PID_FILE.tmp" && mv "$PID_FILE.tmp" "$PID_FILE"; exec sleep 30"#,
            ])
            .env("PID_FILE", &pid_file)
            .env("RELEASE", &release);
        let path = holder.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        let mut shell = run_script(&path).spawn().unwrap();
        let waiting = Instant::now();
        while !pid_file.exists() && waiting.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let survivor = std::fs::read_to_string(&pid_file).unwrap().trim().to_owned();
        // What a terminal sends its foreground job for Ctrl+C.
        assert!(
            Command::new("kill")
                .args(["-INT", "--", &format!("-{}", shell.id())])
                .status()
                .unwrap()
                .success()
        );
        let interrupted = Instant::now();
        let mut held = true;
        // Well past the 3 s a closed terminal gets, which its looks at what runs stretch to about 4 s.
        while interrupted.elapsed() < Duration::from_millis(8000) {
            if shell.try_wait().unwrap().is_some() {
                held = false;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        std::fs::write(&release, "").unwrap();
        shell.wait().unwrap();
        let running = runs(&survivor);
        let status = std::fs::read_to_string(dir.join("status")).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&holder);
        assert!(held, "still waiting for the survivor 8 s after the interrupt");
        assert!(
            !running,
            "the survivor ended before the interrupted sign-in was reported"
        );
        assert_eq!(status.trim(), "130");
    }

    // SFL round 5 on #352: the watchdog saw a helper the CLI started in a session or group of its own, and the CLI then
    // ended, leaving the helper to another parent. Ctrl+C then stops the watchdog, and the interrupt trap's settle
    // still waits for that helper, from what the watchdog saw.
    #[test]
    fn an_interrupt_during_a_stop_still_waits_for_what_the_watchdog_saw() {
        let dir = folder("interrupt-seen");
        let holder = folder("interrupt-seen-pid");
        // A waiter already gone: the watchdog stops the CLI at its first check.
        let mut gone = Command::new("true").spawn().unwrap();
        let gone_id = gone.id();
        gone.wait().unwrap();
        std::fs::write(dir.join("waiter"), gone_id.to_string()).unwrap();
        let pid_file = holder.join("helper");
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                r#"if command -v setsid >/dev/null; then setsid /bin/sh -c 'sleep 6' & else perl -e 'setpgrp(0, 0); exec @ARGV' /bin/sh -c 'sleep 6' & fi
echo $! > "$PID_FILE.tmp" && mv "$PID_FILE.tmp" "$PID_FILE"
trap 'exit 0' TERM
n=0; while [ "$n" -lt 600 ]; do sleep 0.1; n=$((n + 1)); done"#,
            ])
            .env("PID_FILE", &pid_file);
        let path = holder.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        let mut shell = run_script(&path).spawn().unwrap();
        let waiting = Instant::now();
        while !pid_file.exists() && waiting.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let helper = std::fs::read_to_string(&pid_file).unwrap().trim().to_owned();
        // Past the watchdog's first check and the CLI's end on its signal: the helper now has another parent.
        std::thread::sleep(Duration::from_millis(2500));
        assert!(runs(&helper), "the helper runs as the sign-in is interrupted");
        assert!(
            Command::new("kill")
                .args(["-INT", "--", &format!("-{}", shell.id())])
                .status()
                .unwrap()
                .success()
        );
        shell.wait().unwrap();
        let running = runs(&helper);
        let status = std::fs::read_to_string(dir.join("status")).unwrap_or_default();
        if running {
            let _ = Command::new("kill").args(["-KILL", &helper]).status();
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&holder);
        assert!(!running, "the helper ended before the interrupted stop was reported");
        assert_eq!(status.trim(), "130");
    }

    /// When process `pid` started, as the watchdog keeps it: the kernel's count since boot on Linux, seconds since 1970
    /// from `ps`'s start time in UTC elsewhere.
    fn start_of(pid: &str) -> String {
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            let fields = stat.rsplit_once(") ").map_or("", |(_, fields)| fields);
            return fields.split_whitespace().nth(19).unwrap_or_default().to_owned();
        }
        let out = Command::new("/bin/sh")
            .args([
                "-c",
                r#"set -- $(ps -o lstart= -p "$1"); [ $# -gt 0 ] && date -j -f "%a %b %d %T %Y" "$*" +%s"#,
                "sh",
                pid,
            ])
            .env("LC_ALL", "C")
            .env("TZ", "UTC0")
            .output()
            .expect("sh runs");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// Runs a stopped sign-in's script, its waiter already gone, with `seen` as what a watchdog saw before
    /// (`stopping.seen`), and how long it took to end.
    fn stop_with_seen(name: &str, seen: &str) -> Duration {
        let dir = folder(name);
        let mut gone = Command::new("true").spawn().unwrap();
        let gone_id = gone.id();
        gone.wait().unwrap();
        std::fs::write(dir.join("waiter"), gone_id.to_string()).unwrap();
        std::fs::write(dir.join("stopping.seen"), seen).unwrap();
        let mut command = Command::new("sleep");
        command.arg("30");
        let path = dir.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        let started = Instant::now();
        // In a time zone other than the one the starts were read in: a change of zone doesn't change them (SFL round 3
        // on #357).
        let mut shell = run_script(&path).env("TZ", "JST-9").spawn().unwrap();
        shell.wait().unwrap();
        let took = started.elapsed();
        let _ = std::fs::remove_dir_all(&dir);
        took
    }

    // SFL round 5 on #357: a helper the CLI started in a session or group of its own, listed under the CLI before the
    // terminate signal, has another parent by the time its start is read once the CLI has ended on that signal (each
    // read made slow here, through `cat` on Linux and `date` on macOS). It started before the listing, so it is still
    // taken, and the stop waits until it ends.
    #[test]
    fn a_stop_waits_for_a_helper_left_to_another_parent_as_the_cli_ends() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = folder("reparented");
        let holder = folder("reparented-helper");
        let tools = folder("reparented-tools");
        // The first `pgrep` takes 2 s, and the CLI starts the helper during it, so the helper is born while the tree is
        // listed (Codex on #357).
        for (tool, real, delay) in [
            ("cat", ["/bin/cat", "/usr/bin/cat"], "sleep 0.3"),
            ("date", ["/bin/date", "/usr/bin/date"], "sleep 0.3"),
            (
                "pgrep",
                ["/usr/bin/pgrep", "/bin/pgrep"],
                "[ -f \"$0.slow\" ] || { : > \"$0.slow\"; sleep 2; }",
            ),
        ] {
            let real = real
                .into_iter()
                .find(|path| Path::new(path).exists())
                .expect("installed");
            let path = tools.join(tool);
            std::fs::write(&path, format!("#!/bin/sh\n{delay}\nexec {real} \"$@\"\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let helper = holder.join("helper");
        // It notes its own end as it ends, so the stop is timed against the helper itself (#359).
        std::fs::write(&helper, "#!/usr/bin/perl\nsleep 6;\nopen(my $f, '>', \"$0.ended\");\n").unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut gone = Command::new("true").spawn().unwrap();
        let gone_id = gone.id();
        gone.wait().unwrap();
        std::fs::write(dir.join("waiter"), gone_id.to_string()).unwrap();
        let pid_file = holder.join("helper-id");
        let mut command = Command::new("/bin/sh");
        command
            .args([
                "-c",
                r#"trap 'exit 0' TERM
sleep 2
if command -v setsid >/dev/null; then setsid "$HELPER" & else perl -e 'setpgrp(0, 0); exec @ARGV' "$HELPER" & fi
echo $! > "$PID_FILE.tmp" && mv "$PID_FILE.tmp" "$PID_FILE"
n=0; while [ "$n" -lt 600 ]; do sleep 0.1; n=$((n + 1)); done"#,
            ])
            .env("HELPER", &helper)
            .env("PID_FILE", &pid_file);
        let path = holder.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        let mut shell = run_script(&path)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display()))
            .spawn()
            .unwrap();
        let waiting = Instant::now();
        while !pid_file.exists() && waiting.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let helper_id = std::fs::read_to_string(&pid_file).unwrap_or_default().trim().to_owned();
        let started = start_of(&helper_id);
        shell.wait().unwrap();
        let modified = |path: std::path::PathBuf| std::fs::metadata(path).and_then(|file| file.modified()).ok();
        let helper_ended = modified(holder.join("helper.ended"));
        let script_ended = modified(dir.join("ended"));
        let running = !helper_id.is_empty() && runs(&helper_id);
        if running && !started.is_empty() && start_of(&helper_id) == started {
            let _ = Command::new("kill").args(["-KILL", &helper_id]).status();
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&holder);
        let _ = std::fs::remove_dir_all(&tools);
        assert!(!helper_id.is_empty(), "the CLI started the helper");
        // The helper's own note, written as it ends, and the script's, not a time the test thread took, so a test thread
        // held up past the helper's end neither passes a stop that dropped it (SFL round 6 on #357, round 1 on #361) nor
        // fails one that waited (#359).
        assert!(
            matches!((helper_ended, script_ended), (Some(helper), Some(script)) if helper <= script),
            "the stop lasted until the helper ended: helper {helper_ended:?}, script {script_ended:?}"
        );
        assert!(!running, "the helper ended before the stop did");
    }

    // SFL round 3 on #357: a helper whose name holds a line break, started in a session or group of its own by a CLI
    // that then ends, is seen only through the script's tree, and the stop still waits until it ends.
    #[test]
    fn a_stop_waits_for_a_helper_whose_name_holds_a_line_break() {
        let dir = folder("multiline-name");
        let holder = folder("multiline-name-helper");
        let helper = holder.join("a\nb");
        // It sleeps in itself, with no child the watchdog could wait for instead.
        std::fs::write(&helper, "#!/usr/bin/perl\nsleep 4;\n").unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut gone = Command::new("true").spawn().unwrap();
        let gone_id = gone.id();
        gone.wait().unwrap();
        std::fs::write(dir.join("waiter"), gone_id.to_string()).unwrap();
        let pid_file = holder.join("helper");
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                r#"if command -v setsid >/dev/null; then setsid "$HELPER" & else perl -e 'setpgrp(0, 0); exec @ARGV' "$HELPER" & fi
echo $! > "$PID_FILE.tmp" && mv "$PID_FILE.tmp" "$PID_FILE"
trap 'exit 0' TERM
n=0; while [ "$n" -lt 600 ]; do sleep 0.1; n=$((n + 1)); done"#,
            ])
            .env("HELPER", &helper)
            .env("PID_FILE", &pid_file);
        let path = holder.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        let mut shell = run_script(&path).spawn().unwrap();
        // The helper's id and start, noted while it runs, so the cleanup kills only that process (SFL round 4 on #357).
        let waiting = Instant::now();
        while !pid_file.exists() && waiting.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let helper_id = std::fs::read_to_string(&pid_file).unwrap_or_default().trim().to_owned();
        let started = start_of(&helper_id);
        let named = std::fs::read_to_string(format!("/proc/{helper_id}/comm")).ok();
        shell.wait().unwrap();
        let running = !helper_id.is_empty() && runs(&helper_id);
        if running && !started.is_empty() && start_of(&helper_id) == started {
            let _ = Command::new("kill").args(["-KILL", &helper_id]).status();
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&holder);
        assert!(!helper_id.is_empty(), "the CLI started the helper");
        assert!(!running, "the helper ended before the stop did (named {named:?})");
    }

    // #354: what the watchdog saw is kept with when each process started. A process now holding an id it saw, but
    // started at another time, took that id after the process it saw ended, and doesn't keep the stop waiting; the
    // process it saw, started then, does. The ids here are a process of the test's own, outside the script's session or
    // group, so only what the watchdog saw can hold the stop.
    #[test]
    fn a_seen_id_another_process_took_doesn_t_keep_a_stop_waiting() {
        let mut other = Command::new("sleep").arg("30").spawn().unwrap();
        let pid = other.id().to_string();
        let reused = stop_with_seen("seen-reused", &format!(" {pid}=1"));
        let _ = other.kill();
        let _ = other.wait();
        assert!(
            reused < Duration::from_secs(4),
            "the reused id didn't hold the stop: {reused:?}"
        );
        // The positive control, with a process of its own that still has over 5 s to run as the stop starts: the stop
        // lasts until it ends (SFL round 2 on #357).
        let mut same = Command::new("sleep").arg("6").spawn().unwrap();
        let ends = Instant::now() + Duration::from_secs(6);
        let pid = same.id().to_string();
        let seen = format!(" {pid}={}", start_of(&pid));
        let left = ends.saturating_duration_since(Instant::now());
        let took = stop_with_seen("seen-same", &seen);
        let ended = same.try_wait().unwrap().is_some();
        let _ = same.kill();
        let _ = same.wait();
        assert!(
            left > Duration::from_secs(5),
            "the process ran as the stop started: {left:?} left"
        );
        assert!(
            ended && took + Duration::from_millis(500) >= left,
            "it held the stop until it ended: {took:?} of {left:?}"
        );
    }

    // #354: a look at what runs can take longer than `STOPPING`, here a first `pgrep` that takes 7 s. The watchdog's
    // helper renews the mark meanwhile, so the wait for a stopped sign-in lasts until the script has ended rather than
    // ending 5 s after the mark's last renewal while the watchdog still works.
    #[test]
    fn a_stop_waits_while_one_look_at_what_runs_is_slow() {
        let dir = folder("slow-look");
        let tools = folder("slow-look-tools");
        let pgrep = tools.join("pgrep");
        let real = ["/usr/bin/pgrep", "/bin/pgrep"]
            .into_iter()
            .find(|path| Path::new(path).exists())
            .expect("pgrep is installed");
        std::fs::write(
            &pgrep,
            format!("#!/bin/sh\n[ -f \"$0.slow\" ] || {{ : > \"$0.slow\"; sleep 7; }}\nexec {real} \"$@\"\n"),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&pgrep, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut gone = Command::new("true").spawn().unwrap();
        let gone_id = gone.id();
        gone.wait().unwrap();
        std::fs::write(dir.join("waiter"), gone_id.to_string()).unwrap();
        let mut command = Command::new("sleep");
        command.arg("30");
        let path = dir.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        let mut shell = run_script(&path)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display()))
            .spawn()
            .unwrap();
        super::terminal::await_status(&dir, Duration::from_secs(2));
        let ended = dir.join("ended").exists();
        let slowed = tools.join("pgrep.slow").exists();
        shell.wait().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&tools);
        assert!(slowed, "the watchdog's first look was the slow one");
        assert!(ended, "the wait lasted until the script ended");
    }

    /// How a stopped sign-in's script went with fake tools (`stop_with_stalled_look`).
    struct Stalled {
        /// How long the wait for the stop lasted.
        waited: Duration,
        /// Whether the script had ended by then.
        ended: bool,
        /// When, after the script started, a `pgrep` was seen to stall, if one did.
        stalled: Option<Duration>,
        /// Whether the CLI still ran as the wait ended.
        cli_running: bool,
        /// Whether the CLI started (`STUBBORN` notes it).
        cli_started: bool,
        /// How many terminate signals the CLI noted (`COUNTING`).
        terms: usize,
        /// With `sleep` faked to note its half-second naps (`NAPS`), whether one more was taken in the 2 s after the
        /// wait ended: only the heartbeat takes them while the settle is stuck in a look.
        beating: Option<bool>,
        /// For a lookup a fake `ps` left stuck, writing its id to `ps.hung`: whether it still ran as the wait ended.
        hung: Option<bool>,
        /// Seconds from the terminate signal reaching the CLI (`GRACEFUL` notes it) to the kill's mark, if both came.
        grace: Option<f64>,
    }

    /// The fake tools a stopped sign-in's script runs with (`stop_with_stalled_look`).
    struct Look<'a> {
        /// Shell lines the fake `pgrep` runs first, which may end it.
        before: &'a str,
        /// A shell condition, given `$KILLED` (the mark of a killed CLI), under which the fake `pgrep` stalls, the first
        /// time it holds, for `stalls` seconds.
        stall: &'a str,
        stalls: u64,
        /// Other tools faked: a name, and shell lines run before the real one, given `$last`, the last argument.
        fakes: &'a [(&'a str, &'a str)],
        /// When to kill the script outright, with no trap run.
        end_script_after: Option<Duration>,
        /// Whether CodexBar's process id, written beside the waiter's, is already gone.
        app_gone: bool,
    }

    impl Default for Look<'_> {
        fn default() -> Self {
            Look {
                before: "",
                stall: "false",
                stalls: 0,
                fakes: &[],
                end_script_after: None,
                app_gone: false,
            }
        }
    }

    /// Runs a stopped sign-in's script over `cli`, its waiter already gone, with the fake tools `look` describes.
    fn stop_with_stalled_look(name: &str, cli: &[&str], look: Look) -> Stalled {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = folder(name);
        let tools = folder(&format!("{name}-tools"));
        let real = |tool: &str| {
            [format!("/usr/bin/{tool}"), format!("/bin/{tool}")]
                .into_iter()
                .find(|path| Path::new(path).exists())
                .expect("installed")
        };
        let fake = |tool: &str, body: String| {
            let path = tools.join(tool);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        let (before, stall, stalls) = (look.before, look.stall, look.stalls);
        fake(
            "pgrep",
            format!(
                "#!/bin/sh\n{before}\nif [ ! -f \"$0.stalled\" ] && {stall}; then echo $$ > \"$0.stalled.tmp\" && mv \"$0.stalled.tmp\" \"$0.stalled\"; exec sleep {stalls}; fi\nexec {} \"$@\"\n",
                real("pgrep")
            ),
        );
        for (tool, lines) in look.fakes {
            fake(
                tool,
                format!("#!/bin/sh\nfor last; do :; done\n{lines}\nexec {} \"$@\"\n", real(tool)),
            );
        }
        let gone = || {
            let mut gone = Command::new("true").spawn().unwrap();
            let id = gone.id();
            gone.wait().unwrap();
            id
        };
        let waiter = match look.app_gone {
            true => format!("{} {}", gone(), gone()),
            false => gone().to_string(),
        };
        std::fs::write(dir.join("waiter"), waiter).unwrap();
        let mut command = Command::new(cli[0]);
        command.args(&cli[1..]);
        let path = dir.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        let started = Instant::now();
        // The stalled `pgrep`'s id and start, read as soon as it stalls, so the cleanup ends only that process (SFL
        // round 1 on #361), and when that was.
        let marker = tools.join("pgrep.stalled");
        let waiting = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let watching = waiting.clone();
        let watcher = std::thread::spawn(move || {
            while !marker.exists() && watching.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
            let seen = started.elapsed();
            let id = std::fs::read_to_string(&marker).unwrap_or_default().trim().to_owned();
            let start = start_of(&id);
            (id, start, seen)
        });
        let mut shell = run_script(&path)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display()))
            .env("KILLED", dir.join("stopping.killed"))
            .env("STARTED", dir.join("cli.started"))
            .spawn()
            .unwrap();
        if let Some(after) = look.end_script_after {
            std::thread::sleep(after);
            let _ = shell.kill();
        }
        // As long as `close_console` gives the watchdog to start, so a loaded machine doesn't end the wait first.
        super::terminal::await_status(&dir, super::CLI_STOP);
        let waited = started.elapsed();
        waiting.store(false, std::sync::atomic::Ordering::SeqCst);
        let lines = |path: &Path| std::fs::read_to_string(path).map_or(0, |text| text.lines().count());
        let naps = tools.join("sleep.naps");
        let beating = naps.exists().then(|| {
            let before = lines(&naps);
            std::thread::sleep(Duration::from_secs(2));
            lines(&naps) > before
        });
        let terms = lines(&dir.join("cli.started.terms"));
        let ended = dir.join("ended").exists();
        let termed_at = std::fs::read_to_string(dir.join("cli.started.termat"))
            .ok()
            .and_then(|text| text.trim().parse::<f64>().ok());
        let killed_at = std::fs::metadata(dir.join("stopping.killed"))
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|at| at.as_secs_f64());
        let grace = termed_at.zip(killed_at).map(|(termed, killed)| killed - termed);
        // A lookup a fake `ps` left stuck, if it wrote its id: whether it outlived the stop.
        let hung = std::fs::read_to_string(tools.join("ps.hung"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let hung_start = start_of(&hung);
        let hung_running = !hung.is_empty() && runs(&hung);
        if hung_running && !hung_start.is_empty() && start_of(&hung) == hung_start {
            let _ = Command::new("kill").args(["-KILL", &hung]).status();
        }
        let cli_id = std::fs::read_to_string(dir.join("cli"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let cli_start = start_of(&cli_id);
        let cli_running = !cli_id.is_empty() && runs(&cli_id);
        let cli_started = dir.join("cli.started").exists();
        // A CLI the test left running, ended only if it is still that process.
        if cli_running && !cli_start.is_empty() && start_of(&cli_id) == cli_start {
            let _ = Command::new("kill").args(["-KILL", &cli_id]).status();
        }
        let (stalled, stalled_start, seen) = watcher.join().unwrap();
        if !stalled.is_empty() && !stalled_start.is_empty() && runs(&stalled) && start_of(&stalled) == stalled_start {
            let _ = Command::new("kill").args(["-KILL", &stalled]).status();
        }
        shell.wait().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&tools);
        Stalled {
            waited,
            ended,
            stalled: (!stalled.is_empty()).then_some(seen),
            cli_running,
            cli_started,
            terms,
            beating,
            hung: (!hung.is_empty()).then_some(hung_running),
            grace,
        }
    }

    /// Shell lines for a fake `ps` that tell whether the caller is a try the settle runs beside it: `ps`'s parent's
    /// parent is the settle, whose own parent is the script, the leader of the process group. `$R` is the real `ps`.
    const FROM_A_TRY: &str = "R=/bin/ps; [ -x \"$R\" ] || R=/usr/bin/ps\ng=$(\"$R\" -o pgid= -p $$ | tr -d \" \")\na=$(\"$R\" -o ppid= -p $PPID | tr -d \" \")\nb=$(\"$R\" -o ppid= -p \"$a\" | tr -d \" \")\n";

    /// A CLI that notes each terminate signal it gets (`Stalled::terms`) and goes on, so the watchdog kills it. It ends on
    /// its own after 120 s, like `STUBBORN`, so a test of a broken stop still ends.
    const COUNTING: &[&str] = &[
        "perl",
        "-e",
        r#"open(my $f, '>', $ENV{STARTED}); $SIG{TERM} = sub { open(my $t, '>>', "$ENV{STARTED}.terms") or return; print $t "t\n"; close $t }; sleep 1 for 1 .. 120"#,
    ];

    /// A CLI that notes when the terminate signal reached it (`Stalled::grace`) and goes on, so the watchdog kills it;
    /// it ends on its own after 120 s.
    const GRACEFUL: &[&str] = &[
        "perl",
        "-e",
        r#"use Time::HiRes; open(my $f, '>', $ENV{STARTED}); $SIG{TERM} = sub { open(my $t, '>', "$ENV{STARTED}.termat") or return; printf $t "%.3f\n", Time::HiRes::time(); close $t }; sleep 1 for 1 .. 120"#,
    ];

    /// A fake `sleep` that notes each half-second nap (`Stalled::beating`).
    const NAPS: (&str, &str) = ("sleep", "[ \"$last\" != 0.5 ] || echo >> \"$0.naps\"");

    /// A CLI that ignores the terminate signal, so the watchdog kills it, and runs well beyond any test's wait, so
    /// none passes by its ending on its own (SFL round 5 on #361).
    const STUBBORN: &[&str] = &[
        "perl",
        "-e",
        "open(my $f, '>', $ENV{STARTED}) if $ENV{STARTED}; $SIG{TERM} = 'IGNORE'; sleep 120",
    ];

    /// `STUBBORN` in a session of its own, so neither the tree nor the script's session or group finds it.
    const ALONE: &[&str] = &[
        "perl",
        "-e",
        "use POSIX; POSIX::setsid(); open(my $f, '>', $ENV{STARTED}) if $ENV{STARTED}; $SIG{TERM} = 'IGNORE'; sleep 120",
    ];

    // #359: once the CLI is killed, a look that never answers keeps the stopped sign-in busy for 10 s after the last
    // look ended, not until it answers: the mark then lapses and the wait ends while the watchdog is still stuck. The
    // CLI here ignores the terminate signal, so it is killed, and the next look's `pgrep` hangs. The wait lasts the 10 s
    // and the 5 s the mark counts for, not less (SFL round 2 on #361). The heartbeat then ends rather than going on
    // with nothing to renew (#363).
    #[test]
    fn a_look_that_never_answers_once_the_cli_is_killed_holds_a_stop_only_for_a_while() {
        let look = Look {
            stall: "[ -f \"$KILLED\" ]",
            stalls: 120,
            fakes: &[NAPS],
            ..Look::default()
        };
        let stop = stop_with_stalled_look("stalled-look", STUBBORN, look);
        let stalled = stop.stalled.expect("a look after the kill stalled");
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.ended, "the wait ended while the watchdog was still stuck");
        assert!(!stop.cli_running, "the CLI was killed");
        assert!(
            stalled + Duration::from_secs(12) <= stop.waited && stop.waited < Duration::from_secs(40),
            "the stalled look held the stop for 15 s or so: stalled at {stalled:?}, released at {:?}",
            stop.waited
        );
        assert_eq!(stop.beating, Some(false), "the heartbeat ended with its bound");
    }

    // SFL rounds 1 to 4 on #361: a look that stalls before the CLI is killed, here the first `pgrep`, before the
    // terminate signal, for 90 s, doesn't keep the CLI running, even with the CLI's id written late, 25 s in: the
    // heartbeat takes the look as stuck after 20 s, sends the id the terminate signal once it is out and the kill 5 s
    // later, and the wait then ends as after any kill, while the look is still stuck.
    #[test]
    fn a_look_that_stalls_before_the_cli_is_killed_still_stops_the_cli() {
        let look = Look {
            stall: "true",
            stalls: 90,
            fakes: &[("mv", "case \"$last\" in */cli) sleep 25 ;; esac")],
            ..Look::default()
        };
        let stop = stop_with_stalled_look("stalled-first-look", STUBBORN, look);
        assert!(stop.stalled.is_some(), "the first look stalled");
        assert!(stop.cli_started, "the CLI ran: {:?}", stop.waited);
        assert!(!stop.cli_running, "the CLI was stopped by its own id");
        assert!(!stop.ended, "the wait ended while the watchdog was still stuck");
        assert!(
            stop.waited < Duration::from_secs(75),
            "it ended after the kill: {:?}",
            stop.waited
        );
    }

    // SFL rounds 2 and 3 on #361: with every `pgrep` failing, the watchdog still stops the CLI, by the id it wrote, and
    // the stop ends once nothing runs.
    #[test]
    fn a_cli_is_stopped_by_its_own_id_when_pgrep_fails() {
        let look = Look {
            before: "exit 3",
            ..Look::default()
        };
        let stop = stop_with_stalled_look("failed-pgrep", STUBBORN, look);
        assert!(stop.cli_started, "the CLI ran");
        assert!(stop.ended, "the stop ended: {:?}", stop.waited);
        assert!(!stop.cli_running, "the CLI was killed");
        assert!(
            stop.waited < Duration::from_secs(15),
            "the CLI was killed well before it would end: {:?}",
            stop.waited
        );
    }

    // SFL round 5 on #361: a CLI that moved into a session of its own, with `pgrep` failing, is in neither the tree
    // nor the script's session, so two looks find nothing; it still counts as running while it is the script's child,
    // and is killed before the stop ends.
    #[test]
    fn a_cli_in_a_session_of_its_own_is_killed_when_pgrep_fails() {
        let look = Look {
            before: "exit 3",
            ..Look::default()
        };
        let stop = stop_with_stalled_look("own-session-cli", ALONE, look);
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed before the stop ended");
        assert!(stop.ended, "the stop ended: {:?}", stop.waited);
        assert!(
            stop.waited < Duration::from_secs(15),
            "it ended once the CLI was killed: {:?}",
            stop.waited
        );
    }

    // SFL round 5 on #361: reading what an earlier watchdog saw can stall, here a `cat` of it that takes 60 s; the
    // settle reads it with a built-in, after its heartbeat has started, so the CLI is still killed and the stop ends.
    #[test]
    fn a_stalled_read_of_what_a_watchdog_saw_doesn_t_hold_the_stop() {
        let look = Look {
            fakes: &[("cat", "case \"$last\" in *.seen) sleep 60 ;; esac")],
            ..Look::default()
        };
        let stop = stop_with_stalled_look("stalled-seen-read", STUBBORN, look);
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed");
        assert!(stop.ended, "the stop ended: {:?}", stop.waited);
        assert!(
            stop.waited < Duration::from_secs(15),
            "the read didn't hold it: {:?}",
            stop.waited
        );
    }

    // SFL round 5 on #361: once the script is killed outright, its CLI is no longer its child, and may end and leave
    // its id to another process: the heartbeat, still running, signals that id no more. Here the first `pgrep` stalls,
    // so only the heartbeat could signal it, and the CLI, left running, still runs as the wait ends.
    #[test]
    fn a_cli_whose_script_was_killed_isn_t_signalled_by_its_id() {
        let look = Look {
            stall: "true",
            stalls: 90,
            end_script_after: Some(Duration::from_secs(2)),
            ..Look::default()
        };
        let stop = stop_with_stalled_look("script-killed", STUBBORN, look);
        assert!(stop.cli_started, "the CLI ran");
        assert!(
            stop.cli_running,
            "the CLI, no longer the script's child, wasn't signalled"
        );
        assert!(
            stop.waited >= Duration::from_secs(25),
            "the heartbeat's kill was due: {:?}",
            stop.waited
        );
    }

    // #363: the settle sends the CLI the terminate signal with the script's other children, and no more by its id: a
    // CLI that put the default handler back after the first could be cut short by a second.
    #[test]
    fn a_stopped_cli_gets_the_terminate_signal_once() {
        let stop = stop_with_stalled_look("terminate-once", COUNTING, Look::default());
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed");
        assert!(stop.ended, "the stop ended: {:?}", stop.waited);
        assert_eq!(stop.terms, 1, "one terminate signal");
    }

    // #363: with every `pgrep` failing, a lookup of the CLI that fails without saying there is no such process (here
    // for the first 8 s) tells nothing: the CLI isn't taken for ended, the kill isn't counted, and the stop goes on
    // until a lookup that answers lets the CLI be killed by its id. The CLI is in a session of its own, so only that
    // lookup finds it.
    #[test]
    fn a_failed_lookup_of_the_cli_neither_ends_the_stop_nor_counts_as_its_kill() {
        stop_with_failed_lookups("failed-cli-lookup", "exit 2");
    }

    // SFL round 2 on #365: `ps` can fail with exit 1 and print nothing, as it does for no such process (procps when
    // it can't select the ids, Apple's when it can't allocate). That still tells nothing while the id runs.
    #[test]
    fn a_lookup_that_fails_as_for_no_such_process_tells_nothing_while_the_cli_runs() {
        stop_with_failed_lookups("failed-cli-lookup-1", "exit 1");
    }

    /// `ALONE` stopped with every `pgrep` failing and each lookup of the CLI ending with `fail` for its first 8 s: the
    /// stop holds until a lookup answers and the CLI is killed by its id, and no longer.
    fn stop_with_failed_lookups(name: &str, fail: &str) {
        let lines = format!(
            "case \"$*\" in *\"ppid= -o stat=\"*)\n  now=$(date +%s)\n  [ -f \"$0.first\" ] || echo \"$now\" > \"$0.first\"\n  read -r first < \"$0.first\"\n  [ $((now - first)) -ge 8 ] || {fail} ;;\nesac"
        );
        let fakes = [("ps", lines.as_str())];
        let look = Look {
            before: "exit 3",
            fakes: &fakes,
            ..Look::default()
        };
        let stop = stop_with_stalled_look(name, ALONE, look);
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the stop didn't end while the CLI ran");
        assert!(stop.ended, "the stop ended once the CLI was killed: {:?}", stop.waited);
        assert!(
            Duration::from_secs(8) <= stop.waited && stop.waited < Duration::from_secs(30),
            "the CLI was killed once a lookup answered, not left to end on its own: {:?}",
            stop.waited
        );
    }

    // #363: a lookup of the CLI that hangs, here the heartbeat's first, 20 s in, for 15 s, while the first `pgrep`
    // stalls for 45 s, holds only that try: the heartbeat goes on renewing the mark, so the wait doesn't end while the
    // CLI runs, and the CLI is killed once the lookup answers.
    #[test]
    fn a_lookup_of_the_cli_that_hangs_doesn_t_keep_the_heartbeat_from_its_mark() {
        let look = Look {
            stall: "true",
            stalls: 45,
            fakes: &[(
                "ps",
                "case \"$*\" in *\"ppid= -o stat=\"*) [ -f \"$0.hung\" ] || { echo > \"$0.hung\"; sleep 15; } ;; esac",
            )],
            ..Look::default()
        };
        let stop = stop_with_stalled_look("hung-cli-lookup", STUBBORN, look);
        assert!(stop.stalled.is_some(), "the first look stalled");
        assert!(stop.cli_started, "the CLI ran");
        assert!(
            !stop.cli_running,
            "the wait didn't end while the CLI ran: {:?}",
            stop.waited
        );
        assert!(
            stop.waited >= Duration::from_secs(35),
            "the mark was renewed through the hung lookup: {:?}",
            stop.waited
        );
    }

    // #363: a sign-in dropped without `close_console`, as Antigravity's dialog is when cancelled, ends its waiter at
    // once. Its script folder stays while the script runs, so the watchdog, whose first look stalls here, still reads
    // the CLI's id from it and kills the CLI by it; the script deletes the folder as it ends.
    #[test]
    fn a_dropped_sign_in_s_folder_stays_until_its_script_has_stopped_the_cli() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = folder("dropped");
        let tools = folder("dropped-tools");
        let real = ["/usr/bin/pgrep", "/bin/pgrep"]
            .into_iter()
            .find(|path| Path::new(path).exists())
            .expect("pgrep is installed");
        let pgrep = tools.join("pgrep");
        std::fs::write(
            &pgrep,
            format!(
                "#!/bin/sh\n[ -f \"$0.stalled\" ] || {{ echo $$ > \"$0.stalled.tmp\" && mv \"$0.stalled.tmp\" \"$0.stalled\"; exec sleep 90; }}\nexec {real} \"$@\"\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&pgrep, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut waiter = Command::new("sleep").arg("60").spawn().unwrap();
        std::fs::write(dir.join("waiter"), waiter.id().to_string()).unwrap();
        let mut command = Command::new(STUBBORN[0]);
        command.args(&STUBBORN[1..]);
        let path = dir.join("sign-in.command");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        let mut shell = run_script(&path)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display()))
            .env("STARTED", tools.join("cli.started"))
            .spawn()
            .unwrap();
        let until = |done: &dyn Fn() -> bool, limit: Duration| {
            let started = Instant::now();
            while !done() && started.elapsed() < limit {
                std::thread::sleep(Duration::from_millis(50));
            }
            done()
        };
        let written = until(&|| dir.join("cli").exists(), Duration::from_secs(10));
        let cli = std::fs::read_to_string(dir.join("cli"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let cli_start = start_of(&cli);
        // Dropped: the waiter ends, then `Contained` leaves the folder.
        let _ = waiter.kill();
        let _ = waiter.wait();
        super::terminal::leave(&dir);
        let kept = dir.exists();
        let marker = tools.join("pgrep.stalled");
        let stalled_seen = until(&|| marker.exists(), Duration::from_secs(5));
        let stalled = std::fs::read_to_string(&marker).unwrap_or_default().trim().to_owned();
        let stalled_start = start_of(&stalled);
        let stopped = until(&|| !runs(&cli), Duration::from_secs(45));
        if !stopped && !cli_start.is_empty() && start_of(&cli) == cli_start {
            let _ = Command::new("kill").args(["-KILL", &cli]).status();
        }
        // The stalled look ends, so the script can.
        if !stalled_start.is_empty() && runs(&stalled) && start_of(&stalled) == stalled_start {
            let _ = Command::new("kill").args(["-KILL", &stalled]).status();
        }
        let gone = until(&|| !dir.exists(), Duration::from_secs(20));
        let _ = shell.wait();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&tools);
        assert!(written && !cli.is_empty(), "the CLI wrote its id");
        assert!(stalled_seen, "the watchdog's first look stalled");
        assert!(kept, "the folder stayed for the running script");
        assert!(stopped, "the CLI was stopped by its id");
        assert!(gone, "the script deleted the folder as it ended");
    }

    // #363: a folder whose script never started, or has ended, goes at once; a script started after that runs nothing.
    #[test]
    fn a_dropped_sign_in_s_folder_goes_when_no_script_runs_in_it() {
        let unstarted = folder("dropped-unstarted");
        let path = unstarted.join("sign-in.command");
        let ran = unstarted.join("ran");
        let mut command = Command::new("touch");
        command.arg(&ran);
        std::fs::write(&path, script(&command, &unstarted)).unwrap();
        let script_text = std::fs::read(&path).unwrap();
        super::terminal::leave(&unstarted);
        let unstarted_gone = !unstarted.exists();
        // The terminal starts the script only now, from a copy, as the folder is gone.
        std::fs::create_dir(&unstarted).unwrap();
        std::fs::create_dir(unstarted.join("claim")).unwrap();
        std::fs::write(&path, &script_text).unwrap();
        let status = run_script(&path).status().unwrap();
        let ran_anyway = ran.exists();
        let _ = std::fs::remove_dir_all(&unstarted);
        let ended = folder("dropped-ended");
        std::fs::create_dir(ended.join("claim")).unwrap();
        std::fs::write(ended.join("ended"), "").unwrap();
        super::terminal::leave(&ended);
        let ended_gone = !ended.exists();
        let _ = std::fs::remove_dir_all(&ended);
        assert!(unstarted_gone, "a folder no script claimed goes");
        assert!(
            !status.success() && !ran_anyway,
            "a script whose folder was given up runs nothing"
        );
        assert!(ended_gone, "a folder whose script ended goes");
    }

    // SFL round 1 on #365: the check that the settle is still the script's can fail as the kill is due, here every
    // `ps` of one process's parent between the terminate signal and the kill. That isn't the kill done: the CLI is
    // killed by its id instead, and the stop ends.
    #[test]
    fn a_failed_check_before_the_kill_doesn_t_count_as_the_kill() {
        let look = Look {
            fakes: &[(
                "ps",
                "case \"$*\" in \"-o ppid= -p \"*) [ -d \"${KILLED%.killed}.term\" ] && [ ! -f \"$KILLED\" ] && exit 2 ;; esac",
            )],
            ..Look::default()
        };
        let stop = stop_with_stalled_look("failed-kill-check", STUBBORN, look);
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed");
        assert!(stop.ended, "the stop ended: {:?}", stop.waited);
        assert!(
            stop.waited < Duration::from_secs(20),
            "the kill went out at once, not left to the CLI's own end: {:?}",
            stop.waited
        );
    }

    // SFL round 1 on #365: with `pgrep` failing, the settle sends the terminate signal by the CLI's id, and its lookup
    // hangs, here for 50 s. That holds no one else up: the heartbeat, 20 s in, sends it by the id itself and kills the
    // CLI 5 s later, so the wait ends long before the settle's lookup answers.
    #[test]
    fn a_settle_stuck_sending_the_terminate_signal_doesn_t_hold_the_heartbeat() {
        let ps_lines = format!(
            "case \"$*\" in *\"ppid= -o stat=\"*)\n{FROM_A_TRY}if [ \"$b\" = \"$g\" ] && [ ! -f \"$0.hung\" ]; then\n  echo $$ > \"$0.hung.$$.tmp\" && mv \"$0.hung.$$.tmp\" \"$0.hung\"\n  exec sleep 50\nfi ;;\nesac"
        );
        let fakes = [("ps", ps_lines.as_str())];
        let look = Look {
            before: "exit 3",
            fakes: &fakes,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("stuck-terminate", STUBBORN, look);
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed");
        assert_eq!(stop.hung, Some(false), "the settle try stalled and quit stopped it");
        assert!(
            stop.waited < Duration::from_secs(40),
            "the heartbeat killed the CLI while the try was stuck: {:?}",
            stop.waited
        );
        // SFL round 4 on #365: the stuck try runs beside the settle, which goes on and ends the stop itself.
        assert!(stop.ended, "the settle wasn't held by its try: {:?}", stop.waited);
    }

    // Codex on #365, #366: the kill comes at least 3 s after the terminate signal went out, however late in the
    // settle's first wait that was. Here the terminate try's claim on the signal takes 2.8 s, so the signal goes out
    // near the end of the 3 s wait, and the kill still waits at least 3 s from there.
    #[test]
    fn the_kill_waits_its_time_after_a_terminate_signal_that_went_late() {
        let look = Look {
            fakes: &[("mkdir", "case \"$last\" in *.term) sleep 2.8 ;; esac")],
            ..Look::default()
        };
        let stop = stop_with_stalled_look("late-terminate-grace", GRACEFUL, look);
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed");
        let grace = stop.grace.expect("the terminate signal came, then the kill");
        assert!(
            grace >= 3.0,
            "the CLI had at least 3 s after the terminate signal: {grace:.2} s"
        );
    }

    // #366: a terminate signal that lands at try 25 of the 3 s wait still gets at least 3 full seconds before the kill,
    // with every `kill_cli` call after the initial wait preceded by its 0.5 s sleep. Counting `pgrep -P "$script"`
    // calls pins the claim to try 25 regardless of host speed, and `app_gone` enters `finish` directly so `settled`
    // doesn't pad the grace period.
    #[test]
    fn a_late_terminate_signal_still_gets_three_full_seconds() {
        let dir_check = folder("late-term-25-mark");
        let looks = dir_check.join("looks");
        let delayed = dir_check.join("delayed");
        let pgrep_before = format!(
            "for a; do last=$a; done\n[ -f \"$0.root\" ] || echo \"$last\" > \"$0.root\"\nread -r root < \"$0.root\"\n[ \"$last\" != \"$root\" ] || echo x >> '{}'",
            looks.display()
        );
        let mkdir_lines = format!(
            "case \"$last\" in *.term)\n  n=0\n  while [ \"$n\" -lt 200 ]; do\n    if [ -f '{looks}' ] && [ \"$(wc -l < '{looks}' | tr -d ' ')\" -ge 31 ]; then\n      echo > '{delayed}'\n      break\n    fi\n    sleep 0.05\n    n=$((n + 1))\n  done ;;\nesac",
            looks = looks.display(),
            delayed = delayed.display(),
        );
        let fakes = [("mkdir", mkdir_lines.as_str())];
        let look = Look {
            before: pgrep_before.as_str(),
            fakes: &fakes,
            app_gone: true,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("late-term-25", GRACEFUL, look);
        let fired = delayed.exists();
        let _ = std::fs::remove_dir_all(&dir_check);
        assert!(fired, "the terminate claim waited until try 25");
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed");
        let grace = stop.grace.expect("the terminate signal came, then the kill");
        assert!(
            grace >= 3.0,
            "the CLI had at least 3 s after the terminate signal: {grace:.2} s"
        );
    }

    // SFL round 5 on #365: tries that never start don't count as terminate signals sent. Here `pgrep` fails and the
    // settle's first try is stuck 8 s in its lookup of the CLI, then fails; the next try sends the terminate signal, and
    // only then is the kill due.
    #[test]
    fn a_terminate_signal_isn_t_given_up_for_tries_that_never_started() {
        let lines = format!(
            "case \"$*\" in *\"ppid= -o stat=\"*)\n{FROM_A_TRY}if [ \"$b\" = \"$g\" ] && [ ! -f \"$0.slow\" ]; then echo > \"$0.slow\"; sleep 8; exit 2; fi ;; esac"
        );
        let fakes = [("ps", lines.as_str())];
        let look = Look {
            before: "exit 3",
            fakes: &fakes,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("unstarted-terms", COUNTING, look);
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed");
        assert!(stop.terms >= 1, "the terminate signal went out before the kill");
    }

    // SFL round 5 on #365: with no lock to be had for the settle's tries (every `touch` of `mark.finishing` failing),
    // a try still runs beside the settle, not in it. Its check that the settle is still the script's hangs here, once
    // the terminate signal went out, and CodexBar is gone: the settle goes on, kills the CLI with another try and quits,
    // stopping the stuck one with what it runs. Every lookup of the CLI by its id fails, so only the settle's sweep can
    // kill it and the heartbeat can't end the stop first, however slow the machine.
    #[test]
    fn a_settle_without_a_lock_for_its_tries_is_held_by_none_of_them() {
        let lines = format!(
            "case \"$*\" in *\"ppid= -o stat=\"*) exit 2 ;; \"-o ppid= -p \"*)\n{FROM_A_TRY}x=$(\"$R\" -o ppid= -p \"$last\" | tr -d \" \"); if [ \"$x\" = \"$g\" ] && [ -d \"${{KILLED%.killed}}.term\" ] && [ ! -f \"$0.hung\" ]; then echo $$ > \"$0.hung\"; exec sleep 60; fi ;; esac"
        );
        let fakes = [
            ("touch", "case \"$last\" in *.finishing) exit 1 ;; esac"),
            ("ps", lines.as_str()),
        ];
        let look = Look {
            fakes: &fakes,
            app_gone: true,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("lockless-tries", STUBBORN, look);
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed");
        assert!(stop.ended, "the settle quit: {:?}", stop.waited);
        assert!(
            stop.waited < Duration::from_secs(30),
            "held by no try, not by the stuck one's 60 s: {:?}",
            stop.waited
        );
        assert_eq!(
            stop.hung,
            Some(false),
            "a try's lookup was stuck, and was stopped with the settle"
        );
    }

    // SFL round 4 on #365, #366: a claim on the terminate signal that can't be made, here every `mkdir` of `mark.term`
    // failing, isn't taken for another sender's: the CLI still gets the signal once, and the kill follows.
    #[test]
    fn a_terminate_signal_that_can_t_be_claimed_still_goes_out_and_the_kill_follows() {
        let marks = folder("unclaimable-term-marks");
        let failed = marks.join("failed");
        let lines = format!(
            "case \"$last\" in *.term) echo > '{}'; exit 1 ;; esac",
            failed.display()
        );
        let fakes = [("mkdir", lines.as_str())];
        let look = Look {
            fakes: &fakes,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("unclaimable-terminate", COUNTING, look);
        let fired = failed.exists();
        let _ = std::fs::remove_dir_all(&marks);
        assert!(fired, "the terminate claim failed");
        assert!(stop.cli_started, "the CLI ran");
        assert_eq!(stop.terms, 1, "the CLI got one terminate signal");
        assert!(!stop.cli_running, "the CLI was killed");
        assert!(
            stop.waited < Duration::from_secs(30),
            "the kill followed: {:?}",
            stop.waited
        );
    }

    // #366: when the first look stalls so only the heartbeat signals the CLI, and `mark.term` can't be created, the
    // heartbeat still sends `TERM` once before its `KILL` follows 5 s later.
    #[test]
    fn the_heartbeat_sends_the_terminate_signal_once_when_its_claim_fails() {
        let marks = folder("hb-unclaimable-term-marks");
        let failed = marks.join("failed");
        let lines = format!(
            "case \"$last\" in *.term) echo > '{}'; exit 1 ;; esac",
            failed.display()
        );
        let fakes = [("mkdir", lines.as_str())];
        let look = Look {
            stall: "true",
            stalls: 70,
            fakes: &fakes,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("hb-unclaimable-term", COUNTING, look);
        let fired = failed.exists();
        let _ = std::fs::remove_dir_all(&marks);
        assert!(stop.stalled.is_some(), "the first look stalled");
        assert!(fired, "the terminate claim failed");
        assert!(stop.cli_started, "the CLI ran");
        assert_eq!(stop.terms, 1, "the heartbeat sent one terminate signal");
        assert!(!stop.cli_running, "the CLI was killed");
        assert!(
            stop.waited < Duration::from_secs(60),
            "the kill followed the heartbeat's terminate signal: {:?}",
            stop.waited
        );
    }

    // SFL round 4 on #365: a lookup whose answer can't be written leaves the last answer in its file. That stale
    // answer, here one naming the script as the parent of an id now another process's, signals nothing. The stand-in
    // writes it, read-only, for both the settle and its per-try worker files, and the CLI's id is a process of the
    // test's own, with `pgrep` failing.
    #[test]
    fn a_stale_answer_to_a_lookup_signals_nothing() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = folder("stale-answer");
        let tools = folder("stale-answer-tools");
        let pgrep = tools.join("pgrep");
        std::fs::write(&pgrep, "#!/bin/sh\nexit 3\n").unwrap();
        std::fs::set_permissions(&pgrep, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut other = Command::new("sleep").arg("60").spawn().unwrap();
        std::fs::write(dir.join("cli"), other.id().to_string()).unwrap();
        let path = dir.join("stand-in.sh");
        std::fs::write(
            &path,
            "script=$$\n/bin/sh -c '\n  p=$$\n  for f in row row.$p.1 row.$p.2 row.$p.3 row.$p.4 row.$p.5 row.$p.6; do\n    echo \"$1 S\" > \"$DIR/stopping.$f\"\n    chmod 444 \"$DIR/stopping.$f\"\n  done\n  exec /bin/sh -c \"$SETTLE\" sh \"$1\" - \"$DIR/stopping\" \"\"\n' sh \"$script\"\ntouch \"$DIR/settled\"\n",
        )
        .unwrap();
        let mut shell = run_script(&path)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display()))
            .env("DIR", &dir)
            .env("SETTLE", std::ffi::OsStr::from_bytes(super::terminal::settle()))
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !dir.join("settled").exists() && started.elapsed() < Duration::from_secs(50) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let settled = dir.join("settled").exists();
        let spared = other.try_wait().unwrap().is_none();
        let _ = other.kill();
        let _ = other.wait();
        let _ = shell.wait();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let _ = std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o600));
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&tools);
        assert!(settled, "the settle ended");
        assert!(spared, "the other process wasn't signalled");
    }

    // SFL round 2 on #365: the settle and the heartbeat can both be about to send the terminate signal, here the
    // settle's sweep 18 s in, its first look stalled, with each claim on it (`mark.term`) slowed by 10 s, as the
    // heartbeat's try comes due. Only one of them sends it: the one whose claim, made once its own lookup has answered,
    // goes through.
    #[test]
    fn a_settle_and_a_heartbeat_due_together_send_the_terminate_signal_once() {
        let look = Look {
            stall: "true",
            stalls: 18,
            fakes: &[("mkdir", "case \"$last\" in *.term) sleep 10 ;; esac")],
            ..Look::default()
        };
        let stop = stop_with_stalled_look("terminate-race", COUNTING, look);
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed");
        assert_eq!(stop.terms, 1, "one terminate signal");
    }

    // SFL round 2 on #365: CodexBar is gone, and the terminate signal goes out only after the first 3 s, `pgrep` and
    // the CLI's first lookup failing. The settle doesn't quit before the kill that follows it.
    #[test]
    fn a_late_terminate_signal_is_followed_by_the_kill_after_codexbar_is_gone() {
        let look = Look {
            before: "exit 3",
            fakes: &[(
                "ps",
                "case \"$*\" in *\"ppid= -o stat=\"*) [ -f \"$0.failed\" ] || { echo > \"$0.failed\"; exit 2; } ;; esac",
            )],
            app_gone: true,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("late-terminate-no-app", STUBBORN, look);
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed: {:?}", stop.waited);
    }

    // SFL round 2 on #365: a folder its script runs in, where `dropped` can't be written (here a folder of that name is
    // in the way), stays as it is rather than going while the watchdog may still need the CLI's id from it.
    #[test]
    fn a_running_script_s_folder_stays_when_it_can_t_be_left_to_the_script() {
        let dir = folder("undroppable");
        std::fs::create_dir(dir.join("claim")).unwrap();
        std::fs::create_dir(dir.join("dropped")).unwrap();
        std::fs::write(dir.join("cli"), "123").unwrap();
        let doomed = super::terminal::given_up(&dir);
        let kept = dir.join("cli").exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(doomed, None, "nothing to delete");
        assert!(kept, "the CLI's id stays");
    }

    /// `<dir>.gone-<name>`, made and filled, so the folder can't be moved there.
    fn taken_aside(dir: &Path, name: &str) -> std::path::PathBuf {
        let mut taken = dir.as_os_str().to_owned();
        taken.push(format!(".gone-{name}"));
        let taken = std::path::PathBuf::from(taken);
        std::fs::create_dir(&taken).unwrap();
        std::fs::write(taken.join("other"), "").unwrap();
        taken
    }

    // SFL rounds 2 and 3 on #365: a folder given up whose first aside name is taken is moved aside under the next,
    // never deleted where a script could claim it again.
    #[test]
    fn a_given_up_folder_is_moved_aside_under_the_next_name_when_one_is_taken() {
        let dir = folder("aside-taken");
        let taken = taken_aside(&dir, "a");
        let doomed = super::terminal::given_up_naming(&dir, [Some("a".to_owned()), Some("b".to_owned())]);
        let moved = !dir.exists();
        if let Some(doomed) = &doomed {
            let _ = std::fs::remove_dir_all(doomed);
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&taken);
        let mut next = dir.as_os_str().to_owned();
        next.push(".gone-b");
        assert!(moved, "the folder was moved aside");
        assert_eq!(doomed, Some(std::path::PathBuf::from(next)), "under the next name");
    }

    // SFL rounds 2 and 3 on #365: with every aside name taken, a folder claimed to be given up stays where it is,
    // claimed, so no script runs in it; an ended script's folder is deleted where it is.
    #[test]
    fn a_folder_that_can_t_be_moved_aside_is_deleted_in_place_only_once_its_script_ended() {
        let claimed = folder("aside-none-claimed");
        let taken = taken_aside(&claimed, "a");
        let doomed = super::terminal::given_up_naming(&claimed, [Some("a".to_owned())]);
        let stays = claimed.join("claim").is_dir();
        let _ = std::fs::remove_dir_all(&claimed);
        let _ = std::fs::remove_dir_all(&taken);
        let ended = folder("aside-none-ended");
        std::fs::write(ended.join("ended"), "").unwrap();
        let ended_taken = taken_aside(&ended, "a");
        let ended_doomed = super::terminal::given_up_naming(&ended, [Some("a".to_owned()), None]);
        let _ = std::fs::remove_dir_all(&ended);
        let _ = std::fs::remove_dir_all(&ended_taken);
        assert_eq!(doomed, None, "nothing to delete");
        assert!(stays, "it stays, claimed");
        assert_eq!(ended_doomed, Some(ended.clone()), "deleted where it is");
    }

    // SFL round 3 on #365: what says the terminate signal went out is the claim itself, so a write after it that fails,
    // here any `touch` of `mark.termed` as the previous head made, can't leave the kill waiting.
    #[test]
    fn a_terminate_signal_counts_as_sent_though_a_later_write_fails() {
        let look = Look {
            fakes: &[("touch", "case \"$last\" in *.termed) exit 1 ;; esac")],
            ..Look::default()
        };
        let stop = stop_with_stalled_look("unwritten-termed", STUBBORN, look);
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed");
        assert!(stop.ended, "the stop ended: {:?}", stop.waited);
        assert!(
            stop.waited < Duration::from_secs(20),
            "the kill followed the terminate signal: {:?}",
            stop.waited
        );
    }

    // SFL round 3 on #365: a heartbeat try stuck in its lookup, here the first lookup of the CLI, 20 s in, for 60 s,
    // while the first `pgrep` stalls 25 s, isn't taken for something the CLI started: once the settle has killed the
    // CLI, the stop ends.
    #[test]
    fn a_heartbeat_try_stuck_in_its_lookup_isn_t_waited_for() {
        let look = Look {
            stall: "true",
            stalls: 25,
            fakes: &[(
                "ps",
                "case \"$*\" in *\"ppid= -o stat=\"*) [ -f \"$0.hung\" ] || { echo > \"$0.hung\"; exec sleep 60; } ;; esac",
            )],
            ..Look::default()
        };
        let stop = stop_with_stalled_look("stuck-try", STUBBORN, look);
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed");
        assert!(stop.ended, "the stop ended: {:?}", stop.waited);
        assert!(
            stop.waited < Duration::from_secs(50),
            "the stuck try held nothing: {:?}",
            stop.waited
        );
    }

    // SFL round 3 on #365: CodexBar is gone, the terminate signal went late, and every worker lookup of the CLI after
    // it never answers: the settle's last kill try is stuck, but the settle still quits within its 36-tick (18 s)
    // finish bound, so its heartbeat stops and the wait ends, the CLI left running as nothing can tell it is still the
    // CLI. Limiting the fake `ps` stall to worker lookups (`$a != $g`) keeps `busy()`'s own foreground check out of
    // the 90 s sleep if `stopping.term` lands before the initial 30-try loop ends.
    #[test]
    fn a_settle_s_last_kill_try_stuck_in_a_lookup_still_lets_it_quit() {
        let ps_lines = format!(
            "case \"$*\" in *\"ppid= -o stat=\"*)\n{FROM_A_TRY}if [ \"$a\" != \"$g\" ]; then\n  [ -f \"$0.failed\" ] || {{ echo > \"$0.failed\"; exit 2; }}\n  if [ -d \"${{KILLED%.killed}}.term\" ]; then\n    echo $$ > \"$0.hung.$$.tmp\" && mv \"$0.hung.$$.tmp\" \"$0.hung\"\n    exec sleep 90\n  fi\nfi ;;\nesac"
        );
        let fakes = [("ps", ps_lines.as_str())];
        let look = Look {
            before: "exit 3",
            fakes: &fakes,
            app_gone: true,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("stuck-finish", STUBBORN, look);
        assert!(stop.cli_started, "the CLI ran");
        assert_eq!(
            stop.hung,
            Some(false),
            "a kill lookup stalled and quit stopped it before returning"
        );
        assert!(
            stop.waited < Duration::from_secs(60),
            "the settle quit though its kill try was stuck: {:?}",
            stop.waited
        );
    }

    // Codex on #365: the hang-up trap's settle (`-`) kills the CLI however late the terminate signal went. Here `pgrep`
    // fails and the first lookup of the CLI fails too, so the terminate signal goes out only after the 3 s, and the kill
    // is due 3 s after that, past the one try the settle used to make before it quit. The trap runs once the script's
    // foreground CLI has ended, so a stand-in runs the settle as the trap does, with a CLI of its own still running.
    #[test]
    fn a_hang_up_settle_kills_a_cli_whose_terminate_signal_went_late() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = folder("hang-up-settle");
        let tools = folder("hang-up-settle-tools");
        let real = |tool: &str| {
            [format!("/usr/bin/{tool}"), format!("/bin/{tool}")]
                .into_iter()
                .find(|path| Path::new(path).exists())
                .expect("installed")
        };
        let fake = |tool: &str, body: String| {
            let path = tools.join(tool);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        fake("pgrep", "#!/bin/sh\nexit 3\n".to_owned());
        fake(
            "ps",
            format!(
                "#!/bin/sh\ncase \"$*\" in *\"ppid= -o stat=\"*) [ -f \"$0.failed\" ] || {{ echo > \"$0.failed\"; exit 2; }} ;; esac\nexec {} \"$@\"\n",
                real("ps")
            ),
        );
        let path = dir.join("stand-in.sh");
        std::fs::write(
            &path,
            "perl -e \"$CLI\" &\necho $! > \"$DIR/cli\"\n/bin/sh -c \"$SETTLE\" sh $$ - \"$DIR/stopping\" ''\ntouch \"$DIR/settled\"\n",
        )
        .unwrap();
        let mut shell = run_script(&path)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display()))
            .env("DIR", &dir)
            .env("CLI", STUBBORN[2])
            .env("SETTLE", std::ffi::OsStr::from_bytes(super::terminal::settle()))
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !dir.join("settled").exists() && started.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let settled = dir.join("settled").exists();
        let cli = std::fs::read_to_string(dir.join("cli"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let cli_start = start_of(&cli);
        let cli_running = !cli.is_empty() && runs(&cli);
        let termed = dir.join("stopping.term").exists();
        if cli_running && !cli_start.is_empty() {
            let _ = Command::new("kill").args(["-KILL", &cli]).status();
        }
        let _ = shell.wait();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&tools);
        assert!(settled, "the settle ended");
        assert!(termed, "the terminate signal went out");
        assert!(!cli_running, "the settle killed the CLI before it quit");
    }

    // Codex on #365: a settle that quits while its heartbeat's try is stuck in a lookup, here the try's first lookup of
    // the CLI, which never answers, stops that lookup too and leaves no lock behind, so a settle that follows on the
    // same mark, as the interrupt trap's does, still makes its tries. The first `pgrep` stalls 30 s, so the heartbeat's
    // try comes due before the settle kills the CLI and quits.
    #[test]
    fn a_settle_that_quits_leaves_no_stuck_try_or_lock_behind() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = folder("quit-stuck-try");
        let tools = folder("quit-stuck-try-tools");
        let real = |tool: &str| {
            [format!("/usr/bin/{tool}"), format!("/bin/{tool}")]
                .into_iter()
                .find(|path| Path::new(path).exists())
                .expect("installed")
        };
        let fake = |tool: &str, body: String| {
            let path = tools.join(tool);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        fake(
            "pgrep",
            format!(
                "#!/bin/sh\n[ -f \"$0.stalled\" ] || {{ echo > \"$0.stalled\"; exec sleep 30; }}\nexec {} \"$@\"\n",
                real("pgrep")
            ),
        );
        fake(
            "ps",
            format!(
                "#!/bin/sh\ncase \"$*\" in *\"ppid= -o stat=\"*) [ -f \"$0.hung\" ] || {{ echo $$ > \"$0.hung.tmp\" && mv \"$0.hung.tmp\" \"$0.hung\"; exec sleep 120; }} ;; esac\nexec {} \"$@\"\n",
                real("ps")
            ),
        );
        let path = dir.join("stand-in.sh");
        std::fs::write(
            &path,
            "perl -e \"$CLI\" &\necho $! > \"$DIR/cli\"\n/bin/sh -c \"$SETTLE\" sh $$ + \"$DIR/stopping\" ''\ntouch \"$DIR/settled\"\n",
        )
        .unwrap();
        let mut shell = run_script(&path)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display()))
            .env("DIR", &dir)
            .env("CLI", STUBBORN[2])
            .env("SETTLE", std::ffi::OsStr::from_bytes(super::terminal::settle()))
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !dir.join("settled").exists() && started.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let settled = dir.join("settled").exists();
        let hung = std::fs::read_to_string(tools.join("ps.hung"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let hung_start = start_of(&hung);
        std::thread::sleep(Duration::from_millis(300));
        let lookup_runs = !hung.is_empty() && runs(&hung);
        let locked = dir.join("stopping.trying").exists();
        if lookup_runs && !hung_start.is_empty() && start_of(&hung) == hung_start {
            let _ = Command::new("kill").args(["-KILL", &hung]).status();
        }
        let cli = std::fs::read_to_string(dir.join("cli"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let cli_start = start_of(&cli);
        if !cli.is_empty() && runs(&cli) && !cli_start.is_empty() {
            let _ = Command::new("kill").args(["-KILL", &cli]).status();
        }
        let _ = shell.wait();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&tools);
        assert!(settled, "the settle quit");
        assert!(!hung.is_empty(), "the heartbeat's try got stuck in its lookup");
        assert!(!lookup_runs, "the stuck lookup was stopped with the settle");
        assert!(!locked, "no lock was left for the next settle");
    }

    // Codex on #365: once the CLI is killed and something it started still runs, the terminal says so and Return ends
    // the wait. The lookups the stop makes meanwhile keep their answers to themselves, so they can't take the place of
    // the note that it was said. A stand-in runs the settle as the trap does in a pseudoterminal (`script`), with a
    // helper the CLI's kill leaves running.
    #[test]
    fn a_stop_waiting_on_what_the_cli_started_says_so_and_ends_on_return() {
        use std::io::{Read as _, Write as _};
        use std::os::unix::ffi::OsStrExt as _;
        let dir = folder("return-ends-wait");
        let path = dir.join("stand-in.sh");
        std::fs::write(
            &path,
            "( trap '' TERM; sh -c 'echo $$ > \"$DIR/helper\"; exec sleep 60'; : ) &\nperl -e \"$CLI\" &\necho $! > \"$DIR/cli\"\n/bin/sh -c \"$SETTLE\" sh $$ + \"$DIR/stopping\" ''\ntouch \"$DIR/settled\"\n",
        )
        .unwrap();
        let mut terminal = if cfg!(target_os = "macos") {
            let mut command = Command::new("script");
            command.args(["-q", "/dev/null", "sh"]).arg(&path);
            command
        } else {
            let mut command = Command::new("script");
            command.args(["-qfec", &format!("sh '{}'", path.display()), "/dev/null"]);
            command
        };
        let mut shell = terminal
            .env("DIR", &dir)
            .env("CLI", STUBBORN[2])
            .env("SETTLE", std::ffi::OsStr::from_bytes(super::terminal::settle()))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut output = shell.stdout.take().unwrap();
        let (sender, said) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut seen = Vec::new();
            let mut chunk = [0u8; 256];
            while let Ok(read) = output.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                seen.extend_from_slice(&chunk[..read]);
                if String::from_utf8_lossy(&seen).contains("Press Return") {
                    let _ = sender.send(());
                }
            }
        });
        let prompted = said.recv_timeout(Duration::from_secs(30)).is_ok();
        let mut input = shell.stdin.take().unwrap();
        let _ = input.write_all(b"\n");
        let _ = input.flush();
        let started = Instant::now();
        while !dir.join("settled").exists() && started.elapsed() < Duration::from_secs(15) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let ended = dir.join("settled").exists();
        for name in ["helper", "cli"] {
            let id = std::fs::read_to_string(dir.join(name))
                .unwrap_or_default()
                .trim()
                .to_owned();
            if !id.is_empty() && runs(&id) {
                let _ = Command::new("kill").args(["-KILL", &id]).status();
            }
        }
        drop(input);
        let _ = shell.kill();
        let _ = shell.wait();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(prompted, "the terminal said the stop waits for what the CLI started");
        assert!(ended, "Return ended the wait");
    }

    // SFL round 1 on #365: a folder given up is moved aside before anything in it is deleted, so a script the terminal
    // starts meanwhile can't claim it again once its `claim` is deleted.
    #[test]
    fn a_given_up_folder_is_moved_aside_before_it_is_deleted() {
        let dir = folder("given-up");
        std::fs::write(dir.join("sign-in.command"), "").unwrap();
        let doomed = super::terminal::given_up(&dir).expect("no script had claimed it");
        let moved = !dir.exists();
        let claimable = std::fs::create_dir(dir.join("claim")).is_ok();
        let _ = std::fs::remove_dir_all(&doomed);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(moved, "the folder was moved aside first");
        assert!(!claimable, "nothing could claim it again");
    }

    // SFL round 1 on #365: a script that can't enter the CLI's working folder reports a failed sign-in and ends as any
    // script does, so a folder left to it still goes.
    #[test]
    fn a_script_that_can_t_enter_its_working_folder_reports_a_failure_and_ends() {
        let dir = folder("no-working-folder");
        let mut waiter = Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::write(dir.join("waiter"), waiter.id().to_string()).unwrap();
        let mut command = Command::new("true");
        command.current_dir(dir.join("missing"));
        let path = dir.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        let status = run_script(&path).status().unwrap();
        let published = std::fs::read_to_string(dir.join("status")).unwrap_or_default();
        let ended = dir.join("ended").exists();
        let _ = waiter.kill();
        let _ = waiter.wait();
        std::thread::sleep(Duration::from_millis(1500));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!status.success(), "the script failed");
        assert_eq!(published.trim(), "1", "the failure was published");
        assert!(ended, "the script ended as any does");
    }

    /// Runs the script's `calm` against `watchdog`, a process of the test's own, with `ps` answering as `ps` says, and
    /// whether `watchdog` was still running afterwards.
    fn calm_leaves_running(name: &str, ps: &str) -> bool {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        let tools = folder(name);
        let fake = tools.join("ps");
        std::fs::write(&fake, format!("#!/bin/sh\n{ps}\n")).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut watchdog = Command::new("sleep").arg("30").spawn().unwrap();
        let mut run = b"watchdog=$1\n".to_vec();
        run.extend_from_slice(super::terminal::CALM);
        run.extend_from_slice(b"calm\n");
        Command::new("/bin/sh")
            .arg("-c")
            .arg(std::ffi::OsStr::from_bytes(&run))
            .arg("sh")
            .arg(watchdog.id().to_string())
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display()))
            .status()
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let running = watchdog.try_wait().unwrap().is_none();
        let _ = watchdog.kill();
        let _ = watchdog.wait();
        let _ = std::fs::remove_dir_all(&tools);
        running
    }

    // #359: a lookup that answers there is no such process is a watchdog that ended, whose id may now be another's, so
    // nothing is signalled. A lookup the watchdog's last signals ended before it answered still signals (SFL round 1 on
    // #357).
    #[test]
    fn calm_signals_only_a_watchdog_that_may_still_run() {
        assert!(
            calm_leaves_running("calm-none", "exit 1"),
            "no such process: the id isn't signalled"
        );
        assert!(
            !calm_leaves_running("calm-ended", "kill -TERM $$"),
            "a lookup ended by a signal: the watchdog is stopped"
        );
    }

    // SFL rounds 2 and 3 on #352: a waiter reports the code it read and leaves the folder, cancelled or not, so a cancel
    // racing it can't take the `cancel` mark away before the script has settled; `Contained` deletes the folder once the
    // waiter has ended.
    #[test]
    fn a_waiter_reports_its_status_and_leaves_the_folder() {
        let run = |dir: &Path| {
            std::fs::write(dir.join("status"), "0").unwrap();
            Command::new("/bin/sh")
                .args(["-c", &super::terminal::waiter(":"), "sh"])
                .arg(dir.join("unused"))
                .arg(dir.join("status"))
                .arg(dir)
                .arg(std::process::id().to_string())
                .status()
                .unwrap()
                .success()
        };
        let cancelled = folder("waiter-cancelled");
        super::terminal::mark_cancelled(Some(&cancelled));
        let succeeded = run(&cancelled);
        let kept = cancelled.join("cancel").exists();
        let _ = std::fs::remove_dir_all(&cancelled);
        assert!(succeeded, "it reports the code it read");
        assert!(kept, "the cancelled sign-in's mark stays for its script");
        let finished = folder("waiter-finished");
        let succeeded = run(&finished);
        let kept = finished.exists();
        let _ = std::fs::remove_dir_all(&finished);
        assert!(
            succeeded && kept,
            "a finished sign-in's folder stays for `Contained` to delete"
        );
    }

    // SFL round 2 on #352: a watchdog whose script is no longer its parent, as after the script was ended without its
    // trap and its process id went to another process, signals nothing: here that process id is a stand-in's, whose
    // child records any terminate signal.
    #[test]
    fn a_watchdog_whose_script_is_gone_signals_nothing() {
        let dir = folder("orphan-watchdog");
        let signalled = dir.join("signalled");
        let mut stand_in = Command::new("/bin/sh")
            .args([
                "-c",
                r#"( trap 'echo > "$1"; exit 1' TERM; sleep 5 & wait ) & wait"#,
                "sh",
            ])
            .arg(&signalled)
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let mut gone = Command::new("true").spawn().unwrap();
        let gone_id = gone.id();
        gone.wait().unwrap();
        let started = Instant::now();
        let status = Command::new("/bin/sh")
            .args(["-c", &String::from_utf8(super::terminal::watchdog()).unwrap(), "sh"])
            .arg(stand_in.id().to_string())
            .arg(gone_id.to_string())
            .arg(dir.join("stopping"))
            .arg("")
            .status()
            .unwrap();
        let took = started.elapsed();
        let was_signalled = signalled.exists();
        let _ = stand_in.kill();
        let _ = stand_in.wait();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(status.success());
        assert!(!was_signalled, "the stand-in's child wasn't signalled");
        assert!(took < Duration::from_secs(3), "the watchdog stopped at once: {took:?}");
    }

    // #349: a CLI that ends on its own just as its waiter goes, before the watchdog's next check has seen the waiter go,
    // used to be published at once. What it started, here a process that ends on its own a second later, may still be
    // signing in: the script waits for it as the watchdog would. The watchdog can still see the waiter go first; the
    // CLI then records the terminate signal, and the run is tried again, so the script's own path is what passes (SFL
    // round 1 on #352).
    #[test]
    fn a_cli_that_ends_as_its_waiter_goes_is_published_once_what_it_started_has_ended() {
        for _ in 0..5 {
            let dir = folder("ended-first");
            let holder = folder("ended-first-pid");
            let mut waiter = Command::new("sleep").arg("30").spawn().unwrap();
            std::fs::write(dir.join("waiter"), waiter.id().to_string()).unwrap();
            let (pid_file, signalled) = (holder.join("started"), holder.join("signalled"));
            let mut command = Command::new("sh");
            command
                .args([
                    "-c",
                    r#"trap 'echo > "$SIGNALLED"' TERM; ( sleep 2 ) & echo $! > "$PID_FILE.tmp" && mv "$PID_FILE.tmp" "$PID_FILE"; while kill -0 "$WAITER" 2>/dev/null; do sleep 0.02; done"#,
                ])
                .env("PID_FILE", &pid_file)
                .env("SIGNALLED", &signalled)
                .env("WAITER", waiter.id().to_string());
            let path = holder.join("script.sh");
            std::fs::write(&path, script(&command, &dir)).unwrap();
            let mut shell = run_script(&path).spawn().unwrap();
            let waiting = Instant::now();
            while !pid_file.exists() && waiting.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(20));
            }
            let started = std::fs::read_to_string(&pid_file).unwrap().trim().to_owned();
            // Still running as the waiter goes, or the test proves nothing (SFL round 3 on #352).
            assert!(runs(&started), "what the CLI started runs when its waiter goes");
            let _ = waiter.kill();
            let _ = waiter.wait();
            shell.wait().unwrap();
            let running = runs(&started);
            let watchdog_first = signalled.exists();
            let status = std::fs::read_to_string(dir.join("status")).unwrap_or_default();
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&holder);
            if watchdog_first {
                // Let what it started end before the next run.
                std::thread::sleep(Duration::from_millis(2200));
                continue;
            }
            assert!(!running, "what the CLI started ended before its status was published");
            assert_eq!(status.trim(), "0");
            return;
        }
        panic!("the watchdog saw the waiter go first every time");
    }

    // SFL round 1 on #352: a CLI that ends just as the sign-in is cancelled, while its waiter still runs, is published at
    // once. `close_console` has marked the folder `cancel` before stopping the waiter, so the script then waits for what
    // the CLI started, here a process that ends on its own a second later, before it ends.
    #[test]
    fn a_cli_that_ends_as_the_sign_in_is_cancelled_ends_once_what_it_started_has_ended() {
        let dir = folder("ended-at-cancel");
        let holder = folder("ended-at-cancel-pid");
        let mut waiter = Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::write(dir.join("waiter"), waiter.id().to_string()).unwrap();
        let (pid_file, go) = (holder.join("started"), holder.join("go"));
        let mut command = Command::new("sh");
        command
            .args([
                "-c",
                r#"( sleep 2 ) & echo $! > "$PID_FILE.tmp" && mv "$PID_FILE.tmp" "$PID_FILE"; n=0; while [ ! -f "$GO" ] && [ "$n" -lt 600 ]; do sleep 0.02; n=$((n + 1)); done"#,
            ])
            .env("PID_FILE", &pid_file)
            .env("GO", &go);
        let path = holder.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        let mut shell = run_script(&path).spawn().unwrap();
        let waiting = Instant::now();
        while !pid_file.exists() && waiting.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let started = std::fs::read_to_string(&pid_file).unwrap().trim().to_owned();
        assert!(runs(&started), "what the CLI started runs as the sign-in is cancelled");
        // `close_console`'s mark, then the CLI ends while the waiter still runs.
        super::terminal::mark_cancelled(Some(&dir));
        std::fs::write(&go, "").unwrap();
        shell.wait().unwrap();
        let running = runs(&started);
        let ended = dir.join("ended").exists();
        let _ = waiter.kill();
        let _ = waiter.wait();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&holder);
        assert!(!running, "what the CLI started ended before the script did");
        assert!(ended, "the script marked its end");
    }

    // SFL round 1 on #352: the wait follows the `stopping` mark's changes on this process's clock, so a mark whose time
    // reads as the future, after the system clock was set back, still keeps the wait going while it changes.
    #[test]
    fn a_stopping_mark_from_the_future_still_keeps_the_wait_going() {
        let dir = folder("future-mark");
        let stopping = dir.join("stopping");
        std::fs::write(&stopping, "").unwrap();
        let renewing = {
            let stopping = stopping.clone();
            std::thread::spawn(move || {
                let ahead = std::time::SystemTime::now() + Duration::from_secs(3600);
                for step in 0..12 {
                    if let Ok(file) = std::fs::File::options().write(true).open(&stopping) {
                        let _ = file.set_modified(ahead + Duration::from_secs(step));
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
        };
        let started = Instant::now();
        super::terminal::await_status(&dir, Duration::from_millis(200));
        let waited = started.elapsed();
        renewing.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            waited >= Duration::from_millis(1100),
            "waited while the mark changed: {waited:?}"
        );
        assert!(
            waited < Duration::from_secs(9),
            "ended once it stopped changing: {waited:?}"
        );
    }

    // #349: a watchdog still stopping the CLI renews its `stopping` mark, and the wait goes on past the bound for as long
    // as it does; a mark that is no longer renewed, a script ended before it could report, ends the wait.
    #[test]
    fn closing_a_console_waits_while_its_watchdog_is_still_stopping() {
        let dir = folder("renewed");
        let stopping = dir.join("stopping");
        std::fs::write(&stopping, "").unwrap();
        let renewing = {
            let stopping = stopping.clone();
            std::thread::spawn(move || {
                for _ in 0..12 {
                    let _ = std::fs::write(&stopping, "");
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
        };
        let started = Instant::now();
        super::terminal::await_status(&dir, Duration::from_millis(200));
        let waited = started.elapsed();
        renewing.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            waited >= Duration::from_millis(1100),
            "waited while the mark was renewed: {waited:?}"
        );
        assert!(
            waited < Duration::from_secs(9),
            "ended once it was no longer renewed: {waited:?}"
        );
    }

    #[test]
    fn the_cli_stops_when_its_waiter_is_gone() {
        let dir = folder("watchdog");
        // A waiter that ends at once, as when a sign-in is cancelled.
        let mut gone = Command::new("true").spawn().unwrap();
        let gone_id = gone.id();
        gone.wait().unwrap();
        std::fs::write(dir.join("waiter"), gone_id.to_string()).unwrap();
        let mut command = Command::new("sleep");
        command.arg("30");
        let path = dir.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        let started = Instant::now();
        let status = run_script(&path).status().unwrap();
        assert!(status.success(), "the script itself finishes");
        assert!(started.elapsed() < Duration::from_secs(10), "the 30 s CLI was stopped");
        assert_ne!(std::fs::read_to_string(dir.join("status")).unwrap().trim(), "0");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Codex on #365: the script folder goes after the settle has read the CLI's id, here during its first look, which
    // fails as every `pgrep` does. A lookup of the CLI can't write its answer in the folder then, and is read as `ps`
    // answers it, so the CLI, which ignores the terminate signal, is still killed by its id.
    #[test]
    fn a_cli_is_killed_by_its_id_though_its_folder_went_during_the_stop() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = folder("folder-gone-late");
        let holder = folder("folder-gone-late-script");
        let tools = folder("folder-gone-late-tools");
        let pgrep = tools.join("pgrep");
        std::fs::write(
            &pgrep,
            "#!/bin/sh\n[ -f \"$0.stalled\" ] || { echo > \"$0.stalled\"; sleep 3; }\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&pgrep, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut waiter = Command::new("sleep").arg("60").spawn().unwrap();
        std::fs::write(dir.join("waiter"), waiter.id().to_string()).unwrap();
        let started_file = holder.join("started");
        let mut command = Command::new("sh");
        command
            .args(["-c", r#"trap '' TERM; echo > "$STARTED"; exec sleep 60"#])
            .env("STARTED", &started_file);
        let path = holder.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        let mut shell = run_script(&path)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display()))
            .spawn()
            .unwrap();
        let until = |done: &dyn Fn() -> bool, limit: Duration| {
            let started = Instant::now();
            while !done() && started.elapsed() < limit {
                std::thread::sleep(Duration::from_millis(20));
            }
            done()
        };
        let ran = until(
            &|| started_file.exists() && dir.join("cli").exists(),
            Duration::from_secs(10),
        );
        let cli = std::fs::read_to_string(dir.join("cli"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let cli_start = start_of(&cli);
        let _ = waiter.kill();
        let _ = waiter.wait();
        // The settle has read the CLI's id once its first look has begun.
        let looking = until(&|| tools.join("pgrep.stalled").exists(), Duration::from_secs(10));
        std::fs::remove_dir_all(&dir).unwrap();
        let stopped = until(&|| !runs(&cli), Duration::from_secs(25));
        if !stopped && !cli_start.is_empty() && start_of(&cli) == cli_start {
            let _ = Command::new("kill").args(["-KILL", &cli]).status();
        }
        let _ = shell.wait();
        let _ = std::fs::remove_dir_all(&holder);
        let _ = std::fs::remove_dir_all(&tools);
        assert!(ran && !cli.is_empty(), "the CLI ran and wrote its id");
        assert!(looking, "the settle began its first look");
        assert!(stopped, "the CLI was killed by its id");
    }

    // #366 item 1: when `mark.finishing` can't be made, concurrent kill tries run beside the settle at once. Each try
    // writes to its own answer file (`mark.row.<pid>.<n>`), so a concurrent `mine` lookup never overwrites another
    // try's `pgrep` list with the script's own id and causes it to kill the script.
    #[test]
    fn concurrent_tries_without_a_lock_keep_their_answers_apart() {
        let marks = folder("lockless-apart-marks");
        let touch_failed = marks.join("touch.failed");
        let mine_seen = marks.join("mine.seen");
        let pgrep_pid = marks.join("pgrep.pid");
        let pgrep_slow = marks.join("pgrep.slow");
        let overlapped = marks.join("overlapped");
        let touch_lines = format!(
            "case \"$last\" in *.finishing) echo > '{}'; exit 1 ;; esac",
            touch_failed.display()
        );
        let real_ps = ["/usr/bin/ps", "/bin/ps"]
            .into_iter()
            .find(|path| Path::new(path).exists())
            .expect("ps is installed");
        let ps_lines = format!(
            "case \"$*\" in *\"ppid= -o stat=\"*) exit 2 ;; \"-o ppid= -p \"*)\n{FROM_A_TRY}  x=$(\"$R\" -o ppid= -p \"$last\" | tr -d \" \")\n  if [ \"$x\" = \"$g\" ] && [ -d \"${{KILLED%.killed}}.term\" ]; then\n    echo > '{mine_seen}'\n    if [ -f '{pgrep_pid}' ]; then\n      read -r p < '{pgrep_pid}'\n      if [ -n \"$p\" ] && kill -0 \"$p\" 2>/dev/null; then\n        echo > '{overlapped}'\n        {real_ps} \"$@\"\n        sleep 1.5\n        exit 0\n      fi\n    fi\n  fi ;;\nesac",
            mine_seen = mine_seen.display(),
            pgrep_pid = pgrep_pid.display(),
            overlapped = overlapped.display(),
            real_ps = real_ps,
        );
        let pgrep_before = format!(
            "if [ -f '{mine_seen}' ] && [ ! -f '{pgrep_slow}' ]; then\n  echo $$ > '{pgrep_pid}'\n  echo > '{pgrep_slow}'\n  printf '                    \\n'\n  sleep 0.75\nfi",
            mine_seen = mine_seen.display(),
            pgrep_slow = pgrep_slow.display(),
            pgrep_pid = pgrep_pid.display(),
        );
        let fakes = [("touch", touch_lines.as_str()), ("ps", ps_lines.as_str())];
        let look = Look {
            before: pgrep_before.as_str(),
            fakes: &fakes,
            app_gone: true,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("lockless-apart", STUBBORN, look);
        let lock_failed = touch_failed.exists();
        let did_slow = pgrep_slow.exists();
        let did_overlap = overlapped.exists();
        let _ = std::fs::remove_dir_all(&marks);
        assert!(lock_failed, "mark.finishing creation failed");
        assert!(did_slow, "the first kill try's pgrep slowed down");
        assert!(
            did_overlap,
            "a second try's mine ran while the first try's pgrep waited"
        );
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed");
        assert!(stop.ended, "the script survived and ended cleanly: {:?}", stop.waited);
    }

    // #366 item 2: a `ps` lookup error (exit 2 with no row) that never clears doesn't hold a stop once nothing else of
    // the CLI's runs — both once the CLI is reaped (`kill -0` fails) and when another process holds the same id after
    // `mark.killed` is set.
    #[test]
    fn a_persistent_lookup_error_doesn_t_hold_a_stop_once_the_cli_is_gone() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        // Case A: sweep kills the CLI and the script reaps it; `ps` exits 2 forever.
        let marks = folder("persistent-ps-marks");
        let errored = marks.join("errored");
        let ps_lines = format!(
            "case \"$*\" in *\"ppid= -o stat=\"*) echo > '{}'; exit 2 ;; esac",
            errored.display()
        );
        let fakes = [("ps", ps_lines.as_str())];
        let look = Look {
            fakes: &fakes,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("persistent-ps", STUBBORN, look);
        let fired_a = errored.exists();
        let _ = std::fs::remove_dir_all(&marks);
        assert!(fired_a, "the CLI lookup failed with exit 2");
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the sweep killed the CLI");
        assert!(stop.ended, "the stop ended promptly: {:?}", stop.waited);
        assert!(
            stop.waited < Duration::from_secs(20),
            "a reaped CLI didn't hold the stop: {:?}",
            stop.waited
        );

        // Case B: `mark.killed` is set and another live process holds `$cli`, while `ps` exits 2 forever.
        let dir = folder("persistent-ps-reused");
        let tools = folder("persistent-ps-reused-tools");
        let real_ps = ["/usr/bin/ps", "/bin/ps"]
            .into_iter()
            .find(|path| Path::new(path).exists())
            .expect("ps is installed");
        let fake_ps = tools.join("ps");
        std::fs::write(
            &fake_ps,
            format!(
                "#!/bin/sh\ncase \"$*\" in *\"ppid= -o stat=\"*) echo > \"$0.errored\"; exit 2 ;; esac\nexec {real_ps} \"$@\"\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_ps, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut other = Command::new("sleep").arg("45").spawn().unwrap();
        std::fs::write(dir.join("cli"), other.id().to_string()).unwrap();
        let path = dir.join("stand-in.sh");
        std::fs::write(
            &path,
            "/bin/sh -c \"$SETTLE\" sh $$ + \"$DIR/stopping\" ''\ntouch \"$DIR/settled\"\n",
        )
        .unwrap();
        let mut shell = run_script(&path)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display()))
            .env("DIR", &dir)
            .env("SETTLE", std::ffi::OsStr::from_bytes(super::terminal::settle()))
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !dir.join("settled").exists() && started.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let waited = started.elapsed();
        let settled = dir.join("settled").exists();
        let fired_b = tools.join("ps.errored").exists();
        let spared = other.try_wait().unwrap().is_none();
        let _ = other.kill();
        let _ = other.wait();
        let _ = shell.kill();
        let _ = shell.wait();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&tools);
        assert!(fired_b, "the lookup errored with exit 2");
        assert!(settled, "the stop ended once the unknown bound lapsed: {waited:?}");
        assert!(spared, "the unrelated live process wasn't signalled");
    }

    // #366 item 3: when CodexBar is gone and the first terminate try stalls in its `pgrep` sweep (holding
    // `mark.finishing`), `kill_cli` falls back to a by-id try before `finish` quits, so the CLI is still stopped.
    #[test]
    fn a_stuck_first_try_doesn_t_keep_the_cli_alive_when_codexbar_is_gone() {
        let look = Look {
            stall: "[ -f \"${KILLED%.killed}.finishing\" ] && perl -e 'exit(!(-f STDOUT))'",
            stalls: 45,
            app_gone: true,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("stuck-first-try-no-app", STUBBORN, look);
        assert!(stop.stalled.is_some(), "the first try's pgrep sweep stalled");
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed by its id before settle quit");
        assert!(stop.ended, "the script ended cleanly: {:?}", stop.waited);
        assert!(
            stop.waited < Duration::from_secs(25),
            "the stop finished promptly: {:?}",
            stop.waited
        );
    }

    // #366 review (Codex + SFL M1): polling whether a worker finished uses only `kill -0` (`done_job`), never `ps`, so
    // a stalled `ps -o stat= -o ppid=` on a worker cannot block the by-id fallback or `finish`'s bound.
    #[test]
    fn a_stalled_worker_status_lookup_doesn_t_block_fallback_or_finish() {
        let ps_lines = format!(
            "case \"$*\" in *\"stat= -o ppid=\"*)\n{FROM_A_TRY}  x=$(\"$R\" -o ppid= -p \"$last\" 2>/dev/null | tr -d \" \")\n  if [ -n \"$x\" ] && {{ [ \"$x\" = \"$PPID\" ] || [ \"$x\" = \"$a\" ]; }}; then\n    exec sleep 60\n  fi ;;\nesac"
        );
        let fakes = [("ps", ps_lines.as_str())];
        let look = Look {
            stall: "[ -f \"${KILLED%.killed}.finishing\" ] && perl -e 'exit(!(-f STDOUT))'",
            stalls: 45,
            fakes: &fakes,
            app_gone: true,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("done-job-no-ps", STUBBORN, look);
        assert!(stop.stalled.is_some(), "the first try's pgrep sweep stalled");
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed without waiting on ps");
        assert!(stop.ended, "the script ended cleanly: {:?}", stop.waited);
        assert!(
            stop.waited < Duration::from_secs(25),
            "fallback and finish stayed bounded: {:?}",
            stop.waited
        );
    }

    // #366 review (SFL M2): a `TERM` sweep delayed after creating `mark.term` and before sending `TERM` is not
    // preempted by a by-id `KILL` fallback, and the CLI still gets at least 3 full seconds after `TERM`.
    #[test]
    fn a_delayed_terminate_sweep_after_claiming_still_gets_its_grace_period() {
        let marks = folder("delayed-after-claim-marks");
        let delayed = marks.join("delayed");
        let real_mkdir = ["/bin/mkdir", "/usr/bin/mkdir"]
            .into_iter()
            .find(|path| Path::new(path).exists())
            .expect("mkdir is installed");
        let mkdir_lines = format!(
            "case \"$last\" in *.term)\n  {real_mkdir} \"$@\"\n  rc=$?\n  echo > '{delayed}'\n  sleep 5.5\n  exit \"$rc\" ;;\nesac",
            real_mkdir = real_mkdir,
            delayed = delayed.display(),
        );
        let fakes = [("mkdir", mkdir_lines.as_str())];
        let look = Look {
            fakes: &fakes,
            app_gone: true,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("delayed-after-claim", GRACEFUL, look);
        let fired = delayed.exists();
        let _ = std::fs::remove_dir_all(&marks);
        assert!(fired, "the terminate sweep paused after creating mark.term");
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed");
        let grace = stop.grace.expect("TERM arrived before KILL");
        assert!(
            grace >= 3.0,
            "the CLI kept its full grace period after the delayed TERM: {grace:.2} s"
        );
    }

    // #366 review (SFL M3 + Copilot): when `mkdir mark.term` fails and the first sweep stalls in `pgrep`, stopping the
    // stuck sweep before running the by-id fallback (and recording `mark.term.sent`) ensures the CLI receives `TERM`
    // only once even if the sweep would otherwise resume later.
    #[test]
    fn a_stalled_sweep_with_unclaimable_term_still_sends_terminate_once() {
        let marks = folder("stalled-unclaimable-marks");
        let mkdir_failed = marks.join("mkdir.failed");
        let mkdir_lines = format!(
            "case \"$last\" in *.term) echo > '{}'; exit 1 ;; esac",
            mkdir_failed.display()
        );
        let pgrep_before = "if [ ! -f \"$0.stalled\" ] && [ -f \"${KILLED%.killed}.finishing\" ] && perl -e 'exit(!(-f STDOUT))'; then\n  echo $$ > \"$0.stalled.tmp\" && mv \"$0.stalled.tmp\" \"$0.stalled\"\n  n=0; while [ ! -f \"$STARTED.terms\" ] && [ \"$n\" -lt 300 ]; do sleep 0.05; n=$((n + 1)); done\nfi";
        let fakes = [("mkdir", mkdir_lines.as_str())];
        let look = Look {
            before: pgrep_before,
            fakes: &fakes,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("stalled-unclaimable", COUNTING, look);
        let failed = mkdir_failed.exists();
        let _ = std::fs::remove_dir_all(&marks);
        assert!(failed, "mark.term creation failed");
        assert!(stop.stalled.is_some(), "the first sweep stalled in pgrep");
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed");
        assert_eq!(stop.terms, 1, "the CLI received TERM exactly once");
    }

    // #366 review (SFL M4): a `ps -A` scan that stalls inside `quit` is bounded and killed, so `quit` still kills the
    // heartbeat instead of leaving it suspended in `SIGSTOP` and hanging `calm`.
    #[test]
    fn quit_bounds_a_stalled_process_scan_and_kills_the_heartbeat() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = folder("quit-stalled-ps");
        let tools = folder("quit-stalled-ps-tools");
        let real_ps = ["/usr/bin/ps", "/bin/ps"]
            .into_iter()
            .find(|path| Path::new(path).exists())
            .expect("ps is installed");
        let fake_ps = tools.join("ps");
        std::fs::write(
            &fake_ps,
            format!(
                "#!/bin/sh\ncase \"$*\" in *\"-A -o pid= -o ppid=\"*)\n  if [ -f \"$DIR/quit_sent\" ] && [ ! -f \"$0.hung\" ]; then\n    echo $$ > \"$0.hung.tmp\" && mv \"$0.hung.tmp\" \"$0.hung\"\n    exec sleep 60\n  fi ;;\nesac\nexec {real_ps} \"$@\"\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_ps, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("stand-in.sh");
        std::fs::write(
            &path,
            "perl -e \"$CLI\" &\necho $! > \"$DIR/cli\"\n/bin/sh -c \"$SETTLE\" sh $$ + \"$DIR/stopping\" '' &\nsp=$!\nsleep 1\npgrep -P \"$sp\" > \"$DIR/beat\"\necho > \"$DIR/quit_sent\"\nkill -TERM \"$sp\" 2>/dev/null\nwait \"$sp\"\ntouch \"$DIR/settled\"\n",
        )
        .unwrap();
        let mut shell = run_script(&path)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display()))
            .env("DIR", &dir)
            .env("CLI", STUBBORN[2])
            .env("SETTLE", std::ffi::OsStr::from_bytes(super::terminal::settle()))
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !dir.join("settled").exists() && started.elapsed() < Duration::from_secs(15) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let waited = started.elapsed();
        let settled = dir.join("settled").exists();
        let hung = std::fs::read_to_string(tools.join("ps.hung"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let hung_start = start_of(&hung);
        let beat = std::fs::read_to_string(dir.join("beat"))
            .unwrap_or_default()
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned();
        std::thread::sleep(Duration::from_millis(200));
        let scan_runs = !hung.is_empty() && runs(&hung);
        let beat_runs = !beat.is_empty() && runs(&beat);
        let locked = dir.join("stopping.trying").exists();
        if scan_runs && !hung_start.is_empty() && start_of(&hung) == hung_start {
            let _ = Command::new("kill").args(["-KILL", &hung]).status();
        }
        if beat_runs {
            let _ = Command::new("kill").args(["-KILL", &beat]).status();
        }
        let cli = std::fs::read_to_string(dir.join("cli"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !cli.is_empty() && runs(&cli) {
            let _ = Command::new("kill").args(["-KILL", &cli]).status();
        }
        let _ = shell.kill();
        let _ = shell.wait();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&tools);
        assert!(settled, "quit finished despite the stalled ps -A: {waited:?}");
        assert!(waited < Duration::from_secs(10), "quit stayed bounded: {waited:?}");
        assert!(!hung.is_empty(), "the ps -A scan stalled inside quit");
        assert!(!scan_runs, "quit killed the stalled ps -A scan");
        assert!(
            !beat.is_empty() && !beat_runs,
            "quit killed the heartbeat instead of leaving it stopped"
        );
        assert!(!locked, "quit left no mark.trying lock behind");
    }

    // #366 review (SFL R2 #1): before stopping a stuck sweep worker on fallback, `kill_cli` verifies `child "$fin_pid"`
    // so a worker whose PID was reused by another parent's process is never sent `SIGSTOP`/`SIGKILL`.
    #[test]
    fn fallback_skips_stopping_a_reused_worker_pid() {
        let marks = folder("reused-worker-marks");
        let survived = marks.join("survived");
        let pgrep_before = format!(
            "if [ ! -f \"$0.stalled\" ] && [ -f \"${{KILLED%.killed}}.finishing\" ] && perl -e 'exit(!(-f STDOUT))'; then\n  echo $$ > \"$0.stalled.tmp\" && mv \"$0.stalled.tmp\" \"$0.stalled\"\n  n=0; while [ ! -d \"${{KILLED%.killed}}.term\" ] && [ \"$n\" -lt 200 ]; do sleep 0.05; n=$((n + 1)); done\n  [ -d \"${{KILLED%.killed}}.term\" ] && echo > '{}'\n  exit 3\nfi",
            survived.display()
        );
        let ps_lines = format!(
            "case \"$*\" in \"-o ppid= -p \"*)\n{FROM_A_TRY}  if [ -f \"${{KILLED%.killed}}.finishing\" ]; then\n    x=$(\"$R\" -o ppid= -p \"$last\" 2>/dev/null | tr -d \" \")\n    if [ -n \"$x\" ] && [ \"$x\" != \"$g\" ] && {{ [ \"$x\" = \"$a\" ] || [ \"$x\" = \"$b\" ]; }}; then\n      echo 1\n      exit 0\n    fi\n  fi ;;\nesac"
        );
        let fakes = [("ps", ps_lines.as_str())];
        let look = Look {
            before: pgrep_before.as_str(),
            fakes: &fakes,
            app_gone: true,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("reused-worker", STUBBORN, look);
        let did_survive = survived.exists();
        let _ = std::fs::remove_dir_all(&marks);
        assert!(stop.stalled.is_some(), "the first sweep stalled");
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the by-id fallback still killed the CLI");
        assert!(
            did_survive,
            "fallback did not kill a worker PID whose parent no longer matched settle"
        );
    }

    // #366 review (SFL R2 #4): if the first sweep creates `mark.term` and stalls permanently before sending `TERM`,
    // `kill_cli` stops it, releases the empty `mark.term` directory with `rmdir`, sends `TERM` by id, and kills the CLI
    // after its grace period before `finish` quits.
    #[test]
    fn a_stalled_terminate_claim_recovers_before_finish_quits() {
        let marks = folder("stalled-claim-finish-marks");
        let stalled = marks.join("stalled");
        let real_mkdir = ["/bin/mkdir", "/usr/bin/mkdir"]
            .into_iter()
            .find(|path| Path::new(path).exists())
            .expect("mkdir is installed");
        let mkdir_lines = format!(
            "case \"$last\" in *.term)\n  if [ ! -f '{stalled}' ]; then\n    {real_mkdir} \"$@\"\n    echo $$ > '{stalled}.tmp' && mv '{stalled}.tmp' '{stalled}'\n    exec sleep 60\n  fi ;;\nesac",
            real_mkdir = real_mkdir,
            stalled = stalled.display(),
        );
        let fakes = [("mkdir", mkdir_lines.as_str())];
        let look = Look {
            fakes: &fakes,
            app_gone: true,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("stalled-claim-finish", GRACEFUL, look);
        let stalled_pid = std::fs::read_to_string(&stalled).unwrap_or_default().trim().to_owned();
        if !stalled_pid.is_empty() && runs(&stalled_pid) {
            let _ = Command::new("kill").args(["-KILL", &stalled_pid]).status();
        }
        let _ = std::fs::remove_dir_all(&marks);
        assert!(
            !stalled_pid.is_empty(),
            "the first sweep stalled after creating mark.term"
        );
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed before finish quit");
        let grace = stop.grace.expect("direct fallback delivered TERM before KILL");
        assert!(grace >= 3.0, "the CLI got its full grace period: {grace:.2} s");
        assert!(stop.ended, "the script ended cleanly: {:?}", stop.waited);
        assert!(
            stop.waited < Duration::from_secs(30),
            "recovery finished within bound: {:?}",
            stop.waited
        );
    }

    // #366 review (SFL R2 #7): when a sweep creates `mark.term` and stalls past beat 40 while settle is also blocked in
    // `look`, the heartbeat takes over to send `TERM` first (never treating the unsent claim as delivery) and waits its
    // grace period before sending `KILL`.
    #[test]
    fn the_heartbeat_sends_terminate_before_killing_a_stalled_claim() {
        let marks = folder("hb-stalled-claim-marks");
        let stalled = marks.join("stalled");
        let real_mkdir = ["/bin/mkdir", "/usr/bin/mkdir"]
            .into_iter()
            .find(|path| Path::new(path).exists())
            .expect("mkdir is installed");
        let mkdir_lines = format!(
            "case \"$last\" in *.term)\n  if [ ! -f '{stalled}' ]; then\n    {real_mkdir} \"$@\"\n    echo $$ > '{stalled}.tmp' && mv '{stalled}.tmp' '{stalled}'\n    exec sleep 60\n  fi ;;\nesac",
            real_mkdir = real_mkdir,
            stalled = stalled.display(),
        );
        let pgrep_stall = format!("[ -f '{}' ] && perl -e 'exit(-f STDOUT)'", stalled.display());
        let fakes = [("mkdir", mkdir_lines.as_str())];
        let look = Look {
            stall: pgrep_stall.as_str(),
            stalls: 70,
            fakes: &fakes,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("hb-stalled-claim", GRACEFUL, look);
        let stalled_pid = std::fs::read_to_string(&stalled).unwrap_or_default().trim().to_owned();
        if !stalled_pid.is_empty() && runs(&stalled_pid) {
            let _ = Command::new("kill").args(["-KILL", &stalled_pid]).status();
        }
        let _ = std::fs::remove_dir_all(&marks);
        assert!(!stalled_pid.is_empty(), "the sweep stalled after creating mark.term");
        assert!(stop.stalled.is_some(), "settle blocked in look so the heartbeat acted");
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the heartbeat killed the CLI");
        let grace = stop.grace.expect("the heartbeat delivered TERM before KILL");
        assert!(
            grace >= 3.0,
            "the CLI kept its full grace period after heartbeat TERM takeover: {grace:.2} s"
        );
        assert!(
            stop.waited < Duration::from_secs(60),
            "the heartbeat ended the wait promptly: {:?}",
            stop.waited
        );
    }

    // #366 review (SFL R3 #6): when the heartbeat is the first sender and its `mkdir mark.term` creates the directory
    // then stalls 6 s before returning to send `TERM`, the heartbeat does not start its `termed` countdown while its
    // own worker is still running, so the CLI still gets at least 3 full seconds after `TERM`.
    #[test]
    fn the_heartbeat_gives_full_grace_after_its_own_delayed_claim() {
        let marks = folder("hb-delayed-own-claim-marks");
        let delayed = marks.join("delayed");
        let real_mkdir = ["/bin/mkdir", "/usr/bin/mkdir"]
            .into_iter()
            .find(|path| Path::new(path).exists())
            .expect("mkdir is installed");
        let mkdir_lines = format!(
            "case \"$last\" in *.term)\n  {real_mkdir} \"$@\"\n  rc=$?\n  echo > '{delayed}'\n  sleep 6\n  exit \"$rc\" ;;\nesac",
            real_mkdir = real_mkdir,
            delayed = delayed.display(),
        );
        let fakes = [("mkdir", mkdir_lines.as_str())];
        let look = Look {
            stall: "true",
            stalls: 75,
            fakes: &fakes,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("hb-delayed-own-claim", GRACEFUL, look);
        let fired = delayed.exists();
        let _ = std::fs::remove_dir_all(&marks);
        assert!(stop.stalled.is_some(), "the first look stalled so the heartbeat acted");
        assert!(fired, "the heartbeat's mkdir paused 6 s after creating mark.term");
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the heartbeat killed the CLI");
        let grace = stop.grace.expect("the heartbeat delivered TERM before KILL");
        assert!(
            grace >= 3.0,
            "the CLI kept its full grace period after the heartbeat's delayed claim: {grace:.2} s"
        );
    }

    // #366 review (SFL R3 #2): when `dropped` exists while the script is alive, a stalled `ps -o stat= -p` cannot
    // hang `quit` (Linux reads `/proc/$script/stat`; macOS bounds `ps` to 1 s and kills it).
    #[test]
    fn quit_bounds_a_stalled_script_dead_check() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = folder("quit-stalled-script-dead");
        let tools = folder("quit-stalled-script-dead-tools");
        let real_ps = ["/usr/bin/ps", "/bin/ps"]
            .into_iter()
            .find(|path| Path::new(path).exists())
            .expect("ps is installed");
        std::fs::write(dir.join("dropped"), "").unwrap();
        let fake_ps = tools.join("ps");
        std::fs::write(
            &fake_ps,
            format!(
                "#!/bin/sh\ncase \"$*\" in \"-o stat= -p \"*)\n  if [ -f \"$DIR/quit_sent\" ] && [ ! -f \"$0.hung\" ]; then\n    echo $$ > \"$0.hung.tmp\" && mv \"$0.hung.tmp\" \"$0.hung\"\n    exec sleep 60\n  fi ;;\nesac\nexec {real_ps} \"$@\"\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_ps, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("stand-in.sh");
        std::fs::write(
            &path,
            "perl -e \"$CLI\" &\necho $! > \"$DIR/cli\"\n/bin/sh -c \"$SETTLE\" sh $$ + \"$DIR/stopping\" '' &\nsp=$!\nsleep 1\necho > \"$DIR/quit_sent\"\nkill -TERM \"$sp\" 2>/dev/null\nwait \"$sp\"\ntouch \"$DIR/settled\"\n",
        )
        .unwrap();
        let mut shell = run_script(&path)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display()))
            .env("DIR", &dir)
            .env("CLI", STUBBORN[2])
            .env("SETTLE", std::ffi::OsStr::from_bytes(super::terminal::settle()))
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !dir.join("settled").exists() && started.elapsed() < Duration::from_secs(15) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let waited = started.elapsed();
        let settled = dir.join("settled").exists();
        let hung = std::fs::read_to_string(tools.join("ps.hung"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        std::thread::sleep(Duration::from_millis(200));
        let hung_runs = !hung.is_empty() && runs(&hung);
        if hung_runs {
            let _ = Command::new("kill").args(["-KILL", &hung]).status();
        }
        let cli = std::fs::read_to_string(dir.join("cli"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !cli.is_empty() && runs(&cli) {
            let _ = Command::new("kill").args(["-KILL", &cli]).status();
        }
        let _ = shell.kill();
        let _ = shell.wait();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&tools);
        assert!(settled, "quit exited despite stalled script_dead ps: {waited:?}");
        assert!(waited < Duration::from_secs(10), "quit stayed bounded: {waited:?}");
        assert!(!hung_runs, "no stalled script_dead ps was left running");
    }

    // #366 review (SFL R4 #3): when the sign-in folder is deleted and the heartbeat's by-id worker stalls in `ps`
    // through command substitution, `quit` still kills that lookup beneath the worker without needing temp files.
    #[test]
    fn quit_stops_a_heartbeat_lookup_when_the_folder_is_gone() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = folder("quit-folder-gone-lookup");
        let holder = folder("quit-folder-gone-lookup-holder");
        let tools = folder("quit-folder-gone-lookup-tools");
        let real = |tool: &str| {
            [format!("/usr/bin/{tool}"), format!("/bin/{tool}")]
                .into_iter()
                .find(|path| Path::new(path).exists())
                .expect("installed")
        };
        let fake = |tool: &str, body: String| {
            let path = tools.join(tool);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        fake(
            "pgrep",
            format!(
                "#!/bin/sh\nif [ ! -f \"$0.stalled\" ]; then\n  echo > \"$0.stalled\"\n  i=0; while [ ! -f \"$HOLDER/quit_sent\" ] && [ \"$i\" -lt 1400 ]; do sleep 0.05; i=$((i + 1)); done\n  exit 3\nfi\nexec {} \"$@\"\n",
                real("pgrep")
            ),
        );
        fake(
            "ps",
            format!(
                "#!/bin/sh\ncase \"$*\" in *\"ppid= -o stat=\"*)\n  if [ ! -d \"$DIR\" ] && [ ! -f \"$0.lookup_hung\" ]; then\n    echo $$ > \"$0.lookup_hung.tmp\" && mv \"$0.lookup_hung.tmp\" \"$0.lookup_hung\"\n    exec sleep 60\n  fi ;;\nesac\nexec {} \"$@\"\n",
                real("ps")
            ),
        );
        let path = holder.join("stand-in.sh");
        std::fs::write(
            &path,
            "perl -e \"$CLI\" &\ncli_pid=$!\necho \"$cli_pid\" > \"$DIR/cli\"\necho \"$cli_pid\" > \"$HOLDER/cli\"\n/bin/sh -c \"$SETTLE\" sh $$ + \"$DIR/stopping\" '' &\nsp=$!\nn=0\nwhile [ ! -f \"$TOOLS/pgrep.stalled\" ] && [ \"$n\" -lt 200 ]; do sleep 0.05; n=$((n + 1)); done\nrm -rf \"$DIR\"\nn=0\nwhile [ ! -f \"$TOOLS/ps.lookup_hung\" ] && [ \"$n\" -lt 1400 ]; do sleep 0.05; n=$((n + 1)); done\nsleep 0.2\necho > \"$HOLDER/quit_sent\"\nkill -TERM \"$sp\" 2>/dev/null\nwait \"$sp\"\ntouch \"$HOLDER/settled\"\n",
        )
        .unwrap();
        let mut shell = run_script(&path)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display()))
            .env("DIR", &dir)
            .env("HOLDER", &holder)
            .env("TOOLS", &tools)
            .env("CLI", STUBBORN[2])
            .env("SETTLE", std::ffi::OsStr::from_bytes(super::terminal::settle()))
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !holder.join("settled").exists() && started.elapsed() < Duration::from_secs(75) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let settled = holder.join("settled").exists();
        let lookup_hung = std::fs::read_to_string(tools.join("ps.lookup_hung"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        std::thread::sleep(Duration::from_millis(200));
        let lookup_runs = !lookup_hung.is_empty() && runs(&lookup_hung);
        if lookup_runs {
            let _ = Command::new("kill").args(["-KILL", &lookup_hung]).status();
        }
        let cli = std::fs::read_to_string(holder.join("cli"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !cli.is_empty() && runs(&cli) {
            let _ = Command::new("kill").args(["-KILL", &cli]).status();
        }
        let _ = shell.kill();
        let _ = shell.wait();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&holder);
        let _ = std::fs::remove_dir_all(&tools);
        assert!(settled, "quit finished with the folder gone");
        assert!(
            !lookup_hung.is_empty(),
            "heartbeat worker stalled in ps after folder deletion"
        );
        assert!(
            !lookup_runs,
            "quit killed the heartbeat worker's stalled lookup without temp files"
        );
    }

    // #366 review (SFL R2 #5 and #6): `quit` bounds a stalled `ps -o ppid=` check on `mark.worker` (never leaving the
    // heartbeat suspended in `SIGSTOP`), and when `ps -A` times out it still stops `mark.worker` so a stuck heartbeat
    // lookup is not left orphaned.
    #[test]
    fn quit_bounds_a_stalled_worker_lookup_and_cleans_on_scan_timeout() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        let real_ps = ["/usr/bin/ps", "/bin/ps"]
            .into_iter()
            .find(|path| Path::new(path).exists())
            .expect("ps is installed");

        // Part A (SFL R2 #5): `ps -A` exits empty (leaving `ps_hung` unset) and `ps -o ppid= -p "$worker"` stalls.
        let dir_a = folder("quit-stalled-worker-ppid");
        let tools_a = folder("quit-stalled-worker-ppid-tools");
        let mut fake_worker = Command::new("sleep").arg("30").spawn().unwrap();
        let fake_worker_id = fake_worker.id().to_string();
        std::fs::write(dir_a.join("stopping.worker"), &fake_worker_id).unwrap();
        let fake_ps_a = tools_a.join("ps");
        std::fs::write(
            &fake_ps_a,
            format!(
                "#!/bin/sh\ncase \"$*\" in\n  *\"-A -o pid= -o ppid=\"*) [ ! -f \"$DIR/quit_sent\" ] || exit 0 ;;\n  \"-o ppid= -p {fake_worker_id}\")\n    if [ -f \"$DIR/quit_sent\" ] && [ ! -f \"$0.ppid_hung\" ]; then\n      echo $$ > \"$0.ppid_hung.tmp\" && mv \"$0.ppid_hung.tmp\" \"$0.ppid_hung\"\n      exec sleep 60\n    fi ;;\nesac\nexec {real_ps} \"$@\"\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_ps_a, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path_a = dir_a.join("stand-in.sh");
        std::fs::write(
            &path_a,
            "perl -e \"$CLI\" &\necho $! > \"$DIR/cli\"\n/bin/sh -c \"$SETTLE\" sh $$ + \"$DIR/stopping\" '' &\nsp=$!\nsleep 1\npgrep -P \"$sp\" > \"$DIR/beat\"\necho > \"$DIR/quit_sent\"\nkill -TERM \"$sp\" 2>/dev/null\nwait \"$sp\"\ntouch \"$DIR/settled\"\n",
        )
        .unwrap();
        let mut shell_a = run_script(&path_a)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools_a.display()))
            .env("DIR", &dir_a)
            .env("CLI", STUBBORN[2])
            .env("SETTLE", std::ffi::OsStr::from_bytes(super::terminal::settle()))
            .spawn()
            .unwrap();
        let started_a = Instant::now();
        while !dir_a.join("settled").exists() && started_a.elapsed() < Duration::from_secs(15) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let waited_a = started_a.elapsed();
        let settled_a = dir_a.join("settled").exists();
        let ppid_hung = std::fs::read_to_string(tools_a.join("ps.ppid_hung"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let beat_a = std::fs::read_to_string(dir_a.join("beat"))
            .unwrap_or_default()
            .lines()
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned();
        std::thread::sleep(Duration::from_millis(200));
        let ppid_still_runs = !ppid_hung.is_empty() && runs(&ppid_hung);
        let beat_a_runs = !beat_a.is_empty() && runs(&beat_a);
        if ppid_still_runs {
            let _ = Command::new("kill").args(["-KILL", &ppid_hung]).status();
        }
        if beat_a_runs {
            let _ = Command::new("kill").args(["-KILL", &beat_a]).status();
        }
        let cli_a = std::fs::read_to_string(dir_a.join("cli"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !cli_a.is_empty() && runs(&cli_a) {
            let _ = Command::new("kill").args(["-KILL", &cli_a]).status();
        }
        let _ = fake_worker.kill();
        let _ = fake_worker.wait();
        let _ = shell_a.kill();
        let _ = shell_a.wait();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&tools_a);
        assert!(
            settled_a,
            "Part A: quit finished despite stalled worker ppid check: {waited_a:?}"
        );
        assert!(
            waited_a < Duration::from_secs(10),
            "Part A: quit stayed bounded: {waited_a:?}"
        );
        assert!(!ppid_hung.is_empty(), "Part A: worker ppid check stalled");
        assert!(!ppid_still_runs, "Part A: quit killed the stalled worker ppid check");
        assert!(!beat_a.is_empty() && !beat_a_runs, "Part A: quit killed the heartbeat");

        // Part B (SFL R2 #6): `ps -A` times out while a heartbeat worker holds a stuck `ps` lookup; `quit` still kills
        // `mark.worker` and its stuck lookup.
        let dir_b = folder("quit-scan-timeout-orphan");
        let tools_b = folder("quit-scan-timeout-orphan-tools");
        let fake_pgrep_b = tools_b.join("pgrep");
        std::fs::write(
            &fake_pgrep_b,
            "#!/bin/sh\nif [ ! -f \"$0.stalled\" ]; then\n  echo > \"$0.stalled\"\n  i=0; while [ ! -f \"$DIR/quit_sent\" ] && [ \"$i\" -lt 1400 ]; do sleep 0.05; i=$((i + 1)); done\nfi\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_pgrep_b, std::fs::Permissions::from_mode(0o700)).unwrap();
        let fake_ps_b = tools_b.join("ps");
        std::fs::write(
            &fake_ps_b,
            format!(
                "#!/bin/sh\ncase \"$*\" in\n  *\"-A -o pid= -o ppid=\"*)\n    if [ -f \"$DIR/quit_sent\" ] && [ ! -f \"$0.scan_hung\" ]; then\n      echo $$ > \"$0.scan_hung.tmp\" && mv \"$0.scan_hung.tmp\" \"$0.scan_hung\"\n      exec sleep 60\n    fi ;;\n  *\"ppid= -o stat=\"*)\n    if [ ! -f \"$0.lookup_hung\" ]; then\n      echo $$ > \"$0.lookup_hung.tmp\" && mv \"$0.lookup_hung.tmp\" \"$0.lookup_hung\"\n      exec sleep 60\n    fi\n    exit 2 ;;\nesac\nexec {real_ps} \"$@\"\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_ps_b, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path_b = dir_b.join("stand-in.sh");
        std::fs::write(
            &path_b,
            "perl -e \"$CLI\" &\necho $! > \"$DIR/cli\"\n/bin/sh -c \"$SETTLE\" sh $$ + \"$DIR/stopping\" '' &\nsp=$!\nn=0\nwhile [ ! -f \"$TOOLS/ps.lookup_hung\" ] && [ \"$n\" -lt 1400 ]; do sleep 0.05; n=$((n + 1)); done\nsleep 0.2\necho > \"$DIR/quit_sent\"\nkill -TERM \"$sp\" 2>/dev/null\nwait \"$sp\"\ntouch \"$DIR/settled\"\n",
        )
        .unwrap();
        let mut shell_b = run_script(&path_b)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools_b.display()))
            .env("DIR", &dir_b)
            .env("TOOLS", &tools_b)
            .env("CLI", STUBBORN[2])
            .env("SETTLE", std::ffi::OsStr::from_bytes(super::terminal::settle()))
            .spawn()
            .unwrap();
        let started_b = Instant::now();
        while !dir_b.join("settled").exists() && started_b.elapsed() < Duration::from_secs(75) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let settled_b = dir_b.join("settled").exists();
        let scan_hung = std::fs::read_to_string(tools_b.join("ps.scan_hung"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let lookup_hung = std::fs::read_to_string(tools_b.join("ps.lookup_hung"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        std::thread::sleep(Duration::from_millis(200));
        let scan_runs = !scan_hung.is_empty() && runs(&scan_hung);
        let lookup_runs = !lookup_hung.is_empty() && runs(&lookup_hung);
        if scan_runs {
            let _ = Command::new("kill").args(["-KILL", &scan_hung]).status();
        }
        if lookup_runs {
            let _ = Command::new("kill").args(["-KILL", &lookup_hung]).status();
        }
        let cli_b = std::fs::read_to_string(dir_b.join("cli"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !cli_b.is_empty() && runs(&cli_b) {
            let _ = Command::new("kill").args(["-KILL", &cli_b]).status();
        }
        let _ = shell_b.kill();
        let _ = shell_b.wait();
        let _ = std::fs::remove_dir_all(&dir_b);
        let _ = std::fs::remove_dir_all(&tools_b);
        assert!(settled_b, "Part B: quit finished despite stalled ps -A");
        assert!(!scan_hung.is_empty(), "Part B: ps -A timed out in quit");
        assert!(!scan_runs, "Part B: quit killed the timed-out ps -A");
        assert!(
            !lookup_hung.is_empty(),
            "Part B: heartbeat worker held a stuck ps lookup"
        );
        assert!(
            !lookup_runs,
            "Part B: quit still killed mark.worker and its stuck ps lookup after ps -A timeout"
        );
    }

    // #366 item 5: a heartbeat try started while `quit` is already running (here during a slow `child` check inside
    // `quit`) is stopped along with its stuck lookup and leaves no `mark.trying` lock behind.
    #[test]
    fn quit_stops_a_heartbeat_try_started_while_quit_runs() {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = folder("quit-late-try");
        let tools = folder("quit-late-try-tools");
        let real = |tool: &str| {
            [format!("/usr/bin/{tool}"), format!("/bin/{tool}")]
                .into_iter()
                .find(|path| Path::new(path).exists())
                .expect("installed")
        };
        let fake = |tool: &str, body: String| {
            let path = tools.join(tool);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        fake(
            "pgrep",
            "#!/bin/sh\nif [ ! -f \"$0.stalled\" ]; then\n  echo > \"$0.stalled\"\n  i=0; while [ ! -f \"$DIR/quit_sent\" ] && [ \"$i\" -lt 1400 ]; do sleep 0.05; i=$((i + 1)); done\nfi\nexit 3\n".to_owned(),
        );
        fake(
            "ps",
            format!(
                "#!/bin/sh\ncase \"$*\" in\n  *\"ppid= -o stat=\"*)\n    if [ -f \"$DIR/quit_sent\" ] && [ ! -f \"$0.hung\" ]; then\n      echo $$ > \"$0.hung.tmp\" && mv \"$0.hung.tmp\" \"$0.hung\"\n      exec sleep 60\n    fi\n    exit 2 ;;\n  \"-o ppid= -p \"*)\n    for a; do last=$a; done\n    p=$({0} -o ppid= -p $$ 2>/dev/null | tr -d ' ')\n    g=$({0} -o ppid= -p \"$p\" 2>/dev/null | tr -d ' ')\n    if [ \"$p\" = \"$last\" ] || [ \"$g\" = \"$last\" ]; then\n      echo x >> \"$DIR/beats\"\n    elif [ -f \"$DIR/quit_sent\" ] && [ ! -f \"$0.delayed_quit\" ]; then\n      echo > \"$0.delayed_quit\"\n      n=0; while [ ! -f \"$0.hung\" ] && [ \"$n\" -lt 30 ]; do sleep 0.05; n=$((n + 1)); done\n    fi ;;\nesac\nexec {0} \"$@\"\n",
                real("ps")
            ),
        );
        let path = dir.join("stand-in.sh");
        std::fs::write(
            &path,
            "perl -e \"$CLI\" &\necho $! > \"$DIR/cli\"\n/bin/sh -c \"$SETTLE\" sh $$ + \"$DIR/stopping\" '' &\nsp=$!\nn=0\nwhile [ \"$n\" -lt 1400 ]; do\n  [ -f \"$DIR/beats\" ] && [ \"$(wc -l < \"$DIR/beats\" | tr -d ' ')\" -ge 39 ] && break\n  sleep 0.05\n  n=$((n + 1))\ndone\necho > \"$DIR/quit_sent\"\nkill -TERM \"$sp\" 2>/dev/null\nwait \"$sp\"\ntouch \"$DIR/settled\"\n",
        )
        .unwrap();
        let mut shell = run_script(&path)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display()))
            .env("DIR", &dir)
            .env("CLI", STUBBORN[2])
            .env("SETTLE", std::ffi::OsStr::from_bytes(super::terminal::settle()))
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !dir.join("settled").exists() && started.elapsed() < Duration::from_secs(75) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let settled = dir.join("settled").exists();
        let delayed_quit = tools.join("ps.delayed_quit").exists();
        let hung = std::fs::read_to_string(tools.join("ps.hung"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let hung_start = start_of(&hung);
        std::thread::sleep(Duration::from_millis(300));
        let lookup_runs = !hung.is_empty() && runs(&hung);
        let locked = dir.join("stopping.trying").exists();
        if lookup_runs && !hung_start.is_empty() && start_of(&hung) == hung_start {
            let _ = Command::new("kill").args(["-KILL", &hung]).status();
        }
        let cli = std::fs::read_to_string(dir.join("cli"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let cli_start = start_of(&cli);
        if !cli.is_empty() && runs(&cli) && !cli_start.is_empty() {
            let _ = Command::new("kill").args(["-KILL", &cli]).status();
        }
        let _ = shell.kill();
        let _ = shell.wait();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&tools);
        assert!(settled, "the settle quit");
        assert!(delayed_quit, "quit ran while the heartbeat crossed its try deadline");
        assert!(!hung.is_empty(), "a heartbeat try started while quit was running");
        assert!(!lookup_runs, "quit stopped the late heartbeat try and its stuck lookup");
        assert!(!locked, "quit left no mark.trying lock behind");
    }

    // #366 item 6: with the folder deleted after the settle read the CLI's id, and the settle stuck in its first look,
    // the heartbeat still signals and kills the CLI by its id even though `mark.trying` can't be written.
    #[test]
    fn the_heartbeat_kills_the_cli_with_the_folder_gone() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = folder("hb-folder-gone");
        let holder = folder("hb-folder-gone-script");
        let tools = folder("hb-folder-gone-tools");
        let pgrep = tools.join("pgrep");
        std::fs::write(
            &pgrep,
            "#!/bin/sh\n[ -f \"$0.stalled\" ] || { echo $$ > \"$0.stalled.tmp\" && mv \"$0.stalled.tmp\" \"$0.stalled\"; exec sleep 60; }\nexit 3\n",
        )
        .unwrap();
        std::fs::set_permissions(&pgrep, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut waiter = Command::new("sleep").arg("60").spawn().unwrap();
        std::fs::write(dir.join("waiter"), waiter.id().to_string()).unwrap();
        let started_file = holder.join("started");
        let mut command = Command::new("sh");
        command
            .args(["-c", r#"trap '' TERM; echo > "$STARTED"; exec sleep 60"#])
            .env("STARTED", &started_file);
        let path = holder.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        let mut shell = run_script(&path)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display()))
            .spawn()
            .unwrap();
        let until = |done: &dyn Fn() -> bool, limit: Duration| {
            let started = Instant::now();
            while !done() && started.elapsed() < limit {
                std::thread::sleep(Duration::from_millis(50));
            }
            done()
        };
        let ran = until(
            &|| started_file.exists() && dir.join("cli").exists(),
            Duration::from_secs(10),
        );
        let cli = std::fs::read_to_string(dir.join("cli"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let cli_start = start_of(&cli);
        let _ = waiter.kill();
        let _ = waiter.wait();
        let stalled_marker = tools.join("pgrep.stalled");
        let stalled_seen = until(&|| stalled_marker.exists(), Duration::from_secs(10));
        let stalled = std::fs::read_to_string(&stalled_marker)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let stalled_start = start_of(&stalled);
        std::fs::remove_dir_all(&dir).unwrap();
        let folder_gone = !dir.exists();
        let stopped = until(&|| !runs(&cli), Duration::from_secs(70));
        if !stopped && !cli_start.is_empty() && start_of(&cli) == cli_start {
            let _ = Command::new("kill").args(["-KILL", &cli]).status();
        }
        if !stalled_start.is_empty() && runs(&stalled) && start_of(&stalled) == stalled_start {
            let _ = Command::new("kill").args(["-KILL", &stalled]).status();
        }
        let _ = shell.kill();
        let _ = shell.wait();
        let _ = std::fs::remove_dir_all(&holder);
        let _ = std::fs::remove_dir_all(&tools);
        assert!(ran && !cli.is_empty(), "the CLI ran and wrote its id");
        assert!(stalled_seen, "the settle stalled in its first look");
        assert!(folder_gone, "the folder was deleted before the heartbeat ran");
        assert!(stopped, "the heartbeat killed the CLI by its id with the folder gone");
    }

    // #366 review (SFL R5 #1): if a sweep creates `mark.term` and stalls before `TERM`, and `child "$fin_pid"` fails
    // so `kill_cli` cannot stop that sweep, `kill_cli` takes over via `mark.term/hb` (sending `TERM` once and
    // suppressing the delayed sweep's `TERM`) instead of counting the unsent claim as sent and killing without `TERM`.
    #[test]
    fn stalled_claim_with_failed_parent_check_does_not_kill_before_term() {
        let dir_check = folder("stalled-claim-no-parent-mark");
        let fin_file = dir_check.join("fin_pid");
        let real_mkdir = ["/bin/mkdir", "/usr/bin/mkdir"]
            .into_iter()
            .find(|path| Path::new(path).exists())
            .expect("mkdir is installed");
        let mkdir_lines = format!(
            "case \"$last\" in *.term)\n  if [ ! -f '{fin}' ]; then\n    echo \"$PPID\" > '{fin}.tmp' && mv '{fin}.tmp' '{fin}'\n    {real_mkdir} \"$@\"\n    rc=$?\n    sleep 22\n    exit \"$rc\"\n  fi ;;\nesac",
            fin = fin_file.display(),
        );
        let ps_lines = format!(
            "case \"$*\" in \"-o ppid= -p \"*)\n  if [ -f '{fin}' ]; then\n    read -r fp < '{fin}'\n    for a; do last=$a; done\n    [ \"$last\" != \"$fp\" ] || exit 2\n  fi ;;\nesac",
            fin = fin_file.display(),
        );
        let cli_counted: &[&str] = &[
            "perl",
            "-e",
            r#"open(my $f, '>', $ENV{STARTED}); $SIG{TERM} = sub { open(my $t, '>>', "$ENV{STARTED}.terms") or return; print $t "t\n"; close $t }; sleep 1 for 1 .. 120"#,
        ];
        let fakes = [("mkdir", mkdir_lines.as_str()), ("ps", ps_lines.as_str())];
        let look = Look {
            fakes: &fakes,
            app_gone: true,
            ..Look::default()
        };
        let stop = stop_with_stalled_look("stalled-claim-no-parent", cli_counted, look);
        let saw_fin = fin_file.exists();
        let _ = std::fs::remove_dir_all(&dir_check);
        assert!(saw_fin, "the first sweep stalled after creating mark.term");
        assert!(stop.cli_started, "the CLI ran");
        assert!(!stop.cli_running, "the CLI was killed");
        assert!(stop.ended, "the stop ended: {:?}", stop.waited);
        assert_eq!(
            stop.terms, 1,
            "CLI got TERM exactly once (never killed before TERM, never signalled twice)"
        );
    }

    // #366 review (SFL R5 #3): when the folder disappears while the settle's first look is stalled, the heartbeat
    // sends `TERM` and signals the settle via `USR1`/`USR2`, so when the look returns during the grace period the
    // settle does not send a second `TERM`.
    #[test]
    fn settle_and_heartbeat_send_terminate_once_when_the_folder_is_gone() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = folder("folder-gone-single-term");
        let holder = folder("folder-gone-single-term-holder");
        let tools = folder("folder-gone-single-term-tools");
        let terms_file = holder.join("terms");
        let pgrep = tools.join("pgrep");
        std::fs::write(
            &pgrep,
            format!(
                "#!/bin/sh\nif [ ! -f \"$0.stalled\" ]; then\n  echo $$ > \"$0.stalled.tmp\" && mv \"$0.stalled.tmp\" \"$0.stalled\"\n  i=0; while [ ! -f '{terms}' ] && [ \"$i\" -lt 1400 ]; do sleep 0.05; i=$((i + 1)); done\nfi\nexit 3\n",
                terms = terms_file.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&pgrep, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut waiter = Command::new("sleep").arg("60").spawn().unwrap();
        std::fs::write(dir.join("waiter"), waiter.id().to_string()).unwrap();
        let started_file = holder.join("started");
        let mut command = Command::new("perl");
        command
            .args([
                "-e",
                r#"open(my $f, '>', $ENV{STARTED}); $SIG{TERM} = sub { open(my $t, '>>', $ENV{TERMS}) or return; print $t "t\n"; close $t }; sleep 1 for 1 .. 120"#,
            ])
            .env("STARTED", &started_file)
            .env("TERMS", &terms_file);
        let path = holder.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        let mut shell = run_script(&path)
            .env("PATH", format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", tools.display()))
            .spawn()
            .unwrap();
        let until = |done: &dyn Fn() -> bool, limit: Duration| {
            let started = Instant::now();
            while !done() && started.elapsed() < limit {
                std::thread::sleep(Duration::from_millis(50));
            }
            done()
        };
        let ran = until(
            &|| started_file.exists() && dir.join("cli").exists(),
            Duration::from_secs(10),
        );
        let cli = std::fs::read_to_string(dir.join("cli"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let cli_start = start_of(&cli);
        let _ = waiter.kill();
        let _ = waiter.wait();
        let stalled_marker = tools.join("pgrep.stalled");
        let stalled_seen = until(&|| stalled_marker.exists(), Duration::from_secs(10));
        std::fs::remove_dir_all(&dir).unwrap();
        let stopped = until(&|| !runs(&cli), Duration::from_secs(70));
        let terms = std::fs::read_to_string(&terms_file).unwrap_or_default().lines().count();
        if !stopped && !cli_start.is_empty() && start_of(&cli) == cli_start {
            let _ = Command::new("kill").args(["-KILL", &cli]).status();
        }
        let _ = shell.kill();
        let _ = shell.wait();
        let _ = std::fs::remove_dir_all(&holder);
        let _ = std::fs::remove_dir_all(&tools);
        assert!(ran && !cli.is_empty(), "the CLI ran and wrote its id");
        assert!(stalled_seen, "the settle stalled in its first look");
        assert!(stopped, "the CLI was stopped after folder deletion");
        assert_eq!(
            terms, 1,
            "the CLI received TERM once when the settle resumed after the heartbeat sent TERM"
        );
    }

    // #366 item 8: a script killed outright (`SIGKILL`) after `claim` and before `ended` doesn't leave its folder
    // behind, whether `leave` runs after the kill (using the recorded `script` id) or before it (cleaned by the
    // watchdog once the script dies).
    #[test]
    fn a_script_killed_outright_doesn_t_leave_its_folder() {
        let until = |done: &dyn Fn() -> bool, limit: Duration| {
            let started = Instant::now();
            while !done() && started.elapsed() < limit {
                std::thread::sleep(Duration::from_millis(50));
            }
            done()
        };

        // Order A: script killed with SIGKILL before `leave` runs.
        let dir_a = folder("killed-before-leave");
        let mut waiter_a = Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::write(dir_a.join("waiter"), waiter_a.id().to_string()).unwrap();
        let mut cmd_a = Command::new("sleep");
        cmd_a.arg("30");
        let path_a = dir_a.join("sign-in.command");
        std::fs::write(&path_a, script(&cmd_a, &dir_a)).unwrap();
        let mut shell_a = run_script(&path_a).spawn().unwrap();
        let ready_a = until(&|| dir_a.join("script").exists(), Duration::from_secs(5));
        let _ = shell_a.kill();
        let _ = shell_a.wait();
        let cli_a = std::fs::read_to_string(dir_a.join("cli"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let cli_a_start = start_of(&cli_a);
        let had_ended_a = dir_a.join("ended").exists();
        super::terminal::leave(&dir_a);
        let gone_a = !dir_a.exists();
        if !cli_a.is_empty() && runs(&cli_a) && !cli_a_start.is_empty() && start_of(&cli_a) == cli_a_start {
            let _ = Command::new("kill").args(["-KILL", &cli_a]).status();
        }
        let _ = waiter_a.kill();
        let _ = waiter_a.wait();
        let _ = std::fs::remove_dir_all(&dir_a);
        assert!(ready_a && !had_ended_a, "script A claimed and was killed before end");
        assert!(gone_a, "leave deleted the folder of the killed script");

        // Order B: `leave` runs while script is alive (writing `dropped`), then script is killed with SIGKILL.
        let dir_b = folder("killed-after-leave");
        let mut waiter_b = Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::write(dir_b.join("waiter"), waiter_b.id().to_string()).unwrap();
        let mut cmd_b = Command::new("sleep");
        cmd_b.arg("30");
        let path_b = dir_b.join("sign-in.command");
        std::fs::write(&path_b, script(&cmd_b, &dir_b)).unwrap();
        let mut shell_b = run_script(&path_b).spawn().unwrap();
        let ready_b = until(
            &|| dir_b.join("script").exists() && dir_b.join("cli").exists(),
            Duration::from_secs(5),
        );
        let cli_b = std::fs::read_to_string(dir_b.join("cli"))
            .unwrap_or_default()
            .trim()
            .to_owned();
        let cli_b_start = start_of(&cli_b);
        super::terminal::leave(&dir_b);
        let kept_while_live = dir_b.exists() && dir_b.join("dropped").exists();
        let _ = shell_b.kill();
        let _ = shell_b.wait();
        let gone_b = until(&|| !dir_b.exists(), Duration::from_secs(10));
        if !cli_b.is_empty() && runs(&cli_b) && !cli_b_start.is_empty() && start_of(&cli_b) == cli_b_start {
            let _ = Command::new("kill").args(["-KILL", &cli_b]).status();
        }
        let _ = waiter_b.kill();
        let _ = waiter_b.wait();
        let _ = std::fs::remove_dir_all(&dir_b);
        assert!(ready_b, "script B started its watchdog and CLI");
        assert!(kept_while_live, "leave kept the folder while script B was alive");
        assert!(
            gone_b,
            "the watchdog deleted the dropped folder once script B was killed"
        );
    }

    // #366 item 8 coverage: `given_up` only treats a recorded `script` id as gone when it parses as a positive dead pid.
    #[test]
    fn given_up_checks_recorded_script_ids_safely() {
        for (name, content) in [
            ("script-id-invalid", "not-a-pid"),
            ("script-id-zero", "0"),
            ("script-id-neg", "-1"),
        ] {
            let dir = folder(name);
            std::fs::create_dir(dir.join("claim")).unwrap();
            std::fs::write(dir.join("script"), content).unwrap();
            let doomed = super::terminal::given_up(&dir);
            let _ = std::fs::remove_dir_all(&dir);
            assert_eq!(doomed, None, "{name}: must keep folder when script id is unusable");
        }
        let live = folder("script-id-live");
        std::fs::create_dir(live.join("claim")).unwrap();
        std::fs::write(live.join("script"), std::process::id().to_string()).unwrap();
        let live_doomed = super::terminal::given_up(&live);
        let _ = std::fs::remove_dir_all(&live);
        assert_eq!(live_doomed, None, "live script id keeps the folder");

        let mut exited = Command::new("true").spawn().unwrap();
        let dead_id = exited.id();
        exited.wait().unwrap();
        let dead = folder("script-id-dead");
        std::fs::create_dir(dead.join("claim")).unwrap();
        std::fs::write(dead.join("script"), dead_id.to_string()).unwrap();
        let dead_doomed = super::terminal::given_up(&dead);
        if let Some(ref moved) = dead_doomed {
            let _ = std::fs::remove_dir_all(moved);
        }
        let _ = std::fs::remove_dir_all(&dead);
        assert!(dead_doomed.is_some(), "dead script id lets leave delete the folder");

        // An unreaped zombie script also counts as gone, matching `script_dead`.
        let mut zombie_child = Command::new("true").spawn().unwrap();
        let zombie_id = zombie_child.id() as libc::pid_t;
        let wait_z = Instant::now();
        while !super::terminal::is_zombie(zombie_id) && wait_z.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        let became_zombie = super::terminal::is_zombie(zombie_id);
        let zombie = folder("script-id-zombie");
        std::fs::create_dir(zombie.join("claim")).unwrap();
        std::fs::write(zombie.join("script"), zombie_id.to_string()).unwrap();
        let zombie_doomed = super::terminal::given_up(&zombie);
        let _ = zombie_child.wait();
        if let Some(ref moved) = zombie_doomed {
            let _ = std::fs::remove_dir_all(moved);
        }
        let _ = std::fs::remove_dir_all(&zombie);
        assert!(became_zombie, "child entered zombie state before wait");
        assert!(zombie_doomed.is_some(), "zombie script id lets leave delete the folder");
    }

    // SFL rounds 3 and 4 on #347: a Settings sign-in that is cancelled deletes the script folder once its waiter has
    // ended, which can be before the watchdog wakes. The watchdog still stops the CLI: its `stopping` mark can't be
    // written, and a failed redirection must not end it. The folder goes while the CLI runs and the waiter is still
    // alive, so the watchdog can't have written the mark first.
    #[test]
    fn the_cli_stops_when_its_script_folder_went_first() {
        let dir = folder("folder-gone");
        let holder = folder("folder-gone-script");
        let mut waiter = Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::write(dir.join("waiter"), waiter.id().to_string()).unwrap();
        let started_file = holder.join("started");
        let mut command = Command::new("sh");
        command
            .args(["-c", r#"echo > "$STARTED"; exec sleep 30"#])
            .env("STARTED", &started_file);
        let path = holder.join("script.sh");
        std::fs::write(&path, script(&command, &dir)).unwrap();
        let mut shell = run_script(&path).spawn().unwrap();
        let waiting = Instant::now();
        while !started_file.exists() && waiting.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        // SFL round 5 on #347: only a CLI that runs proves its stop.
        assert!(started_file.exists(), "the CLI started");
        std::fs::remove_dir_all(&dir).unwrap();
        let _ = waiter.kill();
        let _ = waiter.wait();
        let stopping = Instant::now();
        shell.wait().unwrap();
        assert!(stopping.elapsed() < Duration::from_secs(10), "the 30 s CLI was stopped");
        let _ = std::fs::remove_dir_all(&holder);
    }
}

#[cfg(windows)]
mod job {
    use std::os::windows::io::AsRawHandle as _;
    use std::process::Child;

    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    use windows::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};
    use windows::core::PCWSTR;

    /// A job whose processes all end when it is closed.
    pub struct Job(HANDLE);

    // SAFETY: a job handle may be used and closed from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        pub fn kill_on_close(child: &Child, launch: super::Launch) -> Option<Self> {
            // SAFETY: no name and default security; the handle is owned by the returned Job and closed on drop.
            let handle = unsafe { CreateJobObjectW(None, PCWSTR::null()) }.ok()?;
            let job = Self(handle);
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            let (flags, limit) = launch.windows_job_limits();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT(flags);
            info.BasicLimitInformation.ActiveProcessLimit = limit;
            // SAFETY: `info` is the structure this information class expects, with its exact size.
            unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    std::ptr::from_ref(&info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            }
            .ok()?;
            // SAFETY: the child's handle is valid while `child` lives, which outlasts this call.
            unsafe { AssignProcessToJobObject(job.0, HANDLE(child.as_raw_handle())) }.ok()?;
            Some(job)
        }
    }

    impl Job {
        /// Stop and wait for verified job members, rescanning for descendants created during cleanup.
        pub fn terminate(&self) -> std::io::Result<()> {
            super::job_drain::terminate(self.0)
        }
    }

    /// Resumes the threads of a process started suspended (it has one). False if none could be resumed.
    pub fn resume(pid: u32) -> bool {
        // SAFETY: a snapshot of all threads; the handle is closed below.
        let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }) else {
            return false;
        };
        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut resumed = false;
        // SAFETY: `entry` is a THREADENTRY32 with its size set, as both calls require.
        let mut more = unsafe { Thread32First(snapshot, &mut entry) }.is_ok();
        while more {
            if entry.th32OwnerProcessID == pid {
                // SAFETY: the thread handle is used for this one call and closed.
                if let Ok(thread) = unsafe { OpenThread(THREAD_SUSPEND_RESUME, false, entry.th32ThreadID) } {
                    resumed |= unsafe { ResumeThread(thread) } != u32::MAX;
                    let _ = unsafe { CloseHandle(thread) };
                }
            }
            // SAFETY: as above.
            more = unsafe { Thread32Next(snapshot, &mut entry) }.is_ok();
        }
        // SAFETY: the snapshot handle came from CreateToolhelp32Snapshot and is closed once.
        let _ = unsafe { CloseHandle(snapshot) };
        resumed
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle came from CreateJobObjectW and is closed once.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

#[cfg(test)]
mod launch_tests {
    use super::Launch;

    #[test]
    fn only_background_probes_are_detached_and_deny_children() {
        for (launch, flags, limits) in [
            (Launch::Hidden, 0x0800_0004, (0x2000, 0)),
            (Launch::Console, 0x0000_0014, (0x2000, 0)),
            (Launch::Probe, 0x0000_000c, (0x2008, 1)),
        ] {
            assert_eq!(launch.windows_flags(), flags);
            assert_eq!(launch.windows_job_limits(), limits);
        }
    }
}
