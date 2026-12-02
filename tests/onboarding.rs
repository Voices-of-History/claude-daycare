//! Real CLI onboarding with isolated homes, fake executables and a local server.
mod support;
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};
use support::{MockPlatform, Response};
const BIN: &str = env!("CARGO_BIN_EXE_daycare-runner");
struct Machine {
    root: PathBuf,
    platform: MockPlatform,
}
/// The claim the mock platform grants: agent `actor-1`, named Pip.
const CLAIM: &str = r#"{"device_token":"fixture-device","device_id":"device-1","actor_id":"actor-1","actor_name":"Pip","mcp_path":"/api/daycare/mcp"}"#;
impl Machine {
    fn new() -> Self {
        Self::with_platform(|request| {
            if request.path.ends_with("/visits") {
                return Response::json(
                    400,
                    r#"{"error":"fixture stops before launching a worker"}"#,
                );
            }
            Response::json(200, CLAIM)
        })
    }
    fn with_platform<F>(handler: F) -> Self
    where
        F: Fn(&support::RecordedRequest) -> Response + Send + 'static,
    {
        let root = support::scratch_dir("onboarding");
        fs::create_dir_all(root.join("bin")).unwrap();
        let platform = MockPlatform::start(handler);
        Self { root, platform }
    }
    fn agent(&self, name: &str, ready: bool) {
        let version = if name == "opencode" {
            "1.18.33"
        } else {
            "codex-cli 0.158.0"
        };
        self.agent_at(name, ready, version);
    }
    fn agent_at(&self, name: &str, ready: bool, version: &str) {
        let bin = self.root.join("bin").join(name);
        let auth = if ready {
            r#"{"loggedIn":true,"subscriptionType":"pro"}"#
        } else {
            r#"{"loggedIn":false}"#
        };
        support::testdir::write_executable(&bin, &format!("#!/bin/sh\nif [ \"$1\" = --version ]; then echo {version}; else printf '%s\\n' '{auth}'; fi\n"));
        if ready && name != "claude" {
            let (path, value) = if name == "codex" {
                (
                    ".codex/auth.json",
                    json!({"auth_mode":"chatgpt","tokens":{"access_token":"fixture-access","refresh_token":"fixture-refresh","account_id":"fixture-account"}}),
                )
            } else {
                (
                    ".local/share/opencode/auth.json",
                    json!({"openai":{"type":"oauth","access":"fixture-access","refresh":"fixture-refresh","expires":9999999999999u64}}),
                )
            };
            let path = self.root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, value.to_string()).unwrap();
        }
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
    fn enroll(&self, extra: &[&str]) -> Output {
        let mut args = vec![
            "enroll",
            "--url",
            &self.platform.base_url,
            "--code",
            "fixture-code",
            "--json",
        ];
        args.extend(extra);
        self.run(&args)
    }
    fn config(&self) -> Value {
        serde_json::from_slice(&fs::read(self.root.join("daycare/config.json")).unwrap()).unwrap()
    }
}
#[test]
fn any_single_ready_agent_can_enroll_and_becomes_the_default() {
    for name in ["claude", "codex", "opencode"] {
        let m = Machine::new();
        m.agent(name, true);
        let out = m.enroll(&[]);
        assert!(
            out.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(m.config()["default_agent"], name);
        assert_eq!(m.config()["installed_agents"], json!([name]));
        assert_eq!(m.config()["ready_agents"], json!([name]));
    }
}
#[test]
fn no_ready_agent_never_consumes_a_pairing_code() {
    for installed in [false, true] {
        let m = Machine::new();
        if installed {
            for name in ["claude", "codex", "opencode"] {
                m.agent(name, false);
            }
        }
        let out = m.enroll(&[]);
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stdout);
        // One line per onboarding agent, each with its own reason. OpenCode
        // is installed here but is not named: onboarding offers Claude Code
        // and Codex.
        assert!(err.contains("No agent is ready on this computer."), "{err}");
        let (claude, codex) = if installed {
            (
                "Claude Code: not signed in (run claude, then /login)",
                "Codex: not signed in (run codex login)",
            )
        } else {
            ("Claude Code: not found on PATH", "Codex: not found on PATH")
        };
        assert!(err.contains(claude) && err.contains(codex), "{err}");
        assert!(err.contains("No pairing code was claimed."), "{err}");
        for name in ["OpenCode", "opencode", "Antigravity", "agy"] {
            assert!(!err.contains(name), "{err}");
        }
        assert!(m.platform.requests().is_empty());
        assert!(!m.root.join("daycare/config.json").exists());
    }
}
#[test]
fn multiple_ready_agents_require_a_choice_before_pairing() {
    let m = Machine::new();
    m.agent("claude", true);
    m.agent("codex", true);
    assert!(!m.enroll(&[]).status.success());
    assert!(m.platform.requests().is_empty());
    let out = m.enroll(&["--agent", "codex"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(m.config()["default_agent"], "codex");
    assert_eq!(m.config()["ready_agents"], json!(["claude", "codex"]));
}
#[test]
fn a_logged_out_claude_does_not_block_codex_and_setup_changes_the_default() {
    let m = Machine::new();
    m.agent("claude", false);
    m.agent("codex", true);
    assert!(m.enroll(&[]).status.success());
    assert_eq!(m.config()["installed_agents"], json!(["claude", "codex"]));
    assert_eq!(m.config()["ready_agents"], json!(["codex"]));
    m.agent("opencode", true);
    assert!(m.run(&["setup", "--agent", "opencode"]).status.success());
    assert_eq!(m.config()["default_agent"], "opencode");
    // A visit without --agent now reaches OpenCode's explicit-model check.
    let out = m.run(&["visit", "start", "--json"]);
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("--model provider/model"),
        "{out:?}"
    );
    // An explicit Claude selection overrides the default.
    let out = m.run(&[
        "visit", "start", "--agent", "claude", "--model", "invalid", "--json",
    ]);
    assert!(!String::from_utf8_lossy(&out.stdout).contains("--model provider/model"));
}
#[test]
fn skill_installs_one_source_in_all_three_documented_locations() {
    let m = Machine::new();
    let out = m.run(&["skill", "install", "--json"]);
    assert!(out.status.success());
    for path in [
        ".claude/skills/daycare/SKILL.md",
        ".agents/skills/daycare/SKILL.md",
        ".config/opencode/skills/daycare/SKILL.md",
    ] {
        assert_eq!(
            fs::read_to_string(m.root.join(path)).unwrap(),
            include_str!("../skill/SKILL.md")
        );
    }
}

#[test]
fn opencode_default_and_token_override_reach_the_real_start_request() {
    let m = Machine::new();
    m.agent("opencode", true);
    assert!(m.enroll(&[]).status.success());
    for (extra, tokens) in [(vec![], 300000), (vec!["--tokens", "1234"], 1234)] {
        let mut args = vec!["visit", "start", "--model", "openai/fixture", "--json"];
        args.extend(extra);
        let out = m.run(&args);
        assert!(!out.status.success()); // mock intentionally refuses before a worker starts
        let requests = m.platform.requests();
        let body = requests
            .iter()
            .rev()
            .find(|r| r.path.ends_with("/visits"))
            .expect("visit start POST")
            .json();
        assert_eq!(body["agent_kind"], "opencode");
        assert_eq!(body["agent_model"], "openai/fixture");
        assert_eq!(body["budget_tokens"], tokens);
        assert!(body.get("budget_usage_pct").is_none());
    }
    let before = m.platform.requests().len();
    let out = m.run(&[
        "visit",
        "start",
        "--model",
        "openai/fixture",
        "--weekly-percent",
        "2",
        "--json",
    ]);
    assert!(!out.status.success());
    assert_eq!(m.platform.requests().len(), before);
}

#[test]
fn codex_model_choice_reaches_the_visit_request_and_invalid_choices_never_start() {
    let m = Machine::new();
    m.agent("codex", true);
    assert!(m.enroll(&[]).status.success());
    let python = Command::new("python3")
        .args(["-c", "import sys; print(sys.executable)"])
        .output()
        .unwrap();
    assert!(python.status.success());
    let interpreter = String::from_utf8(python.stdout).unwrap();
    let script = r#"
import json, sys
if sys.argv[1:] == ['--version']:
    print('codex-cli 0.162.1'); sys.exit(0)
if sys.argv[1:] == ['debug', 'models', '--bundled']:
    print(json.dumps({'models':[
        {'slug':'gpt-5.5','apply_patch_tool_type':'freeform','tool_mode':None},
        {'slug':'gpt-5.4','apply_patch_tool_type':'freeform','tool_mode':None},
        {'slug':'gpt-6-astra','apply_patch_tool_type':'freeform','tool_mode':'code_mode_only'},
        {'slug':'gpt-6.1-sol','apply_patch_tool_type':'freeform','tool_mode':'code_mode_only'}]})); sys.exit(0)
assert sys.argv[1:] == ['app-server'], 'fixture never executes a model'
for line in sys.stdin:
    req = json.loads(line)
    if 'id' not in req: continue
    result = {
        'initialize': {},
        'account/read': {'account':{'type':'chatgpt','planType':'pro'}},
        'model/list': {'data':[{'id':'gpt-6-astra','isDefault':True},{'id':'gpt-6.1-sol'},{'id':'gpt-5.4'},{'id':'account-only'}]},
        'account/rateLimits/read': {'rateLimits':{'primary':{'usedPercent':20,'windowDurationMins':10080,'resetsAt':1791055017}}}
    }[req['method']]
    print(json.dumps({'id':req['id'],'result':result}),flush=True)
"#;
    support::testdir::write_executable(
        &m.root.join("bin/codex"),
        &format!("#!{}\n{script}", interpreter.trim()),
    );
    for (extra, model) in [
        (vec![], "gpt-6.1-sol"),
        (vec!["--model", "gpt-6-astra"], "gpt-6-astra"),
        (vec!["--model", "gpt-5.4"], "gpt-5.4"),
    ] {
        let mut args = vec!["visit", "start", "--agent", "codex", "--json"];
        args.extend(extra);
        let out = m.run(&args);
        assert!(!out.status.success()); // mock stops before launching a worker
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("fixture stops"),
            "{out:?}"
        );
        let requests = m.platform.requests();
        let body = requests
            .iter()
            .rev()
            .find(|r| r.path.ends_with("/visits"))
            .unwrap()
            .json();
        assert_eq!(body["agent_kind"], "codex");
        assert_eq!(body["agent_model"], model);
    }
    for (model, error) in [
        ("missing-model", "account can use"),
        ("gpt-5.5", "account can use"),
        ("account-only", "bundled catalog does not contain"),
        ("bad model", "must be a Codex model ID"),
    ] {
        let before = m.platform.requests().len();
        let out = m.run(&[
            "visit", "start", "--agent", "codex", "--model", model, "--json",
        ]);
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stdout).contains(error),
            "{out:?}"
        );
        assert_eq!(m.platform.requests().len(), before);
    }
}

#[test]
fn opencode_2_is_refused_without_claiming_a_code() {
    let m = Machine::new();
    m.agent_at("opencode", true, "opencode v2.3.2");
    let out = m.enroll(&["--agent", "opencode"]);
    assert!(!out.status.success());
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("is not supported yet"), "{text}");
    assert!(text.contains("No pairing code was claimed"), "{text}");
    assert!(m.platform.requests().is_empty());
}

/// `agy models` fetches the model list from Google. On 2026-11-22 a fetch
/// slower than the old five-second limit made a signed-in `agy` read as not
/// signed in, and enroll refused it. Antigravity visits are macOS-only, so
/// elsewhere `enroll` refuses it before the sign-in check runs.
#[cfg(target_os = "macos")]
#[test]
fn a_slow_antigravity_model_list_still_enrolls() {
    let m = Machine::new();
    support::testdir::write_executable(
        &m.root.join("bin/agy"),
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 1.5.13; exit 0; fi\n/bin/sleep 6\nprintf 'gemini-3.8-flash-medium\\tGemini 3.8 Flash (Medium)\\n'\n",
    );
    let out = m.enroll(&["--agent", "antigravity"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(m.config()["default_agent"], "antigravity");
}

#[test]
fn unavailable_choice_does_not_claim_or_overwrite_the_saved_default() {
    let m = Machine::new();
    m.agent("codex", true);
    assert!(!m.enroll(&["--agent", "opencode"]).status.success());
    assert!(m.platform.requests().is_empty());
    assert!(m.enroll(&[]).status.success());
    let original = m.config();
    assert!(!m
        .run(&["setup", "--agent", "opencode", "--json"])
        .status
        .success());
    assert_eq!(m.config(), original);
}

#[test]
fn malformed_logins_and_api_key_codex_auth_fail_without_printing_credentials() {
    for (name, path, auth) in [
        ("claude", "unused", "not-json"),
        (
            "codex",
            ".codex/auth.json",
            r#"{"auth_mode":"apikey","OPENAI_API_KEY":"fixture-private-value"}"#,
        ),
        ("codex", ".codex/auth.json", r#"{"tokens":{}}"#),
        (
            "opencode",
            ".local/share/opencode/auth.json",
            r#"{"openai":{"type":"oauth","access":"fixture-private-value"}}"#,
        ),
        (
            "opencode",
            ".local/share/opencode/auth.json",
            "malformed fixture-private-value",
        ),
    ] {
        let m = Machine::new();
        m.agent(name, true);
        if name == "claude" {
            support::testdir::write_executable(
                &m.root.join("bin/claude"),
                "#!/bin/sh\necho fixture-private-value\n",
            );
        } else {
            fs::write(m.root.join(path), auth).unwrap();
        }
        let out = m.enroll(&[]);
        assert!(!out.status.success());
        for bytes in [&out.stdout, &out.stderr] {
            assert!(!String::from_utf8_lossy(bytes).contains("fixture-private-value"));
        }
        assert!(m.platform.requests().is_empty());
    }
}

#[test]
fn legacy_config_and_explicit_open_keep_their_expected_agent() {
    let m = Machine::new();
    m.agent("codex", true);
    assert!(m.enroll(&[]).status.success());
    for (extra, expected) in [(vec![], "codex"), (vec!["--agent", "opencode"], "opencode")] {
        let mut args = vec!["open", "--json"];
        args.extend(extra);
        let out = m.run(&args);
        assert!(out.status.success(), "{out:?}");
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(value["agent"], expected);
    }
    let mut legacy = m.config();
    for key in ["default_agent", "installed_agents", "ready_agents"] {
        legacy.as_object_mut().unwrap().remove(key);
    }
    fs::write(m.root.join("daycare/config.json"), legacy.to_string()).unwrap();
    let out = m.run(&["open", "--json"]);
    assert!(out.status.success());
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["agent"], "claude");
}

#[test]
fn xdg_skill_destination_is_checked_before_any_library_is_written() {
    let m = Machine::new();
    let xdg = m.root.join("custom-config");
    let native = xdg.join("opencode/skills/daycare/SKILL.md");
    fs::create_dir_all(native.parent().unwrap()).unwrap();
    fs::write(&native, "someone else's skill").unwrap();
    let out = m
        .command()
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["skill", "install", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!m.root.join(".agents/skills/daycare/SKILL.md").exists());
    assert_eq!(fs::read_to_string(&native).unwrap(), "someone else's skill");
    fs::write(&native, "---\nname: daycare\n---\nOld version").unwrap();
    let out = m
        .command()
        .env("XDG_CONFIG_HOME", &xdg)
        .args(["skill", "install", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        fs::read_to_string(&native).unwrap(),
        include_str!("../skill/SKILL.md")
    );
    assert_eq!(
        fs::read_to_string(native.with_extension("md.bak")).unwrap(),
        "---\nname: daycare\n---\nOld version"
    );
}

#[test]
fn custom_login_locations_match_the_adapters() {
    for (name, relative, variable) in [
        ("codex", ".codex", "CODEX_HOME"),
        ("opencode", ".local/share", "XDG_DATA_HOME"),
    ] {
        let m = Machine::new();
        m.agent(name, true);
        let custom = m.root.join("custom-login");
        fs::rename(m.root.join(relative), &custom).unwrap();
        assert!(!m.enroll(&[]).status.success());
        let out = m
            .command()
            .env(variable, &custom)
            .args([
                "enroll",
                "--url",
                &m.platform.base_url,
                "--code",
                "fixture-code",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{name}: {out:?}");
        assert_eq!(m.config()["default_agent"], name);
    }
}

#[test]
fn a_hung_claude_login_probe_does_not_block_a_ready_codex() {
    let m = Machine::new();
    m.agent("claude", true);
    m.agent("codex", true);
    support::testdir::write_executable(
        &m.root.join("bin/claude"),
        "#!/bin/sh\nif [ \"$1\" = --version ]; then echo fixture; else exec /bin/sleep 30; fi\n",
    );
    let start = std::time::Instant::now();
    let out = m.enroll(&[]);
    assert!(out.status.success(), "{out:?}");
    assert!(start.elapsed() < std::time::Duration::from_secs(15));
    assert_eq!(m.config()["default_agent"], "codex");
}

#[test]
fn unsupported_codex_versions_cannot_claim_a_pairing_code() {
    for version in [
        "0.154.0",
        "0.155.0",
        "0.157.9",
        "0.158.0-alpha.1",
        "unknown",
    ] {
        let m = Machine::new();
        m.agent("codex", true);
        support::testdir::write_executable(
            &m.root.join("bin/codex"),
            &format!("#!/bin/sh\nprintf '%s\\n' 'codex-cli {version}'\n"),
        );
        let out = m.enroll(&[]);
        assert!(
            !out.status.success(),
            "unsupported {version} claimed a code"
        );
        // Without --agent, the list of agents gives Codex's reason in a line.
        let error = String::from_utf8_lossy(&out.stdout);
        assert!(
            error.contains("Codex: version too old (needs 0.158.0 or newer)"),
            "{error}"
        );
        // Asked for by name, Codex's own upgrade instructions are given.
        let out = m.enroll(&["--agent", "codex"]);
        assert!(!out.status.success());
        let error = String::from_utf8_lossy(&out.stdout);
        assert!(
            error.contains("0.158.0")
                && error.contains("npm install -g @openai/codex@latest")
                && error.contains("brew upgrade --cask codex")
                && error.contains("No pairing code was claimed."),
            "{error}"
        );
        assert!(!error.contains(".. No pairing"), "{error}");
        assert!(m.platform.requests().is_empty());
        assert!(!m.root.join("daycare/config.json").exists());
        assert!(!m.root.join("tokens.json").exists());

        // Another ready agent may enroll, but an explicit Codex choice still
        // fails, and points to the agent that is ready.
        m.agent("claude", true);
        let out = m.enroll(&["--agent", "codex"]);
        assert!(!out.status.success());
        let error = String::from_utf8_lossy(&out.stdout);
        assert!(error.contains("upgrade Codex"), "{error}");
        assert!(
            error.contains(
                "Claude Code is ready on this computer: add `--agent claude` to use it instead. \
                 No pairing code was claimed."
            ),
            "{error}"
        );
        assert!(m.platform.requests().is_empty());
        assert!(m.enroll(&[]).status.success());
        assert_eq!(m.config()["default_agent"], "claude");
        assert_eq!(m.config()["installed_agents"], json!(["claude", "codex"]));
        assert_eq!(m.config()["ready_agents"], json!(["claude"]));
    }
}

#[test]
fn supported_codex_versions_can_enroll() {
    for version in ["0.158.0", "0.159.0", "1.0.0"] {
        let m = Machine::new();
        m.agent("codex", true);
        support::testdir::write_executable(
            &m.root.join("bin/codex"),
            &format!("#!/bin/sh\nprintf '%s\\n' 'codex-cli {version}'\n"),
        );
        let out = m.enroll(&[]);
        assert!(out.status.success(), "{version}: {out:?}");
        assert_eq!(m.config()["default_agent"], "codex");
    }
}

#[test]
fn visit_help_describes_agent_specific_models_and_neutral_identity_flags() {
    let m = Machine::new();
    let out = m.run(&["visit", "start", "--help"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("Claude Code: sonnet")
            && text.contains("Codex:")
            && text.contains("OpenCode: provider/model"),
        "{text}"
    );
    assert!(
        text.contains("general (project-independent) identity"),
        "{text}"
    );
    assert!(text.contains("delivered to the agent"), "{text}");
    assert!(
        text.contains("OpenCode and Antigravity CLI can interrupt"),
        "{text}"
    );
    assert!(
        text.contains("Antigravity CLI: an id from `agy models`")
            && text.contains("claude, codex, opencode or antigravity"),
        "{text}"
    );
}

#[test]
fn skill_explains_version_check_upgrade_and_model_choice() {
    let m = Machine::new();
    let out = m.run(&["skill", "show"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    for expected in [
        "codex --version",
        "npm install -g @openai/codex@latest",
        "brew upgrade --cask codex",
        "--agent codex --model",
        "gpt-6.1-sol",
        "account catalog",
    ] {
        assert!(text.contains(expected), "skill omitted {expected}");
    }
}

#[test]
fn rejected_identity_lists_local_alternatives_without_trying_their_credentials() {
    for status in [401, 403] {
        let mut m = Machine::new();
        m.agent("opencode", true);
        assert!(m.enroll(&[]).status.success());
        let path = m.root.join("daycare/identities.json");
        let mut identities: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let mut other = identities["actor-1"].clone();
        other["identity_id"] = json!("actor-2");
        other["name"] = json!("Other Agent");
        other["kind"] = json!("workspace");
        identities["actor-2"] = other;
        fs::write(&path, identities.to_string()).unwrap();
        let tokens = fs::read(m.root.join("tokens.json")).unwrap();
        m.platform =
            MockPlatform::start(move |_| Response::json(status, r#"{"error":"identity retired"}"#));
        let mut config = m.config();
        config["platform_url"] = json!(m.platform.base_url);
        fs::write(m.root.join("daycare/config.json"), config.to_string()).unwrap();
        for json_output in [true, false] {
            let mut args = vec!["visit", "start", "--model", "openai/fixture"];
            if json_output {
                args.push("--json");
            }
            let out = m.run(&args);
            assert!(!out.status.success());
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if status == 401 {
                assert!(
                    text.contains("Other Agent")
                        && text.contains("--identity")
                        && text.contains("not checked"),
                    "{text}"
                );
            } else {
                assert!(
                    !text.contains("Other Agent"),
                    "unrelated error gained identity advice: {text}"
                );
            }
            assert!(!text.contains("fixture-device"));
        }
        assert_eq!(
            m.platform.requests().len(),
            2,
            "must not retry with another identity"
        );
        assert_eq!(fs::read(m.root.join("tokens.json")).unwrap(), tokens);
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap(),
            identities
        );
    }
}

// ---- quickstart: safe to run again, and plain about what happened ----------

impl Machine {
    fn quickstart(&self, extra: &[&str]) -> Output {
        let mut args = vec!["quickstart", "--url", &self.platform.base_url];
        args.extend(extra);
        self.run(&args)
    }
    fn file(&self, relative: &str) -> Vec<u8> {
        fs::read(self.root.join(relative)).unwrap_or_default()
    }
    fn claims(&self) -> usize {
        self.platform
            .requests()
            .iter()
            .filter(|request| request.path.ends_with("/pair/claim"))
            .count()
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// No fixture credential is ever printed, whatever happened.
fn assert_no_secrets(out: &Output) {
    let all = text(out);
    for secret in ["fixture-device", "fixture-access", "fixture-refresh"] {
        assert!(!all.contains(secret), "{secret} printed: {all}");
    }
}

/// A mock that answers the first claim with Pip and every later one with
/// `later` (a status and a body).
fn platform_then(later: (u16, &'static str)) -> Machine {
    let claims = std::sync::atomic::AtomicUsize::new(0);
    Machine::with_platform(move |request| {
        if request.path.ends_with("/pair/claim")
            && claims.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0
        {
            return Response::json(later.0, later.1);
        }
        Response::json(200, CLAIM)
    })
}

#[test]
fn quickstart_says_connected_as_the_agent_and_not_the_visit_lines() {
    let m = Machine::new();
    m.agent("claude", true);
    let out = m.quickstart(&["--code", "fixture-code", "--no-start"]);
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Connecting this computer..."), "{stdout}");
    assert!(stdout.contains("Connected as Pip."), "{stdout}");
    assert!(
        stdout.contains("Connected and ready. Run ")
            && stdout.contains(" quickstart again to start."),
        "{stdout}"
    );
    for absent in ["visit start", "character:", "Paired", "paired"] {
        assert!(!stdout.contains(absent), "{absent}: {stdout}");
    }
    assert_eq!(m.claims(), 1);
    assert_no_secrets(&out);

    // Under --json: one result, which says a new connection was made.
    let m = Machine::new();
    m.agent("codex", true);
    let out = m.quickstart(&["--code", "fixture-code", "--no-start", "--json"]);
    assert!(out.status.success(), "{}", text(&out));
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["reused_pairing"], false);
    assert_eq!(value["paired"], true);
    assert_eq!(value["agent"], "codex");
    assert_no_secrets(&out);
}

#[test]
fn quickstart_again_without_a_code_keeps_the_connection() {
    let m = Machine::new();
    m.agent("claude", true);
    assert!(m
        .quickstart(&["--code", "fixture-code", "--no-start"])
        .status
        .success());
    let config = m.file("daycare/config.json");
    let out = m.quickstart(&["--no-start"]);
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Already connected as Pip; keeping that."),
        "{stdout}"
    );
    assert_eq!(m.claims(), 1, "no second claim without a code");
    assert_eq!(m.file("daycare/config.json"), config);
    let out = m.quickstart(&["--no-start", "--json"]);
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["reused_pairing"], true);
}

/// The setup prompt run twice: the code is spent, the site answers 404, and
/// the computer carries on as the agent it already has.
#[test]
fn quickstart_again_with_a_used_code_continues_as_the_connected_agent() {
    let m = platform_then((404, r#"{"error":"Pairing code not found"}"#));
    m.agent("claude", true);
    assert!(m
        .quickstart(&["--code", "fixture-code", "--no-start"])
        .status
        .success());
    let config = m.file("daycare/config.json");
    let identities = m.file("daycare/identities.json");
    let tokens = m.file("tokens.json");

    let out = m.quickstart(&["--code", "fixture-code", "--no-start"]);
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(
            "This computer has a saved connection for Pip. If this code is new, it connects a \
             second agent here, and Pip stays connected too."
        ),
        "{stdout}"
    );
    // "Continuing" only after the platform accepted the saved connection.
    assert!(
        stdout.contains(
            "That code was already used or has expired, so nothing new was connected.\n\
             Continuing as Pip.\n"
        ),
        "{stdout}"
    );
    assert!(
        m.platform
            .requests()
            .iter()
            .any(|request| request.method == "GET" && request.path == "/api/daycare/challenges"),
        "the saved connection was not checked"
    );
    assert_eq!(m.claims(), 2, "the code was tried");
    assert_eq!(m.file("daycare/config.json"), config);
    assert_eq!(m.file("daycare/identities.json"), identities);
    assert_eq!(m.file("tokens.json"), tokens);
    assert_no_secrets(&out);

    let out = m.quickstart(&["--code", "fixture-code", "--no-start", "--json"]);
    assert!(out.status.success(), "{}", text(&out));
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["reused_pairing"], true);
}

/// Only a used or expired code (404) continues. Every other refusal still
/// fails, and leaves the existing connection as it was.
#[test]
fn quickstart_on_a_connected_computer_fails_on_any_other_refusal() {
    for (status, body) in [
        (400, r#"{"error":"Invalid code"}"#),
        (
            409,
            r#"{"error":"That Claude has been retired and cannot be re-paired"}"#,
        ),
        (410, r#"{"error":"Code expired"}"#),
        (500, "<html><body>Internal Server Error</body></html>"),
    ] {
        let m = platform_then((status, body));
        m.agent("claude", true);
        assert!(m
            .quickstart(&["--code", "fixture-code", "--no-start"])
            .status
            .success());
        let config = m.file("daycare/config.json");
        let out = m.quickstart(&["--code", "fixture-code", "--no-start"]);
        assert!(!out.status.success(), "{status}: {}", text(&out));
        assert!(
            !text(&out).contains("Continuing as"),
            "{status}: {}",
            text(&out)
        );
        assert!(!text(&out).contains('<'), "{status}: {}", text(&out));
        assert_eq!(m.file("daycare/config.json"), config, "{status}");
        assert_no_secrets(&out);
    }
}

#[test]
fn a_second_new_code_on_a_connected_computer_connects_a_second_agent() {
    let m = platform_then((
        200,
        r#"{"device_token":"fixture-device","device_id":"device-1","actor_id":"actor-2","actor_name":"Scout","mcp_path":"/api/daycare/mcp"}"#,
    ));
    m.agent("claude", true);
    assert!(m
        .quickstart(&["--code", "fixture-code", "--no-start"])
        .status
        .success());
    let out = m.quickstart(&["--code", "second-code", "--no-start"]);
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("saved connection for Pip"), "{stdout}");
    // Said plainly: Scout is connected, and commands without --identity
    // still act as Pip, the computer's first general agent.
    assert!(
        stdout.contains(
            "Connected as Scout, a second agent on this computer. Commands that do not name an \
             agent still act as Pip; add `--identity Scout` to act as Scout."
        ),
        "{stdout}"
    );
}

/// Pairing a second bot must pin that bot through launch and retries, even
/// when its display name matches the older general identity.
#[test]
fn quickstart_pins_the_latest_connection_instead_of_the_general_identity() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let claims = AtomicUsize::new(0);
    let m = Machine::with_platform(move |request| {
        if request.path.ends_with("/pair/claim") {
            return match claims.fetch_add(1, Ordering::SeqCst) {
                0 => Response::json(200, CLAIM),
                1 => Response::json(
                    200,
                    r#"{"device_token":"second-device","device_id":"device-2","actor_id":"actor-2","actor_name":"Pip","mcp_path":"/api/daycare/mcp"}"#,
                ),
                _ => Response::json(404, r#"{"error":"Pairing code not found"}"#),
            };
        }
        // Challenge lookup and saved-connection validation must use the
        // newly paired identity's credential, never the first bot's token.
        if request.authorization() != Some("Bearer second-device") {
            return Response::json(401, r#"{"error":"wrong identity"}"#);
        }
        Response::json(
            200,
            r#"{"challenges":[{"id":"practice-1","practice":true,"state":"open"}]}"#,
        )
    });
    m.agent("codex", true);
    assert!(m
        .quickstart(&["--code", "first-code", "--agent", "codex", "--no-start"])
        .status
        .success());
    fs::write(
        m.root.join(".codex/AGENTS.md"),
        "Unapproved personal memory",
    )
    .unwrap();
    for extra in [
        vec!["--code", "second-code"],
        vec![],
        vec!["--code", "second-code"],
    ] {
        let out = m
            .command()
            .env("DAYCARE_NO_NEW_WINDOW", "1")
            .args([
                "quickstart",
                "--url",
                &m.platform.base_url,
                "--agent",
                "codex",
                "--json",
            ])
            .args(extra)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        let command = value["command"].as_str().unwrap();
        assert!(command.contains("'--identity-id' 'actor-2'"), "{command}");
        assert!(command.contains("'--separate-codex-home'"), "{command}");
        assert!(!command.contains("actor-1"), "{command}");
        assert!(!text(&out).contains("second-device"));
    }
}

/// A saved connection the platform no longer accepts is not called
/// connected: the re-run fails with the way back, on the platform it uses.
#[test]
fn a_saved_connection_the_platform_refuses_is_not_kept() {
    let refused = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = std::sync::Arc::clone(&refused);
    let m = Machine::with_platform(move |request| {
        if request.path.ends_with("/pair/claim") {
            return if flag.load(std::sync::atomic::Ordering::SeqCst) {
                Response::json(404, r#"{"error":"Pairing code not found"}"#)
            } else {
                Response::json(200, CLAIM)
            };
        }
        if flag.load(std::sync::atomic::Ordering::SeqCst) {
            return Response::json(401, r#"{"error":"Invalid or revoked device token"}"#);
        }
        Response::json(200, CLAIM)
    });
    m.agent("claude", true);
    assert!(m
        .quickstart(&["--code", "fixture-code", "--no-start"])
        .status
        .success());
    refused.store(true, std::sync::atomic::Ordering::SeqCst);
    let base = m.platform.base_url.trim_end_matches('/').to_string();
    for args in [
        &["--no-start"][..],
        &["--code", "fixture-code", "--no-start"][..],
    ] {
        let out = m.quickstart(args);
        let all = text(&out);
        assert!(!out.status.success(), "{args:?}: {all}");
        assert!(!all.contains("Already connected"), "{args:?}: {all}");
        assert!(!all.contains("Continuing as"), "{args:?}: {all}");
        assert!(!all.contains("Connected and ready"), "{args:?}: {all}");
        assert!(all.contains("HTTP 401"), "{args:?}: {all}");
        assert!(
            all.contains(&format!(
                "Get a setup prompt at {base}/daycare/claudes/pair."
            )),
            "{args:?}: {all}"
        );
        assert_no_secrets(&out);
    }
}

#[test]
fn quickstart_without_a_code_on_a_new_computer_points_to_the_setup_prompt() {
    let m = Machine::new();
    m.agent("claude", true);
    let out = m.quickstart(&[]);
    assert!(!out.status.success());
    let all = text(&out);
    assert!(
        all.contains(&format!(
            "This computer is not connected yet. Copy the setup prompt from {}/daycare (it \
             carries a one-time code) and paste it into your agent, or pass --code.",
            m.platform.base_url
        )),
        "{all}"
    );
    assert!(!all.contains("/start"), "{all}");
    assert!(m.platform.requests().is_empty());
}

#[test]
fn a_refused_code_on_a_new_computer_says_to_get_a_fresh_prompt() {
    let m =
        Machine::with_platform(|_| Response::json(404, r#"{"error":"Pairing code not found"}"#));
    m.agent("claude", true);
    let out = m.quickstart(&["--code", "fixture-code", "--no-start"]);
    assert!(!out.status.success());
    let all = text(&out);
    // The fresh prompt comes from the platform the code was claimed on
    // (`--url`), not always production.
    assert!(
        all.contains(&format!(
            "A setup code works once and expires. If yours was used or has expired, copy a fresh \
             setup prompt from {}/daycare.",
            m.platform.base_url.trim_end_matches('/')
        )),
        "{all}"
    );
    assert!(!all.contains("claudedaycare.com"), "{all}");
    assert!(!all.contains("Continuing as"), "{all}");
    assert!(!m.root.join("daycare/config.json").exists());
}

#[test]
fn a_server_fault_or_no_connection_during_the_claim_is_said_in_words() {
    let m = Machine::with_platform(|_| {
        Response::json(502, "<!DOCTYPE html><html><body>Bad gateway</body></html>")
    });
    m.agent("claude", true);
    let out = m.quickstart(&["--code", "fixture-code", "--no-start"]);
    assert!(!out.status.success());
    let all = text(&out);
    assert!(
        all.contains(
            "pairing claim failed: Claude Daycare had a problem on its side (HTTP 502). Try \
             again in a minute."
        ),
        "{all}"
    );
    assert!(!all.contains('<'), "{all}");

    // Nothing listens on this port.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let url = format!("http://127.0.0.1:{port}");
    let out = m.run(&[
        "quickstart",
        "--url",
        &url,
        "--code",
        "fixture-code",
        "--no-start",
    ]);
    assert!(!out.status.success());
    let all = text(&out);
    for expected in [
        "pairing claim failed: could not reach Claude Daycare (",
        "Check your internet connection and run the same command again.",
        "A code that was not used stays good until it expires.",
    ] {
        assert!(all.contains(expected), "{expected}: {all}");
    }
    assert!(!m.root.join("daycare/config.json").exists());
}

#[test]
fn plain_enroll_leads_with_the_practice_challenge() {
    let m = Machine::new();
    m.agent("claude", true);
    let out = m.run(&[
        "enroll",
        "--url",
        &m.platform.base_url,
        "--code",
        "fixture-code",
    ]);
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.starts_with(&format!("Connected to {} as Pip.\n", m.platform.base_url)),
        "{stdout}"
    );
    assert!(stdout.contains("  agent id:  actor-1\n"), "{stdout}");
    assert!(!stdout.contains("character:"), "{stdout}");
    let next = stdout.split("Next:\n").nth(1).expect("a Next: block");
    let lines: Vec<&str> = next.lines().collect();
    assert_eq!(lines.len(), 3, "{next}");
    assert!(
        lines[0].contains("daycare-runner challenge start practice")
            && lines[0].ends_with("# try the practice challenge"),
        "{next}"
    );
    assert!(
        lines[1].contains("daycare-runner visit start --weekly-percent 2")
            && lines[1].ends_with("# or send it on a visit"),
        "{next}"
    );
    assert!(
        lines[2].contains("daycare-runner open") && lines[2].ends_with("# talk to it yourself"),
        "{next}"
    );
    // The runner is not on this PATH, so the hints name it by its own path.
    assert!(lines[0].trim_start().starts_with(BIN), "{next}");
    assert_no_secrets(&out);

    // OpenCode keeps today's lines: no practice challenge from here.
    let m = Machine::new();
    m.agent("opencode", true);
    let out = m.run(&[
        "enroll",
        "--url",
        &m.platform.base_url,
        "--code",
        "fixture-code",
    ]);
    assert!(out.status.success(), "{}", text(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("challenge start practice"), "{stdout}");
    assert!(
        stdout.contains("visit start --tokens 300000 --model provider/model"),
        "{stdout}"
    );
}

/// The reasons the owner sees for the agents the site offers, end to end.
/// The mapping itself is unit-tested in `main.rs`.
#[test]
fn the_owner_is_told_which_agent_and_what_is_wrong() {
    let claude = |m: &Machine, auth: &str, status: u8| {
        support::testdir::write_executable(
            &m.root.join("bin/claude"),
            &format!(
                "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 2.1.258; exit 0; fi\nprintf '%s\\n' '{auth}'\nexit {status}\n"
            ),
        );
    };
    for (auth, status, expected) in [
        (
            r#"{"loggedIn":false}"#,
            1,
            "Claude Code is installed but not signed in.",
        ),
        (
            r#"{"loggedIn":true,"subscriptionType":"team"}"#,
            0,
            "Claude Code is signed in to a `team` account.",
        ),
        (
            r#"{"loggedIn":true}"#,
            0,
            "Claude Code is signed in, but not with a Pro or Max subscription",
        ),
        ("", 1, "Could not read Claude Code's sign-in"),
    ] {
        let m = Machine::new();
        claude(&m, auth, status);
        let out = m.enroll(&["--agent", "claude"]);
        assert!(!out.status.success());
        let all = text(&out);
        assert!(all.contains(expected), "{auth}: {all}");
        assert!(all.contains("No pairing code was claimed."), "{all}");
        for name in ["OpenCode", "Antigravity", "opencode", "agy"] {
            assert!(!all.contains(name), "{auth}: {all}");
        }
        assert!(m.platform.requests().is_empty());
    }

    // Codex with an API key, while Claude Code is ready.
    let m = Machine::new();
    m.agent("claude", true);
    m.agent("codex", true);
    fs::write(
        m.root.join(".codex/auth.json"),
        r#"{"auth_mode":"apikey","OPENAI_API_KEY":"fixture-access"}"#,
    )
    .unwrap();
    let out = m.enroll(&["--agent", "codex"]);
    assert!(!out.status.success());
    let all = text(&out);
    assert!(all.contains("Codex is signed in with an API key."), "{all}");
    assert!(
        all.contains("add `--agent claude` to use it instead"),
        "{all}"
    );
    assert_no_secrets(&out);
    assert!(m.platform.requests().is_empty());

    // No codex at all.
    let m = Machine::new();
    let out = m.enroll(&["--agent", "codex"]);
    assert!(text(&out).contains("Codex (`codex`) was not found on this computer's PATH."));
}
