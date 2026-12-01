//! Tests for the review fixes on the runner's onboarding quick wins, written
//! from the decisions taken after the independent review, not from the code:
//! the seal check comes before sending, a failed submit names only submit, the
//! sign-in check reads stdout, the report link's slug is the platform's, hints
//! name the runner's real path, a second agent is described honestly, a saved
//! connection is checked before it is called working, missing / slow / failing
//! agents read differently, and re-pair links use the configured host.
//!
//! Black-box: the built binary and the library's public functions, with fake
//! agents that only record, a mock platform and an isolated HOME. No real
//! agent is run and no real home, keychain or network is touched.
mod support;
use daycare_runner::approval::scan::Roots;
use daycare_runner::approval::Prompt;
use daycare_runner::challenge::scan::{CredentialFiles, SecretSet};
use daycare_runner::challenge::submit::{
    self, gather_secrets, ChallengeFolder, SecretSources, SubmitRequest,
};
use daycare_runner::keychain::FileTokenStore;
use daycare_runner::paths::Layout;
use daycare_runner::platform::{PlatformClient, SignedUploader};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use support::{MockPlatform, RecordedRequest, Response};

const BIN: &str = env!("CARGO_BIN_EXE_daycare-runner");
const TOKEN: &str = "rv_token_do_not_leak_4242";
const CLAIM: &str = r#"{"device_token":"rv-device-one","device_id":"device-1","actor_id":"actor-1","actor_name":"Pip","mcp_path":"/api/daycare/mcp"}"#;
const CLAIM_SCOUT: &str = r#"{"device_token":"rv-device-two","device_id":"device-1","actor_id":"actor-2","actor_name":"Scout","mcp_path":"/api/daycare/mcp"}"#;
const PRODUCTION: &str = "claudedaycare.com";

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn in_order(text: &str, needles: &[&str]) {
    let mut from = 0;
    for needle in needles {
        let at = text[from..]
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} missing or out of order in:\n{text}"));
        from += at + needle.len();
    }
}

// ============================================================================
// The challenge rig: a fake machine, a fake claude and codex, a mock platform.
// ============================================================================

const FAKE_CODEX: &str = r#"#!/usr/bin/env python3
import json, os, pathlib, sys
args = sys.argv[1:]
if args == ['--version']:
    print('codex-cli 0.162.1'); sys.exit(0)
if args[:2] == ['debug', 'prompt-input']:
    folder = os.getcwd()
    def fill(v):
        if isinstance(v, str): return v.replace('{{FOLDER}}', folder).replace('{{AGENTS_MD}}', '')
        if isinstance(v, list): return [fill(x) for x in v]
        if isinstance(v, dict): return {k: fill(x) for k, x in v.items()}
        return v
    print(json.dumps(fill(json.loads(pathlib.Path(os.environ['FAKE_CODEX_FIXTURE']).read_text())))); sys.exit(0)
if args == ['app-server']:
    sys.exit(1)
print('CODEX-SCREEN', flush=True)
"#;

struct Rig {
    root: PathBuf,
    home: PathBuf,
    daycare: PathBuf,
    tokens: PathBuf,
    /// A bin dir holding only the fakes this test wants, then `/usr/bin:/bin`.
    bin: PathBuf,
}

impl Rig {
    fn new(label: &str) -> Rig {
        let root = support::scratch_dir(label);
        let home = root.join("fake-home");
        fs::create_dir_all(&home).unwrap();
        let bin = root.join("bin");
        fs::create_dir_all(&bin).unwrap();
        Rig {
            daycare: root.join("daycare-state"),
            tokens: root.join("tokens.json"),
            home,
            bin,
            root,
        }
    }

    fn path(&self) -> String {
        format!("{}:/usr/bin:/bin", self.bin.display())
    }

    fn challenge_root(&self) -> PathBuf {
        self.home.join("daycare/challenges")
    }

    /// A fake claude that is signed in, for the name `claude` on PATH.
    fn claude_on_path(&self) -> PathBuf {
        let fake = support::fake_claude(&self.root, "CLAUDE-SCREEN\n", 0, 0);
        std::os::unix::fs::symlink(&fake, self.bin.join("claude")).unwrap();
        fake
    }

    fn codex(&self) -> PathBuf {
        let codex = self.root.join("fake-codex");
        support::testdir::write_executable(&codex, FAKE_CODEX);
        let auth = self.home.join(".codex/auth.json");
        fs::create_dir_all(auth.parent().unwrap()).unwrap();
        fs::write(
            auth,
            json!({"auth_mode":"chatgpt","tokens":{"account_id":"a","access_token":"x",
                "refresh_token":"y","id_token":"z"}})
            .to_string(),
        )
        .unwrap();
        codex
    }

    fn fixture(&self) -> String {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/codex-prompt-input-challenge.json")
            .to_string_lossy()
            .into_owned()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(BIN);
        command
            .env_clear()
            .env("DAYCARE_HOME", &self.daycare)
            .env("DAYCARE_TOKEN_FILE", &self.tokens)
            .env("DAYCARE_SKIP_CLAUDE_PREFLIGHT", "1")
            .env("DAYCARE_CHALLENGE_ROOT", self.challenge_root())
            .env("DAYCARE_NO_NEW_WINDOW", "1")
            .env("PATH", self.path())
            .env("HOME", &self.home)
            .stdin(Stdio::null());
        command
    }

    fn run(&self, env: &[(&str, &str)], args: &[&str]) -> Output {
        let mut command = self.command();
        for (name, value) in env {
            command.env(name, value);
        }
        command.args(args).output().expect("run daycare-runner")
    }

    fn enroll(&self, platform: &MockPlatform) {
        let out = self.run(
            &[],
            &["enroll", "--url", &platform.base_url, "--code", "PAIR-1234"],
        );
        assert!(out.status.success(), "{}", text(&out));
    }
}

fn challenge_platform() -> MockPlatform {
    MockPlatform::start(move |request: &RecordedRequest| {
        let path = request.path.as_str();
        if path.ends_with("/pair/claim") {
            return Response::json(200, &CLAIM.replace("rv-device-one", TOKEN));
        }
        if request.method == "GET" && path == "/api/daycare/challenges" {
            return Response::json(
                200,
                &json!({"challenges":[
                    {"id":"c-1","title":"Signup Rescue","state":"open","practice":true}
                ]})
                .to_string(),
            );
        }
        if request.method == "GET" && path == "/api/daycare/challenges/c-1" {
            return Response::json(
                200,
                &json!({
                    "challenge": {"id":"c-1","slug":"signup-rescue","title":"Signup Rescue",
                        "state":"open","brief_md":"Make the signup form work.",
                        "weights":{"vote":40,"goal":40,"third":20}},
                    "inputs": [],
                })
                .to_string(),
            );
        }
        if request.method == "POST" && path == "/api/daycare/challenges/c-1/attempts" {
            return Response::json(200, r#"{"entry_id":"entry-1"}"#);
        }
        Response::json(404, r#"{"error":"not here"}"#)
    })
}

// ============================================================================
// Decision 1: the seal check happens before sending, not before the work.
// ============================================================================

/// Words that would put the check before the work. OpenCode, which does not
/// start by itself, may keep them; Claude Code and Codex may not.
fn assert_no_before_the_work(all: &str) {
    let lower = all.to_lowercase();
    for stale in ["before you start the work", "quit before you start"] {
        assert!(!lower.contains(stale), "{stale:?} is still said:\n{all}");
    }
}

#[test]
fn claude_code_banner_puts_the_checks_before_sending() {
    let rig = Rig::new("rv-banner-claude");
    let platform = challenge_platform();
    rig.enroll(&platform);
    rig.claude_on_path();
    let out = rig.run(&[], &["challenge", "start", "c-1", "--agent", "claude"]);
    assert!(out.status.success(), "{}", text(&out));
    let all = stdout(&out);
    assert_no_before_the_work(&all);
    in_order(
        &all,
        &[
            "Before you send anything, check Claude Code yourself:",
            "/status",
            "/memory",
            "/mcp",
            "What happens now:",
            "1.",
            "begins the challenge by itself",
            "2.",
            "When it says it is done, make the checks above, then type /exit.",
            "3.",
            "unless a check above showed something you did not approve",
            "CLAUDE-SCREEN",
        ],
    );
    // The check lines tell the owner to run the commands before /exit, and
    // not to type yes if anything else is listed.
    let checks = all
        .split("What happens now:")
        .next()
        .unwrap()
        .split("check Claude Code yourself:")
        .nth(1)
        .unwrap()
        .to_string();
    assert!(checks.contains("/exit"), "{checks}");
    assert!(checks.to_lowercase().contains("yes"), "{checks}");
    assert!(
        checks.contains("this folder")
            || checks.contains("This folder")
            || checks.contains("folder's"),
        "{checks}"
    );
    // The agent starts on the brief by itself, message last.
    let argv = support::recorded_argv(&rig.root);
    assert!(
        argv.last().is_some_and(|last| last.contains("BRIEF.md")),
        "{argv:?}"
    );
}

#[test]
fn codex_banner_puts_the_mcp_check_before_sending() {
    let rig = Rig::new("rv-banner-codex");
    let platform = challenge_platform();
    rig.enroll(&platform);
    let codex = rig.codex();
    let fixture = rig.fixture();
    let out = rig.run(
        &[("FAKE_CODEX_FIXTURE", &fixture)],
        &[
            "challenge",
            "start",
            "c-1",
            "--agent",
            "codex",
            "--codex-bin",
            codex.to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "{}", text(&out));
    let all = stdout(&out);
    assert_no_before_the_work(&all);
    in_order(
        &all,
        &[
            "Before you send anything, check Codex yourself:",
            "/mcp",
            "What happens now:",
            "2.",
            "When it says it is done, make the checks above, then type /exit.",
            "3.",
            "unless a check above showed something you did not approve",
            "CODEX-SCREEN",
        ],
    );
    assert!(
        !all.contains("/status") && !all.contains("/memory"),
        "Codex is not told to run Claude Code's commands:\n{all}"
    );
}

#[test]
fn the_new_window_steps_for_claude_and_codex_never_say_before_the_work() {
    let rig = Rig::new("rv-window-steps");
    let platform = challenge_platform();
    rig.enroll(&platform);
    for agent in ["claude", "codex"] {
        let out = rig.run(
            &[],
            &[
                "challenge",
                "start",
                "c-1",
                "--agent",
                agent,
                "--new-window",
            ],
        );
        assert!(out.status.success(), "{agent}: {}", text(&out));
        let all = text(&out);
        assert_no_before_the_work(&all);
        assert!(all.contains("starts on the brief"), "{agent}: {all}");
        assert!(all.contains("/exit"), "{agent}: {all}");
        // The check is a thing the owner does after it is done, before /exit
        // and before the yes.
        let steps = all.split("1. ").nth(1).unwrap_or_default();
        assert!(steps.contains("2. "), "{agent}: {all}");
        assert!(steps.contains("3. "), "{agent}: {all}");
        assert!(
            steps.contains("check") && steps.contains("yes"),
            "{agent}: {all}"
        );
    }
}

// ============================================================================
// Decision 2: after a failed submit the window shows only the submit line.
// ============================================================================

/// Run the window's command with nothing on stdin, the way an agent's shell
/// tool would: no shell follows.
fn run_script(rig: &Rig, script: &str, path: &str) -> String {
    text(&run_window(
        rig,
        script,
        path,
        Path::new("/usr/bin/true"),
        WindowStdin::Null,
    ))
}

/// What the window's command gets on stdin.
#[derive(Clone, Copy, Debug)]
enum WindowStdin {
    /// `/dev/null`.
    Null,
    /// A pipe this test holds open and never writes to.
    OpenPipe,
    /// A terminal: a pty, through Python (`PTY`).
    Terminal,
}

/// Runs its arguments on a new pty, copies what they print to stdout, and
/// exits with their status. Not `pty.spawn`: on macOS it can wait forever
/// after the child exits, so this checks the child itself.
const PTY: &str = r#"import os, pty, select, sys
pid, fd = pty.fork()
if pid == 0:
    os.execvp(sys.argv[1], sys.argv[1:])
status = None
while True:
    data = b""
    if select.select([fd], [], [], 0.1)[0]:
        try:
            data = os.read(fd, 65536)
        except OSError:
            pass
        os.write(1, data)
    if status is None:
        done, status = os.waitpid(pid, os.WNOHANG)
        status = status if done else None
    if status is not None and not data:
        break
sys.exit(os.waitstatus_to_exitcode(status))
"#;

/// Run the window's command as `sh -c` would, with `shell` as $SHELL. Fails
/// the test if it is still running after 60 seconds (waiting on its stdin).
fn run_window(rig: &Rig, script: &str, path: &str, shell: &Path, stdin: WindowStdin) -> Output {
    let mut command = match stdin {
        WindowStdin::Terminal => {
            let mut command = Command::new("python3");
            command.args(["-I", "-c", PTY, "sh", "-c", script]);
            command
        }
        WindowStdin::Null | WindowStdin::OpenPipe => {
            let mut command = Command::new("sh");
            command.arg("-c").arg(script);
            command
        }
    };
    command
        .env_clear()
        .env("PATH", path)
        .env("HOME", &rig.home)
        .env("SHELL", shell)
        .env("DAYCARE_HOME", &rig.daycare)
        .env("DAYCARE_TOKEN_FILE", &rig.tokens)
        .env("DAYCARE_CHALLENGE_ROOT", rig.challenge_root())
        .env("DAYCARE_SKIP_CLAUDE_PREFLIGHT", "1")
        .current_dir(&rig.root)
        .stdin(match stdin {
            WindowStdin::OpenPipe => Stdio::piped(),
            WindowStdin::Null | WindowStdin::Terminal => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let held = child.stdin.take();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            child.kill().ok();
            panic!("the window was still running after 60 seconds, on {stdin:?} stdin");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    drop(held);
    let mut out = child.wait_with_output().unwrap();
    // A pty ends its lines with \r\n.
    out.stdout = String::from_utf8_lossy(&out.stdout)
        .replace("\r\n", "\n")
        .into_bytes();
    out
}

fn fake_shell(rig: &Rig) -> PathBuf {
    let shell = rig.root.join("fake-shell");
    support::testdir::write_executable(
        &shell,
        "#!/bin/sh\necho \"SHELL-RAN marker=${DAYCARE_CHALLENGE_WINDOW:-unset}\"\n",
    );
    shell
}

fn window_script(rig: &Rig) -> String {
    let out = rig.run(
        &[],
        &[
            "challenge",
            "start",
            "c-1",
            "--agent",
            "claude",
            "--new-window",
            "--json",
        ],
    );
    assert!(out.status.success(), "{}", text(&out));
    let json: Value = serde_json::from_str(stdout(&out).trim()).unwrap();
    json["command"].as_str().unwrap().to_string()
}

#[test]
fn a_failed_submit_names_only_submit_and_a_failed_start_names_both() {
    // Failed submit: the start works (a fake claude), and the submit has
    // nothing in output/ to send, so it fails.
    let rig = Rig::new("rv-script-submit");
    let platform = challenge_platform();
    rig.enroll(&platform);
    rig.claude_on_path();
    let script = window_script(&rig);
    let ran = run_script(&rig, &script, &rig.path());
    let after = ran
        .split("That did not finish")
        .nth(1)
        .unwrap_or_else(|| panic!("the script did not report a failure:\n{ran}"));
    assert!(after.contains("challenge submit"), "{after}");
    assert!(
        !after.contains("challenge start"),
        "a failed submit must not suggest a new attempt:\n{after}"
    );
    assert!(!ran.contains("You can close this window"), "{ran}");

    // Failed start: no claude at all on this PATH, so the start fails.
    let rig = Rig::new("rv-script-start");
    let platform = challenge_platform();
    rig.enroll(&platform);
    let script = window_script(&rig);
    let ran = run_script(&rig, &script, "/usr/bin:/bin");
    let after = ran
        .split("That did not finish")
        .nth(1)
        .unwrap_or_else(|| panic!("the script did not report a failure:\n{ran}"));
    assert!(after.contains("challenge start"), "{after}");
    assert!(after.contains("challenge submit"), "{after}");
    in_order(after, &["challenge start", "challenge submit"]);
}

/// The window is given one short command, `challenge window`, every word
/// quoted. Its start runs with the window's marker (so it says this window
/// lists the files next), and the agent never sees the marker. With no
/// terminal on stdin, a failed submit ends it with status 1 and no shell.
#[test]
fn the_window_marks_only_its_start() {
    let rig = Rig::new("rv-window-marker");
    let platform = challenge_platform();
    rig.enroll(&platform);
    rig.claude_on_path();
    let command = window_script(&rig);
    assert!(command.starts_with("'/"), "{command}");
    assert!(
        command.ends_with("' 'challenge' 'window' 'c-1' '--agent' 'claude'"),
        "{command}"
    );
    let shell = fake_shell(&rig);
    let out = run_window(&rig, &command, &rig.path(), &shell, WindowStdin::Null);
    let ran = text(&out);
    assert_eq!(out.status.code(), Some(1), "{ran}");
    in_order(
        &ran,
        &[
            "  3. This window then lists the files it would send.",
            "CLAUDE-SCREEN",
            "That did not finish. Read the message above, then send the files with:\n",
            " challenge submit c-1\n",
        ],
    );
    assert!(!ran.contains("SHELL-RAN"), "{ran}");
    let env = support::recorded_env(&rig.root);
    assert!(env.contains_key("HOME"), "the agent did not run: {env:?}");
    assert!(!env.contains_key("DAYCARE_CHALLENGE_WINDOW"), "{env:?}");

    // It is for a terminal window: never under --json, never inside a
    // challenge session.
    let out = rig.run(&[], &["challenge", "window", "c-1", "--json"]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("has no --json"), "{}", text(&out));
    let out = rig.run(
        &[("DAYCARE_CHALLENGE_SESSION", "e1")],
        &["challenge", "window", "c-1"],
    );
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("does not run inside a challenge session"),
        "{}",
        text(&out)
    );
}

/// The pasted line run from an agent's shell tool: stdin is `/dev/null` or a
/// pipe left open. The window says what to run next and exits 1 instead of
/// starting a shell that would wait on that pipe, or end at once and read
/// as success.
#[test]
fn without_a_terminal_the_window_exits_1_and_starts_no_shell() {
    let rig = Rig::new("rv-window-no-tty");
    let platform = challenge_platform();
    rig.enroll(&platform);
    let command = window_script(&rig);
    let shell = fake_shell(&rig);
    for stdin in [WindowStdin::Null, WindowStdin::OpenPipe] {
        // No claude on this PATH, so the start fails.
        let out = run_window(&rig, &command, "/usr/bin:/bin", &shell, stdin);
        let ran = text(&out);
        assert_eq!(out.status.code(), Some(1), "{stdin:?}: {ran}");
        in_order(
            &ran,
            &[
                "That did not finish. Read the message above, then run this again:\n",
                " challenge start c-1 --agent claude\n",
                "If your agent already finished, send its files with:\n",
                " challenge submit c-1\n",
            ],
        );
        assert!(!ran.contains("SHELL-RAN"), "{stdin:?}: {ran}");
    }
}

/// In a terminal the window ends on the owner's shell, in the same process,
/// without the window's marker.
#[test]
fn on_a_terminal_the_window_ends_on_the_owners_shell() {
    let rig = Rig::new("rv-window-tty");
    let platform = challenge_platform();
    rig.enroll(&platform);
    let command = window_script(&rig);
    let shell = fake_shell(&rig);
    let out = run_window(
        &rig,
        &command,
        "/usr/bin:/bin",
        &shell,
        WindowStdin::Terminal,
    );
    let ran = text(&out);
    assert!(out.status.success(), "{ran}");
    in_order(
        &ran,
        &[
            "That did not finish. Read the message above, then run this again:\n",
            " challenge submit c-1\n",
            "SHELL-RAN marker=unset\n",
        ],
    );
}

// ============================================================================
// Decision 3: `claude auth status` at challenge time is judged from stdout.
// ============================================================================

fn claude_with_auth(rig: &Rig, name: &str, answer: &str, exit: i32) -> PathBuf {
    let path = rig.root.join(name);
    support::testdir::write_executable(
        &path,
        &format!(
            "#!/bin/sh\nif [ \"$1\" = auth ]; then\n  printf '%s\\n' '{answer}'\n  exit {exit}\nfi\n\
             if [ \"$1\" = --version ]; then echo '2.1.258 (Claude Code)'; exit 0; fi\n\
             echo CLAUDE-SCREEN\n"
        ),
    );
    path
}

fn start_with_claude(rig: &Rig, claude: &Path) -> Output {
    rig.run(
        &[],
        &[
            "challenge",
            "start",
            "c-1",
            "--agent",
            "claude",
            "--claude-bin",
            claude.to_str().unwrap(),
            "--print",
        ],
    )
}

#[test]
fn a_nonzero_auth_status_with_signed_in_json_is_not_reported_as_signed_out() {
    let rig = Rig::new("rv-auth-status");
    let platform = challenge_platform();
    rig.enroll(&platform);
    let personal = r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"max"}"#;

    // A real sign-out still says so, whatever the exit code.
    for exit in [0, 1] {
        let claude = claude_with_auth(&rig, "claude-out", r#"{"loggedIn":false}"#, exit);
        let out = start_with_claude(&rig, &claude);
        let all = text(&out);
        assert!(!out.status.success(), "exit {exit}: {all}");
        assert!(all.contains("not signed in"), "exit {exit}: {all}");
    }

    // Signed in but the command exits 1: never "not signed in".
    let claude = claude_with_auth(&rig, "claude-in", personal, 1);
    let out = start_with_claude(&rig, &claude);
    let all = text(&out);
    assert!(
        !all.contains("not signed in") && !all.contains("Not signed in"),
        "{all}"
    );

    // A plan that is not personal is refused as that plan, not as signed out.
    let team = r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"team"}"#;
    let claude = claude_with_auth(&rig, "claude-team", team, 1);
    let out = start_with_claude(&rig, &claude);
    let all = text(&out);
    assert!(!out.status.success(), "{all}");
    assert!(all.contains("Pro or Max"), "{all}");
    assert!(!all.contains("not signed in"), "{all}");
}

// ============================================================================
// Decision 8 (part): an explicit --claude-bin is never "on PATH".
// ============================================================================

#[test]
fn a_missing_claude_bin_path_does_not_blame_path() {
    let rig = Rig::new("rv-claude-bin");
    let platform = challenge_platform();
    rig.enroll(&platform);
    let missing = rig.root.join("no/such/claude");
    let out = start_with_claude(&rig, &missing);
    let all = text(&out);
    assert!(!out.status.success(), "{all}");
    assert!(all.contains("Claude Code"), "{all}");
    // It may suggest leaving the flag out, but must not say the given path
    // was looked up on PATH.
    assert!(
        !all.contains("was not found on PATH") && !all.contains("Claude Code (`claude`)"),
        "an explicit path is not looked up on PATH:\n{all}"
    );
    assert!(all.contains("--claude-bin"), "{all}");
}

// ============================================================================
// Decision 4: the report link's slug is the platform's, and only a plain one.
// ============================================================================

const SUBMIT_TOKEN: &str = "rv-submit-token-9001";
const GRANT: &str = "rv-grant-5150";

#[derive(Default)]
struct World {
    base: String,
    slug: Option<&'static str>,
}

fn submit_platform() -> (MockPlatform, Arc<Mutex<World>>) {
    let world = Arc::new(Mutex::new(World::default()));
    let seen = Arc::clone(&world);
    let base: Arc<OnceLock<String>> = Arc::new(OnceLock::new());
    let seen_base = Arc::clone(&base);
    let platform = MockPlatform::start(move |request: &RecordedRequest| {
        let mut world = seen.lock().unwrap();
        world.base = seen_base.get().cloned().unwrap_or_default();
        let path = request.path.as_str();
        if request.method == "PUT" && path.starts_with("/storage/") {
            return Response::json(200, r#"{"Key":"x"}"#);
        }
        if request.authorization() != Some(&format!("Bearer {SUBMIT_TOKEN}")) {
            return Response::json(401, r#"{"error":"Unauthorized"}"#);
        }
        if request.method == "GET" && path == "/api/daycare/challenges/c-1" {
            return Response::json(
                200,
                &json!({
                    "id": "c-1", "slug": world.slug, "title": "Signup Rescue",
                    "state": "open", "closes_at": "2099-11-20T00:00:00Z",
                    "limits": {"upload_folder": "output", "max_files": 100,
                        "max_file_bytes": 26_214_400, "max_total_bytes": 47_185_920,
                        "test_budget": null, "allowed_extensions": null},
                    "inputs": [],
                })
                .to_string(),
            );
        }
        if request.method == "POST" && path == "/api/daycare/challenges/c-1/submissions" {
            let files = request.json()["files"].as_array().unwrap().clone();
            let uploads: Vec<Value> = files
                .iter()
                .map(|file| {
                    let p = file["path"].as_str().unwrap();
                    json!({"path": p, "storage_path": format!("entries/e/v1/{p}"),
                        "signed_url": format!("{}/storage/v1/object/upload/sign/b/entries/e/v1/{p}?token={GRANT}", world.base),
                        "token": GRANT})
                })
                .collect();
            return Response::json(
                201,
                &json!({"submission_id":"sub-1","entry_id":"e","version":1,"uploads":uploads})
                    .to_string(),
            );
        }
        if request.method == "POST" && path.ends_with("/confirm") {
            return Response::json(200, r#"{"ok":true,"entry_id":"e","version":1}"#);
        }
        Response::json(404, r#"{"error":"not here"}"#)
    });
    base.set(platform.base_url.clone()).unwrap();
    (platform, world)
}

struct Machine {
    home: PathBuf,
    daycare: PathBuf,
    tokens: PathBuf,
}

impl Machine {
    fn new(label: &str, record_slug: &str) -> Machine {
        let root = support::scratch_dir(label);
        let home = root.join("fake-home");
        let machine = Machine {
            daycare: root.join("daycare-state"),
            tokens: root.join("tokens.json"),
            home,
        };
        fs::create_dir_all(machine.folder().join("output")).unwrap();
        fs::write(
            machine.folder().join(".daycare-record.json"),
            json!({"version":1,"challenge_id":"c-1","challenge_slug":record_slug,
                "title":"Signup Rescue","entry_id":"e","actor_id":"actor-1"})
            .to_string(),
        )
        .unwrap();
        fs::write(machine.folder().join("output/index.html"), "<p>hi</p>\n").unwrap();
        machine
    }

    fn challenge_root(&self) -> PathBuf {
        self.home.join("daycare/challenges")
    }

    fn folder(&self) -> PathBuf {
        self.challenge_root().join("c-1")
    }
}

struct Yes(Vec<&'static str>);

impl Prompt for Yes {
    fn ask(&mut self, _question: &str) -> Option<String> {
        (!self.0.is_empty()).then(|| format!("{}\n", self.0.remove(0)))
    }
}

/// Submit once through the library; returns the report URL and the screen.
fn submit_once(machine: &Machine, platform: &MockPlatform) -> (String, String) {
    let layout = Layout::at(&machine.daycare);
    let store = FileTokenStore::new(machine.tokens.clone());
    let roots = Roots {
        home: machine.home.clone(),
        claude_config_dir: machine.home.join(".claude"),
        claude_json: machine.home.join(".claude.json"),
        codex_home: machine.home.join(".codex"),
        agents_home: machine.home.join(".agents"),
        opencode_config_dir: machine.home.join(".config/opencode"),
        opencode_dot_dir: machine.home.join(".opencode"),
        challenge_root: machine.challenge_root(),
        daycare_root: machine.daycare.clone(),
    };
    let credentials = CredentialFiles {
        daycare_token_files: vec![machine.tokens.clone()],
        codex_auth: machine.home.join(".codex/auth.json"),
        opencode_auth: machine.home.join(".local/share/opencode/auth.json"),
        claude_credentials: machine.home.join(".claude/.credentials.json"),
    };
    let secrets: SecretSet = gather_secrets(SecretSources {
        layout: &layout,
        store: &store,
        identity_token: SUBMIT_TOKEN,
        roots: &roots,
        credentials: &credentials,
    })
    .unwrap();
    let client = PlatformClient::new(&platform.base_url);
    let uploader = SignedUploader::new();
    let folder =
        ChallengeFolder::locate(Some("c-1"), &machine.challenge_root(), Path::new("/")).unwrap();
    let mut screen = Vec::new();
    let result = submit::run(
        SubmitRequest {
            platform: &client,
            uploader: &uploader,
            token: SUBMIT_TOKEN,
            folder,
            secrets: &secrets,
            submitted_at: "2026-11-30T12:00:00Z",
        },
        &mut Yes(vec!["light", "Claude Code", "yes"]),
        &mut screen,
    );
    let screen = String::from_utf8_lossy(&screen).into_owned();
    let submitted = result.unwrap_or_else(|error| panic!("{error}\n{screen}"));
    (submitted.report_url, screen)
}

#[test]
fn the_report_link_uses_the_platforms_slug_never_the_agent_written_record() {
    let (platform, world) = submit_platform();
    world.lock().unwrap().slug = Some("signup-rescue_2");
    let machine = Machine::new("rv-slug-platform", "../../evil?x=1");
    let (url, screen) = submit_once(&machine, &platform);
    let base = platform.base_url.trim_end_matches('/');
    assert_eq!(
        url,
        format!("{base}/daycare/challenges/signup-rescue_2/report")
    );
    assert!(screen.contains(&url), "{screen}");
    assert!(!screen.contains("evil"), "{screen}");
}

#[test]
fn a_slug_with_anything_but_letters_digits_dash_underscore_is_never_linked() {
    let bad: [&'static str; 11] = [
        "..",
        ".",
        "a..b",
        "../x",
        "a/b",
        "a b",
        "x?y",
        "x#y",
        "v1.2",
        "%2e%2e",
        "caf\u{e9}",
    ];
    for slug in bad {
        let (platform, world) = submit_platform();
        world.lock().unwrap().slug = Some(slug);
        // A good slug in the record must not rescue it either.
        let machine = Machine::new("rv-slug-bad", "signup-rescue");
        let (url, screen) = submit_once(&machine, &platform);
        let base = platform.base_url.trim_end_matches('/');
        assert_eq!(url, format!("{base}/daycare/challenges"), "{slug:?}");
        assert!(!screen.contains("Your report:"), "{slug:?}: {screen}");
        assert!(!screen.contains("/report"), "{slug:?}: {screen}");
    }
    // No slug at all, and an empty one, fall back the same way.
    let (platform, world) = submit_platform();
    world.lock().unwrap().slug = None;
    let machine = Machine::new("rv-slug-none", "signup-rescue");
    let (url, _) = submit_once(&machine, &platform);
    assert!(
        url.ends_with("/daycare/challenges") && !url.contains("/report"),
        "{url}"
    );
    let (platform, world) = submit_platform();
    world.lock().unwrap().slug = Some("");
    let machine = Machine::new("rv-slug-empty", "signup-rescue");
    let (url, _) = submit_once(&machine, &platform);
    assert!(
        url.ends_with("/daycare/challenges") && !url.contains("/report"),
        "{url}"
    );
}

#[test]
fn report_link_accepts_a_plain_slug_and_refuses_the_rest() {
    let base = "https://example.test/";
    let (label, url) = submit::report_link(base, Some("A-b_9"));
    assert_eq!(label, "Your report");
    assert_eq!(url, "https://example.test/daycare/challenges/A-b_9/report");
    for slug in [Some("a/b"), Some(".."), Some("a.b"), Some(""), None] {
        let (_, url) = submit::report_link(base, slug);
        assert_eq!(url, "https://example.test/daycare/challenges", "{slug:?}");
    }
}

// ============================================================================
// Decision 5: hints name the runner's real path; bare name if it is gone.
// ============================================================================

#[test]
fn a_hint_names_the_bare_runner_when_the_program_is_deleted_or_missing() {
    use daycare_runner::hints::{runner_for, NAME};
    let root = support::scratch_dir("rv-hints");
    let bin = root.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let exe = bin.join("daycare-runner");
    support::testdir::write_executable(&exe, "#!/bin/sh\nexit 0\n");
    let nowhere = std::ffi::OsString::from("/nowhere");

    // A real file that is not on PATH: its own path, not the bare name.
    let hint = runner_for(Some(&exe), Some(&nowhere), Some(&root.join("elsewhere")));
    assert_eq!(hint, exe.display().to_string());
    assert_ne!(hint, NAME);

    // Linux reports a replaced binary as "... (deleted)": not a path to anything.
    let deleted = bin.join("daycare-runner (deleted)");
    support::testdir::write_executable(&deleted, "#!/bin/sh\nexit 0\n");
    assert_eq!(
        runner_for(Some(&deleted), Some(&nowhere), Some(&root)),
        NAME
    );
    // A path that names nothing.
    let gone = bin.join("never-was");
    assert_eq!(runner_for(Some(&gone), Some(&nowhere), Some(&root)), NAME);
    // A relative path, or none at all.
    assert_eq!(
        runner_for(Some(Path::new("daycare-runner")), None, None),
        NAME
    );
    assert_eq!(runner_for(None, None, None), NAME);
}

#[test]
fn a_hint_in_an_error_names_the_running_binary_not_a_bare_command() {
    let rig = Rig::new("rv-hint-binary");
    let platform = challenge_platform();
    rig.enroll(&platform);
    // The saved credential is gone: the error tells the owner to enroll again.
    fs::remove_file(&rig.tokens).unwrap();
    let out = rig.run(&[], &["challenge", "list"]);
    let all = text(&out);
    assert!(!out.status.success(), "{all}");
    // The runner is not on PATH here, so a bare name would not run.
    assert!(all.contains(&format!("run `{BIN} ")), "{all}");
    assert!(!all.contains("`daycare-runner "), "{all}");
}

// ============================================================================
// The onboarding rig: quickstart against a mock platform.
// ============================================================================

struct Onboard {
    root: PathBuf,
}

impl Onboard {
    fn new(label: &str) -> Onboard {
        let root = support::scratch_dir(label);
        fs::create_dir_all(root.join("bin")).unwrap();
        Onboard { root }
    }

    fn claude(&self, body: &str) {
        support::testdir::write_executable(
            &self.root.join("bin/claude"),
            &format!("#!/bin/sh\n{body}\n"),
        );
    }

    fn claude_ready(&self) {
        self.claude(
            "if [ \"$1\" = --version ]; then echo '2.1.258 (Claude Code)'; exit 0; fi\n\
             printf '%s\\n' '{\"loggedIn\":true,\"subscriptionType\":\"pro\"}'",
        );
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.env_clear()
            .env("HOME", &self.root)
            .env("PATH", self.root.join("bin"))
            .env("DAYCARE_HOME", self.root.join("daycare"))
            .env("DAYCARE_TOKEN_FILE", self.root.join("tokens.json"))
            .env("DAYCARE_NO_NEW_WINDOW", "1");
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn quickstart(&self, url: &str, code: Option<&str>) -> Output {
        let mut args = vec!["quickstart", "--url", url, "--no-start"];
        if let Some(code) = code {
            args.extend(["--code", code]);
        }
        self.run(&args)
    }
}

/// A platform that answers claims in order, and lists challenges with `list`.
fn onboarding_platform(
    claims: Vec<(u16, &'static str)>,
    list: (u16, &'static str),
) -> MockPlatform {
    let seen = AtomicUsize::new(0);
    MockPlatform::start(move |request: &RecordedRequest| {
        if request.path.ends_with("/pair/claim") {
            let at = seen.fetch_add(1, Ordering::SeqCst).min(claims.len() - 1);
            return Response::json(claims[at].0, claims[at].1);
        }
        if request.method == "GET" && request.path == "/api/daycare/challenges" {
            return Response::json(list.0, list.1);
        }
        Response::json(200, CLAIM)
    })
}

fn requests_to(platform: &MockPlatform, path: &str) -> Vec<RecordedRequest> {
    platform
        .requests()
        .into_iter()
        .filter(|request| request.path == path)
        .collect()
}

// ============================================================================
// Decision 6: a second agent says plainly which agent commands act as.
// ============================================================================

#[test]
fn a_second_agent_says_which_agent_commands_act_as_and_how_to_choose() {
    let rig = Onboard::new("rv-second-agent");
    rig.claude_ready();
    let platform = onboarding_platform(
        vec![(200, CLAIM), (200, CLAIM_SCOUT)],
        (200, r#"{"challenges":[]}"#),
    );
    let first = rig.quickstart(&platform.base_url, Some("code-one"));
    assert!(first.status.success(), "{}", text(&first));
    let second = rig.quickstart(&platform.base_url, Some("code-two"));
    let all = text(&second);
    assert!(second.status.success(), "{all}");
    assert!(all.contains("Scout"), "{all}");
    assert!(all.contains("Pip"), "{all}");
    // The way to choose the new one, written so it can be pasted.
    assert!(all.contains("--identity Scout"), "{all}");

    // What the message claims must match what the computer does. Find which
    // agent a command without --identity acts as, from `challenge list`
    // sending its token to the platform.
    let before = platform.requests().len();
    let list = rig.run(&["challenge", "list"]);
    assert!(list.status.success(), "{}", text(&list));
    let used_token = platform
        .requests()
        .into_iter()
        .skip(before)
        .filter_map(|request| request.authorization().map(str::to_string))
        .next()
        .expect("challenge list sent a credential");
    let acts_as = if used_token.contains("rv-device-two") {
        "Scout"
    } else {
        "Pip"
    };
    // The message must name the agent that is really the default, in a
    // clause that is not the `--identity` instruction.
    let other = if acts_as == "Scout" { "Pip" } else { "Scout" };
    let clauses: Vec<&str> = all.split(['.', ';', '\n']).collect();
    assert!(
        clauses.iter().any(|c| {
            c.contains(acts_as)
                && !c.contains("--identity")
                && (c.contains("act as") || c.contains("acts as") || c.contains("uses"))
        }),
        "default is {acts_as}, message:\n{all}"
    );
    // The other one is reachable with the flag.
    assert!(all.contains(&format!("--identity {other}")), "{all}");
    // And it never says the computer switched to the other one.
    assert!(
        !all.contains(&format!("now uses {other}"))
            && !all.contains(&format!("now acts as {other}"))
            && !all.contains(&format!("switched to {other}")),
        "claims a switch that did not happen (default {acts_as}):\n{all}"
    );
}

// ============================================================================
// Decision 7: "Already connected" / "Continuing as" only after the credential
// worked; a refused credential stops with the 401 message.
// ============================================================================

#[test]
fn already_connected_is_said_only_after_the_saved_credential_worked() {
    let rig = Onboard::new("rv-already-ok");
    rig.claude_ready();
    let platform = onboarding_platform(vec![(200, CLAIM)], (200, r#"{"challenges":[]}"#));
    assert!(rig
        .quickstart(&platform.base_url, Some("code-one"))
        .status
        .success());
    let before = requests_to(&platform, "/api/daycare/challenges").len();
    let out = rig.quickstart(&platform.base_url, None);
    let all = text(&out);
    assert!(out.status.success(), "{all}");
    assert!(all.contains("Already connected as Pip"), "{all}");
    // It asked the platform, with the saved credential, before saying so.
    let asked = requests_to(&platform, "/api/daycare/challenges");
    assert!(asked.len() > before, "no authenticated read: {all}");
    assert!(
        asked
            .last()
            .unwrap()
            .authorization()
            .is_some_and(|a| a.starts_with("Bearer ")),
        "{all}"
    );
}

#[test]
fn a_refused_saved_credential_stops_with_the_401_message_and_never_says_connected() {
    let rig = Onboard::new("rv-already-401");
    rig.claude_ready();
    let first = onboarding_platform(vec![(200, CLAIM)], (200, r#"{"challenges":[]}"#));
    // Connect, then point the same saved connection at a platform that
    // refuses its credential: the saved URL is what `--url` repeats.
    assert!(rig
        .quickstart(&first.base_url, Some("code-one"))
        .status
        .success());
    let refusing = MockPlatform::start(|request: &RecordedRequest| {
        if request.path == "/api/daycare/challenges" {
            return Response::json(401, r#"{"error":"Invalid or revoked device token"}"#);
        }
        Response::json(200, CLAIM)
    });
    // Rewrite the saved platform url in the config to the refusing host.
    let config = rig.root.join("daycare/config.json");
    let saved = fs::read_to_string(&config).unwrap();
    fs::write(&config, saved.replace(&first.base_url, &refusing.base_url)).unwrap();

    // Without a code.
    let out = rig.quickstart(&refusing.base_url, None);
    let all = text(&out);
    assert!(!out.status.success(), "{all}");
    assert!(!all.contains("Already connected"), "{all}");
    assert!(!all.contains("Continuing as"), "{all}");
    assert!(
        all.contains("refused") || all.contains("401") || all.contains("pair"),
        "{all}"
    );
    // The way back is on the connected platform, not production.
    assert!(
        all.contains(&format!("{}/daycare/claudes/pair", refusing.base_url)),
        "{all}"
    );
    assert!(!all.contains(PRODUCTION), "{all}");

    // With a used code (404) the same: it must not carry on as the old agent.
    let refusing_used = MockPlatform::start(|request: &RecordedRequest| {
        if request.path.ends_with("/pair/claim") {
            return Response::json(404, r#"{"error":"code not found"}"#);
        }
        if request.path == "/api/daycare/challenges" {
            return Response::json(401, r#"{"error":"Invalid or revoked device token"}"#);
        }
        Response::json(200, CLAIM)
    });
    let saved = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        saved.replace(&refusing.base_url, &refusing_used.base_url),
    )
    .unwrap();
    let out = rig.quickstart(&refusing_used.base_url, Some("old-code"));
    let all = text(&out);
    assert!(!out.status.success(), "{all}");
    assert!(!all.contains("Continuing as"), "{all}");
    assert!(!all.contains("Already connected"), "{all}");
}

#[test]
fn before_the_claim_only_a_saved_connection_is_mentioned() {
    let rig = Onboard::new("rv-before-claim");
    rig.claude_ready();
    let platform = onboarding_platform(
        vec![(200, CLAIM), (200, CLAIM_SCOUT)],
        (200, r#"{"challenges":[]}"#),
    );
    assert!(rig
        .quickstart(&platform.base_url, Some("code-one"))
        .status
        .success());
    let out = rig.quickstart(&platform.base_url, Some("code-two"));
    let all = text(&out);
    assert!(out.status.success(), "{all}");
    assert!(all.contains("a saved connection for Pip"), "{all}");
    // A new code was claimed, so nothing says the old connection is "working".
    assert!(!all.contains("Already connected"), "{all}");
    assert!(!all.contains("Continuing as"), "{all}");
}

#[test]
fn a_used_code_continues_only_after_an_authenticated_read_worked() {
    let rig = Onboard::new("rv-continuing");
    rig.claude_ready();
    let platform = onboarding_platform(
        vec![(200, CLAIM), (404, r#"{"error":"code not found"}"#)],
        (200, r#"{"challenges":[]}"#),
    );
    assert!(rig
        .quickstart(&platform.base_url, Some("code-one"))
        .status
        .success());
    let before = requests_to(&platform, "/api/daycare/challenges").len();
    let out = rig.quickstart(&platform.base_url, Some("code-one"));
    let all = text(&out);
    assert!(out.status.success(), "{all}");
    assert!(all.contains("Continuing as Pip"), "{all}");
    assert!(
        requests_to(&platform, "/api/daycare/challenges").len() > before,
        "{all}"
    );
}

// ============================================================================
// Decision 8: missing, slow and failing agents read differently.
// ============================================================================

#[test]
fn a_missing_a_slow_and_a_failing_claude_get_three_different_messages() {
    let platform = onboarding_platform(vec![(200, CLAIM)], (200, r#"{"challenges":[]}"#));

    let missing = Onboard::new("rv-claude-missing");
    let m = missing.run(&[
        "quickstart",
        "--url",
        &platform.base_url,
        "--code",
        "c",
        "--no-start",
        "--agent",
        "claude",
    ]);
    let slow = Onboard::new("rv-claude-slow");
    slow.claude("if [ \"$1\" = --version ]; then /bin/sleep 30; fi");
    let s = slow.run(&[
        "quickstart",
        "--url",
        &platform.base_url,
        "--code",
        "c",
        "--no-start",
        "--agent",
        "claude",
    ]);
    let failing = Onboard::new("rv-claude-failing");
    failing.claude("if [ \"$1\" = --version ]; then echo broken >&2; exit 3; fi");
    let f = failing.run(&[
        "quickstart",
        "--url",
        &platform.base_url,
        "--code",
        "c",
        "--no-start",
        "--agent",
        "claude",
    ]);
    let (m, s, f) = (text(&m), text(&s), text(&f));
    for out in [&m, &s, &f] {
        assert!(out.contains("No pairing code was claimed"), "{out}");
    }
    assert_ne!(m, s);
    assert_ne!(m, f);
    assert_ne!(s, f);
    assert!(m.contains("not found"), "{m}");
    assert!(!s.contains("not found"), "{s}");
    assert!(!f.contains("not found"), "{f}");
    // The slow one says it did not answer in time; the failing one says it failed.
    assert!(s.contains("did not answer"), "{s}");
    assert!(f.contains("failed"), "{f}");
    assert!(!f.contains("did not answer"), "{f}");
    assert!(
        platform
            .requests()
            .iter()
            .all(|r| !r.path.ends_with("/pair/claim")),
        "a claim was sent"
    );
}

#[test]
fn a_missing_a_slow_and_a_failing_codex_get_three_different_messages() {
    let platform = onboarding_platform(vec![(200, CLAIM)], (200, r#"{"challenges":[]}"#));
    let args = |url: &str| {
        vec![
            "quickstart".to_string(),
            "--url".into(),
            url.to_string(),
            "--code".into(),
            "c".into(),
            "--no-start".into(),
            "--agent".into(),
            "codex".into(),
        ]
    };
    let run = |rig: &Onboard| {
        let args = args(&platform.base_url);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        text(&rig.run(&args))
    };
    let missing = Onboard::new("rv-codex-missing");
    let m = run(&missing);
    let slow = Onboard::new("rv-codex-slow");
    support::testdir::write_executable(
        &slow.root.join("bin/codex"),
        "#!/bin/sh\nif [ \"$1\" = --version ]; then /bin/sleep 30; fi\n",
    );
    let s = run(&slow);
    let failing = Onboard::new("rv-codex-failing");
    support::testdir::write_executable(
        &failing.root.join("bin/codex"),
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo broken >&2; exit 3; fi\n",
    );
    let f = run(&failing);
    for out in [&m, &s, &f] {
        assert!(out.contains("No pairing code was claimed"), "{out}");
    }
    assert_ne!(m, s);
    assert_ne!(m, f);
    assert_ne!(s, f);
    assert!(m.contains("not found"), "{m}");
    assert!(!s.contains("not found"), "{s}");
    assert!(!f.contains("not found"), "{f}");
    assert!(s.contains("did not answer"), "{s}");
    assert!(f.contains("failed"), "{f}");
}

// ============================================================================
// Decision 9: re-pair and refused-code links use the configured host.
// ============================================================================

#[test]
fn the_401_re_pair_link_names_the_connected_platform_not_production() {
    let rig = Rig::new("rv-401-link");
    let platform = challenge_platform();
    rig.enroll(&platform);
    // Same machine, but the platform now refuses the credential.
    let refusing = MockPlatform::start(|_| {
        Response::json(401, r#"{"error":"Invalid or revoked device token"}"#)
    });
    let config = rig.daycare.join("config.json");
    let saved = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        saved.replace(&platform.base_url, &refusing.base_url),
    )
    .unwrap();
    let out = rig.run(&[], &["challenge", "list"]);
    let all = text(&out);
    assert!(!out.status.success(), "{all}");
    assert!(
        all.contains(&format!("{}/daycare/claudes/pair", refusing.base_url)),
        "{all}"
    );
    assert!(!all.contains(PRODUCTION), "{all}");
}

#[test]
fn a_refused_code_points_at_the_url_it_was_claimed_on() {
    for status in [400u16, 404, 409, 410] {
        let rig = Onboard::new("rv-refused-code");
        rig.claude_ready();
        let platform =
            MockPlatform::start(move |_| Response::json(status, r#"{"error":"code not found"}"#));
        let out = rig.quickstart(&platform.base_url, Some("stale"));
        let all = text(&out);
        assert!(!out.status.success(), "{status}: {all}");
        assert!(
            all.contains(&format!("{}/daycare", platform.base_url)),
            "{status}: {all}"
        );
        assert!(!all.contains(PRODUCTION), "{status}: {all}");
        assert!(all.contains("works once and expires"), "{status}: {all}");
        assert!(!all.contains("minute"), "{status}: {all}");
    }
}
