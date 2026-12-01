//! Onboarding quick wins, written from the plan's message tables: which agent
//! is wrong and why, no claim before the agent check passes, a re-run that is
//! safe, and plain platform errors. Black-box: the built binary, an isolated
//! HOME, fake agents on PATH and a mock platform. No real agent is run.
mod support;
use serde_json::json;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
    sync::atomic::{AtomicUsize, Ordering},
};
use support::{MockPlatform, Response};

const BIN: &str = env!("CARGO_BIN_EXE_daycare-runner");
const CLAIM: &str = r#"{"device_token":"fixture-device","device_id":"device-1","actor_id":"actor-1","actor_name":"Pip","mcp_path":"/api/daycare/mcp"}"#;
const SECRETS: [&str; 3] = ["fixture-device", "fixture-access", "fixture-refresh"];
const NOT_CLAIMED: &str = "No pairing code was claimed";
const OTHERS: [&str; 4] = ["OpenCode", "Antigravity", "agy", "opencode"];

struct Rig {
    root: PathBuf,
    platform: MockPlatform,
}

impl Rig {
    fn with<F>(handler: F) -> Rig
    where
        F: Fn(&support::RecordedRequest) -> Response + Send + 'static,
    {
        let root = support::scratch_dir("qw-onboarding");
        fs::create_dir_all(root.join("bin")).unwrap();
        Rig {
            root,
            platform: MockPlatform::start(handler),
        }
    }

    fn new() -> Rig {
        Rig::with(|_| Response::json(200, CLAIM))
    }

    /// First claim succeeds as Pip; every later claim answers `later`.
    fn then(later: (u16, &'static str)) -> Rig {
        let claims = AtomicUsize::new(0);
        Rig::with(move |request| {
            if request.path.ends_with("/pair/claim") && claims.fetch_add(1, Ordering::SeqCst) > 0 {
                return Response::json(later.0, later.1);
            }
            Response::json(200, CLAIM)
        })
    }

    /// A fake `claude` whose `auth status --json` prints `answer` (or exits 1).
    fn claude(&self, answer: Option<&str>) {
        let body = match answer {
            Some(json) => format!("printf '%s\\n' '{json}'"),
            None => "exit 1".to_string(),
        };
        support::testdir::write_executable(
            &self.root.join("bin/claude"),
            &format!("#!/bin/sh\nif [ \"$1\" = --version ]; then echo '2.1.258 (Claude Code)'; exit 0; fi\n{body}\n"),
        );
    }

    fn claude_ready(&self) {
        self.claude(Some(r#"{"loggedIn":true,"subscriptionType":"pro"}"#));
    }

    fn codex_binary(&self) {
        support::testdir::write_executable(
            &self.root.join("bin/codex"),
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'codex-cli 0.158.0'; fi\n",
        );
    }

    fn codex_auth(&self, value: serde_json::Value) {
        let path = self.root.join(".codex/auth.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, value.to_string()).unwrap();
    }

    fn codex_ready(&self) {
        self.codex_binary();
        self.codex_auth(json!({"auth_mode":"chatgpt","tokens":{
            "access_token":"fixture-access","refresh_token":"fixture-refresh","account_id":"fixture-account"}}));
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(BIN);
        cmd.env_clear()
            .env("HOME", &self.root)
            .env("PATH", self.root.join("bin"))
            .env("DAYCARE_HOME", self.root.join("daycare"))
            .env("DAYCARE_TOKEN_FILE", self.root.join("tokens.json"));
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn quickstart(&self, extra: &[&str]) -> Output {
        self.quickstart_at(&self.platform.base_url, extra)
    }

    fn quickstart_at(&self, url: &str, extra: &[&str]) -> Output {
        let mut args = vec![
            "quickstart",
            "--url",
            url,
            "--code",
            "fixture-code",
            "--no-start",
        ];
        args.extend(extra);
        self.run(&args)
    }

    fn claims(&self) -> usize {
        self.platform
            .requests()
            .iter()
            .filter(|request| request.path.ends_with("/pair/claim"))
            .count()
    }

    fn config(&self) -> Vec<u8> {
        fs::read(self.root.join("daycare/config.json")).unwrap_or_default()
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn assert_clean(out: &Output) {
    let all = text(out);
    for secret in SECRETS.iter().chain(["fixture-key"].iter()) {
        assert!(!all.contains(secret), "{secret} printed: {all}");
    }
}

/// A refusal before any claim: failed, said so, and the mock saw no claim.
fn refused(rig: &Rig, out: &Output) -> String {
    let all = text(out);
    assert!(!out.status.success(), "{all}");
    assert!(all.contains(NOT_CLAIMED), "{all}");
    assert_eq!(rig.claims(), 0, "a claim was sent: {all}");
    assert!(!rig.root.join("daycare/config.json").exists(), "{all}");
    assert_clean(out);
    all
}

fn has_all(all: &str, needles: &[&str]) {
    for needle in needles {
        assert!(all.contains(needle), "missing {needle:?} in {all}");
    }
}

fn has_none(all: &str, needles: &[&str]) {
    for needle in needles {
        assert!(!all.contains(needle), "unexpected {needle:?} in {all}");
    }
}

// ---- item 5: which agent, and what is wrong --------------------------------

#[test]
fn claude_missing_names_claude_code_and_the_path_and_nothing_else() {
    let rig = Rig::new();
    let all = refused(&rig, &rig.quickstart(&["--agent", "claude"]));
    has_all(
        &all,
        &["was not found on this computer's PATH", "Claude Code"],
    );
    has_none(&all, &OTHERS);
    has_none(&all, &["Codex"]);
}

#[test]
fn claude_signed_out_says_to_log_in() {
    let rig = Rig::new();
    rig.claude(Some(r#"{"loggedIn":false}"#));
    let all = refused(&rig, &rig.quickstart(&["--agent", "claude"]));
    has_all(
        &all,
        &["installed but not signed in", "/login", "Claude Code"],
    );
    has_none(&all, &OTHERS);
}

#[test]
fn claude_on_a_team_plan_names_the_plan_and_offers_codex() {
    let rig = Rig::new();
    rig.claude(Some(r#"{"loggedIn":true,"subscriptionType":"team"}"#));
    let all = refused(&rig, &rig.quickstart(&["--agent", "claude"]));
    has_all(
        &all,
        &["`team` account", "personal Pro or Max", "--agent codex"],
    );
    has_none(&all, &OTHERS);
}

#[test]
fn claude_with_no_subscription_reads_as_an_api_key_sign_in() {
    let rig = Rig::new();
    rig.claude(Some(r#"{"loggedIn":true}"#));
    let all = refused(&rig, &rig.quickstart(&["--agent", "claude"]));
    has_all(&all, &["API key", "Pro or Max"]);
    has_none(&all, &OTHERS);
}

#[test]
fn claude_that_cannot_be_checked_says_so_and_does_not_say_signed_out() {
    let rig = Rig::new();
    rig.claude(None);
    let all = refused(&rig, &rig.quickstart(&["--agent", "claude"]));
    has_all(&all, &["Could not read Claude Code's sign-in"]);
    has_none(&all, &["installed but not signed in", "API key"]);
}

#[test]
fn codex_missing_names_codex() {
    let rig = Rig::new();
    let all = refused(&rig, &rig.quickstart(&["--agent", "codex"]));
    has_all(&all, &["`codex`) was not found", "Codex"]);
    has_none(&all, &OTHERS);
    has_none(&all, &["Claude Code"]);
}

#[test]
fn codex_without_auth_says_to_sign_in_with_chatgpt() {
    let rig = Rig::new();
    rig.codex_binary();
    let all = refused(&rig, &rig.quickstart(&["--agent", "codex"]));
    has_all(&all, &["not signed in with ChatGPT", "codex login"]);
}

#[test]
fn codex_on_an_api_key_says_so() {
    let rig = Rig::new();
    rig.codex_binary();
    rig.codex_auth(json!({"OPENAI_API_KEY": "fixture-key", "auth_mode": "apikey"}));
    let all = refused(&rig, &rig.quickstart(&["--agent", "codex"]));
    has_all(&all, &["signed in with an API key", "ChatGPT"]);
}

#[test]
fn a_chosen_agent_that_is_not_ready_names_its_reason_and_the_ready_one() {
    let rig = Rig::new();
    rig.claude_ready();
    rig.codex_binary(); // installed, signed out
    let all = refused(&rig, &rig.quickstart(&["--agent", "codex"]));
    has_all(
        &all,
        &["Codex", "not signed in with ChatGPT", "--agent claude"],
    );
    has_none(&all, &OTHERS);
}

#[test]
fn nothing_ready_lists_claude_code_and_codex_one_line_each() {
    let rig = Rig::new();
    let all = refused(&rig, &rig.quickstart(&[]));
    has_all(&all, &["No agent is ready"]);
    let line = |prefix: &str| all.lines().any(|l| l.trim_start().starts_with(prefix));
    assert!(line("Claude Code:"), "{all}");
    assert!(line("Codex:"), "{all}");
    has_none(&all, &OTHERS);
}

#[test]
fn two_ready_agents_ask_for_a_choice_with_both_flags() {
    let rig = Rig::new();
    rig.claude_ready();
    rig.codex_ready();
    let all = refused(&rig, &rig.quickstart(&[]));
    has_all(
        &all,
        &[
            "More than one agent is ready",
            "--agent claude",
            "--agent codex",
        ],
    );
}

// ---- item 5 and 11: no config, the not-paired message ----------------------

#[test]
fn quickstart_without_a_code_points_to_daycare_not_start() {
    let rig = Rig::new();
    rig.claude_ready();
    let out = rig.run(&["quickstart", "--url", &rig.platform.base_url, "--no-start"]);
    let all = text(&out);
    assert!(!out.status.success(), "{all}");
    assert!(all.contains("/daycare"), "{all}");
    assert!(!all.contains("/start"), "{all}");
    assert_eq!(rig.claims(), 0);
}

#[test]
fn a_command_with_no_config_says_not_connected_without_an_os_error() {
    let rig = Rig::new();
    for args in [&["challenge", "list"][..], &["visit", "start"][..]] {
        let out = rig.run(args);
        let all = text(&out);
        assert!(!out.status.success(), "{args:?}: {all}");
        assert!(all.contains("not connected to Claude Daycare yet"), "{all}");
        assert!(all.contains("/daycare"), "{all}");
        assert!(!all.contains("os error"), "{all}");
        assert!(!all.contains("/start"), "{all}");
    }
}

// ---- item 5: platform errors in plain words --------------------------------

#[test]
fn a_500_with_an_html_body_is_plain_and_prints_no_markup() {
    let rig = Rig::with(|_| {
        Response::json(
            500,
            "<html><head><title>Oops</title></head><body><h1>Server error</h1></body></html>",
        )
    });
    rig.claude_ready();
    let out = rig.quickstart(&[]);
    let all = text(&out);
    assert!(!out.status.success(), "{all}");
    has_all(&all, &["problem on its side"]);
    assert!(!all.contains('<') && !all.contains('>'), "{all}");
    assert_clean(&out);
}

#[test]
fn an_unreachable_platform_says_so_and_keeps_the_code_good() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let rig = Rig::new();
    rig.claude_ready();
    let out = rig.quickstart_at(&format!("http://127.0.0.1:{port}"), &[]);
    let all = text(&out);
    assert!(!out.status.success(), "{all}");
    has_all(
        &all,
        &[
            "could not reach Claude Daycare",
            "Check your internet connection",
            "A code that was not used stays good until it expires.",
        ],
    );
    assert_clean(&out);
}

#[test]
fn a_refused_code_on_a_new_computer_fails_and_says_to_get_a_fresh_prompt() {
    let rig = Rig::with(|_| Response::json(404, r#"{"error":"code not found"}"#));
    rig.claude_ready();
    let out = rig.quickstart(&[]);
    let all = text(&out);
    assert_eq!(out.status.code(), Some(1), "{all}");
    has_all(
        &all,
        &[
            "lasts 60 minutes",
            "moving an agent, 10",
            "fresh setup prompt",
        ],
    );
    assert_clean(&out);
}

// ---- item 11: running quickstart again -------------------------------------

#[test]
fn a_used_code_on_a_connected_computer_carries_on_as_the_same_agent() {
    let rig = Rig::then((404, r#"{"error":"code not found"}"#));
    rig.claude_ready();
    let first = rig.quickstart(&[]);
    assert!(first.status.success(), "{}", text(&first));
    let before = rig.config();
    assert!(!before.is_empty());

    let second = rig.quickstart(&[]);
    let all = text(&second);
    assert_eq!(second.status.code(), Some(0), "{all}");
    has_all(&all, &["saved connection for Pip", "Continuing as Pip"]);
    assert_eq!(rig.config(), before, "the config changed");
    assert_eq!(rig.claims(), 2);
    assert_clean(&second);
}

#[test]
fn only_a_404_continues_so_a_409_on_a_connected_computer_fails() {
    let rig = Rig::then((409, r#"{"error":"conflict"}"#));
    rig.claude_ready();
    assert!(rig.quickstart(&[]).status.success());
    let before = rig.config();
    let second = rig.quickstart(&[]);
    assert_eq!(second.status.code(), Some(1), "{}", text(&second));
    assert_eq!(rig.config(), before);
}

#[test]
fn a_fresh_quickstart_says_connected_as_pip_and_has_no_visit_lines() {
    let rig = Rig::new();
    rig.claude_ready();
    let out = rig.quickstart(&[]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{}", text(&out));
    assert!(stdout.contains("Connected as Pip."), "{stdout}");
    has_none(&text(&out), &["visit start", "character:"]);
    assert_clean(&out);
}

// ---- item 9: plain enroll leads with the practice challenge ----------------

#[test]
fn plain_enroll_leads_next_with_the_practice_challenge() {
    let rig = Rig::new();
    rig.claude_ready();
    let out = rig.run(&[
        "enroll",
        "--url",
        &rig.platform.base_url,
        "--code",
        "fixture-code",
    ]);
    let all = text(&out);
    assert!(out.status.success(), "{all}");
    assert!(all.contains("Connected to"), "{all}");
    let practice = all.find("challenge start practice").expect(&all);
    let visit = all.find("visit start").expect(&all);
    assert!(practice < visit, "{all}");
    has_none(&all, &["character:"]);
    assert_clean(&out);
}

// ---- hints use the runner's real path --------------------------------------

#[test]
fn the_no_start_hint_names_the_binary_that_is_running() {
    let rig = Rig::new();
    rig.claude_ready();
    let out = rig.quickstart(&[]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{}", text(&out));
    assert!(stdout.contains(" quickstart again to start."), "{stdout}");
    // Not on PATH here, so the hint is the binary's own path, not a bare name.
    let line = stdout
        .lines()
        .find(|l| l.contains("quickstart again to start."))
        .unwrap();
    assert!(line.contains(BIN), "{line}");
}

#[cfg(unix)]
#[test]
fn the_hint_is_the_bare_name_when_that_name_on_path_is_this_binary() {
    let rig = Rig::new();
    rig.claude_ready();
    std::os::unix::fs::symlink(BIN, rig.root.join("bin/daycare-runner")).unwrap();
    let out = rig.quickstart(&[]);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{}", text(&out));
    assert!(
        stdout.contains("Run daycare-runner quickstart again to start."),
        "{stdout}"
    );
}
