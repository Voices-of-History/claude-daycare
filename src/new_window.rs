//! Open a new terminal window that runs one shell script.
//!
//! `challenge start` has to run in a real terminal: it starts the person's
//! own agent interactively and waits for it, and `challenge submit` asks for a
//! typed yes. When the setup is driven by the person's agent (the setup prompt
//! from the site), that agent's shell tool is not a terminal, so the most it
//! could do before was print a command for the person to copy. This opens the
//! window for them instead, with the start already typed and running.
//!
//! Nothing here widens what runs: the window runs this same binary with the
//! same arguments the person could have typed, and every typed-yes gate stays
//! in that window, in front of the person.
//!
//! macOS uses Terminal.app through `osascript`. Linux desktops try the usual
//! terminal launchers, and only when a display is present. WSL and headless
//! machines return `Ok(None)`, and the caller prints the script to paste.

use crate::paths::shell_quote;
use crate::{Error, Result};
use std::process::{Command, Stdio};

/// Which launcher opened the window.
pub type Launcher = &'static str;

/// Open a terminal window running `script` with `sh -c`. `Ok(None)` means no
/// graphical terminal is available here; the caller should print `script`.
pub fn open(script: &str) -> Result<Option<Launcher>> {
    if std::env::var_os("DAYCARE_NO_NEW_WINDOW").is_some() {
        return Ok(None);
    }
    match std::env::consts::OS {
        "macos" => open_macos(script).map(Some),
        "linux" => Ok(open_linux(script)),
        _ => Ok(None),
    }
}

fn open_macos(script: &str) -> Result<Launcher> {
    let status = Command::new("osascript")
        .args(applescript_args(script))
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

/// The `osascript` arguments that open one Terminal window running `script`.
/// Terminal's `do script` hands the text to the person's login shell, so the
/// script is wrapped in `sh -c` to run the same everywhere.
pub fn applescript_args(script: &str) -> Vec<String> {
    let command = format!("sh -c {}", shell_quote(script));
    vec![
        "-e".into(),
        "tell application \"Terminal\" to activate".into(),
        "-e".into(),
        format!(
            "tell application \"Terminal\" to do script \"{}\"",
            applescript_escape(&command)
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

fn open_linux(script: &str) -> Option<Launcher> {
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
    for (launcher, args) in linux_candidates(script) {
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
/// that make each one run `sh -c <script>`.
pub fn linux_candidates(script: &str) -> Vec<(Launcher, Vec<String>)> {
    let sh = |prefix: &[&str]| -> Vec<String> {
        prefix
            .iter()
            .map(|s| s.to_string())
            .chain(["sh".to_string(), "-c".to_string(), script.to_string()])
            .collect()
    };
    vec![
        ("x-terminal-emulator", sh(&["-e"])),
        ("gnome-terminal", sh(&["--"])),
        ("konsole", sh(&["-e"])),
        (
            "xfce4-terminal",
            vec!["-x".into(), "sh".into(), "-c".into(), script.into()],
        ),
        ("kitty", sh(&[])),
        ("alacritty", sh(&["-e"])),
        ("xterm", sh(&["-e"])),
    ]
}

/// Set for the `challenge start` a challenge window runs, so its banner can
/// say that this same window lists the files next. A `DAYCARE_` name, so the
/// agent's session never inherits it.
pub const WINDOW_ENV: &str = "DAYCARE_CHALLENGE_WINDOW";

/// The script a challenge window runs: start the challenge, and when the
/// agent session ends cleanly, go straight to `challenge submit`, which shows
/// every file and waits for the person's typed yes. If either step fails, the
/// window says what to run next instead of leaving the person at a prompt.
/// A failed submit names only the submit command: a new `challenge start`
/// would open a new attempt and leave the finished work behind. The window
/// then stays open on a shell so the person can read what happened.
pub fn challenge_script(start_argv: &[String], submit_argv: &[String]) -> String {
    let join = |argv: &[String]| {
        argv.iter()
            .map(|word| shell_quote(word))
            .collect::<Vec<_>>()
            .join(" ")
    };
    format!(
        "{WINDOW_ENV}=1 {start}; s=$?; if [ \"$s\" -eq 0 ]; then {submit}; s=$?; echo; if [ \"$s\" \
         -eq 0 ]; then echo 'You can close this window.'; else echo 'That did not finish. Read the \
         message above, then send the files with:'; printf '  %s\\n' {submit_shown}; fi; else \
         echo; echo 'That did not finish. Read the message above, then run this again:'; printf \
         '  %s\\n' {start_shown}; echo 'If your agent already finished, send its files with:'; \
         printf '  %s\\n' {submit_shown}; fi; exec \"${{SHELL:-/bin/sh}}\"",
        start = join(start_argv),
        submit = join(submit_argv),
        start_shown = shell_quote(&display_join(start_argv)),
        submit_shown = shell_quote(&display_join(submit_argv)),
    )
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

    #[test]
    fn applescript_escapes_quotes_and_backslashes() {
        assert_eq!(applescript_escape(r#"a "b" \c"#), r#"a \"b\" \\c"#);
    }

    #[test]
    fn the_terminal_script_is_one_quoted_sh_command() {
        let args = applescript_args("echo 'hi there' && echo \"x\"");
        assert_eq!(args[0], "-e");
        assert_eq!(args[2], "-e");
        assert!(args[3].starts_with("tell application \"Terminal\" to do script \"sh -c "));
        assert!(args[3].ends_with('"'));
        // The inner double quotes are escaped for AppleScript.
        assert!(args[3].contains("\\\"x\\\""), "{}", args[3]);
    }

    #[test]
    fn the_challenge_script_submits_only_after_a_clean_start() {
        let script = challenge_script(
            &[
                "/home/me/.local/bin/daycare-runner".into(),
                "challenge".into(),
                "start".into(),
                "abc-123".into(),
            ],
            &[
                "/home/me/.local/bin/daycare-runner".into(),
                "challenge".into(),
                "submit".into(),
                "abc-123".into(),
            ],
        );
        let (start, rest) = script.split_once("; s=$?; ").unwrap();
        assert!(
            start.starts_with("DAYCARE_CHALLENGE_WINDOW=1 '/home/me/"),
            "{start}"
        );
        assert!(start.ends_with("'challenge' 'start' 'abc-123'"), "{start}");
        // Submit runs only in the branch where the start exited 0.
        assert!(
            rest.starts_with(
                "if [ \"$s\" -eq 0 ]; then '/home/me/.local/bin/daycare-runner' 'challenge' \
                 'submit' 'abc-123'; s=$?;"
            ),
            "{rest}"
        );
        assert!(rest.ends_with("exec \"${SHELL:-/bin/sh}\""), "{rest}");
    }

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    /// The exact script, for words with a space and a single quote, and the
    /// AppleScript text Terminal is handed for it.
    #[test]
    fn the_challenge_script_is_exact_for_awkward_words() {
        let start = argv(&["/a b/daycare-runner", "challenge", "start", "it's"]);
        let submit = argv(&["/a b/daycare-runner", "challenge", "submit", "it's"]);
        let script = challenge_script(&start, &submit);
        assert_eq!(
            script,
            r#"DAYCARE_CHALLENGE_WINDOW=1 '/a b/daycare-runner' 'challenge' 'start' 'it'"'"'s'; s=$?; if [ "$s" -eq 0 ]; then '/a b/daycare-runner' 'challenge' 'submit' 'it'"'"'s'; s=$?; echo; if [ "$s" -eq 0 ]; then echo 'You can close this window.'; else echo 'That did not finish. Read the message above, then send the files with:'; printf '  %s\n' ''"'"'/a b/daycare-runner'"'"' challenge submit '"'"'it'"'"'"'"'"'"'"'"'s'"'"''; fi; else echo; echo 'That did not finish. Read the message above, then run this again:'; printf '  %s\n' ''"'"'/a b/daycare-runner'"'"' challenge start '"'"'it'"'"'"'"'"'"'"'"'s'"'"''; echo 'If your agent already finished, send its files with:'; printf '  %s\n' ''"'"'/a b/daycare-runner'"'"' challenge submit '"'"'it'"'"'"'"'"'"'"'"'s'"'"''; fi; exec "${SHELL:-/bin/sh}""#
        );
        assert_eq!(
            display_join(&start),
            r#"'/a b/daycare-runner' challenge start 'it'"'"'s'"#
        );
        // Terminal gets `sh -c '<script>'`, with AppleScript's own escapes on
        // top: undoing them gives back exactly that command.
        let args = applescript_args(&script);
        let inner = args[3]
            .strip_prefix("tell application \"Terminal\" to do script \"")
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap();
        let unescaped = inner.replace("\\\"", "\"").replace("\\\\", "\\");
        assert_eq!(unescaped, format!("sh -c {}", shell_quote(&script)));
    }

    /// Run the script under /bin/sh with stand-ins for start and submit, for
    /// a clean run and for a failed one.
    #[test]
    fn the_challenge_script_says_what_to_run_when_a_step_fails() {
        let dir = crate::testdir::unique_dir("challenge-script");
        let fake = |name: &str, status: i32| {
            let path = dir.join(name);
            crate::testdir::write_executable(
                &path,
                &format!(
                    "#!/bin/sh\necho \"{name} ran window=$DAYCARE_CHALLENGE_WINDOW args=$*\"\nexit {status}\n"
                ),
            );
            path.to_string_lossy().into_owned()
        };
        let run = |start: &str, submit: &str| {
            let script = challenge_script(
                &[start.to_string(), "it's".to_string()],
                &[submit.to_string(), "it's".to_string()],
            );
            let output = std::process::Command::new("/bin/sh")
                .args(["-c", &script])
                .env("SHELL", "/usr/bin/true")
                .env_remove(WINDOW_ENV)
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap()
        };

        let (start_ok, submit_ok) = (fake("start-ok", 0), fake("submit-ok", 0));
        let screen = run(&start_ok, &submit_ok);
        assert_eq!(
            screen,
            "start-ok ran window=1 args=it's\nsubmit-ok ran window= args=it's\n\nYou can close \
             this window.\n"
        );

        let start_bad = fake("start-bad", 1);
        let screen = run(&start_bad, &submit_ok);
        assert!(!screen.contains("submit-ok ran"), "{screen}");
        assert!(!screen.contains("You can close this window."), "{screen}");
        assert!(
            screen.ends_with(&format!(
                "That did not finish. Read the message above, then run this again:\n  {start_bad} \
                 'it'\"'\"'s'\nIf your agent already finished, send its files with:\n  \
                 {submit_ok} 'it'\"'\"'s'\n"
            )),
            "{screen}"
        );

        // A submit that fails (no typed yes, a refusal) names only the
        // submit: a new start would open a new attempt and lose the work.
        let submit_bad = fake("submit-bad", 1);
        let screen = run(&start_ok, &submit_bad);
        assert_eq!(
            screen,
            format!(
                "start-ok ran window=1 args=it's\nsubmit-bad ran window= args=it's\n\nThat did \
                 not finish. Read the message above, then send the files with:\n  {submit_bad} \
                 'it'\"'\"'s'\n"
            )
        );
        assert!(!screen.contains("run this again"), "{screen}");
        assert!(!screen.contains(&format!("  {start_ok} ")), "{screen}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn every_linux_candidate_ends_with_the_script() {
        for (_, args) in linux_candidates("true") {
            assert_eq!(args.last().map(String::as_str), Some("true"));
        }
    }
}
