//! A real Terminal window on this Mac, opened through `new_window::open`:
//! the line Terminal types runs whole, `challenge window` runs the start and
//! the submit, and the window ends on the owner's shell. macOS only, and only
//! when asked, because it opens a window on the desktop:
//!
//! ```text
//! cargo test --test real_window -- --ignored --nocapture
//! ```
//!
//! Everything the window runs is isolated: `dev/mock-platform.py` on
//! 127.0.0.1, a throwaway HOME, a stand-in `claude` and a stand-in shell. The
//! window's own login shell has the real environment, so the program the
//! window is given is a wrapper that runs the runner under `env -i` with only
//! the throwaway paths. Nothing reads or writes the real `~/.claude`,
//! `~/.codex`, `~/.claude-daycare`, `~/.local/bin` or the keychain, and
//! nothing reaches the network.
//!
//! Driving Terminal through `osascript` needs macOS's Automation permission
//! for whatever runs this test. If macOS asks for it, this test does not
//! answer: it stops after 30 seconds and says so. To check by hand instead:
//! run `daycare-runner challenge start <id> --new-window --agent claude` in a
//! terminal, switch to the window it opens, and confirm the typed line ends
//! with `'challenge' 'window' '<id>' '--agent' 'claude'` and no `quote>`
//! prompt appears.
#![cfg(target_os = "macos")]

mod support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_daycare-runner");
const CHALLENGE: &str = "challenge-live";

/// Run one AppleScript, giving up after 30 seconds (an unanswered
/// Automation prompt would otherwise hold it forever).
fn osascript(script: &str) -> String {
    let mut child = Command::new("osascript")
        .args(["-e", script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if child.try_wait().unwrap().is_some() {
            break;
        }
        if Instant::now() > deadline {
            child.kill().ok();
            panic!(
                "osascript did not answer in 30 seconds. macOS may be asking for the Automation \
                 permission; this test does not answer it. Script: {script}"
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "osascript failed ({}): {}\nScript: {script}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn window_ids() -> Vec<String> {
    let ids = osascript("tell application \"Terminal\" to get id of every window");
    ids.split(", ")
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .collect()
}

fn quoted(path: &Path) -> String {
    daycare_runner::paths::shell_quote(&path.to_string_lossy())
}

struct MockPlatform(Child);

impl Drop for MockPlatform {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn start_mock_platform(root: &Path) -> (MockPlatform, String) {
    let port = free_port();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("dev/mock-platform.py");
    let child = Command::new("python3")
        .arg("-I")
        .arg(&script)
        .arg(port.to_string())
        .arg(root.join("state.json"))
        .env("DAYCARE_MOCK_CHALLENGE", "1")
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let platform = MockPlatform(child);
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "the mock platform did not start");
        std::thread::sleep(Duration::from_millis(100));
    }
    (platform, format!("http://127.0.0.1:{port}"))
}

/// A `claude` that answers the checks a start makes and then "works" for a
/// few seconds, recording what it was given. It never reads the terminal.
fn stand_in_claude(path: &Path, record: &Path) {
    support::testdir::write_executable(
        path,
        &format!(
            r#"#!/bin/sh
case "$1" in
  --version) echo '2.1.258 (Claude Code)'; exit 0 ;;
  auth) printf '%s\n' '{{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"max"}}'; exit 0 ;;
esac
if [ -n "$DAYCARE_USAGE_SAMPLER" ]; then
  printf '%s\n' 'Claude Code (stand-in)'
  IFS= read -r usage_command
  printf '%s\n' '{{"cachedUsageUtilization":{{"fetchedAtMs":9999999999999,"utilization":{{"limits":[{{"kind":"weekly_all","group":"weekly","percent":12,"resets_at":"2099-09-02T07:00:00Z","is_active":false,"scope":null}}]}}}}}}' > "$HOME/.claude.json"
  printf '%s\n' 'Current week (all models)' '12% used' 'Resets Sep 2'
  exit 0
fi
env > '{record}/claude.env'
echo "STAND-IN CLAUDE: working for 8 seconds"
sleep 8
echo "STAND-IN CLAUDE: done"
exit 0
"#,
            record = record.display()
        ),
    );
}

#[test]
#[ignore = "opens a real Terminal window: cargo test --test real_window -- --ignored"]
fn a_real_terminal_window_runs_the_whole_command() {
    let root = support::scratch_dir("real-window");
    let record = root.join("record");
    let home = root.join("home");
    let bin = root.join("bin");
    for dir in [&record, &home.join(".local/bin"), &bin] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let (_platform, url) = start_mock_platform(&root);

    // The runner, copied so a build elsewhere cannot change it mid-run.
    let runner = root.join("runner-bin");
    support::testdir::copy_executable(Path::new(BIN), &runner);
    stand_in_claude(&bin.join("claude"), &record);
    let shell = root.join("stand-in-shell");
    support::testdir::write_executable(
        &shell,
        &format!(
            "#!/bin/sh\necho \"SHELL-HANDOFF pid=$$ marker=${{DAYCARE_CHALLENGE_WINDOW:-unset}}\"\n\
             echo $$ > '{}/shell.pid'\n",
            record.display()
        ),
    );
    let env = [
        ("HOME", home.clone()),
        (
            "PATH",
            PathBuf::from(format!("{}:/usr/bin:/bin", bin.display())),
        ),
        ("SHELL", shell.clone()),
        ("DAYCARE_HOME", root.join("daycare-state")),
        ("DAYCARE_TOKEN_FILE", root.join("tokens.json")),
        ("DAYCARE_CHALLENGE_ROOT", home.join("daycare/challenges")),
        ("DAYCARE_SKIP_CLAUDE_PREFLIGHT", PathBuf::from("1")),
    ];
    // The program the window is given: the runner under `env -i`, with only
    // the throwaway paths (and the window's TERM).
    let wrapper = home.join(".local/bin/daycare-runner");
    let assignments: Vec<String> = env
        .iter()
        .map(|(name, value)| format!("{name}={}", quoted(value)))
        .collect();
    support::testdir::write_executable(
        &wrapper,
        &format!(
            "#!/bin/sh\nexec /usr/bin/env -i TERM=\"$TERM\" {} {} \"$@\"\n",
            assignments.join(" "),
            quoted(&runner)
        ),
    );

    let enroll = Command::new(&wrapper)
        .args([
            "enroll",
            "--url",
            &url,
            "--code",
            "LIVE-TEST",
            "--device-name",
            "window-check",
            "--agent",
            "claude",
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        enroll.status.success(),
        "{}{}",
        String::from_utf8_lossy(&enroll.stdout),
        String::from_utf8_lossy(&enroll.stderr)
    );

    // The new code path: the short line, typed by Terminal.
    let argv: Vec<String> = [
        wrapper.to_str().unwrap(),
        "challenge",
        "window",
        CHALLENGE,
        "--agent",
        "claude",
        "--full",
    ]
    .iter()
    .map(|word| word.to_string())
    .collect();
    let line = daycare_runner::new_window::command_line(&argv);
    eprintln!("typed line ({} bytes): {line}", line.len());
    let before = window_ids();
    let opened = daycare_runner::new_window::open(&argv).expect("Terminal opened no window");
    assert_eq!(opened, Some("Terminal"));
    let new: Vec<String> = window_ids()
        .into_iter()
        .filter(|id| !before.contains(id))
        .collect();
    assert_eq!(new.len(), 1, "new windows: {new:?}");
    let id = &new[0];
    let tab = format!("tab 1 of window id {id}");
    eprintln!("window id {id}");

    // While the stand-in claude works: the window is busy, and its processes
    // include the runner (the window's and the start's).
    let deadline = Instant::now() + Duration::from_secs(60);
    while !record.join("claude.env").exists() {
        assert!(
            Instant::now() < deadline,
            "the agent never started; the window shows:\n{}",
            osascript(&format!(
                "tell application \"Terminal\" to get history of {tab}"
            ))
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    let during = osascript(&format!(
        "tell application \"Terminal\" to get {{busy, processes}} of {tab}"
    ));
    eprintln!("during the session: {during}");
    assert!(during.starts_with("true"), "{during}");
    assert!(during.contains("runner-bin"), "{during}");
    let window_pid = Command::new("pgrep")
        .args([
            "-f",
            &format!("{} challenge window {CHALLENGE}", runner.display()),
        ])
        .output()
        .unwrap();
    let window_pid = String::from_utf8_lossy(&window_pid.stdout)
        .trim()
        .to_string();
    assert!(!window_pid.is_empty(), "no `challenge window` process");

    // Then: the submit (nothing in output/, so it does not finish), and the
    // hand-over to the stand-in shell, in the same process.
    let deadline = Instant::now() + Duration::from_secs(90);
    while !record.join("shell.pid").exists() {
        assert!(
            Instant::now() < deadline,
            "the window never reached a shell"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    std::thread::sleep(Duration::from_millis(500));
    let after = osascript(&format!(
        "tell application \"Terminal\" to get {{busy, processes}} of {tab}"
    ));
    let history = osascript(&format!(
        "tell application \"Terminal\" to get history of {tab}"
    ));
    eprintln!("after the hand-over: {after}\n--- window ---\n{history}\n--- end ---");
    let unwrapped = history.replace(['\n', '\r'], "");
    assert!(unwrapped.contains(&line), "the typed line is not whole");
    assert!(!history.contains("quote>"), "the shell waited for a quote");
    let shell_pid = std::fs::read_to_string(record.join("shell.pid")).unwrap();
    assert_eq!(
        shell_pid.trim(),
        window_pid,
        "the shell is not the window's process"
    );
    for needle in [
        "  3. This window then lists the files it would send.",
        "STAND-IN CLAUDE: done",
        "is empty, so there is nothing to send",
        "That did not finish. Read the message above, then send the files with:",
        &format!(" challenge submit {CHALLENGE} --full"),
        &format!("SHELL-HANDOFF pid={window_pid} marker=unset"),
    ] {
        assert!(history.contains(needle), "{needle:?} missing");
    }
    assert!(
        !history.contains("run this again"),
        "a new start was suggested"
    );
    let agent_env = std::fs::read_to_string(record.join("claude.env")).unwrap();
    assert!(
        !agent_env.contains("DAYCARE_CHALLENGE_WINDOW"),
        "{agent_env}"
    );

    osascript(&format!(
        "tell application \"Terminal\" to close window id {id}"
    ));
    assert!(!window_ids().contains(id), "window {id} is still open");
    std::fs::remove_dir_all(&root).ok();
}
