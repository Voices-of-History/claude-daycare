//! Challenge-window quick wins, written from the plan: the agent starts on the
//! brief, the window says what happens, and a sent entry ends with a link.
//! Black-box: the built binary (and the submit library with a scripted prompt),
//! fake agents that only record, a mock platform. No real agent is run.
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
const TOKEN: &str = "qw_token_do_not_leak_1234";
const GRANT: &str = "qw-upload-grant-777";
/// Typed here from the plan, deliberately not imported from the runner.
const MESSAGE: &str = "Read BRIEF.md in this folder and do the challenge it describes. Put everything you want to submit in output/. When you are finished, tell me in one short paragraph what you made, then tell me to type /exit so Daycare can show me the files and ask before anything is sent.";

// ---- the machine -----------------------------------------------------------

/// A fake `codex`: probe (`debug prompt-input`) answers the fixture; the
/// interactive session records its argv and prints a marker.
const FAKE_CODEX: &str = r#"#!/usr/bin/env python3
import json, os, pathlib, sys
record = pathlib.Path('@RECORD@')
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
(record / 'codex.argv').write_text('\n'.join(args) + '\n')
(record / 'codex.env').write_text(''.join(f'{k}={v}\n' for k, v in sorted(os.environ.items())))
print('CODEX-SCREEN', flush=True)
"#;

struct Rig {
    root: PathBuf,
    home: PathBuf,
    daycare: PathBuf,
    tokens: PathBuf,
    path: String,
    claude: PathBuf,
    codex: PathBuf,
    opencode: PathBuf,
    record: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        if let Ok(reached) = std::fs::read_to_string(support::claude_marker(&self.root)) {
            panic!("this test launched a real client: {}", reached.trim());
        }
    }
}

impl Rig {
    fn new(label: &str) -> Rig {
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
        let opencode = support::fake_opencode(&root, &root.join("oc-record"));
        Rig {
            daycare: root.join("daycare-state"),
            tokens: root.join("tokens.json"),
            home,
            path,
            claude,
            codex,
            opencode,
            record,
            root,
        }
    }

    fn challenge_root(&self) -> PathBuf {
        self.home.join("daycare/challenges")
    }

    fn folder(&self) -> PathBuf {
        self.challenge_root().join("c-1")
    }

    fn command(&self) -> Command {
        let mut command = Command::new(BIN);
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

    fn start(&self, env: &[(&str, &str)], agent: &str, extra: &[&str]) -> Output {
        let claude = self.claude.to_string_lossy().into_owned();
        let codex = self.codex.to_string_lossy().into_owned();
        let opencode = self.opencode.to_string_lossy().into_owned();
        let mut args = vec!["challenge", "start", "c-1", "--agent", agent];
        match agent {
            "claude" => args.extend(["--claude-bin", &claude]),
            "codex" => args.extend(["--codex-bin", &codex]),
            _ => args.extend(["--opencode-bin", &opencode, "--model", "openai/gpt-5.5"]),
        }
        args.extend_from_slice(extra);
        self.run(env, &args)
    }

    fn fixture(&self) -> String {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/codex-prompt-input-challenge.json")
            .to_string_lossy()
            .into_owned()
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

fn json_of(out: &Output) -> Value {
    serde_json::from_str(stdout(out).trim()).unwrap_or_else(|_| panic!("not JSON: {}", text(out)))
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

fn recorded(rig: &Rig, name: &str) -> Vec<String> {
    std::fs::read_to_string(rig.record.join(name))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn platform() -> MockPlatform {
    let base: Arc<OnceLock<String>> = Arc::new(OnceLock::new());
    let seen = Arc::clone(&base);
    let platform = MockPlatform::start(move |request: &RecordedRequest| {
        let base = seen.get().cloned().unwrap_or_default();
        let path = request.path.as_str();
        if path.ends_with("/pair/claim") {
            return Response::json(
                200,
                &format!(
                    r#"{{"device_token":"{TOKEN}","device_id":"device-1","actor_id":"actor-1","actor_name":"Pip","mcp_path":"/api/daycare/mcp"}}"#
                ),
            );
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
            let _ = &base;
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
    });
    base.set(platform.base_url.clone()).unwrap();
    platform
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

// ---- item 3: the agent starts on the brief ---------------------------------

#[test]
fn claude_code_gets_the_opening_message_last_and_after_a_flag_without_a_value() {
    let rig = Rig::new("qw-claude-argv");
    let platform = platform();
    rig.enroll(&platform);
    let out = rig.start(&[], "claude", &["--json"]);
    assert!(out.status.success(), "{}", text(&out));
    let argv = support::recorded_argv(&rig.root);
    assert_eq!(argv.last().map(String::as_str), Some(MESSAGE), "{argv:?}");
    let n = argv.len();
    assert_eq!(argv[n - 2], "--strict-mcp-config", "{argv:?}");
    // The variadic --mcp-config takes exactly one path, then another flag.
    let at = argv
        .iter()
        .position(|a| a == "--mcp-config")
        .expect("--mcp-config");
    assert!(argv[at + 1].ends_with(".json") || Path::new(&argv[at + 1]).is_absolute());
    assert!(argv[at + 2].starts_with("--"), "{argv:?}");
    assert_eq!(argv.iter().filter(|a| a.as_str() == MESSAGE).count(), 1);
}

#[test]
fn codex_gets_the_message_last_after_cd_and_sandbox() {
    let rig = Rig::new("qw-codex-argv");
    rig.codex_login();
    let platform = platform();
    rig.enroll(&platform);
    let fixture = rig.fixture();
    let out = rig.start(&[("FAKE_CODEX_FIXTURE", &fixture)], "codex", &["--json"]);
    assert!(out.status.success(), "{}", text(&out));
    let argv = recorded(&rig, "codex.argv");
    assert_eq!(argv.last().map(String::as_str), Some(MESSAGE), "{argv:?}");
    assert_eq!(argv[0], "--cd");
    assert_eq!(argv[2], "--sandbox");
    assert_eq!(argv[3], "workspace-write");
    assert_eq!(argv.iter().filter(|a| a.as_str() == MESSAGE).count(), 1);
}

#[test]
fn opencode_is_never_told_to_read_the_brief() {
    let rig = Rig::new("qw-opencode-argv");
    let platform = platform();
    rig.enroll(&platform);
    let out = rig.start(&[], "opencode", &["--print", "--json"]);
    assert!(out.status.success(), "{}", text(&out));
    let args = strings(&json_of(&out)["launch"]["args"]);
    assert!(!args.is_empty());
    assert!(args.iter().all(|a| !a.contains("BRIEF.md")), "{args:?}");
}

#[test]
fn print_shows_the_message_once_and_the_printed_line_runs_the_same_argv() {
    let rig = Rig::new("qw-print");
    let platform = platform();
    rig.enroll(&platform);
    let printed = rig.start(&[], "claude", &["--print", "--json"]);
    assert!(printed.status.success(), "{}", text(&printed));
    assert!(
        support::recorded_argv(&rig.root).is_empty(),
        "--print started the agent"
    );
    let printed = json_of(&printed);
    let command = printed["launch"]["command"].as_str().unwrap().to_string();
    assert_eq!(command.matches(MESSAGE).count(), 1, "{command}");

    // Run the printed line itself, from the challenge folder.
    let ran = Command::new("sh")
        .arg("-c")
        .arg(&command)
        .current_dir(rig.folder())
        .env("PATH", &rig.path)
        .env("HOME", &rig.home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(ran.status.success(), "{}", text(&ran));
    let argv = support::recorded_argv(&rig.root);
    assert_eq!(argv, strings(&printed["launch"]["args"]));
    assert_eq!(argv.last().map(String::as_str), Some(MESSAGE));
}

#[test]
fn the_banner_precedes_the_agent_and_step_three_follows_the_window_variable() {
    let rig = Rig::new("qw-banner");
    let platform = platform();
    rig.enroll(&platform);

    // By hand: step 3 names the submit command.
    let out = rig.start(&[], "claude", &[]);
    assert!(out.status.success(), "{}", text(&out));
    let by_hand = stdout(&out);
    in_order(
        &by_hand,
        &[
            "What happens now:",
            "1.",
            "begins the challenge by itself",
            "2.",
            "make the checks above",
            "/exit",
            "3.",
            "challenge submit c-1: it lists the files it would send. Type yes to send them, \
             unless a check above showed something you did not approve.",
            "Nothing is uploaded before step 3",
            "CLAUDE-SCREEN",
        ],
    );

    // In the challenge window: the window lists the files, no command named.
    let out = rig.start(&[("DAYCARE_CHALLENGE_WINDOW", "1")], "claude", &[]);
    assert!(out.status.success(), "{}", text(&out));
    let window = stdout(&out);
    in_order(
        &window,
        &[
            "What happens now:",
            "3.",
            "window",
            "lists the files it would send",
            "Nothing is uploaded before step 3",
            "CLAUDE-SCREEN",
        ],
    );
    assert!(!window.contains("challenge submit c-1:"), "{window}");
    // The agent never inherits the window marker.
    let env = support::recorded_env(&rig.root);
    assert!(!env.contains_key("DAYCARE_CHALLENGE_WINDOW"), "{env:?}");
}

#[test]
fn the_practice_alias_resolves_for_show_and_for_start() {
    let rig = Rig::new("qw-alias");
    let platform = platform();
    rig.enroll(&platform);
    let shown = rig.run(&[], &["challenge", "show", "practice", "--json"]);
    assert!(shown.status.success(), "{}", text(&shown));
    assert!(text(&shown).contains("Signup Rescue"), "{}", text(&shown));
    assert!(
        platform
            .requests()
            .iter()
            .any(|r| r.path == "/api/daycare/challenges/c-1"),
        "the alias never reached the practice challenge's id"
    );
    let claude = rig.claude.to_string_lossy().into_owned();
    let started = rig.run(
        &[],
        &[
            "challenge",
            "start",
            "practice",
            "--agent",
            "claude",
            "--claude-bin",
            &claude,
        ],
    );
    assert!(started.status.success(), "{}", text(&started));
    assert!(rig.folder().join(".daycare-record.json").exists());
}

#[test]
fn submit_practice_finds_the_practice_folder_start_made() {
    let rig = Rig::new("qw-alias-submit");
    let platform = platform();
    rig.enroll(&platform);
    let claude = rig.claude.to_string_lossy().into_owned();
    let started = rig.run(
        &[],
        &[
            "challenge",
            "start",
            "practice",
            "--agent",
            "claude",
            "--claude-bin",
            &claude,
        ],
    );
    assert!(started.status.success(), "{}", text(&started));
    // No terminal here, so submit stops at its own check; it must get past
    // the alias and the folder lookup first.
    let out = rig.run(&[], &["challenge", "submit", "practice"]);
    let all = text(&out);
    assert!(!all.contains("no practice challenge"), "{all}");
    assert!(!all.contains("no challenge folder"), "{all}");
    assert!(!all.contains("not a challenge id"), "{all}");
}

// ---- items 3 and 12: submit ------------------------------------------------

#[derive(Default)]
struct World {
    base: String,
    versions: u64,
    refuse_upload: bool,
    /// The slug the platform answers for the challenge.
    slug: Option<&'static str>,
}

fn submit_platform() -> (MockPlatform, Arc<Mutex<World>>) {
    let world = Arc::new(Mutex::new(World {
        slug: Some("signup-rescue"),
        ..World::default()
    }));
    let seen = Arc::clone(&world);
    let base: Arc<OnceLock<String>> = Arc::new(OnceLock::new());
    let seen_base = Arc::clone(&base);
    let platform = MockPlatform::start(move |request: &RecordedRequest| {
        let mut world = seen.lock().unwrap();
        world.base = seen_base.get().cloned().unwrap_or_default();
        let path = request.path.as_str();
        if request.method == "PUT" && path.starts_with("/storage/v1/object/upload/sign/") {
            return if world.refuse_upload {
                Response::json(403, r#"{"error":"bad grant"}"#)
            } else {
                Response::json(200, r#"{"Key":"x"}"#)
            };
        }
        if request.method == "GET" && path == "/api/daycare/challenges/c-1" {
            return Response::json(
                200,
                &json!({"id":"c-1","slug":world.slug,"title":"Signup Rescue","state":"open",
                    "closes_at":"2099-11-20T00:00:00Z",
                    "limits":{"upload_folder":"output","max_files":100,"max_file_bytes":26214400,
                        "max_total_bytes":47185920,"test_budget":null,"allowed_extensions":null},
                    "inputs":[]})
                .to_string(),
            );
        }
        if request.method == "POST" && path == "/api/daycare/challenges/c-1/submissions" {
            world.versions += 1;
            let version = world.versions;
            let uploads: Vec<Value> = request.json()["files"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| {
                    let p = f["path"].as_str().unwrap();
                    let storage = format!("entries/entry-1/v{version}/{p}");
                    json!({"path": p, "storage_path": storage, "token": GRANT,
                        "signed_url": format!("{}/storage/v1/object/upload/sign/b/{storage}?token={GRANT}", world.base)})
                })
                .collect();
            return Response::json(
                201,
                &json!({"submission_id":format!("sub-{version}"),"entry_id":"entry-1",
                    "version":version,"uploads":uploads})
                .to_string(),
            );
        }
        if request.method == "POST" && path.ends_with("/confirm") {
            return Response::json(
                200,
                &format!(
                    r#"{{"ok":true,"entry_id":"entry-1","version":{}}}"#,
                    world.versions
                ),
            );
        }
        Response::json(404, r#"{"error":"not here"}"#)
    });
    base.set(platform.base_url.clone()).unwrap();
    (platform, world)
}

struct Folder {
    home: PathBuf,
    daycare: PathBuf,
    tokens: PathBuf,
}

impl Folder {
    fn new(label: &str, slug: Option<&str>) -> Folder {
        let root = support::scratch_dir(label);
        let home = root.join("fake-home");
        let folder = home.join("daycare/challenges/c-1");
        std::fs::create_dir_all(folder.join("output")).unwrap();
        let mut record = json!({"version":1,"challenge_id":"c-1","title":"Signup Rescue",
            "entry_id":"entry-1","actor_id":"actor-1"});
        if let Some(slug) = slug {
            record["challenge_slug"] = json!(slug);
        }
        std::fs::write(folder.join(".daycare-record.json"), record.to_string()).unwrap();
        Folder {
            daycare: root.join("daycare-state"),
            tokens: root.join("tokens.json"),
            home,
        }
    }

    fn challenge_root(&self) -> PathBuf {
        self.home.join("daycare/challenges")
    }

    fn put(&self, name: &str, body: &str) {
        std::fs::write(self.challenge_root().join("c-1/output").join(name), body).unwrap();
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
            challenge_root: self.challenge_root(),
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

struct Answers(Vec<&'static str>);

impl Prompt for Answers {
    fn ask(&mut self, _question: &str) -> Option<String> {
        (!self.0.is_empty()).then(|| format!("{}\n", self.0.remove(0)))
    }
}

fn submit_with(
    folder: &Folder,
    platform: &MockPlatform,
    answers: Vec<&'static str>,
) -> (daycare_runner::Result<submit::Submitted>, String) {
    let client = PlatformClient::new(&platform.base_url);
    let uploader = SignedUploader::new();
    let located =
        ChallengeFolder::locate(Some("c-1"), &folder.challenge_root(), Path::new("/")).unwrap();
    let secrets = folder.secrets();
    let mut screen = Vec::new();
    let result = submit::run(
        SubmitRequest {
            platform: &client,
            uploader: &uploader,
            token: TOKEN,
            folder: located,
            secrets: &secrets,
            submitted_at: "2026-11-21T12:00:00Z",
        },
        &mut Answers(answers),
        &mut screen,
    );
    (result, String::from_utf8_lossy(&screen).into_owned())
}

fn is_hex64(word: &str) -> bool {
    word.len() == 64 && word.bytes().all(|b| b.is_ascii_hexdigit())
}

#[test]
fn a_typed_yes_ends_with_sent_and_a_report_link_and_no_hash_on_the_sent_line() {
    let folder = Folder::new("qw-submit-yes", Some("signup-rescue"));
    let (platform, _world) = submit_platform();
    folder.put("entry.html", "<p>hello</p>\n");
    let (result, screen) = submit_with(&folder, &platform, vec!["light", "Claude Code", "yes"]);
    result.unwrap_or_else(|e| panic!("{e}\n{screen}"));
    let base = platform.base_url.trim_end_matches('/');

    let sent = screen
        .lines()
        .find(|l| l.starts_with("Sent: version 1"))
        .unwrap_or_else(|| panic!("no Sent line in {screen}"));
    assert!(sent.contains("1 file"), "{sent}");
    assert!(!sent.split_whitespace().any(is_hex64), "{sent}");
    assert!(
        screen
            .lines()
            .any(|l| l == format!("Your report: {base}/daycare/challenges/signup-rescue/report")),
        "{screen}"
    );
    in_order(
        &screen,
        &[
            "Sent: version 1",
            "Your report:",
            "Your report shows the checks as soon as they have run.",
        ],
    );
    assert!(!screen.contains("Delivered"), "{screen}");
    // The record keeps the hash even though the screen does not show it.
    let record =
        std::fs::read_to_string(folder.challenge_root().join("c-1/.daycare-record.json")).unwrap();
    assert!(record.contains("sha256"), "{record}");
}

#[test]
fn without_a_typed_yes_there_is_no_sent_and_no_report_link() {
    let folder = Folder::new("qw-submit-no", Some("signup-rescue"));
    let (platform, _world) = submit_platform();
    folder.put("entry.html", "<p>hello</p>\n");
    let (_result, screen) = submit_with(&folder, &platform, vec!["light", "Claude Code", "no"]);
    assert!(
        !screen.contains("Sent:") && !screen.contains("Your report:"),
        "{screen}"
    );
    assert!(
        platform
            .requests()
            .iter()
            .all(|r| !r.path.ends_with("/confirm")),
        "a confirm was sent without a yes"
    );
}

#[test]
fn a_challenge_with_no_slug_ends_on_the_challenge_list() {
    // The folder's record still has one: the platform's answer decides.
    let folder = Folder::new("qw-submit-noslug", Some("signup-rescue"));
    let (platform, world) = submit_platform();
    world.lock().unwrap().slug = None;
    folder.put("entry.html", "<p>hello</p>\n");
    let (result, screen) = submit_with(&folder, &platform, vec!["light", "Claude Code", "yes"]);
    result.unwrap_or_else(|e| panic!("{e}\n{screen}"));
    let base = platform.base_url.trim_end_matches('/');
    assert!(
        screen
            .lines()
            .any(|l| l == format!("Your challenges: {base}/daycare/challenges")),
        "{screen}"
    );
    assert!(!screen.contains("/report"), "{screen}");
}

#[test]
fn an_empty_output_folder_says_how_to_start_again() {
    let folder = Folder::new("qw-submit-empty", Some("signup-rescue"));
    let (platform, _world) = submit_platform();
    let (result, screen) = submit_with(&folder, &platform, vec!["light", "Claude Code", "yes"]);
    let message = result.unwrap_err().message().to_string();
    assert!(message.contains("empty"), "{message}");
    assert!(message.contains("challenge start"), "{message}");
    assert!(message.contains("c-1"), "{message}");
    assert!(!screen.contains("Sent:"), "{screen}");
}

#[test]
fn a_refused_upload_reads_cleanly_with_no_double_dots() {
    let folder = Folder::new("qw-submit-refused", Some("signup-rescue"));
    let (platform, world) = submit_platform();
    world.lock().unwrap().refuse_upload = true;
    folder.put("entry.html", "<p>hello</p>\n");
    let (result, screen) = submit_with(&folder, &platform, vec!["light", "Claude Code", "yes"]);
    let message = result.unwrap_err().message().to_string();
    assert!(!message.contains(".."), "{message}");
    assert!(!screen.contains("Sent:"), "{screen}");
}
