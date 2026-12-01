//! The lighter practice run, tested from the plan's decisions.
//!
//! Start and the CLI run the built binary against a mock platform, a fake
//! HOME and a recording fake `claude`/`codex`. Submit drives the library's
//! `submit::run_with` with a recording prompt. No network, no keychain, no
//! model, never a real agent.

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
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use support::{MockPlatform, RecordedRequest, Response};

const BIN: &str = env!("CARGO_BIN_EXE_daycare-runner");
const TOKEN: &str = "practice_light_token_do_not_leak_7001";
const NINE: &str = "9999-12-30T00:00:00.000Z";
const FUTURE: &str = "2099-11-20T00:00:00Z";
const CLAIM: &str = r#"{"device_token":"practice_light_token_do_not_leak_7001","device_id":"device-1","actor_id":"actor-1","actor_name":"Pip","mcp_path":"/api/daycare/mcp"}"#;

/// How the platform describes a challenge's practice-ness.
#[derive(Clone, Copy)]
struct Shape {
    closes_at: &'static str,
    flag: Option<bool>,
}

const BY_CLOSE: Shape = Shape {
    closes_at: NINE,
    flag: None,
};
const BY_FLAG: Shape = Shape {
    closes_at: FUTURE,
    flag: Some(true),
};
const REAL: Shape = Shape {
    closes_at: FUTURE,
    flag: None,
};
const REAL_FLAG_FALSE: Shape = Shape {
    closes_at: FUTURE,
    flag: Some(false),
};
/// A ranked challenge that never closes: the platform's flag says it is not
/// practice, whatever its year-9999 close suggests.
const RANKED_NINE: Shape = Shape {
    closes_at: NINE,
    flag: Some(false),
};

fn detail(id: &str, shape: Shape) -> String {
    let mut v = json!({
        "id": id, "slug": id, "title": "Sheet Rescue", "state": "open",
        "brief_md": "Make the sheet add up.", "closes_at": shape.closes_at,
        "weights": {"vote": 40, "goal": 40, "third": 20},
        "limits": {"upload_folder": "output", "max_files": 100, "max_file_bytes": 26214400,
            "max_total_bytes": 47185920, "test_budget": null, "allowed_extensions": null},
        "inputs": [],
    });
    if let Some(flag) = shape.flag {
        v["practice"] = json!(flag);
    }
    v.to_string()
}

fn start_platform(shape: Arc<Mutex<Shape>>) -> MockPlatform {
    MockPlatform::start(move |r: &RecordedRequest| {
        let p = r.path.as_str();
        if p.ends_with("/pair/claim") {
            return Response::json(200, CLAIM);
        }
        match (r.method.as_str(), p) {
            ("GET", "/api/daycare/challenges") => {
                let s = *shape.lock().unwrap();
                let mut c = json!({"id": "c-1", "slug": "c-1", "title": "Sheet Rescue",
                    "state": "open", "closes_at": s.closes_at});
                if let Some(f) = s.flag {
                    c["practice"] = json!(f);
                }
                Response::json(200, &json!({"challenges": [c]}).to_string())
            }
            ("GET", "/api/daycare/challenges/c-1") => {
                Response::json(200, &detail("c-1", *shape.lock().unwrap()))
            }
            ("POST", "/api/daycare/challenges/c-1/attempts") => {
                Response::json(200, r#"{"entry_id":"entry-1"}"#)
            }
            _ => Response::json(404, r#"{"error":"not here"}"#),
        }
    })
}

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
            home,
            path,
            claude,
            codex,
            record,
            root,
        }
    }

    fn folder(&self, id: &str) -> PathBuf {
        self.home.join("daycare/challenges").join(id)
    }

    fn run(&self, env: &[(&str, &str)], args: &[&str]) -> Output {
        let mut c = Command::new(BIN);
        c.env_clear()
            .env("DAYCARE_HOME", self.root.join("daycare-state"))
            .env("DAYCARE_TOKEN_FILE", self.root.join("tokens.json"))
            .env("DAYCARE_SKIP_CLAUDE_PREFLIGHT", "1")
            .env("DAYCARE_NO_NEW_WINDOW", "1")
            .env(
                "DAYCARE_CHALLENGE_ROOT",
                self.home.join("daycare/challenges"),
            )
            .env("PATH", &self.path)
            .env("HOME", &self.home)
            .stdin(Stdio::null());
        for (k, v) in env {
            c.env(k, v);
        }
        c.args(args).output().expect("run daycare-runner")
    }

    fn enroll(&self, platform: &MockPlatform) {
        let out = self.run(
            &[],
            &["enroll", "--url", &platform.base_url, "--code", "PAIR-1234"],
        );
        assert!(out.status.success(), "{}", text(&out));
    }

    fn start(&self, env: &[(&str, &str)], agent: &str, extra: &[&str]) -> Output {
        let claude = self.claude.to_string_lossy().into_owned();
        let codex = self.codex.to_string_lossy().into_owned();
        let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/codex-prompt-input-challenge.json")
            .to_string_lossy()
            .into_owned();
        let mut args = vec!["challenge", "start", "c-1", "--agent", agent];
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

    /// (Claude usage reads, Codex app-server calls).
    fn readings(&self) -> (usize, usize) {
        let n = |p: PathBuf| {
            std::fs::read_to_string(p)
                .map(|t| t.lines().count())
                .unwrap_or(0)
        };
        (
            n(self.root.join("usage-calls")),
            n(self.record.join("meter-calls")),
        )
    }
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn ready(shape: Shape, label: &str) -> (Machine, MockPlatform, Arc<Mutex<Shape>>) {
    let m = Machine::new(label);
    let shape = Arc::new(Mutex::new(shape));
    let p = start_platform(Arc::clone(&shape));
    m.enroll(&p);
    (m, p, shape)
}

// ---- 1. practice only by the platform's answer ---------------------------

#[test]
fn practice_is_recognised_by_the_flag_or_by_a_year_9999_close() {
    for (label, shape) in [("flag", BY_FLAG), ("close", BY_CLOSE)] {
        let (m, _p, _) = ready(shape, &format!("pl-1-{label}"));
        let out = m.start(&[], "claude", &[]);
        assert!(out.status.success(), "{label}: {}", text(&out));
        assert_eq!(m.readings(), (0, 0), "{label}: a reading was taken");
        assert!(!m.folder("c-1").join("meter").exists(), "{label}");
        assert!(
            !stdout(&out).contains("Usage reading"),
            "{label}: {}",
            stdout(&out)
        );
        // The agent is not told about a meter/ this run never makes.
        let pointer = std::fs::read_to_string(m.folder("c-1").join("CLAUDE.md")).unwrap();
        assert!(!pointer.contains("meter/"), "{label}: {pointer}");
        assert!(
            pointer.contains("Leave `.daycare-record.json` alone"),
            "{pointer}"
        );
    }
}

#[test]
fn a_flag_of_false_on_a_dated_close_is_a_real_challenge() {
    let (m, _p, _) = ready(REAL_FLAG_FALSE, "pl-1-false");
    let out = m.start(&[], "claude", &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(m.readings(), (2, 0));
    assert!(m.folder("c-1").join("meter/start.json").is_file());
}

#[test]
fn a_flag_of_false_on_a_year_9999_close_is_a_ranked_challenge_at_start() {
    let (m, _p, _) = ready(RANKED_NINE, "pl-1-ranked-nine");
    let out = m.start(&[], "claude", &[]);
    assert!(out.status.success(), "{}", text(&out));
    let s = stdout(&out);
    assert_eq!(m.readings(), (2, 0), "{s}");
    assert!(m.folder("c-1").join("meter/start.json").is_file());
    assert!(m.folder("c-1").join("meter/end.json").is_file());
    assert!(
        s.contains("Before you send anything, check Claude Code yourself:"),
        "{s}"
    );
    assert!(s.contains("make the checks above, then type /exit."), "{s}");
    assert!(!s.contains("Optional:"), "{s}");
    let pointer = std::fs::read_to_string(m.folder("c-1").join("CLAUDE.md")).unwrap();
    assert!(
        pointer.contains("Leave `.daycare-record.json` and `meter/` alone"),
        "{pointer}"
    );
    // The folder's record does not call it practice either, so `challenge
    // submit practice` never finds it.
    let record: Value = serde_json::from_slice(
        &std::fs::read(m.folder("c-1").join(".daycare-record.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(record["practice"], false, "{record}");
    let json = m.start(&[], "claude", &["--json"]);
    let v: Value = serde_json::from_str(stdout(&json).trim()).unwrap();
    assert!(v["meter"]["start"].is_object(), "{v}");
    assert!(v.get("practice").is_none(), "{v}");
}

#[test]
fn practice_never_resolves_to_a_ranked_challenge_that_never_closes() {
    let (m, _p, _) = ready(RANKED_NINE, "pl-1-ranked-alias");
    let out = m.run(
        &[],
        &["challenge", "start", "practice", "--agent", "claude"],
    );
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("there is no practice challenge open right now"),
        "{}",
        text(&out)
    );
    assert_eq!(m.readings(), (0, 0));
    assert!(!m.folder("c-1").exists());
}

#[test]
fn a_record_claiming_practice_on_a_real_challenge_changes_nothing_at_start() {
    let (m, _p, _) = ready(REAL, "pl-1-record");
    let folder = m.folder("c-1");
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
    let out = m.start(&[], "claude", &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(m.readings(), (2, 0));
    assert!(stdout(&out).contains("Before you send anything, check Claude Code yourself:"));
}

// ---- 2. practice start ----------------------------------------------------

#[test]
fn a_stale_meter_dir_is_removed_when_a_practice_run_starts() {
    let (m, _p, shape) = ready(REAL, "pl-2-stale");
    assert!(m.start(&[], "claude", &[]).status.success());
    assert!(m.folder("c-1").join("meter/end.json").is_file());
    *shape.lock().unwrap() = BY_FLAG;
    let out = m.start(&[], "claude", &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        !m.folder("c-1").join("meter").exists(),
        "meter/ was left behind"
    );
    assert_eq!(m.readings(), (2, 0), "the practice run read usage");
}

#[test]
fn json_start_for_practice_has_a_null_meter_and_practice_true() {
    let (m, _p, _) = ready(BY_CLOSE, "pl-2-json");
    let out = m.start(&[], "claude", &["--json"]);
    assert!(out.status.success(), "{}", text(&out));
    let v: Value = serde_json::from_str(stdout(&out).trim()).unwrap();
    assert_eq!(v["meter"], Value::Null, "{v}");
    assert_eq!(v["practice"], true, "{v}");
    assert_eq!(m.readings(), (0, 0));
    // The checks are the window's: one, and optional.
    let manual = v["verification"]["manual"].as_array().unwrap();
    assert_eq!(manual.len(), 1, "{v}");
    assert!(manual[0].as_str().unwrap().starts_with("Optional: "), "{v}");
    // Under --full, every check, as for any other challenge.
    let full = m.start(&[], "claude", &["--json", "--full"]);
    let v: Value = serde_json::from_str(stdout(&full).trim()).unwrap();
    let manual = v["verification"]["manual"].as_array().unwrap();
    assert_eq!(manual.len(), 3, "{v}");
    assert!(manual
        .iter()
        .all(|c| !c.as_str().unwrap().starts_with("Optional")));
}

#[test]
fn codex_practice_takes_no_reading_and_writes_no_meter() {
    let (m, _p, _) = ready(BY_CLOSE, "pl-2-codex");
    m.codex_login();
    let out = m.start(&[], "codex", &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(m.readings(), (0, 0));
    assert!(!m.folder("c-1").join("meter").exists());
}

// ---- 3. practice window ---------------------------------------------------

#[test]
fn the_practice_window_keeps_the_safeguards_and_one_optional_check() {
    let (m, _p, _) = ready(BY_CLOSE, "pl-3-claude");
    let out = m.start(&[("DAYCARE_CHALLENGE_WINDOW", "1")], "claude", &[]);
    assert!(out.status.success(), "{}", text(&out));
    let s = stdout(&out);
    for needle in [
        "Only output/ is ever uploaded, and only after you type yes.",
        "A program running as you can still read what you can read.",
        "/status",
        "/memory",
        "/mcp",
        "do not type yes",
        "When it says it is done, type /exit.",
    ] {
        assert!(s.contains(needle), "{needle:?} missing:\n{s}");
    }
    for gone in [
        "self-reported",
        "Before you send anything, check",
        "make the checks above",
        "Deny rules bind",
    ] {
        assert!(!s.contains(gone), "{gone:?} present:\n{s}");
    }
    // Exactly one check line, and it is optional.
    let checks: Vec<&str> = s.lines().filter(|l| l.contains("/status")).collect();
    assert_eq!(checks.len(), 1, "{s}");
    assert!(checks[0].contains("Optional"), "{}", checks[0]);
    // The agent still starts with the opening message.
    let argv = support::recorded_argv(&m.root).join(" ");
    assert!(argv.contains("Read BRIEF.md"), "{argv}");
}

#[test]
fn the_practice_window_for_codex_names_only_mcp() {
    let (m, _p, _) = ready(BY_CLOSE, "pl-3-codex");
    m.codex_login();
    let out = m.start(&[("DAYCARE_CHALLENGE_WINDOW", "1")], "codex", &[]);
    assert!(out.status.success(), "{}", text(&out));
    let s = stdout(&out);
    assert!(s.contains("/mcp"), "{s}");
    assert!(s.contains("do not type yes"), "{s}");
    assert!(!s.contains("/status") && !s.contains("/memory"), "{s}");
    assert!(s.contains("A program running as you can still read what you can read."));
    assert!(!s.contains("self-reported"));
    assert!(s.contains("When it says it is done, type /exit."));
    let argv = std::fs::read_to_string(m.record.join("codex.argv")).unwrap();
    assert!(argv.contains("Read BRIEF.md"), "{argv}");
}

// ---- 4. --full ------------------------------------------------------------

#[test]
fn full_on_start_restores_readings_and_the_check_block_for_practice() {
    let (m, _p, _) = ready(BY_CLOSE, "pl-4-start");
    let out = m.start(&[], "claude", &["--full"]);
    assert!(out.status.success(), "{}", text(&out));
    let s = stdout(&out);
    assert_eq!(m.readings(), (2, 0));
    assert!(m.folder("c-1").join("meter/start.json").is_file());
    assert!(m.folder("c-1").join("meter/end.json").is_file());
    assert!(
        s.contains("Before you send anything, check Claude Code yourself:"),
        "{s}"
    );
    assert!(s.contains("Usage reading before the session"), "{s}");
    assert!(s.contains("Usage reading after the session"), "{s}");
}

/// Run by hand, a practice start kept whole by `--full` names the submit
/// that keeps it whole too; nothing else names `--full`.
#[test]
fn full_by_hand_names_submit_with_full_and_nothing_else_does() {
    let (m, _p, shape) = ready(BY_CLOSE, "pl-4-by-hand");
    let out = m.start(&[], "claude", &["--full"]);
    assert!(out.status.success(), "{}", text(&out));
    let s = stdout(&out);
    let step = s
        .lines()
        .find(|line| line.starts_with("  3. "))
        .unwrap_or_else(|| panic!("no step 3:\n{s}"));
    assert!(
        step.contains(" challenge submit c-1 --full: it lists the files it would send."),
        "{step}"
    );
    // The same practice run without --full, and any other challenge with
    // it, name no --full anywhere.
    let plain = m.start(&[], "claude", &[]);
    assert!(plain.status.success(), "{}", text(&plain));
    assert!(!text(&plain).contains("--full"), "{}", text(&plain));
    for ranked in [REAL, RANKED_NINE] {
        *shape.lock().unwrap() = ranked;
        let out = m.start(&[], "claude", &["--full"]);
        assert!(out.status.success(), "{}", text(&out));
        assert!(!text(&out).contains("--full"), "{}", text(&out));
        assert!(
            stdout(&out).contains(" challenge submit c-1: it lists the files"),
            "{}",
            stdout(&out)
        );
    }
}

/// The help says what --full does on each command, and that the questions
/// come from submit's.
#[test]
fn the_help_says_submit_needs_full_for_the_questions() {
    let m = Machine::new("pl-4-help");
    let start = text(&m.run(&[], &["challenge", "start", "--help"]));
    assert!(
        start.contains("`challenge submit <id> --full`, which asks the two questions"),
        "{start}"
    );
    assert!(
        !start.contains("keep the usage readings and the two questions at submit"),
        "{start}"
    );
    let submit = text(&m.run(&[], &["challenge", "submit", "--help"]));
    assert!(
        submit.contains("Practice only: ask the two questions and send the usage readings"),
        "{submit}"
    );
}

#[test]
fn full_on_start_with_codex_reads_usage_for_practice() {
    let (m, _p, _) = ready(BY_CLOSE, "pl-4-codex");
    m.codex_login();
    let out = m.start(&[], "codex", &["--full"]);
    assert!(out.status.success(), "{}", text(&out));
    assert!(m.readings().1 > 0, "the app-server was not asked");
}

/// The command a `--new-window` start gives its window, from `--json`.
fn window_command(m: &Machine, extra: &[&str]) -> String {
    let mut args = vec![
        "challenge",
        "start",
        "c-1",
        "--agent",
        "claude",
        "--new-window",
        "--json",
    ];
    args.extend_from_slice(extra);
    let out = m.run(&[], &args);
    assert!(out.status.success(), "{}", text(&out));
    let v: Value = serde_json::from_str(stdout(&out).trim()).unwrap();
    v["command"].as_str().unwrap().to_string()
}

/// Run a window's command the way the window would, on a PATH with no
/// `claude` (so its start fails and it names both commands). With no
/// terminal on stdin it starts no shell and exits 1.
fn run_window(m: &Machine, command: &str) -> String {
    let out = Command::new("sh")
        .arg("-c")
        .arg(command)
        .env_clear()
        .env("DAYCARE_HOME", m.root.join("daycare-state"))
        .env("DAYCARE_TOKEN_FILE", m.root.join("tokens.json"))
        .env("DAYCARE_SKIP_CLAUDE_PREFLIGHT", "1")
        .env("DAYCARE_CHALLENGE_ROOT", m.home.join("daycare/challenges"))
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &m.home)
        .env("SHELL", "/usr/bin/true")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    text(&out)
}

#[test]
fn new_window_passes_full_through_only_when_asked() {
    let (m, _p, _) = ready(BY_CLOSE, "pl-4-window");
    let plain = window_command(&m, &[]);
    assert!(!plain.contains("--full"), "{plain}");
    assert!(
        plain.ends_with("' 'challenge' 'window' 'c-1' '--agent' 'claude'"),
        "{plain}"
    );
    let full = window_command(&m, &["--full"]);
    assert!(
        full.ends_with("' 'challenge' 'window' 'c-1' '--agent' 'claude' '--full'"),
        "{full}"
    );
    // Every runner command the window runs or suggests carries it: the
    // start fails here, so the window names both.
    let ran = run_window(&m, &full);
    let after = ran
        .split("That did not finish")
        .nth(1)
        .unwrap_or_else(|| panic!("the window did not report a failure:\n{ran}"));
    let commands: Vec<&str> = after
        .lines()
        .filter(|line| line.contains(" challenge "))
        .collect();
    assert_eq!(commands.len(), 2, "{after}");
    assert!(
        commands[0].ends_with(" challenge start c-1 --agent claude --full"),
        "{after}"
    );
    assert!(
        commands[1].ends_with(" challenge submit c-1 --full"),
        "{after}"
    );
    let ran = run_window(&m, &plain);
    assert!(!ran.contains("--full"), "{ran}");
}

#[test]
fn quickstart_has_no_full_and_its_window_never_carries_it() {
    let m = Machine::new("pl-4-quickstart");
    let p = start_platform(Arc::new(Mutex::new(BY_CLOSE)));
    let bin = m.root.join("qs-bin");
    std::fs::create_dir_all(&bin).unwrap();
    support::testdir::write_executable(
        &bin.join("claude"),
        &format!("#!/bin/sh\nexec '{}' \"$@\"\n", m.claude.display()),
    );
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let base = [
        "quickstart",
        "--url",
        p.base_url.as_str(),
        "--code",
        "PAIR-1234",
        "--agent",
        "claude",
    ];
    let mut with_full = base.to_vec();
    with_full.push("--full");
    let out = Command::new(BIN)
        .env_clear()
        .env("HOME", &m.home)
        .env("PATH", &path)
        .env("DAYCARE_HOME", m.root.join("qs-state"))
        .env("DAYCARE_TOKEN_FILE", m.root.join("qs-tokens.json"))
        .env("DAYCARE_NO_NEW_WINDOW", "1")
        .args(&with_full)
        .output()
        .unwrap();
    assert!(!out.status.success(), "--full was accepted by quickstart");
    assert!(text(&out).contains("--full"), "{}", text(&out));
    assert!(
        p.requests()
            .iter()
            .all(|r| !r.path.ends_with("/pair/claim")),
        "a claim was sent"
    );

    let mut json = base.to_vec();
    json.push("--json");
    let out = Command::new(BIN)
        .env_clear()
        .env("HOME", &m.home)
        .env("PATH", &path)
        .env("DAYCARE_HOME", m.root.join("qs-state"))
        .env("DAYCARE_TOKEN_FILE", m.root.join("qs-tokens.json"))
        .env("DAYCARE_NO_NEW_WINDOW", "1")
        .args(&json)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let v: Value = serde_json::from_str(stdout(&out).trim()).unwrap();
    let command = v["command"].as_str().unwrap();
    assert!(command.contains(" 'challenge' 'window' "), "{command}");
    assert!(!command.contains("--full"), "{command}");
}

/// The numbered steps printed before the window opens (here: where it could
/// not open, so the paste line and the same steps).
fn window_steps(out: &Output) -> Vec<String> {
    stdout(out)
        .lines()
        .filter(|line| {
            let line = line.trim_start();
            line.starts_with("1. ") || line.starts_with("2. ") || line.starts_with("3. ")
        })
        .map(|line| line.trim_start().to_string())
        .collect()
}

const PRACTICE_STEP_2: &str = "2. When it says it is done, type /exit.";
const FULL_STEP_2: &str =
    "2. When it says it is done, make the checks the window lists, then type /exit.";

/// The steps printed outside the window agree with the practice window: no
/// check before /exit for a practice run, the checks under --full and for
/// any other challenge.
#[test]
fn the_steps_outside_the_window_agree_with_the_practice_window() {
    let (m, _p, shape) = ready(BY_FLAG, "pl-4-window-steps");
    let start = |id: &str, extra: &[&str]| {
        let mut args = vec![
            "challenge",
            "start",
            id,
            "--agent",
            "claude",
            "--new-window",
        ];
        args.extend_from_slice(extra);
        let out = m.run(&[], &args);
        assert!(out.status.success(), "{}", text(&out));
        window_steps(&out)
    };
    let practice = start("practice", &[]);
    assert_eq!(practice.len(), 3, "{practice:?}");
    assert_eq!(practice[1], PRACTICE_STEP_2);
    assert!(!practice.iter().any(|s| s.contains("make the checks")));
    assert_eq!(start("practice", &["--full"])[1], FULL_STEP_2);
    *shape.lock().unwrap() = REAL;
    assert_eq!(start("c-1", &[])[1], FULL_STEP_2);
    // Nothing was started here: the window would have.
    assert_eq!(m.readings(), (0, 0));
}

/// Quickstart's first screen, always practice, says what its window says.
#[test]
fn quickstart_steps_agree_with_the_practice_window() {
    let m = Machine::new("pl-4-quickstart-steps");
    let p = start_platform(Arc::new(Mutex::new(BY_CLOSE)));
    let bin = m.root.join("qs-bin");
    std::fs::create_dir_all(&bin).unwrap();
    support::testdir::write_executable(
        &bin.join("claude"),
        &format!("#!/bin/sh\nexec '{}' \"$@\"\n", m.claude.display()),
    );
    let out = Command::new(BIN)
        .env_clear()
        .env("HOME", &m.home)
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("DAYCARE_HOME", m.root.join("qs-state"))
        .env("DAYCARE_TOKEN_FILE", m.root.join("qs-tokens.json"))
        .env("DAYCARE_NO_NEW_WINDOW", "1")
        .args([
            "quickstart",
            "--url",
            p.base_url.as_str(),
            "--code",
            "PAIR-1234",
            "--agent",
            "claude",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    let steps = window_steps(&out);
    assert_eq!(steps.len(), 3, "{}", stdout(&out));
    assert_eq!(steps[1], PRACTICE_STEP_2);
    assert!(
        !stdout(&out).contains("make the checks"),
        "{}",
        stdout(&out)
    );
}

// ---- 5. a real challenge is unchanged -------------------------------------

#[test]
fn a_real_challenge_takes_readings_and_prints_the_full_check_block() {
    for agent in ["claude", "codex"] {
        let (m, _p, _) = ready(REAL, &format!("pl-5-{agent}"));
        m.codex_login();
        let out = m.start(&[], agent, &[]);
        assert!(out.status.success(), "{agent}: {}", text(&out));
        let s = stdout(&out);
        assert!(
            s.contains("Before you send anything, check"),
            "{agent}: {s}"
        );
        assert!(
            s.contains("Your account of how the work was done is self-reported."),
            "{agent}: {s}"
        );
        assert!(
            s.contains("Usage reading before the session"),
            "{agent}: {s}"
        );
        assert!(
            s.contains("Usage reading after the session"),
            "{agent}: {s}"
        );
        assert!(
            s.contains("make the checks above, then type /exit."),
            "{agent}: {s}"
        );
        assert!(
            m.folder("c-1").join("meter/start.json").is_file(),
            "{agent}"
        );
        assert!(m.folder("c-1").join("meter/end.json").is_file(), "{agent}");
        let json = m.start(&[], agent, &["--json"]);
        let v: Value = serde_json::from_str(stdout(&json).trim()).unwrap();
        assert!(v["meter"]["start"].is_object(), "{agent}: {v}");
        assert!(v.get("practice").is_none(), "{agent}: {v}");
    }
}

// ---- submit (library) -----------------------------------------------------

struct Platform {
    mock: MockPlatform,
}

fn submit_platform(shape: Shape) -> Platform {
    let versions = Arc::new(Mutex::new(0u64));
    let base: Arc<OnceLock<String>> = Arc::new(OnceLock::new());
    let seen = Arc::clone(&base);
    let mock = MockPlatform::start(move |r: &RecordedRequest| {
        let p = r.path.as_str();
        if r.method == "PUT" && p.starts_with("/storage/v1/object/upload/sign/") {
            return Response::json(200, r#"{"Key":"x"}"#);
        }
        if r.method == "GET" && p == "/api/daycare/challenges/c-1" {
            return Response::json(200, &detail("c-1", shape));
        }
        if r.method == "POST" && p == "/api/daycare/challenges/c-1/submissions" {
            let mut v = versions.lock().unwrap();
            *v += 1;
            let version = *v;
            let b = seen.get().cloned().unwrap_or_default();
            let uploads: Vec<Value> = r.json()["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| {
                    let path = f["path"].as_str().unwrap();
                    let storage = format!("entries/entry-1/v{version}/{path}");
                    json!({"path": path, "storage_path": storage, "token": "g",
                        "signed_url": format!("{b}/storage/v1/object/upload/sign/b/{storage}?token=g")})
                })
                .collect();
            return Response::json(
                201,
                &json!({"submission_id": format!("sub-{version}"), "entry_id": "entry-1",
                    "version": version, "uploads": uploads})
                .to_string(),
            );
        }
        if r.method == "POST" && p.ends_with("/confirm") {
            return Response::json(200, r#"{"ok":true,"entry_id":"entry-1","version":1}"#);
        }
        Response::json(404, r#"{"error":"not here"}"#)
    });
    base.set(mock.base_url.clone()).unwrap();
    Platform { mock }
}

struct Folder {
    home: PathBuf,
    daycare: PathBuf,
    tokens: PathBuf,
}

impl Folder {
    fn new(label: &str, record_says_practice: bool) -> Folder {
        let root = support::scratch_dir(label);
        let home = root.join("fake-home");
        let f = home.join("daycare/challenges/c-1");
        std::fs::create_dir_all(f.join("output")).unwrap();
        std::fs::create_dir_all(f.join("meter")).unwrap();
        std::fs::write(
            f.join(".daycare-record.json"),
            json!({"version": 1, "challenge_id": "c-1", "challenge_slug": "c-1",
                "title": "Sheet Rescue", "entry_id": "entry-1", "actor_id": "actor-1",
                "practice": record_says_practice})
            .to_string(),
        )
        .unwrap();
        std::fs::write(f.join("output/entry.html"), "<p>totals</p>\n").unwrap();
        for (name, used) in [("start", 40.0), ("end", 41.5)] {
            std::fs::write(
                f.join(format!("meter/{name}.json")),
                json!({"version": 1, "reading": name, "ok": true, "used_percentage": used,
                    "taken_at": "2026-11-30T12:00:00Z"})
                .to_string(),
            )
            .unwrap();
        }
        Folder {
            daycare: root.join("daycare-state"),
            tokens: root.join("tokens.json"),
            home,
        }
    }

    fn root(&self) -> PathBuf {
        self.home.join("daycare/challenges")
    }

    fn record(&self) -> Value {
        serde_json::from_slice(
            &std::fs::read(self.root().join("c-1/.daycare-record.json")).unwrap(),
        )
        .unwrap()
    }

    fn secrets(&self) -> SecretSet {
        let layout = Layout::at(&self.daycare);
        let store = FileTokenStore::new(self.tokens.clone());
        let roots = Roots {
            home: self.home.clone(),
            claude_config_dir: self.home.join(".claude"),
            claude_json: self.home.join(".claude.json"),
            codex_home: self.home.join(".codex"),
            agents_home: self.home.join(".agents"),
            opencode_config_dir: self.home.join(".config/opencode"),
            opencode_dot_dir: self.home.join(".opencode"),
            challenge_root: self.root(),
            daycare_root: self.daycare.clone(),
        };
        let credentials = CredentialFiles {
            daycare_token_files: vec![self.tokens.clone()],
            codex_auth: self.home.join(".codex/auth.json"),
            opencode_auth: self.home.join(".local/share/opencode/auth.json"),
            claude_credentials: self.home.join(".claude/.credentials.json"),
        };
        gather_secrets(SecretSources {
            layout: &layout,
            store: &store,
            identity_token: TOKEN,
            roots: &roots,
            credentials: &credentials,
        })
        .unwrap()
    }
}

struct Recording {
    answers: Vec<Option<&'static str>>,
    asked: Vec<String>,
}

impl Prompt for Recording {
    fn ask(&mut self, q: &str) -> Option<String> {
        self.asked.push(q.to_string());
        if self.answers.is_empty() {
            return None;
        }
        self.answers.remove(0).map(|a| format!("{a}\n"))
    }
}

struct Run {
    result: daycare_runner::Result<submit::Submitted>,
    screen: String,
    asked: Vec<String>,
}

fn submit_run(f: &Folder, p: &Platform, full: bool, answers: Vec<Option<&'static str>>) -> Run {
    let client = PlatformClient::new(&p.mock.base_url);
    let uploader = SignedUploader::new();
    let located = ChallengeFolder::locate(Some("c-1"), &f.root(), Path::new("/")).unwrap();
    let secrets = f.secrets();
    let mut prompt = Recording {
        answers,
        asked: Vec::new(),
    };
    let mut screen = Vec::new();
    let result = submit::run_with(
        SubmitRequest {
            platform: &client,
            uploader: &uploader,
            token: TOKEN,
            folder: located,
            secrets: &secrets,
            submitted_at: "2026-11-30T12:30:00Z",
        },
        full,
        &mut prompt,
        &mut screen,
    );
    Run {
        result,
        screen: String::from_utf8_lossy(&screen).into_owned(),
        asked: prompt.asked,
    }
}

fn posted_body(p: &Platform) -> Value {
    let posts: Vec<_> = p
        .mock
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST" && r.path.ends_with("/submissions"))
        .collect();
    assert_eq!(posts.len(), 1, "{} submission POSTs", posts.len());
    posts[0].json()
}

const PRACTICE_LINE: &str =
    "This is a practice run, so there are no questions about how the work was done.";

#[test]
fn practice_submit_asks_only_yes_and_sends_a_fixed_declaration_without_meter() {
    for (label, shape) in [("flag", BY_FLAG), ("close", BY_CLOSE)] {
        let f = Folder::new(&format!("pl-sub-{label}"), false);
        let p = submit_platform(shape);
        let run = submit_run(&f, &p, false, vec![Some("yes")]);
        run.result
            .as_ref()
            .unwrap_or_else(|e| panic!("{label}: {e}\n{}", run.screen));
        assert_eq!(run.asked.len(), 1, "{label}: {:?}", run.asked);
        assert!(run.asked[0].contains("Type yes"), "{:?}", run.asked);
        assert!(
            run.screen.contains(PRACTICE_LINE),
            "{label}: {}",
            run.screen
        );
        let body = posted_body(&p);
        assert_eq!(body["declaration"]["direction"], "not asked (practice run)");
        assert_eq!(body["declaration"]["tools"], json!([]));
        assert!(body["declaration"].get("meter").is_none(), "{body}");
        assert!(body.get("meter").is_none(), "{body}");
        assert!(!body.to_string().contains("used_percentage"), "{body}");
        assert!(f.record().get("meter").is_none(), "{}", f.record());
        // True whether the platform checks a practice entry at once or the
        // team does later.
        assert!(
            run.screen
                .contains("Your report shows the checks as soon as they have run."),
            "{label}: {}",
            run.screen
        );
        assert!(!run.screen.contains("the team"), "{label}: {}", run.screen);
    }
}

#[test]
fn practice_submit_without_a_typed_yes_sends_nothing() {
    for answer in [Some("no"), Some("y"), Some(""), None] {
        let f = Folder::new("pl-sub-no", false);
        let p = submit_platform(BY_CLOSE);
        let run = submit_run(&f, &p, false, vec![answer]);
        assert!(run.result.is_err(), "{answer:?} sent");
        assert_eq!(run.asked.len(), 1, "{answer:?}: {:?}", run.asked);
        let sent: Vec<_> = p
            .mock
            .requests()
            .into_iter()
            .filter(|r| r.method != "GET")
            .map(|r| r.path)
            .collect();
        assert!(sent.is_empty(), "{answer:?}: {sent:?}");
        assert!(!run.screen.contains("Sent:"), "{}", run.screen);
    }
}

#[test]
fn a_record_claiming_practice_on_a_real_challenge_still_gets_both_questions() {
    let f = Folder::new("pl-sub-claim", true);
    let p = submit_platform(REAL);
    let run = submit_run(
        &f,
        &p,
        false,
        vec![Some("light"), Some("Claude Code"), Some("yes")],
    );
    run.result
        .as_ref()
        .unwrap_or_else(|e| panic!("{e}\n{}", run.screen));
    assert_eq!(run.asked.len(), 3, "{:?}", run.asked);
    assert!(!run.screen.contains(PRACTICE_LINE));
    let body = posted_body(&p);
    assert_eq!(body["declaration"]["direction"], "light");
    assert_eq!(body["declaration"]["tools"], json!(["Claude Code"]));
    assert_eq!(
        body["declaration"]["meter"]["start"]["used_percentage"],
        40.0
    );
    assert!(run.screen.contains("self-reported"), "{}", run.screen);
}

/// A practice submit under `--full` that gets no yes says to run it again
/// with `--full`; without it, or on any other challenge, the hint is the one
/// it always was.
#[test]
fn the_retry_hint_keeps_full_only_for_a_practice_run_kept_whole() {
    let runner = daycare_runner::hints::runner();
    let questions_then_no = || vec![Some("light"), Some("Claude Code"), Some("no")];
    for (label, shape, full, answers, again) in [
        (
            "practice-full",
            BY_CLOSE,
            true,
            questions_then_no(),
            "challenge submit --full` again",
        ),
        (
            "practice",
            BY_CLOSE,
            false,
            vec![Some("no")],
            "challenge submit` again",
        ),
        (
            "real-full",
            REAL,
            true,
            questions_then_no(),
            "challenge submit` again",
        ),
        (
            "ranked-nine-full",
            RANKED_NINE,
            true,
            questions_then_no(),
            "challenge submit` again",
        ),
    ] {
        let f = Folder::new(&format!("pl-sub-retry-{label}"), false);
        let p = submit_platform(shape);
        let asked = answers.len();
        let run = submit_run(&f, &p, full, answers);
        assert_eq!(run.asked.len(), asked, "{label}: {:?}", run.asked);
        let error = run
            .result
            .as_ref()
            .err()
            .unwrap_or_else(|| panic!("{label} sent"));
        assert_eq!(
            error.message(),
            format!(
                "you did not type yes, so nothing was sent. Run `{runner} {again} when you are \
                 ready"
            ),
            "{label}"
        );
        assert!(
            p.mock.requests().iter().all(|r| r.method == "GET"),
            "{label}: something was sent"
        );
    }
}

/// Nothing in output/: the way back keeps `--full` the same way.
#[test]
fn an_empty_output_names_start_with_full_only_for_a_practice_run_kept_whole() {
    for (label, shape, full, start) in [
        (
            "practice-full",
            BY_CLOSE,
            true,
            "challenge start c-1 --full",
        ),
        ("practice", BY_CLOSE, false, "challenge start c-1"),
        ("real-full", REAL, true, "challenge start c-1"),
    ] {
        let f = Folder::new(&format!("pl-sub-empty-{label}"), false);
        std::fs::remove_file(f.root().join("c-1/output/entry.html")).unwrap();
        let p = submit_platform(shape);
        let run = submit_run(&f, &p, full, vec![]);
        let error = run
            .result
            .as_ref()
            .err()
            .unwrap_or_else(|| panic!("{label} sent"));
        assert!(error.message().ends_with(start), "{label}: {error}");
        assert!(run.asked.is_empty(), "{label}: {:?}", run.asked);
    }
}

#[test]
fn a_flag_of_false_on_a_year_9999_close_gets_both_questions_and_the_meter_at_submit() {
    let f = Folder::new("pl-sub-ranked-nine", false);
    let p = submit_platform(RANKED_NINE);
    let run = submit_run(
        &f,
        &p,
        false,
        vec![Some("light"), Some("Claude Code"), Some("yes")],
    );
    run.result
        .as_ref()
        .unwrap_or_else(|e| panic!("{e}\n{}", run.screen));
    assert_eq!(run.asked.len(), 3, "{:?}", run.asked);
    assert!(!run.screen.contains(PRACTICE_LINE), "{}", run.screen);
    let body = posted_body(&p);
    assert_eq!(body["declaration"]["direction"], "light");
    assert_eq!(body["declaration"]["tools"], json!(["Claude Code"]));
    assert_eq!(body["declaration"]["meter"]["end"]["used_percentage"], 41.5);
    assert!(f.record().get("meter").is_some(), "{}", f.record());
}

#[test]
fn full_submit_restores_both_questions_and_the_meter_for_practice() {
    let f = Folder::new("pl-sub-full", false);
    let p = submit_platform(BY_CLOSE);
    let run = submit_run(
        &f,
        &p,
        true,
        vec![Some("heavy"), Some("Codex"), Some("yes")],
    );
    run.result
        .as_ref()
        .unwrap_or_else(|e| panic!("{e}\n{}", run.screen));
    assert_eq!(run.asked.len(), 3, "{:?}", run.asked);
    assert!(!run.screen.contains(PRACTICE_LINE));
    let body = posted_body(&p);
    assert_eq!(body["declaration"]["direction"], "heavy");
    assert_eq!(body["declaration"]["tools"], json!(["Codex"]));
    assert_eq!(body["declaration"]["meter"]["end"]["used_percentage"], 41.5);
}

// ---- 6. lifetime text -----------------------------------------------------

/// The runner states no lifetime for a code, so its words stay true whatever
/// lifetime the platform gives one.
#[test]
fn the_pairing_hint_says_a_code_expires_and_names_no_lifetime() {
    let m = Machine::new("pl-6");
    let p = MockPlatform::start(|_| Response::json(404, r#"{"error":"code not found"}"#));
    let out = m.run(&[], &["enroll", "--url", &p.base_url, "--code", "OLD"]);
    assert!(!out.status.success());
    let s = text(&out);
    assert!(
        s.contains(&format!(
            "A setup code works once and expires. If yours was used or has expired, copy a \
             fresh setup prompt from {}/daycare.",
            p.base_url
        )),
        "{s}"
    );
    assert!(!s.contains("minute"), "{s}");
    // Nothing else the runner says to an owner offers a figure.
    for args in [
        ["--help"].as_slice(),
        &["quickstart", "--help"],
        &["enroll", "--help"],
    ] {
        let h = m.run(&[], args);
        for figure in ["10 minutes", "60 minutes"] {
            assert!(!text(&h).contains(figure), "{figure} in {args:?}");
        }
    }
}
