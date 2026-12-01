//! Open a new terminal window that runs one runner command, and what that
//! command does there.
//!
//! `challenge start` has to run in a real terminal: it starts the person's
//! own agent interactively and waits for it, and `challenge submit` asks for a
//! typed yes. When the setup is driven by the person's agent (the setup prompt
//! from the site), that agent's shell tool is not a terminal, so the most it
//! could do before was print a command for the person to copy. This opens the
//! window for them instead, with the start already typed and running.
//!
//! Nothing here widens what runs: the window runs this same binary as
//! `challenge window`, which runs the same `challenge start` and `challenge
//! submit` the person could have typed, and every typed-yes gate stays in
//! that window, in front of the person.
//!
//! The window's steps live in the runner ([`challenge_steps`]), not in a shell
//! script handed to the terminal. Terminal.app types what it is given into
//! the new window's line, and macOS cuts that line at 1,024 bytes (MAX_CANON)
//! before the shell reads it: a script that grew past that was cut mid-quote,
//! and the shell sat waiting for the closing quote with nothing started. The
//! typed line is now one short command ([`command_line`]).
//!
//! macOS uses Terminal.app through `osascript`. Linux desktops try the usual
//! terminal launchers, and only when a display is present. WSL and headless
//! machines return `Ok(None)`, and the caller prints the line to paste.

use crate::paths::shell_quote;
use crate::{Error, Result};
use std::io::Write;
use std::process::{Command, Stdio};

/// Which launcher opened the window.
pub type Launcher = &'static str;

/// The longest line Terminal is asked to type. macOS keeps at most 1,024
/// bytes of a line the shell has not read yet (MAX_CANON), newline included;
/// past that the text is cut, quotes and all. A longer line (only a very long
/// home folder, model or identity name could make one) is printed to paste
/// instead, where the shell reads it as it comes.
pub const TYPED_LINE_LIMIT: usize = 1000;

/// Open a terminal window running `argv` (the program, then its arguments).
/// `Ok(None)` means no graphical terminal is available here; the caller
/// should print [`command_line`] for the person to paste.
pub fn open(argv: &[String]) -> Result<Option<Launcher>> {
    if std::env::var_os("DAYCARE_NO_NEW_WINDOW").is_some() {
        return Ok(None);
    }
    match std::env::consts::OS {
        "macos" => open_macos(&command_line(argv)).map(Some),
        "linux" => Ok(open_linux(argv)),
        _ => Ok(None),
    }
}

fn open_macos(line: &str) -> Result<Launcher> {
    if line.len() > TYPED_LINE_LIMIT {
        return Err(Error::new(format!(
            "The command is {} bytes, longer than Terminal can type into a new window ({} \
             bytes), so no window was opened.",
            line.len(),
            TYPED_LINE_LIMIT
        )));
    }
    let status = Command::new("osascript")
        .args(applescript_args(line))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| Error::new(format!("could not run osascript: {error}")))?;
    if status.status.success() {
        Ok("Terminal")
    } else {
        let stderr = String::from_utf8_lossy(&status.stderr);
        let excerpt: String = stderr.chars().take(200).collect();
        Err(Error::new(format!(
            "Terminal did not open a window ({}): {excerpt}",
            status.status
        )))
    }
}

/// The `osascript` arguments that open one Terminal window and type `line`
/// into it. Terminal's `do script` hands the text to the person's login
/// shell, so `line` must read the same to any of them: [`command_line`]
/// quotes every word that could split or expand.
pub fn applescript_args(line: &str) -> Vec<String> {
    vec![
        "-e".into(),
        "tell application \"Terminal\" to activate".into(),
        "-e".into(),
        format!(
            "tell application \"Terminal\" to do script \"{}\"",
            applescript_escape(line)
        ),
    ]
}

/// Escape text for an AppleScript double-quoted string literal.
pub fn applescript_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            _ => out.push(c),
        }
    }
    out
}

fn open_linux(argv: &[String]) -> Option<Launcher> {
    if crate::wsl::detect().is_some() {
        // A Windows-side window would start outside this distro's PATH and
        // login; printing the command is the honest answer until it is tested.
        return None;
    }
    let has_display =
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some();
    if !has_display {
        return None;
    }
    for (launcher, args) in linux_candidates(argv) {
        let spawned = Command::new(launcher)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if spawned.is_ok() {
            return Some(launcher);
        }
    }
    None
}

/// Terminal launchers to try on a Linux desktop, in order, with the arguments
/// that make each one run `argv` directly (no shell in between).
pub fn linux_candidates(argv: &[String]) -> Vec<(Launcher, Vec<String>)> {
    let with = |prefix: &[&str]| -> Vec<String> {
        prefix
            .iter()
            .map(|s| s.to_string())
            .chain(argv.iter().cloned())
            .collect()
    };
    vec![
        ("x-terminal-emulator", with(&["-e"])),
        ("gnome-terminal", with(&["--"])),
        ("konsole", with(&["-e"])),
        ("xfce4-terminal", with(&["-x"])),
        ("kitty", with(&[])),
        ("alacritty", with(&["-e"])),
        ("xterm", with(&["-e"])),
    ]
}

/// A command as it is typed into the new window, or pasted when none opens:
/// every word quoted. A bare word is not safe even when it is plain text:
/// zsh with `correct_all` (Oh My Zsh's `ENABLE_CORRECTION`) offers to turn
/// `claude` into `.claude` in a home folder that holds one, and a yes makes
/// the runner refuse `--agent .claude`. zsh never corrects a quoted word.
pub fn command_line(argv: &[String]) -> String {
    argv.iter()
        .map(|word| shell_quote(word))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Set for the `challenge start` a challenge window runs, so its banner can
/// say that this same window lists the files next. A `DAYCARE_` name, so the
/// agent's session never inherits it.
pub const WINDOW_ENV: &str = "DAYCARE_CHALLENGE_WINDOW";

/// What a challenge window does: start the challenge, and when the agent
/// session ends cleanly, go straight to `challenge submit`, which shows every
/// file and waits for the person's typed yes. If either step fails, the
/// window says what to run next instead of leaving the person at a prompt.
/// A failed submit names only the submit command: a new `challenge start`
/// would open a new attempt and leave the finished work behind.
///
/// `run` runs one command in this terminal and says whether it exited 0;
/// its second argument is whether that command gets [`WINDOW_ENV`] (the
/// start does, the submit does not). What the window says goes to `say`.
/// Returns whether both steps finished; the caller then does what
/// [`after_steps`] says.
pub fn challenge_steps(
    start: &[String],
    submit: &[String],
    say: &mut dyn Write,
    run: &mut dyn FnMut(&[String], bool) -> bool,
) -> std::io::Result<bool> {
    let mut finished = false;
    if run(start, true) {
        let sent = run(submit, false);
        writeln!(say)?;
        if sent {
            finished = true;
            writeln!(say, "You can close this window.")?;
        } else {
            writeln!(
                say,
                "That did not finish. Read the message above, then send the files with:"
            )?;
            writeln!(say, "  {}", display_join(submit))?;
        }
    } else {
        writeln!(say)?;
        writeln!(
            say,
            "That did not finish. Read the message above, then run this again:"
        )?;
        writeln!(say, "  {}", display_join(start))?;
        writeln!(say, "If your agent already finished, send its files with:")?;
        writeln!(say, "  {}", display_join(submit))?;
    }
    say.flush()?;
    Ok(finished)
}

/// What a challenge window does once its steps are over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterSteps {
    /// Become the person's shell ([`exec_shell`]), so the window stays open
    /// on a prompt and they can read what happened.
    Shell,
    /// Exit with this status, and start no shell.
    Exit(i32),
}

/// A shell only when a person is at this terminal. Without a terminal on
/// stdin (an agent's shell tool running the pasted line, a pipe), a shell
/// would wait on that input for good, or end at once and read as success,
/// so the exit status says how it went instead: 0 when both steps
/// finished, 1 when either did not.
pub fn after_steps(finished: bool, stdin_is_terminal: bool) -> AfterSteps {
    match (stdin_is_terminal, finished) {
        (true, _) => AfterSteps::Shell,
        (false, true) => AfterSteps::Exit(0),
        (false, false) => AfterSteps::Exit(1),
    }
}

/// Whether stdin is a terminal.
pub fn stdin_is_terminal() -> bool {
    // SAFETY: isatty has no preconditions.
    unsafe { libc::isatty(0) == 1 }
}

/// Run one window step in this terminal and wait for it: `argv[0]` with the
/// rest as its arguments, on this terminal's stdin, stdout and stderr.
/// `marker` sets [`WINDOW_ENV`] for it; otherwise it is removed. Ctrl-C and
/// Ctrl-\ belong to the step (and the agent it starts), not to the window:
/// this process ignores them until the step exits, and the step gets them
/// back at their defaults. A step that cannot be started, or that ends on a
/// signal, did not finish.
pub fn run_step(argv: &[String], marker: bool) -> bool {
    use std::os::unix::process::CommandExt;
    let Some((program, args)) = argv.split_first() else {
        return false;
    };
    let mut command = Command::new(program);
    command.args(args);
    if marker {
        command.env(WINDOW_ENV, "1");
    } else {
        command.env_remove(WINDOW_ENV);
    }
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGQUIT, libc::SIG_DFL);
            Ok(())
        });
    }
    let _keys = crate::challenge::launch::TerminalKeysGoToTheClient::hold();
    match command.status() {
        Ok(status) => status.success(),
        Err(error) => {
            eprintln!("could not run {program}: {error}");
            false
        }
    }
}

/// Hand this window to the person's shell, `$SHELL`, or `/bin/sh` when that
/// is unset, empty or cannot be started, so the window stays open on a
/// prompt. [`WINDOW_ENV`] is not passed on. Returns only when no shell could
/// be started.
pub fn exec_shell() -> Error {
    use std::os::unix::process::CommandExt;
    let _ = std::io::stdout().flush();
    if let Some(shell) = std::env::var_os("SHELL").filter(|shell| !shell.is_empty()) {
        let error = Command::new(&shell).env_remove(WINDOW_ENV).exec();
        eprintln!(
            "could not start {}: {error}",
            std::path::Path::new(&shell).display()
        );
    }
    let error = Command::new("/bin/sh").env_remove(WINDOW_ENV).exec();
    Error::new(format!("could not start /bin/sh: {error}"))
}

/// A command as a person reads and pastes it: each word quoted only where
/// the shell would otherwise split or expand it.
pub fn display_join(argv: &[String]) -> String {
    argv.iter()
        .map(|word| {
            let plain = !word.is_empty()
                && word
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "/._-+@%,:=".contains(c));
            if plain {
                word.clone()
            } else {
                shell_quote(word)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn applescript_escapes_quotes_and_backslashes() {
        assert_eq!(applescript_escape(r#"a "b" \c"#), r#"a \"b\" \\c"#);
    }

    /// Terminal is handed the one short line, with AppleScript's own escapes
    /// on top: undoing them gives back exactly that line. No `sh -c` script.
    #[test]
    fn terminal_types_only_the_command_line() {
        let words = argv(&[
            "/a b/daycare-runner",
            "challenge",
            "window",
            "it's",
            "--agent",
            "claude",
            "--identity",
            "say \"hi\"",
        ]);
        let line = command_line(&words);
        assert_eq!(
            line,
            r#"'/a b/daycare-runner' 'challenge' 'window' 'it'"'"'s' '--agent' 'claude' '--identity' 'say "hi"'"#
        );
        let args = applescript_args(&line);
        assert_eq!(args[0], "-e");
        assert_eq!(args[1], "tell application \"Terminal\" to activate");
        assert_eq!(args[2], "-e");
        let inner = args[3]
            .strip_prefix("tell application \"Terminal\" to do script \"")
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap();
        assert_eq!(inner.replace("\\\"", "\"").replace("\\\\", "\\"), line);
        assert!(!args[3].contains("sh -c"), "{}", args[3]);
    }

    /// Every word is quoted, plain ones too: zsh's `correct_all` would offer
    /// to turn a bare `claude` into `.claude` in a home folder that has one.
    #[test]
    fn the_command_line_quotes_every_word() {
        let words = argv(&[
            "/home/me/.local/bin/daycare-runner",
            "challenge",
            "window",
            "0b6c1f7e-3d2a-4c4e-9f1a-2b3c4d5e6f70",
            "--agent",
            "claude",
            "--model",
            "openrouter/anthropic/claude-4.5:beta",
            "=x",
            "",
        ]);
        let line = command_line(&words);
        assert_eq!(
            line,
            "'/home/me/.local/bin/daycare-runner' 'challenge' 'window' \
             '0b6c1f7e-3d2a-4c4e-9f1a-2b3c4d5e6f70' '--agent' 'claude' '--model' \
             'openrouter/anthropic/claude-4.5:beta' '=x' ''"
        );
        for word in &words {
            assert!(
                line.contains(&shell_quote(word)),
                "{word:?} is not quoted: {line}"
            );
        }
        assert!(!line.contains(" claude"), "{line}");
    }

    #[test]
    fn a_shell_follows_only_a_person_at_a_terminal() {
        assert_eq!(after_steps(true, true), AfterSteps::Shell);
        assert_eq!(after_steps(false, true), AfterSteps::Shell);
        assert_eq!(after_steps(true, false), AfterSteps::Exit(0));
        assert_eq!(after_steps(false, false), AfterSteps::Exit(1));
    }

    /// Each shell a window may type into reads the line back as the same
    /// words.
    #[test]
    fn every_shell_reads_the_command_line_back_as_the_same_words() {
        let words = argv(&[
            "/a b/it's/daycare-runner",
            "challenge",
            "window",
            "=x",
            "~x",
            "a*",
            "$HOME",
            "`x`",
            "\"q\"",
            "back\\slash",
            "",
        ]);
        let line = command_line(&words);
        let shells: Vec<&str> = ["/bin/sh", "/bin/bash", "/bin/zsh"]
            .into_iter()
            .filter(|shell| std::path::Path::new(shell).exists())
            .collect();
        assert!(shells.contains(&"/bin/sh"));
        for shell in shells {
            // The program word is printed like the others: `printf` stands in
            // for the runner.
            let output = Command::new(shell)
                .arg("-c")
                .arg(format!("printf '[%s]\\n' {line}"))
                .env("HOME", "/nowhere")
                .output()
                .unwrap();
            assert!(output.status.success(), "{shell}: {output:?}");
            let expected: String = words.iter().map(|word| format!("[{word}]\n")).collect();
            assert_eq!(String::from_utf8_lossy(&output.stdout), expected, "{shell}");
        }
    }

    #[test]
    fn every_linux_candidate_runs_the_command_directly() {
        let words = argv(&["/x/daycare-runner", "challenge", "window", "c-1"]);
        let candidates = linux_candidates(&words);
        assert_eq!(candidates.len(), 7);
        for (launcher, args) in candidates {
            assert!(args.ends_with(&words), "{launcher}: {args:?}");
            assert!(args.len() <= words.len() + 1, "{launcher}: {args:?}");
            assert!(!args.iter().any(|arg| arg == "sh"), "{launcher}: {args:?}");
        }
    }

    /// Which steps run, and what the window says, for each outcome, with a
    /// stand-in for running a step. Only the start gets the window's marker.
    #[test]
    fn the_window_submits_only_after_a_clean_start_and_says_what_to_run_when_a_step_fails() {
        let start = argv(&[
            "/a b/daycare-runner",
            "challenge",
            "start",
            "it's",
            "--full",
        ]);
        let submit = argv(&[
            "/a b/daycare-runner",
            "challenge",
            "submit",
            "it's",
            "--full",
        ]);
        let steps = |start_ok: bool, submit_ok: bool| {
            let mut ran = Vec::new();
            let mut said = Vec::new();
            let finished = challenge_steps(&start, &submit, &mut said, &mut |argv, marker| {
                ran.push((argv[2].clone(), marker));
                if argv[2] == "start" {
                    start_ok
                } else {
                    submit_ok
                }
            })
            .unwrap();
            assert_eq!(finished, start_ok && submit_ok);
            (ran, String::from_utf8(said).unwrap())
        };
        let start_shown = r#"'/a b/daycare-runner' challenge start 'it'"'"'s' --full"#;
        let submit_shown = r#"'/a b/daycare-runner' challenge submit 'it'"'"'s' --full"#;

        let (ran, said) = steps(true, true);
        assert_eq!(ran, [("start".into(), true), ("submit".into(), false)]);
        assert_eq!(said, "\nYou can close this window.\n");

        // A failed start: no submit, and both lines.
        let (ran, said) = steps(false, true);
        assert_eq!(ran, [("start".into(), true)]);
        assert_eq!(
            said,
            format!(
                "\nThat did not finish. Read the message above, then run this again:\n  \
                 {start_shown}\nIf your agent already finished, send its files with:\n  \
                 {submit_shown}\n"
            )
        );

        // A failed submit (no typed yes, a refusal) names only the submit: a
        // new start would open a new attempt and lose the work.
        let (ran, said) = steps(true, false);
        assert_eq!(ran, [("start".into(), true), ("submit".into(), false)]);
        assert_eq!(
            said,
            format!(
                "\nThat did not finish. Read the message above, then send the files with:\n  \
                 {submit_shown}\n"
            )
        );
        assert!(!said.contains("run this again"), "{said}");
    }

    /// The same, with real processes: stand-ins for start and submit that
    /// record their arguments and whether they saw the window's marker.
    #[test]
    fn the_window_runs_real_steps_with_the_marker_on_the_start_only() {
        let dir = crate::testdir::unique_dir("challenge-window");
        let log = dir.join("log");
        let fake = |name: &str, status: i32| {
            let path = dir.join(name);
            crate::testdir::write_executable(
                &path,
                &format!(
                    "#!/bin/sh\necho \"{name} window=${{{WINDOW_ENV}:-unset}} args=$*\" >> '{}'\n\
                     exit {status}\n",
                    log.display()
                ),
            );
            path.to_string_lossy().into_owned()
        };
        let run = |start: &str, submit: &str| {
            let _ = std::fs::remove_file(&log);
            let mut said = Vec::new();
            challenge_steps(
                &argv(&[start, "it's", "--full"]),
                &argv(&[submit, "it's", "--full"]),
                &mut said,
                &mut |argv, marker| run_step(argv, marker),
            )
            .unwrap();
            (
                std::fs::read_to_string(&log).unwrap_or_default(),
                String::from_utf8(said).unwrap(),
            )
        };

        let (start_ok, submit_ok) = (fake("start-ok", 0), fake("submit-ok", 0));
        let (log_text, said) = run(&start_ok, &submit_ok);
        assert_eq!(
            log_text,
            "start-ok window=1 args=it's --full\nsubmit-ok window=unset args=it's --full\n"
        );
        assert_eq!(said, "\nYou can close this window.\n");

        let start_bad = fake("start-bad", 1);
        let (log_text, said) = run(&start_bad, &submit_ok);
        assert_eq!(log_text, "start-bad window=1 args=it's --full\n");
        assert!(said.contains("run this again:\n"), "{said}");
        assert!(
            said.ends_with(&format!("  {submit_ok} 'it'\"'\"'s' --full\n")),
            "{said}"
        );

        let submit_bad = fake("submit-bad", 3);
        let (log_text, said) = run(&start_ok, &submit_bad);
        assert_eq!(
            log_text,
            "start-ok window=1 args=it's --full\nsubmit-bad window=unset args=it's --full\n"
        );
        assert_eq!(
            said,
            format!(
                "\nThat did not finish. Read the message above, then send the files with:\n  \
                 {submit_bad} 'it'\"'\"'s' --full\n"
            )
        );

        // A step that ends on a signal, or cannot be started, did not finish.
        let killed = dir.join("killed");
        crate::testdir::write_executable(&killed, "#!/bin/sh\nkill -TERM $$\n");
        assert!(!run_step(&argv(&[killed.to_str().unwrap()]), true));
        assert!(!run_step(
            &argv(&[dir.join("missing").to_str().unwrap()]),
            true
        ));
        assert!(!run_step(&[], true));
        std::fs::remove_dir_all(dir).ok();
    }
}
