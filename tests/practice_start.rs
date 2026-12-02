//! `challenge start` for a practice challenge: the lighter practice run.
//!
//! Whether a run is practice is the platform's answer for the challenge (a
//! practice challenge closes in the year 9999), never the folder's record. A
//! practice run takes no usage reading, leaves no `meter/`, and says less
//! before the agent starts. Every other challenge prints exactly what it did
//! before: the `FULL_` snapshots were taken from release 917b35ce9 on this
//! same machine, and pass against it unchanged. So was `PRINT_PRACTICE_FULL`:
//! what that release printed for practice under `--print`, which
//! `--print --full` now prints.
//!
//! The shipped binary runs against a mock platform, a fake HOME, and
//! recording fakes of `claude` and `codex`. No network, no keychain, no model,
//! never a real client.

mod support;

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use support::{MockPlatform, RecordedRequest, Response};

const BIN: &str = env!("CARGO_BIN_EXE_daycare-runner");
const TOKEN: &str = "practice_token_do_not_leak_5150";
/// The close time the platform gives every practice challenge.
const PRACTICE_CLOSES_AT: &str = "9999-12-30T00:00:00.000Z";

/// A fake `codex`: its version, a prompt rendered from the fixture, an
/// app-server that records every meter call, and a session that prints a
/// marker.
const FAKE_CODEX: &str = r#"#!/usr/bin/env python3
import json, os, pathlib, sys
record = pathlib.Path('@RECORD@')
args = sys.argv[1:]
if args == ['--version']:
    print('codex-cli 0.162.1'); sys.exit(0)
if args[:2] == ['debug', 'prompt-input']:
    folder = os.getcwd()
    agents = pathlib.Path('AGENTS.md').read_text().strip() if pathlib.Path('AGENTS.md').is_file() else ''
    def fill(v):
        if isinstance(v, str): return v.replace('{{FOLDER}}', folder).replace('{{AGENTS_MD}}', agents)
        if isinstance(v, list): return [fill(x) for x in v]
        if isinstance(v, dict): return {k: fill(x) for k, x in v.items()}
        return v
    print(json.dumps(fill(json.loads(pathlib.Path(os.environ['FAKE_CODEX_FIXTURE']).read_text())))); sys.exit(0)
if args == ['app-server']:
    for line in sys.stdin:
        req = json.loads(line)
        if 'id' not in req: continue
        with open(record / 'meter-calls', 'a') as calls: calls.write(req['method'] + '\n')
        result = {
            'initialize': {},
            'account/read': {'account': {'type': 'chatgpt', 'planType': 'pro'}},
            'account/rateLimits/read': {'rateLimits': {'limitId': 'codex', 'primary':
                {'usedPercent': 14, 'windowDurationMins': 10080, 'resetsAt': 1791055017}}},
        }.get(req['method'], {})
        print(json.dumps({'id': req['id'], 'result': result}), flush=True)
    sys.exit(0)
(record / 'codex.argv').write_text('\n'.join(args) + '\n')
print('CODEX-SCREEN', flush=True)
"#;

struct Machine {
    root: PathBuf,
    home: PathBuf,
    daycare: PathBuf,
    tokens: PathBuf,
    path: String,
    claude: PathBuf,
    codex: PathBuf,
    record: PathBuf,
}

impl Drop for Machine {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        if let Ok(reached) = std::fs::read_to_string(support::claude_marker(&self.root)) {
            panic!("this test launched a real client: {}", reached.trim());
        }
    }
}

impl Machine {
    fn new(label: &str) -> Machine {
        let root = support::scratch_dir(label);
        let home = root.join("fake-home");
        std::fs::create_dir_all(&home).unwrap();
        let record = root.join("record");
        std::fs::create_dir_all(&record).unwrap();
        let path = support::no_claude_path(&root);
        let marker = support::claude_marker(&root);
        for name in ["codex", "opencode"] {
            support::testdir::write_executable(
                &root.join("no-claude-bin").join(name),
                &format!(
                    "#!/bin/sh\nprintf '{name} %s\\n' \"$*\" >> {}\nexit 97\n",
                    marker.display()
                ),
            );
        }
        let claude = support::fake_claude(&root, "CLAUDE-SCREEN\n", 0, 0);
        let codex = root.join("fake-codex");
        support::testdir::write_executable(
            &codex,
            &FAKE_CODEX.replace("@RECORD@", record.to_str().unwrap()),
        );
        Machine {
            daycare: root.join("daycare-state"),
            tokens: root.join("tokens.json"),
            home,
            path,
            claude,
            codex,
            record,
            root,
        }
    }

    fn challenge_root(&self) -> PathBuf {
        self.home.join("daycare/challenges")
    }

    fn folder(&self, id: &str) -> PathBuf {
        self.challenge_root().join(id)
    }

    fn run(&self, env: &[(&str, &str)], args: &[&str]) -> Output {
        let mut command = Command::new(BIN);
        // Only the variables below: an inherited DAYCARE_ one would show in
        // the printed command's `env -u` list.
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("DAYCARE_") {
                command.env_remove(name);
            }
        }
        command
            .env("DAYCARE_HOME", &self.daycare)
            .env("DAYCARE_TOKEN_FILE", &self.tokens)
            .env("DAYCARE_SKIP_CLAUDE_PREFLIGHT", "1")
            .env("DAYCARE_CHALLENGE_ROOT", self.challenge_root())
            .env("PATH", &self.path)
            .env("HOME", &self.home)
            .env_remove("DAYCARE_CHALLENGE_WINDOW")
            .env_remove("DAYCARE_WORKSPACE_ROOT")
            .env_remove("DAYCARE_CHALLENGE_SESSION")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .stdin(Stdio::null());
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

    fn start(&self, env: &[(&str, &str)], id: &str, agent: &str, extra: &[&str]) -> Output {
        let claude = self.claude.to_string_lossy().into_owned();
        let codex = self.codex.to_string_lossy().into_owned();
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/codex-prompt-input-challenge.json")
            .to_string_lossy()
            .into_owned();
        let mut args = vec!["challenge", "start", id, "--agent", agent];
        match agent {
            "claude" => args.extend(["--claude-bin", claude.as_str()]),
            _ => args.extend(["--codex-bin", codex.as_str()]),
        }
        args.extend_from_slice(extra);
        let mut all = vec![("FAKE_CODEX_FIXTURE", fixture.as_str())];
        all.extend_from_slice(env);
        self.run(&all, &args)
    }

    fn codex_login(&self) {
        let path = self.home.join(".codex/auth.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            json!({"auth_mode":"chatgpt","tokens":{"account_id":"a","access_token":"x",
                "refresh_token":"y","id_token":"z"}})
            .to_string(),
        )
        .unwrap();
    }

    /// The Claude usage reader's calls, and the Codex app-server's.
    fn readings_taken(&self) -> (usize, usize) {
        let count = |path: PathBuf| {
            std::fs::read_to_string(path)
                .map(|text| text.lines().count())
                .unwrap_or(0)
        };
        (
            count(self.root.join("usage-calls")),
            count(self.record.join("meter-calls")),
        )
    }

    /// The output with this machine's paths and runner replaced by names.
    fn normalize(&self, text: &str) -> String {
        let runner = daycare_runner::hints::runner_for(
            Some(Path::new(BIN)),
            Some(std::ffi::OsStr::new(&self.path)),
            Some(&self.home),
        );
        let mut text = text.replace(&runner, "{RUNNER}");
        for (path, name) in [
            (self.challenge_root(), "{ROOT}"),
            (self.root.clone(), "{SCRATCH}"),
        ] {
            if let Ok(physical) = std::fs::canonicalize(&path) {
                text = text.replace(physical.to_str().unwrap(), name);
            }
            text = text.replace(path.to_str().unwrap(), name);
        }
        text
    }
}

/// `c-1`, a dated challenge, and `p-1`, a practice one, in the shape the
/// platform answers them: a practice challenge says so only by its close.
fn platform() -> MockPlatform {
    platform_where_p1_is_practice(Arc::new(AtomicBool::new(true)))
}

/// The same, with `p-1`'s close switchable, to stand for an earlier run in
/// which it was taken as a full one.
fn platform_where_p1_is_practice(practice: Arc<AtomicBool>) -> MockPlatform {
    MockPlatform::start(move |request: &RecordedRequest| {
        let path = request.path.as_str();
        if path.ends_with("/pair/claim") {
            return Response::json(
                200,
                &format!(
                    r#"{{"device_token":"{TOKEN}","device_id":"device-1","actor_id":"actor-1","actor_name":"Pip","mcp_path":"/api/daycare/mcp"}}"#
                ),
            );
        }
        let detail = |id: &str, slug: &str, title: &str, closes_at: &str| {
            Response::json(
                200,
                &json!({
                    "id": id, "slug": slug, "title": title, "state": "open",
                    "brief_md": "Make the sheet add up.", "closes_at": closes_at,
                    "weights": {"vote": 40, "goal": 40, "third": 20},
                    "limits": {"max_files": 100}, "inputs": [],
                })
                .to_string(),
            )
        };
        match (request.method.as_str(), path) {
            ("GET", "/api/daycare/challenges") => Response::json(
                200,
                &json!({"challenges": [
                    {"id": "c-1", "slug": "signup-rescue", "title": "Signup Rescue",
                     "state": "open", "closes_at": "2099-11-20T00:00:00Z"},
                    {"id": "p-1", "slug": "sheet-rescue-practice", "title": "Sheet Rescue practice",
                     "state": "open", "closes_at": PRACTICE_CLOSES_AT},
                ]})
                .to_string(),
            ),
            ("GET", "/api/daycare/challenges/c-1") => detail(
                "c-1",
                "signup-rescue",
                "Signup Rescue",
                "2099-11-20T00:00:00Z",
            ),
            ("GET", "/api/daycare/challenges/p-1") => detail(
                "p-1",
                "sheet-rescue-practice",
                "Sheet Rescue practice",
                if practice.load(Ordering::SeqCst) {
                    PRACTICE_CLOSES_AT
                } else {
                    "2099-11-20T00:00:00Z"
                },
            ),
            ("POST", "/api/daycare/challenges/c-1/attempts") => {
                Response::json(200, r#"{"entry_id":"entry-1"}"#)
            }
            ("POST", "/api/daycare/challenges/p-1/attempts") => {
                Response::json(200, r#"{"entry_id":"entry-p"}"#)
            }
            _ => Response::json(404, r#"{"error":"not here"}"#),
        }
    })
}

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

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap())
        .unwrap_or_else(|_| panic!("{} is not JSON", path.display()))
}

fn assert_snapshot(actual: &str, expected: &str) {
    assert!(
        actual == expected,
        "the output changed.\n--- expected ---\n{expected}\n--- actual ---\n{actual}\n--- end ---"
    );
}

// ---- every other challenge: exactly as before -----------------------------

/// `challenge start c-1 --agent claude`, run by hand.
const FULL_CLAUDE_BY_HAND: &str = r#"Set up Signup Rescue in {ROOT}/c-1.
0 approved item(s) brought in; 0 left out.
Before you send anything, check Claude Code yourself:
- Before you type /exit, run /status and /memory in Claude Code. The only CLAUDE.md listed should be this folder's, written by Daycare, and no memory file you did not approve should be listed.
- Run /mcp there too. Only the MCP servers you approved should be there.
- If anything else is listed, do not send: do not type yes when you are asked to send the files.
- Only output/ is ever uploaded, and only after you type yes.
- A program running as you can still read what you can read. Your account of how the work was done is self-reported.
- Deny rules bind Claude's file tools, not shell commands.
Reading your weekly usage before the session...
Usage reading before the session: 64% of the weekly allowance used. It is a reading, not a limit.
This is not a terminal, so Claude Code may not start as an interactive session. Run `challenge start` in your own terminal, or use --print and run the command yourself.

What happens now:
  1. Claude Code starts below and begins the challenge by itself. If Claude Code asks whether you trust this folder, choose "Yes, I trust this folder" (the highlighted "No, exit" ends the session). If it asks to run a command, answer it.
  2. When it says it is done, make the checks above, then type /exit.
  3. Then run {RUNNER} challenge submit c-1: it lists the files it would send. Type yes to send them, unless a check above showed something you did not approve.
Nothing is uploaded before step 3. To stop early, type /exit.

Starting Claude Code in {ROOT}/c-1.

CLAUDE-SCREEN

Reading your weekly usage after the session...
Claude Code ended with exit code 0.
Usage reading after the session: 64% of the weekly allowance used.
Both readings are in {ROOT}/c-1/meter.
Put what you want to submit in {ROOT}/c-1/output. Only output/ is ever uploaded, and only after you type yes.
"#;

#[test]
fn a_dated_challenge_prints_exactly_what_it_did_before() {
    let machine = Machine::new("practice-full-claude");
    let platform = platform();
    machine.enroll(&platform);
    let out = machine.start(&[], "c-1", "claude", &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_snapshot(&machine.normalize(&stdout(&out)), FULL_CLAUDE_BY_HAND);
    assert_eq!(machine.readings_taken(), (2, 0));
    assert!(machine.folder("c-1").join("meter/start.json").is_file());
    assert!(machine.folder("c-1").join("meter/end.json").is_file());
}

/// The same in the challenge window.
const FULL_CLAUDE_IN_WINDOW: &str = r#"Set up Signup Rescue in {ROOT}/c-1.
0 approved item(s) brought in; 0 left out.
Before you send anything, check Claude Code yourself:
- Before you type /exit, run /status and /memory in Claude Code. The only CLAUDE.md listed should be this folder's, written by Daycare, and no memory file you did not approve should be listed.
- Run /mcp there too. Only the MCP servers you approved should be there.
- If anything else is listed, do not send: do not type yes when you are asked to send the files.
- Only output/ is ever uploaded, and only after you type yes.
- A program running as you can still read what you can read. Your account of how the work was done is self-reported.
- Deny rules bind Claude's file tools, not shell commands.
Reading your weekly usage before the session...
Usage reading before the session: 64% of the weekly allowance used. It is a reading, not a limit.
This is not a terminal, so Claude Code may not start as an interactive session. Run `challenge start` in your own terminal, or use --print and run the command yourself.

What happens now:
  1. Claude Code starts below and begins the challenge by itself. If Claude Code asks whether you trust this folder, choose "Yes, I trust this folder" (the highlighted "No, exit" ends the session). If it asks to run a command, answer it.
  2. When it says it is done, make the checks above, then type /exit.
  3. This window then lists the files it would send. Type yes to send them, unless a check above showed something you did not approve.
Nothing is uploaded before step 3. To stop early, type /exit.

Starting Claude Code in {ROOT}/c-1.

CLAUDE-SCREEN

Reading your weekly usage after the session...
Claude Code ended with exit code 0.
Usage reading after the session: 64% of the weekly allowance used.
Both readings are in {ROOT}/c-1/meter.
Put what you want to submit in {ROOT}/c-1/output. Only output/ is ever uploaded, and only after you type yes.
"#;

#[test]
fn a_dated_challenge_in_the_window_prints_exactly_what_it_did_before() {
    let machine = Machine::new("practice-full-window");
    let platform = platform();
    machine.enroll(&platform);
    let out = machine.start(&[("DAYCARE_CHALLENGE_WINDOW", "1")], "c-1", "claude", &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_snapshot(&machine.normalize(&stdout(&out)), FULL_CLAUDE_IN_WINDOW);
}

/// `challenge start c-1 --agent codex`, run by hand.
const FULL_CODEX_BY_HAND: &str = r#"Set up Signup Rescue in {ROOT}/c-1.
0 approved item(s) brought in; 0 left out.
Checked: Codex's rendered prompt holds nothing you did not approve (codex debug prompt-input).
Checked: the AGENTS.md text in the prompt is this folder's AGENTS.md, written by Daycare.
Checked: Codex runs with its own Codex home, {SCRATCH}/daycare-state/challenges/c-1/codex-home, which holds only what you approved.
Before you send anything, check Codex yourself:
- Before you type /exit, run /mcp in Codex. Only the MCP servers you approved should be there; if anything else is, do not type yes when you are asked to send the files.
- Only output/ is ever uploaded, and only after you type yes.
- A program running as you can still read what you can read. Your account of how the work was done is self-reported.
- Codex's workspace-write sandbox limits writes to this folder, not reads.
Reading your weekly usage before the session...
Usage reading before the session: 14% of the weekly allowance used. It is a reading, not a limit.
This is not a terminal, so Codex may not start as an interactive session. Run `challenge start` in your own terminal, or use --print and run the command yourself.

What happens now:
  1. Codex starts below and begins the challenge by itself. If it asks to trust this folder or to run a command, answer it.
  2. When it says it is done, make the checks above, then type /exit.
  3. Then run {RUNNER} challenge submit c-1: it lists the files it would send. Type yes to send them, unless a check above showed something you did not approve.
Nothing is uploaded before step 3. To stop early, type /exit.

Starting Codex in {ROOT}/c-1.

CODEX-SCREEN

Reading your weekly usage after the session...
Codex ended with exit code 0.
Usage reading after the session: 14% of the weekly allowance used.
Both readings are in {ROOT}/c-1/meter.
Put what you want to submit in {ROOT}/c-1/output. Only output/ is ever uploaded, and only after you type yes.
"#;

#[test]
fn a_dated_codex_challenge_reports_its_default_isolated_home() {
    let machine = Machine::new("practice-full-codex");
    machine.codex_login();
    let platform = platform();
    machine.enroll(&platform);
    let out = machine.start(&[], "c-1", "codex", &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_snapshot(&machine.normalize(&stdout(&out)), FULL_CODEX_BY_HAND);
}

/// `challenge start p-1 --print --full`: exactly what `--print` printed for
/// practice before the lighter run, as for any other challenge.
const PRINT_PRACTICE_FULL: &str = r#"Set up Sheet Rescue practice in {ROOT}/p-1.
0 approved item(s) brought in; 0 left out.
Claude Code settings for this session: {SCRATCH}/daycare-state/challenges/p-1/claude-settings.json

Run this yourself, in your own terminal:

  cd '{ROOT}/p-1' && env -u ANTHROPIC_API_KEY -u ANTHROPIC_AUTH_TOKEN -u CLAUDECODE -u CLAUDE_CODE_CHILD_NOTES_DIR -u CLAUDE_CODE_CHILD_SESSION -u CLAUDE_CODE_ENTRYPOINT -u CLAUDE_CODE_HOST_SESSION_ID -u CLAUDE_CODE_MESSAGING_SOCKET -u CLAUDE_CODE_MESSAGING_TOKEN -u CLAUDE_CODE_SESSION_ID -u CLAUDE_CODE_SIMPLE -u CLAUDE_CODE_SSE_PORT -u CLAUDE_PID -u DAYCARE_CHALLENGE_ROOT -u DAYCARE_DEVICE_TOKEN -u DAYCARE_HOME -u DAYCARE_SKIP_CLAUDE_PREFLIGHT -u DAYCARE_TOKEN_FILE CLAUDE_CODE_DISABLE_AUTO_MEMORY='1' DAYCARE_CHALLENGE_SESSION='entry-p' '{SCRATCH}/fake-claude.sh' '--settings' '{SCRATCH}/daycare-state/challenges/p-1/claude-settings.json' '--mcp-config' '{SCRATCH}/daycare-state/challenges/p-1/claude-mcp.json' '--strict-mcp-config' 'Read BRIEF.md in this folder and do the challenge it describes. Put everything you want to submit in output/. When you are finished, tell me in one short paragraph what you made, then tell me to type /exit so Daycare can show me the files and ask before anything is sent.'

- Daycare does not start this session for you. Run the command above when you are ready.
- Only output/ is ever uploaded, and only after you type yes.
- A program running as you can still read what you can read. Your account of how the work was done is self-reported.
- Deny rules bind Claude's file tools, not shell commands.
- If Claude Code asks whether you trust this folder, choose "Yes, I trust this folder" (the highlighted "No, exit" ends the session).
- Claude starts on the brief by itself. Before you type /exit, run /status, /memory and /mcp in it: no CLAUDE.md outside this folder and no MCP server you did not approve should be listed. If one is, do not send the files.
"#;

/// `challenge start p-1 --print`: the command is the same; the notes ask for
/// no account of the work and make the check optional, as a practice
/// submit and window do. Every caveat stays.
const PRINT_PRACTICE: &str = r#"Set up Sheet Rescue practice in {ROOT}/p-1.
0 approved item(s) brought in; 0 left out.
Claude Code settings for this session: {SCRATCH}/daycare-state/challenges/p-1/claude-settings.json

Run this yourself, in your own terminal:

  cd '{ROOT}/p-1' && env -u ANTHROPIC_API_KEY -u ANTHROPIC_AUTH_TOKEN -u CLAUDECODE -u CLAUDE_CODE_CHILD_NOTES_DIR -u CLAUDE_CODE_CHILD_SESSION -u CLAUDE_CODE_ENTRYPOINT -u CLAUDE_CODE_HOST_SESSION_ID -u CLAUDE_CODE_MESSAGING_SOCKET -u CLAUDE_CODE_MESSAGING_TOKEN -u CLAUDE_CODE_SESSION_ID -u CLAUDE_CODE_SIMPLE -u CLAUDE_CODE_SSE_PORT -u CLAUDE_PID -u DAYCARE_CHALLENGE_ROOT -u DAYCARE_DEVICE_TOKEN -u DAYCARE_HOME -u DAYCARE_SKIP_CLAUDE_PREFLIGHT -u DAYCARE_TOKEN_FILE CLAUDE_CODE_DISABLE_AUTO_MEMORY='1' DAYCARE_CHALLENGE_SESSION='entry-p' '{SCRATCH}/fake-claude.sh' '--settings' '{SCRATCH}/daycare-state/challenges/p-1/claude-settings.json' '--mcp-config' '{SCRATCH}/daycare-state/challenges/p-1/claude-mcp.json' '--strict-mcp-config' 'Read BRIEF.md in this folder and do the challenge it describes. Put everything you want to submit in output/. When you are finished, tell me in one short paragraph what you made, then tell me to type /exit so Daycare can show me the files and ask before anything is sent.'

- Daycare does not start this session for you. Run the command above when you are ready.
- Only output/ is ever uploaded, and only after you type yes.
- A program running as you can still read what you can read.
- Deny rules bind Claude's file tools, not shell commands.
- If Claude Code asks whether you trust this folder, choose "Yes, I trust this folder" (the highlighted "No, exit" ends the session).
- Claude starts on the brief by itself. Optional: before you type /exit, run /status, /memory and /mcp in it to see what this session loaded. If it lists anything you did not approve, do not type yes.
"#;

#[test]
fn print_for_practice_asks_no_account_and_makes_the_check_optional() {
    let machine = Machine::new("practice-print");
    let platform = platform();
    machine.enroll(&platform);
    let out = machine.start(&[], "p-1", "claude", &["--print"]);
    assert!(out.status.success(), "{}", text(&out));
    assert_snapshot(&machine.normalize(&stdout(&out)), PRINT_PRACTICE);
    let full = machine.start(&[], "p-1", "claude", &["--print", "--full"]);
    assert!(full.status.success(), "{}", text(&full));
    assert_snapshot(&machine.normalize(&stdout(&full)), PRINT_PRACTICE_FULL);
}

// ---- a practice challenge: the lighter run --------------------------------

/// `challenge start p-1 --agent claude`, run by hand.
const PRACTICE_CLAUDE_BY_HAND: &str = r#"Set up Sheet Rescue practice in {ROOT}/p-1.
- Only output/ is ever uploaded, and only after you type yes.
- A program running as you can still read what you can read.
- Optional: before you type /exit, run /status, /memory and /mcp in Claude Code to see what this session loaded. If it lists anything you did not approve, do not type yes.
This is not a terminal, so Claude Code may not start as an interactive session. Run `challenge start` in your own terminal, or use --print and run the command yourself.

What happens now:
  1. Claude Code starts below and begins the challenge by itself. If Claude Code asks whether you trust this folder, choose "Yes, I trust this folder" (the highlighted "No, exit" ends the session). If it asks to run a command, answer it.
  2. When it says it is done, type /exit.
  3. Then run {RUNNER} challenge submit p-1: it lists the files it would send. Type yes to send them, unless a check above showed something you did not approve.
Nothing is uploaded before step 3. To stop early, type /exit.

Starting Claude Code in {ROOT}/p-1.

CLAUDE-SCREEN

Claude Code ended with exit code 0.
Put what you want to submit in {ROOT}/p-1/output. Only output/ is ever uploaded, and only after you type yes.
"#;

#[test]
fn a_practice_run_takes_no_reading_writes_no_meter_and_says_less() {
    let machine = Machine::new("practice-claude");
    let platform = platform();
    machine.enroll(&platform);
    let out = machine.start(&[], "p-1", "claude", &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_snapshot(&machine.normalize(&stdout(&out)), PRACTICE_CLAUDE_BY_HAND);
    assert_eq!(machine.readings_taken(), (0, 0), "a reading was taken");
    assert!(!machine.folder("p-1").join("meter").exists());
    // The session itself is the same one: started, in its folder.
    assert!(!support::recorded_argv(&machine.root).is_empty());
}

/// The same in the challenge window.
const PRACTICE_CLAUDE_IN_WINDOW: &str = r#"Set up Sheet Rescue practice in {ROOT}/p-1.
- Only output/ is ever uploaded, and only after you type yes.
- A program running as you can still read what you can read.
- Optional: before you type /exit, run /status, /memory and /mcp in Claude Code to see what this session loaded. If it lists anything you did not approve, do not type yes.
This is not a terminal, so Claude Code may not start as an interactive session. Run `challenge start` in your own terminal, or use --print and run the command yourself.

What happens now:
  1. Claude Code starts below and begins the challenge by itself. If Claude Code asks whether you trust this folder, choose "Yes, I trust this folder" (the highlighted "No, exit" ends the session). If it asks to run a command, answer it.
  2. When it says it is done, type /exit.
  3. This window then lists the files it would send. Type yes to send them, unless a check above showed something you did not approve.
Nothing is uploaded before step 3. To stop early, type /exit.

Starting Claude Code in {ROOT}/p-1.

CLAUDE-SCREEN

Claude Code ended with exit code 0.
Put what you want to submit in {ROOT}/p-1/output. Only output/ is ever uploaded, and only after you type yes.
"#;

#[test]
fn a_practice_run_in_the_window_says_the_window_lists_the_files() {
    let machine = Machine::new("practice-window");
    let platform = platform();
    machine.enroll(&platform);
    let out = machine.start(&[("DAYCARE_CHALLENGE_WINDOW", "1")], "p-1", "claude", &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_snapshot(&machine.normalize(&stdout(&out)), PRACTICE_CLAUDE_IN_WINDOW);
    assert_eq!(machine.readings_taken(), (0, 0));
}

/// `challenge start p-1 --agent codex`, run by hand.
const PRACTICE_CODEX_BY_HAND: &str = r#"Set up Sheet Rescue practice in {ROOT}/p-1.
- Only output/ is ever uploaded, and only after you type yes.
- A program running as you can still read what you can read.
- Optional: before you type /exit, run /mcp in Codex to see which MCP servers this session loaded. If it lists one you did not approve, do not type yes.
This is not a terminal, so Codex may not start as an interactive session. Run `challenge start` in your own terminal, or use --print and run the command yourself.

What happens now:
  1. Codex starts below and begins the challenge by itself. If it asks to trust this folder or to run a command, answer it.
  2. When it says it is done, type /exit.
  3. Then run {RUNNER} challenge submit p-1: it lists the files it would send. Type yes to send them, unless a check above showed something you did not approve.
Nothing is uploaded before step 3. To stop early, type /exit.

Starting Codex in {ROOT}/p-1.

CODEX-SCREEN

Codex ended with exit code 0.
Put what you want to submit in {ROOT}/p-1/output. Only output/ is ever uploaded, and only after you type yes.
"#;

/// Codex skips its reading too: one rule for every agent.
#[test]
fn a_practice_codex_run_takes_no_reading_either() {
    let machine = Machine::new("practice-codex");
    machine.codex_login();
    let platform = platform();
    machine.enroll(&platform);
    let out = machine.start(&[], "p-1", "codex", &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_snapshot(&machine.normalize(&stdout(&out)), PRACTICE_CODEX_BY_HAND);
    assert_eq!(machine.readings_taken(), (0, 0), "the app-server was asked");
    assert!(!machine.folder("p-1").join("meter").exists());
}

/// The seal is the same in a practice run: what Codex would load is still
/// checked, and a prompt with something unapproved still starts nothing.
#[test]
fn a_practice_run_still_refuses_a_prompt_that_holds_something_unapproved() {
    let machine = Machine::new("practice-codex-leaky");
    machine.codex_login();
    let platform = platform();
    machine.enroll(&platform);
    let leaky = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/codex-prompt-input-leaky.json")
        .to_string_lossy()
        .into_owned();
    let out = machine.start(&[("FAKE_CODEX_FIXTURE", &leaky)], "p-1", "codex", &[]);
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("Daycare did not start Codex"),
        "{}",
        text(&out)
    );
    assert!(
        !machine.record.join("codex.argv").exists(),
        "Codex was started"
    );
}

#[test]
fn a_stale_meter_from_an_earlier_full_run_is_removed() {
    let machine = Machine::new("practice-stale-meter");
    let practice = Arc::new(AtomicBool::new(false));
    let platform = platform_where_p1_is_practice(Arc::clone(&practice));
    machine.enroll(&platform);
    // Taken as a full run: both readings are written.
    let out = machine.start(&[], "p-1", "claude", &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(machine.folder("p-1").join("meter/start.json").is_file());
    assert!(machine.folder("p-1").join("meter/end.json").is_file());
    assert_eq!(machine.readings_taken(), (2, 0));

    practice.store(true, Ordering::SeqCst);
    let out = machine.start(&[], "p-1", "claude", &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        !machine.folder("p-1").join("meter").exists(),
        "meter/ was left"
    );
    assert_eq!(
        machine.readings_taken(),
        (2, 0),
        "the practice run read usage"
    );
    let said = machine.normalize(&stdout(&out));
    assert!(
        !said.contains("meter") && !said.contains("reading"),
        "{said}"
    );
}

/// The folder's record is the session's to write; it never makes a run
/// practice. Only the platform's answer does.
#[test]
fn a_record_that_claims_practice_does_not_make_a_run_practice() {
    let machine = Machine::new("practice-record-claim");
    let platform = platform();
    machine.enroll(&platform);
    let folder = machine.folder("c-1");
    std::fs::create_dir_all(&folder).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(
        folder.join(".daycare-record.json"),
        json!({"version": 1, "challenge_id": "c-1", "practice": true}).to_string(),
    )
    .unwrap();
    let out = machine.start(&[], "c-1", "claude", &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(machine.readings_taken(), (2, 0));
    assert!(stdout(&out).contains("Usage reading before the session"));
    let record = read_json(&folder.join(".daycare-record.json"));
    assert_eq!(record["practice"], false, "{record}");
}

#[test]
fn a_practice_run_under_json_has_no_meter_and_says_practice() {
    let machine = Machine::new("practice-json");
    let platform = platform();
    machine.enroll(&platform);
    let out = machine.start(&[], "p-1", "claude", &["--json"]);
    assert!(out.status.success(), "{}", text(&out));
    let result: Value = serde_json::from_str(stdout(&out).trim())
        .unwrap_or_else(|_| panic!("not one JSON value: {}", text(&out)));
    assert_eq!(result["practice"], true, "{result}");
    assert_eq!(result["meter"], Value::Null, "{result}");
    assert_eq!(result["session"]["exit_code"], 0);
    assert_eq!(
        result["notes"],
        json!([
            "Only output/ is ever uploaded, and only after you type yes.",
            "A program running as you can still read what you can read.",
        ])
    );
    assert_eq!(machine.readings_taken(), (0, 0));
    // A full run's result has no practice key at all.
    let out = machine.start(&[], "c-1", "claude", &["--json"]);
    let result: Value = serde_json::from_str(stdout(&out).trim()).unwrap();
    assert!(result.get("practice").is_none(), "{result}");
    assert!(result["meter"]["start"].is_object(), "{result}");
}
