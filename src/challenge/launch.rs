//! The interactive challenge session (plan task N9): verify, read the meter,
//! start the owner's client in this terminal, wait for it, read the meter
//! again.
//!
//! A practice run (`RunShape::Practice`) verifies the same way but takes no
//! reading, removes any `meter/` an earlier run left, and says less before
//! the client starts: where the folder is, what is uploaded and when, that a
//! program running as the owner can read what they can, one optional check,
//! and the three steps. Every other run prints exactly what it did before.
//!
//! The client is started with exactly the program, arguments, folder and
//! environment `--print` shows (`exclusion::LaunchSpec`): the session marker
//! set, `ANTHROPIC_API_KEY` and every Daycare credential variable removed. The
//! runner's own token is held in memory and never reaches the child.
//!
//! While the client runs, this process ignores Ctrl-C and Ctrl-\ so the
//! keys reach the client (Claude Code, Codex and OpenCode use Ctrl-C themselves)
//! and the runner survives to take the end reading. The child gets the
//! default handling back before it starts.

use super::client::{ChallengeClient, ExclusionPlan, Verification};
use super::exclusion::{Excluded, LaunchSpec, PlanInput};
use super::meter::{self, MeterContext, Reading};
use super::verify;
use super::RunShape;
use crate::approval::scan::Client;
use crate::out::Out;
use crate::paths::Layout;
use crate::{Error, Result};
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Stdio};

/// How the client's process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionExit {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

impl SessionExit {
    pub fn to_json(self) -> Value {
        json!({ "started": true, "exit_code": self.code, "signal": self.signal })
    }

    fn describe(self) -> String {
        match (self.code, self.signal) {
            (Some(code), _) => format!("exit code {code}"),
            (None, Some(signal)) => format!("signal {signal}"),
            (None, None) => "an unknown status".into(),
        }
    }
}

/// A `Command` for `spec`: its program, folder and environment, no arguments.
pub fn base_command(spec: &LaunchSpec) -> Command {
    let mut command = Command::new(&spec.program);
    command.current_dir(&spec.cwd);
    for name in &spec.env_unset {
        command.env_remove(name);
    }
    for (name, value) in &spec.env_set {
        command.env(name, value);
    }
    command
}

/// SIGINT and SIGQUIT ignored in this process until dropped. Also held by a
/// challenge window while its start or submit runs (`new_window::run_step`).
pub(crate) struct TerminalKeysGoToTheClient {
    previous: Vec<(libc::c_int, libc::sighandler_t)>,
}

impl TerminalKeysGoToTheClient {
    pub(crate) fn hold() -> Self {
        let previous = [libc::SIGINT, libc::SIGQUIT]
            .into_iter()
            // SAFETY: setting a disposition to SIG_IGN has no preconditions.
            .map(|signal| (signal, unsafe { libc::signal(signal, libc::SIG_IGN) }))
            .collect();
        TerminalKeysGoToTheClient { previous }
    }
}

impl Drop for TerminalKeysGoToTheClient {
    fn drop(&mut self) {
        for (signal, handler) in &self.previous {
            // SAFETY: restores the disposition this guard replaced.
            unsafe { libc::signal(*signal, *handler) };
        }
    }
}

/// Run the client in this terminal and wait for it. Stdin and stderr are
/// inherited; stdout too, unless `stdout_to_stderr` (for `--json`).
pub fn run_interactive(spec: &LaunchSpec, stdout_to_stderr: bool) -> Result<SessionExit> {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    let mut command = base_command(spec);
    command
        .args(&spec.args)
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit());
    if stdout_to_stderr {
        command.stdout(Stdio::from(std::io::stderr()));
    } else {
        command.stdout(Stdio::inherit());
    }
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGQUIT, libc::SIG_DFL);
            Ok(())
        });
    }
    let _keys = TerminalKeysGoToTheClient::hold();
    let mut child = command.spawn().map_err(|error| {
        Error::new(format!(
            "could not start {}: {error}. Is it installed and on PATH?",
            spec.program
        ))
    })?;
    let status = child.wait()?;
    Ok(SessionExit {
        code: status.code(),
        signal: status.signal(),
    })
}

/// What the interactive start needs beyond the plan.
pub struct SessionRun<'a> {
    pub client: &'a dyn ChallengeClient,
    pub plan: &'a ExclusionPlan,
    pub input: &'a PlanInput<'a>,
    pub layout: &'a Layout,
    pub challenge_id: &'a str,
    pub title: &'a str,
    /// The approved copies, already as printed by `--print`.
    pub approved: Vec<Value>,
    pub excluded: &'a [Excluded],
    pub notes: Vec<&'static str>,
    /// Practice: no readings, the shorter window.
    pub shape: RunShape,
    /// A practice challenge kept whole by `--full`: the submit command the
    /// owner is told to run carries `--full` too, or it would skip the
    /// questions and the readings this run took.
    pub submit_full: bool,
    pub now: fn() -> String,
}

fn say(out: Out, line: impl std::fmt::Display) {
    // Under --json, stdout is the one result; the person watching the
    // terminal still reads what happens on stderr.
    if out.json {
        eprintln!("{line}");
    } else {
        println!("{line}");
    }
}

fn print_verification(out: Out, product: &str, verification: &Verification) {
    for line in &verification.proven {
        say(out, format!("Checked: {line}."));
    }
    if !verification.manual.is_empty() {
        say(
            out,
            format!("Before you send anything, check {product} yourself:"),
        );
        for line in &verification.manual {
            say(out, format!("- {line}"));
        }
    }
}

/// A practice run's one check, in place of `verification.manual`. OpenCode
/// keeps its own: the owner starts its work, so its check comes first.
fn practice_checks(client: Client, verification: &Verification) -> Vec<String> {
    match client {
        Client::Claude => vec![verify::claude_practice_check()],
        Client::Codex => vec![verify::codex_practice_check()],
        Client::Opencode => verification.manual.clone(),
    }
}

/// Remove the `meter/` an earlier full run left in the folder, so its
/// readings are never taken for a practice run's. Only Daycare's two
/// readings go, then the folder if nothing else is in it. A link or a file
/// in `meter/`'s place is removed itself, never followed.
///
/// Every step works inside a directory already opened without following a
/// link, never through a path: a process still running in the folder cannot
/// swap `meter/` for a link between a check and a removal, and so cannot
/// point a removal outside the folder. A failure names the folder.
pub fn remove_stale_meter(folder: &Path) -> Result<()> {
    remove_meter_in(folder).map_err(|error| {
        Error::new(format!(
            "could not remove the usage readings an earlier run left in {}: {error}",
            folder.join(meter::METER_DIR).display()
        ))
    })
}

fn remove_meter_in(folder: &Path) -> std::io::Result<()> {
    use std::io::ErrorKind::NotFound;
    let folder_fd = at::open_dir(None, &at::c_name(folder.as_os_str())?)?;
    let meter_name = at::c_name(meter::METER_DIR.as_ref())?;
    let meter_fd = match at::open_dir(Some(&folder_fd), &meter_name) {
        Ok(fd) => fd,
        Err(error) if error.kind() == NotFound => return Ok(()),
        // A link or a file in meter/'s place: it goes, never what it names.
        Err(error) if at::not_a_directory(&error) => {
            return match at::unlink(&folder_fd, &meter_name, false) {
                Err(error) if error.kind() != NotFound => Err(error),
                _ => Ok(()),
            };
        }
        Err(error) => return Err(error),
    };
    for reading in [meter::START_FILE, meter::END_FILE] {
        let name = Path::new(reading).file_name().unwrap_or_default();
        let name = at::c_name(name)?;
        match at::unlink(&meter_fd, &name, false) {
            Ok(()) => {}
            Err(error) if error.kind() == NotFound => {}
            // A directory by that name is not a reading: it stays.
            Err(_) if at::open_dir(Some(&meter_fd), &name).is_ok() => {}
            Err(error) => return Err(error),
        }
    }
    drop(meter_fd);
    // Anything else in it is not Daycare's: the folder stays with it. This
    // removes only an empty directory, never through a link.
    let _ = at::unlink(&folder_fd, &meter_name, true);
    Ok(())
}

/// The calls `remove_stale_meter` makes relative to an open directory.
mod at {
    use std::ffi::{CStr, CString, OsStr};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    pub fn c_name(name: &OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
    }

    /// Open a directory (relative to `at`, if given), never through a link
    /// in its last part.
    pub fn open_dir(at: Option<&OwnedFd>, name: &CStr) -> io::Result<OwnedFd> {
        let dir = at.map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd);
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `name` is NUL-terminated, and `dir` is open or AT_FDCWD.
        let fd = unsafe { libc::openat(dir, name.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` was opened just now, and nothing else owns it.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// `open_dir` found a link, or something that is not a directory.
    pub fn not_a_directory(error: &io::Error) -> bool {
        matches!(error.raw_os_error(), Some(libc::ENOTDIR | libc::ELOOP))
    }

    /// Remove `name` inside `dir`: a file or a link itself, never what a link
    /// names, or with `directory` an empty directory.
    pub fn unlink(dir: &OwnedFd, name: &CStr, directory: bool) -> io::Result<()> {
        let flags = if directory { libc::AT_REMOVEDIR } else { 0 };
        // SAFETY: `name` is NUL-terminated, and `dir` is open.
        if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn reading_summary(reading: &Reading) -> String {
    match &reading.outcome {
        Ok(snapshot) => format!("{}% of the weekly allowance used", snapshot.used_percentage),
        Err(error) => format!("no reading ({error})"),
    }
}

/// `challenge start <id>` without `--print`.
pub fn run_session(run: SessionRun<'_>, out: Out) -> Result<()> {
    let SessionRun {
        client,
        plan,
        input,
        layout,
        challenge_id,
        title,
        approved,
        excluded,
        notes,
        shape,
        submit_full,
        now,
    } = run;
    let folder = input.folder;
    let product = client.product_name();

    // A refusal here launches nothing; the folder stays for a retry.
    let verification = client.verify(plan, input)?;

    // The checks this run asks for, on screen and under --json alike: a
    // practice run's one (optional for Claude Code and Codex), or every one.
    let manual = match shape {
        RunShape::Practice => practice_checks(client.client(), &verification),
        RunShape::Full => verification.manual.clone(),
    };

    say(out, format!("Set up {title} in {}.", folder.display()));
    if shape.is_practice() {
        for note in &notes {
            say(out, format!("- {note}"));
        }
        for check in &manual {
            say(out, format!("- {check}"));
        }
    } else {
        say(
            out,
            format!(
                "{} approved item(s) brought in; {} left out.",
                approved.len(),
                excluded.len()
            ),
        );
        print_verification(out, product, &verification);
        for note in &notes {
            say(out, format!("- {note}"));
        }
    }

    let context = MeterContext {
        client: client.client(),
        challenge_id,
        entry_id: input.entry_id,
    };
    // A practice run takes no reading.
    let start = match shape {
        RunShape::Practice => None,
        RunShape::Full => {
            say(out, "Reading your weekly usage before the session...");
            let start = meter::take(client, layout, now);
            let start_file = meter::write_start(
                folder,
                &meter::reading_json("start", &start, &context, None),
            )?;
            say(
                out,
                format!(
                    "Usage reading before the session: {}. It is a reading, not a limit.",
                    reading_summary(&start)
                ),
            );
            Some((start, start_file))
        }
    };
    // SAFETY: isatty has no preconditions.
    if unsafe { libc::isatty(0) } != 1 {
        say(
            out,
            format!(
                "This is not a terminal, so {product} may not start as an interactive session. \
                 Run `challenge start` in your own terminal, or use --print and run the command \
                 yourself."
            ),
        );
    }
    let in_window = std::env::var_os(crate::new_window::WINDOW_ENV).is_some();
    for line in what_happens_now(
        client.client(),
        product,
        challenge_id,
        in_window,
        shape,
        submit_full,
    ) {
        say(out, line);
    }
    say(out, format!("Starting {product} in {}.", folder.display()));
    say(out, "");

    let exit = client.interactive(plan, out.json);
    let session = match &exit {
        Ok(exit) => exit.to_json(),
        Err(error) => json!({ "started": false, "error": error.message() }),
    };
    say(out, "");
    let readings = match start {
        None => None,
        Some((start, start_file)) => {
            say(out, "Reading your weekly usage after the session...");
            let end = meter::take(client, layout, now);
            let end_file = meter::write_end(
                folder,
                &meter::reading_json("end", &end, &context, Some(session.clone())),
            )?;
            Some((start, start_file, end, end_file))
        }
    };
    let exit = exit?;

    let mut result = json!({
        "ok": true,
        "challenge_id": challenge_id,
        "entry_id": input.entry_id,
        "client": client.client(),
        "folder": folder,
        "launch": plan.launch.to_json(),
        "settings_file": plan.settings_file,
        "mcp_config_file": plan.mcp_config_file,
        "codex_home": plan.codex_home,
        "verification": {
            "proven": verification.proven,
            "manual": manual,
        },
        "session": session,
        "meter": readings.as_ref().map(|(start, start_file, end, end_file)| json!({
            "start_file": start_file,
            "end_file": end_file,
            "start": meter::reading_json("start", start, &context, None),
            "end": meter::reading_json("end", end, &context, None),
        })),
        "approved": approved,
        "excluded": excluded.iter().map(|excluded| json!({
            "id": excluded.id, "how": excluded.how,
        })).collect::<Vec<_>>(),
        "notes": notes,
    });
    if shape.is_practice() {
        result["practice"] = json!(true);
    }
    out.emit(result, || {
        println!("{product} ended with {}.", exit.describe());
        if let Some((_, _, end, _)) = &readings {
            println!("Usage reading after the session: {}.", reading_summary(end));
            println!(
                "Both readings are in {}.",
                folder.join(meter::METER_DIR).display()
            );
        }
        println!(
            "Put what you want to submit in {}. Only output/ is ever uploaded, and only \
             after you type yes.",
            folder.join("output").display()
        );
    });
    Ok(())
}

/// What to answer when Claude Code asks whether to trust the challenge folder.
/// Its own prompt highlights "No, exit", and that answer ends the session
/// before the work starts. Used by this banner and by `quickstart`'s window
/// steps. The site prints the same sentence, byte for byte
/// (`CLAUDE_TRUST_STEP` in the platform's `src/app/daycare/agentSetup.ts`);
/// change both together.
pub const CLAUDE_TRUST_STEP: &str = "If Claude Code asks whether you trust this folder, choose \
     \"Yes, I trust this folder\" (the highlighted \"No, exit\" ends the session).";

/// The three steps, said just before the agent starts. Claude Code and Codex
/// start on the brief by themselves (`exclusion::OPENING_MESSAGE`); OpenCode
/// is told to. Because they start by themselves, their checks (printed above
/// these steps) come before `/exit`, and a check that fails means no yes. In
/// a practice run that check is optional, so step 2 does not ask for it;
/// step 3 still says a failed one means no yes. In a challenge window
/// `challenge submit` follows in the same window; run anywhere else, the
/// owner runs it, so step 3 says how: with `--full` when `submit_full` (a
/// practice challenge kept whole by `--full`), or submit would skip the
/// questions and the readings. Claude Code's step 1 says which answer to its
/// trust question keeps the session going (`CLAUDE_TRUST_STEP`); Codex keeps
/// the general sentence.
pub fn what_happens_now(
    client: Client,
    product: &str,
    challenge_id: &str,
    in_window: bool,
    shape: RunShape,
    submit_full: bool,
) -> Vec<String> {
    let done = match shape {
        RunShape::Full => "  2. When it says it is done, make the checks above, then type /exit.",
        RunShape::Practice => "  2. When it says it is done, type /exit.",
    };
    let (first, second) = match client {
        Client::Claude => (
            format!(
                "  1. {product} starts below and begins the challenge by itself. \
                 {CLAUDE_TRUST_STEP} If it asks to run a command, answer it."
            ),
            done,
        ),
        Client::Codex => (
            format!(
                "  1. {product} starts below and begins the challenge by itself. If it asks to \
                 trust this folder or to run a command, answer it."
            ),
            done,
        ),
        Client::Opencode => (
            "  1. OpenCode starts below. Tell it: Read BRIEF.md and do the challenge.".to_string(),
            "  2. When it says it is done, type /exit.",
        ),
    };
    let last = if in_window {
        "  3. This window then lists the files it would send. Type yes to send them, unless a \
         check above showed something you did not approve."
            .to_string()
    } else {
        format!(
            "  3. Then run {} challenge submit {challenge_id}{}: it lists the files it would \
             send. Type yes to send them, unless a check above showed something you did not \
             approve.",
            crate::hints::runner(),
            if submit_full { " --full" } else { "" }
        )
    };
    vec![
        String::new(),
        "What happens now:".to_string(),
        first,
        second.to_string(),
        last,
        "Nothing is uploaded before step 3. To stop early, type /exit.".to_string(),
        String::new(),
    ]
}

/// Notes for a practice run's window, in place of `notes`. What is uploaded
/// and when, and that a program running as the owner can still read what
/// they can. Nothing about an account of the work: a practice run asks for
/// none. OpenCode keeps its own two notes, which the general one does not
/// cover: it has no sandbox, and it runs on the owner's own key.
pub fn practice_notes(client: Client) -> Vec<&'static str> {
    let mut notes = vec![
        "Only output/ is ever uploaded, and only after you type yes.",
        "A program running as you can still read what you can read.",
    ];
    if client == Client::Opencode {
        notes.extend([
            "OpenCode has no sandbox: its shell commands run as you, under your own OpenCode \
             permissions.",
            "OpenCode runs on your own provider API key. Daycare checks only which kind of login \
             it is, and never stores or sends the key.",
        ]);
    }
    notes
}

/// Notes for the interactive launch, in place of `--print`'s.
pub fn notes(client: Client) -> Vec<&'static str> {
    let mut notes = vec![
        "Only output/ is ever uploaded, and only after you type yes.",
        "A program running as you can still read what you can read. Your account of how the \
         work was done is self-reported.",
    ];
    match client {
        Client::Claude => notes.push("Deny rules bind Claude's file tools, not shell commands."),
        Client::Codex => {
            notes.push("Codex's workspace-write sandbox limits writes to this folder, not reads.")
        }
        Client::Opencode => notes.extend([
            "OpenCode has no sandbox: its shell commands run as you, under your own OpenCode \
             permissions.",
            "OpenCode runs on your own provider API key. Daycare checks only which kind of login \
             it is, and never stores or sends the key.",
        ]),
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    #[test]
    fn the_banner_says_what_happens_for_each_client() {
        let window = what_happens_now(
            Client::Claude,
            "Claude Code",
            "c-1",
            true,
            RunShape::Full,
            false,
        );
        assert_eq!(
            window,
            [
                "",
                "What happens now:",
                "  1. Claude Code starts below and begins the challenge by itself. If Claude \
                 Code asks whether you trust this folder, choose \"Yes, I trust this folder\" \
                 (the highlighted \"No, exit\" ends the session). If it asks to run a command, \
                 answer it.",
                "  2. When it says it is done, make the checks above, then type /exit.",
                "  3. This window then lists the files it would send. Type yes to send them, \
                 unless a check above showed something you did not approve.",
                "Nothing is uploaded before step 3. To stop early, type /exit.",
                "",
            ]
        );
        // Codex's own trust question is not Claude Code's: it keeps the
        // general sentence.
        let codex = what_happens_now(Client::Codex, "Codex", "c-1", true, RunShape::Full, false);
        assert_eq!(
            codex[2],
            "  1. Codex starts below and begins the challenge by itself. If it asks to trust \
             this folder or to run a command, answer it."
        );
        assert!(!codex
            .iter()
            .any(|line| line.contains("Yes, I trust this folder")));
        assert_eq!(codex[3], window[3]);
        let opencode = what_happens_now(
            Client::Opencode,
            "OpenCode",
            "c-1",
            true,
            RunShape::Full,
            false,
        );
        assert_eq!(
            opencode[2],
            "  1. OpenCode starts below. Tell it: Read BRIEF.md and do the challenge."
        );
        // OpenCode's own check is made before the owner starts the work.
        assert_eq!(opencode[3], "  2. When it says it is done, type /exit.");
        // Run by hand, nothing submits after it: step 3 names the command.
        let by_hand = what_happens_now(
            Client::Claude,
            "Claude Code",
            "c-1",
            false,
            RunShape::Full,
            false,
        );
        assert_eq!(
            by_hand[4],
            format!(
                "  3. Then run {} challenge submit c-1: it lists the files it would send. Type \
                 yes to send them, unless a check above showed something you did not approve.",
                crate::hints::runner()
            )
        );
    }

    /// The trust sentence, as one literal. The site prints the same bytes
    /// (`CLAUDE_TRUST_STEP` in the platform's `src/app/daycare/agentSetup.ts`,
    /// pinned by its own test there); nothing can compare across the two
    /// repos, so each holds the literal. Straight quotes, so both match.
    #[test]
    fn the_claude_trust_step_is_the_sentence_the_site_prints() {
        assert_eq!(
            CLAUDE_TRUST_STEP,
            r#"If Claude Code asks whether you trust this folder, choose "Yes, I trust this folder" (the highlighted "No, exit" ends the session)."#
        );
        assert!(CLAUDE_TRUST_STEP.is_ascii());
    }

    /// Claude Code and Codex start on the brief by themselves, so no check
    /// may ask for something "before you start the work": each is made
    /// before /exit, and a failed one means the files are not sent.
    #[test]
    fn the_seal_checks_come_before_sending_not_before_working() {
        let claude = crate::challenge::verify::claude_manual_checks();
        assert_eq!(
            claude,
            [
                "Before you type /exit, run /status and /memory in Claude Code. The only \
                 CLAUDE.md listed should be this folder's, written by Daycare, and no memory \
                 file you did not approve should be listed.",
                "Run /mcp there too. Only the MCP servers you approved should be there.",
                "If anything else is listed, do not send: do not type yes when you are asked to \
                 send the files.",
            ]
        );
        let codex = crate::challenge::verify::codex_manual_checks();
        assert_eq!(
            codex,
            [
                "Before you type /exit, run /mcp in Codex. Only the MCP servers you approved \
              should be there; if anything else is, do not type yes when you are asked to send \
              the files."
            ]
        );
        for line in claude.iter().chain(&codex) {
            for stale in ["before you start", "Ctrl-D", "once Codex starts", "quit"] {
                assert!(!line.contains(stale), "{stale:?} in {line}");
            }
        }
    }

    /// A practice run's steps: step 2 asks for no check, step 3 still says a
    /// failed one means no yes, and the rest is the full run's, word for word.
    #[test]
    fn the_practice_banner_drops_only_the_required_checks_from_step_two() {
        for (client, product) in [(Client::Claude, "Claude Code"), (Client::Codex, "Codex")] {
            for in_window in [true, false] {
                let full =
                    what_happens_now(client, product, "p-1", in_window, RunShape::Full, false);
                let practice =
                    what_happens_now(client, product, "p-1", in_window, RunShape::Practice, false);
                assert_eq!(practice[3], "  2. When it says it is done, type /exit.");
                for at in [0, 1, 2, 4, 5, 6] {
                    assert_eq!(practice[at], full[at], "{product} line {at}");
                }
                assert!(practice[4].contains(
                    "unless a check above showed something you did not \
                     approve"
                ));
            }
        }
        // OpenCode's steps were already the short ones.
        assert_eq!(
            what_happens_now(
                Client::Opencode,
                "OpenCode",
                "p-1",
                true,
                RunShape::Practice,
                false
            ),
            what_happens_now(
                Client::Opencode,
                "OpenCode",
                "p-1",
                true,
                RunShape::Full,
                false
            )
        );
    }

    /// A practice challenge kept whole by `--full`, run by hand: step 3's
    /// submit carries `--full`, or it would skip the questions and the
    /// readings. Nothing else names it: not a plain practice run, not the
    /// window (its own submit already carries it), not any other challenge.
    #[test]
    fn step_three_by_hand_carries_full_only_for_a_practice_run_kept_whole() {
        let runner = crate::hints::runner();
        for (client, product) in [
            (Client::Claude, "Claude Code"),
            (Client::Codex, "Codex"),
            (Client::Opencode, "OpenCode"),
        ] {
            let kept = what_happens_now(client, product, "p-1", false, RunShape::Full, true);
            assert_eq!(
                kept[4],
                format!(
                    "  3. Then run {runner} challenge submit p-1 --full: it lists the files it \
                     would send. Type yes to send them, unless a check above showed something \
                     you did not approve."
                ),
                "{product}"
            );
            // The rest is the full run's, word for word.
            let full = what_happens_now(client, product, "p-1", false, RunShape::Full, false);
            for at in [0, 1, 2, 3, 5, 6] {
                assert_eq!(kept[at], full[at], "{product} line {at}");
            }
            for lines in [
                full,
                what_happens_now(client, product, "p-1", false, RunShape::Practice, false),
                what_happens_now(client, product, "p-1", true, RunShape::Full, true),
            ] {
                assert!(
                    lines.iter().all(|line| !line.contains("--full")),
                    "{lines:?}"
                );
            }
        }
    }

    /// The practice window, before the steps, for each client.
    #[test]
    fn the_practice_window_says_where_what_goes_the_caveat_and_one_optional_check() {
        let none = Verification::default();
        let lines = |client: Client, verification: &Verification| -> Vec<String> {
            practice_notes(client)
                .into_iter()
                .map(str::to_string)
                .chain(practice_checks(client, verification))
                .collect()
        };
        assert_eq!(
            lines(Client::Claude, &none),
            [
                "Only output/ is ever uploaded, and only after you type yes.",
                "A program running as you can still read what you can read.",
                "Optional: before you type /exit, run /status, /memory and /mcp in Claude Code \
                 to see what this session loaded. If it lists anything you did not approve, do \
                 not type yes.",
            ]
        );
        assert_eq!(
            lines(Client::Codex, &none)[2],
            "Optional: before you type /exit, run /mcp in Codex to see which MCP servers this \
             session loaded. If it lists one you did not approve, do not type yes."
        );
        let opencode = Verification {
            proven: vec!["proven".into()],
            manual: crate::challenge::opencode::manual_checks(),
        };
        let opencode_lines = lines(Client::Opencode, &opencode);
        assert_eq!(opencode_lines.len(), 5, "{opencode_lines:?}");
        assert!(opencode_lines[2].starts_with("OpenCode has no sandbox"));
        assert!(opencode_lines[3].starts_with("OpenCode runs on your own provider API key"));
        assert_eq!(opencode_lines[4], opencode.manual[0]);
        // A practice run asks for no account of the work, so no note says
        // one is self-reported; the full run's caveat still does.
        for client in [Client::Claude, Client::Codex, Client::Opencode] {
            assert!(practice_notes(client)
                .iter()
                .all(|note| !note.contains("self-reported")));
        }
        assert!(notes(Client::Claude)[1].ends_with(
            "Your account of how the work was done is \
             self-reported."
        ));
    }

    /// The optional checks keep the seal check's point and moment: before
    /// /exit, and a bad answer means no yes.
    #[test]
    fn the_practice_checks_still_come_before_sending() {
        for line in [
            crate::challenge::verify::claude_practice_check(),
            crate::challenge::verify::codex_practice_check(),
        ] {
            assert!(
                line.starts_with("Optional: before you type /exit, run /"),
                "{line}"
            );
            assert!(line.ends_with("do not type yes."), "{line}");
            for stale in ["before you start", "Ctrl-D", "quit"] {
                assert!(!line.contains(stale), "{stale:?} in {line}");
            }
        }
    }

    #[test]
    fn a_stale_meter_folder_is_removed_and_nothing_else_is_touched() {
        let base = crate::testdir::unique_dir("daycare-stale-meter");
        let folder = base.join("p-1");
        std::fs::create_dir_all(folder.join("meter")).unwrap();
        std::fs::write(folder.join("meter/start.json"), "{}").unwrap();
        std::fs::write(folder.join("meter/end.json"), "{}").unwrap();
        remove_stale_meter(&folder).unwrap();
        assert!(!folder.join("meter").exists());
        // Nothing there: nothing to do.
        remove_stale_meter(&folder).unwrap();

        // A file that is not Daycare's keeps the folder, and itself.
        std::fs::create_dir_all(folder.join("meter")).unwrap();
        std::fs::write(folder.join("meter/start.json"), "{}").unwrap();
        std::fs::write(folder.join("meter/notes.txt"), "mine").unwrap();
        remove_stale_meter(&folder).unwrap();
        assert!(!folder.join("meter/start.json").exists());
        assert_eq!(
            std::fs::read_to_string(folder.join("meter/notes.txt")).unwrap(),
            "mine"
        );
        std::fs::remove_dir_all(folder.join("meter")).unwrap();

        // A link in meter/'s place, or in a reading's, goes; its target stays.
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("start.json"), "kept").unwrap();
        std::os::unix::fs::symlink(&outside, folder.join("meter")).unwrap();
        remove_stale_meter(&folder).unwrap();
        assert!(std::fs::symlink_metadata(folder.join("meter")).is_err());
        std::fs::create_dir_all(folder.join("meter")).unwrap();
        std::os::unix::fs::symlink(outside.join("start.json"), folder.join("meter/start.json"))
            .unwrap();
        remove_stale_meter(&folder).unwrap();
        assert!(!folder.join("meter").exists());
        assert_eq!(
            std::fs::read_to_string(outside.join("start.json")).unwrap(),
            "kept"
        );

        // A plain file in meter/'s place goes too.
        std::fs::write(folder.join("meter"), "not a folder").unwrap();
        remove_stale_meter(&folder).unwrap();
        assert!(std::fs::symlink_metadata(folder.join("meter")).is_err());

        // A directory named like a reading is not one: it stays, and so does
        // meter/ around it.
        std::fs::create_dir_all(folder.join("meter/start.json")).unwrap();
        std::fs::write(folder.join("meter/end.json"), "{}").unwrap();
        remove_stale_meter(&folder).unwrap();
        assert!(folder.join("meter/start.json").is_dir());
        assert!(!folder.join("meter/end.json").exists());
        std::fs::remove_dir_all(folder.join("meter")).unwrap();
        std::fs::remove_dir_all(base).ok();
    }

    /// A reading that cannot be removed stops the start with the folder
    /// named, not a bare OS error.
    #[test]
    fn a_stale_meter_that_cannot_be_removed_says_where() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return; // root removes it anyway
        }
        let base = crate::testdir::unique_dir("daycare-stale-meter-locked");
        let folder = base.join("p-1");
        std::fs::create_dir_all(folder.join("meter")).unwrap();
        std::fs::write(folder.join("meter/start.json"), "{}").unwrap();
        let locked = std::fs::Permissions::from_mode(0o500);
        std::fs::set_permissions(folder.join("meter"), locked).unwrap();
        let error = remove_stale_meter(&folder).unwrap_err();
        let open = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(folder.join("meter"), open).unwrap();
        assert!(
            error.message().starts_with(&format!(
                "could not remove the usage readings an earlier run left in {}: ",
                folder.join("meter").display()
            )),
            "{error}"
        );
        assert!(folder.join("meter/start.json").is_file());
        std::fs::remove_dir_all(base).ok();
    }

    #[test]
    fn the_child_gets_exactly_the_launch_environment_and_folder() {
        let base = crate::testdir::unique_dir("daycare-interactive");
        std::fs::create_dir_all(&base).unwrap();
        let script = base.join("client.sh");
        crate::testdir::write_executable(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {argv}\nenv > {env}\npwd > {cwd}\nexit 3\n",
                argv = base.join("argv").display(),
                env = base.join("env").display(),
                cwd = base.join("cwd").display(),
            ),
        );
        std::env::set_var("DAYCARE_LAUNCH_TEST_SECRET", "kept-out");
        let spec = LaunchSpec {
            program: script.to_string_lossy().into_owned(),
            args: vec!["--settings".into(), "a b".into()],
            cwd: base.clone(),
            env_set: BTreeMap::from([("DAYCARE_CHALLENGE_SESSION".to_string(), "e1".to_string())]),
            env_unset: vec!["DAYCARE_LAUNCH_TEST_SECRET".into()],
        };
        let exit = run_interactive(&spec, true).unwrap();
        assert_eq!(
            exit,
            SessionExit {
                code: Some(3),
                signal: None
            }
        );
        assert_eq!(
            std::fs::read_to_string(base.join("argv")).unwrap(),
            "--settings\na b\n"
        );
        let env = std::fs::read_to_string(base.join("env")).unwrap();
        assert!(env.contains("DAYCARE_CHALLENGE_SESSION=e1"), "{env}");
        assert!(!env.contains("kept-out"), "{env}");
        assert_eq!(
            PathBuf::from(std::fs::read_to_string(base.join("cwd")).unwrap().trim()),
            std::fs::canonicalize(&base).unwrap()
        );
        // A program that is not there is an error, not a silent pass.
        let missing = LaunchSpec {
            program: base.join("nope").to_string_lossy().into_owned(),
            ..spec
        };
        assert!(run_interactive(&missing, true).is_err());
        std::fs::remove_dir_all(base).ok();
    }
}
