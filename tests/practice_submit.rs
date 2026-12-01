//! `challenge submit` for a practice challenge: one typed yes.
//!
//! A practice run asks no declaration questions and sends a fixed one, the
//! direction `not asked (practice run)` and no tools, with no usage reading.
//! Whether a run is practice is the platform's answer for the challenge, never
//! the folder's record, which the session can write. Without a typed yes
//! nothing is sent, as for every run.
//!
//! Drives the library's `submit::run_with` with a recording prompt and a mock
//! platform. No network, no keychain, no model.

mod support;

use daycare_runner::approval::scan::Roots;
use daycare_runner::approval::Prompt;
use daycare_runner::challenge::scan::{CredentialFiles, SecretSet};
use daycare_runner::challenge::submit::{
    self, gather_secrets, ChallengeFolder, SecretSources, SubmitRequest, PRACTICE_DIRECTION,
};
use daycare_runner::keychain::FileTokenStore;
use daycare_runner::paths::Layout;
use daycare_runner::platform::{PlatformClient, SignedUploader};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use support::{MockPlatform, RecordedRequest, Response};

const TOKEN: &str = "practice_submit_token_do_not_leak_6262";
const GRANT: &str = "practice-upload-grant-818";
/// The close time the platform gives every practice challenge.
const PRACTICE_CLOSES_AT: &str = "9999-12-30T00:00:00.000Z";

/// What the mock platform answers for `c-1`.
#[derive(Default)]
struct World {
    base: String,
    versions: u64,
    /// `c-1` closes in the year 9999, as a practice challenge does.
    practice: bool,
}

fn platform(practice: bool) -> (MockPlatform, Arc<Mutex<World>>) {
    let world = Arc::new(Mutex::new(World {
        practice,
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
            return Response::json(200, r#"{"Key":"x"}"#);
        }
        if request.method == "GET" && path == "/api/daycare/challenges/c-1" {
            let closes_at = if world.practice {
                PRACTICE_CLOSES_AT
            } else {
                "2099-11-20T00:00:00Z"
            };
            return Response::json(
                200,
                &json!({"id":"c-1","slug":"sheet-rescue-practice","title":"Sheet Rescue",
                    "state":"open","closes_at":closes_at,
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

/// A challenge folder `challenge start` made, with `output/entry.html` and,
/// unless told otherwise, the two readings a full start leaves in `meter/`.
struct Folder {
    home: PathBuf,
    daycare: PathBuf,
    tokens: PathBuf,
}

impl Folder {
    fn new(label: &str, record_says_practice: bool) -> Folder {
        let root = support::scratch_dir(label);
        let home = root.join("fake-home");
        let folder = home.join("daycare/challenges/c-1");
        std::fs::create_dir_all(folder.join("output")).unwrap();
        std::fs::create_dir_all(folder.join("meter")).unwrap();
        std::fs::write(
            folder.join(".daycare-record.json"),
            json!({"version": 1, "challenge_id": "c-1", "challenge_slug": "sheet-rescue-practice",
                "title": "Sheet Rescue", "entry_id": "entry-1", "actor_id": "actor-1",
                "practice": record_says_practice})
            .to_string(),
        )
        .unwrap();
        std::fs::write(folder.join("output/entry.html"), "<p>totals</p>\n").unwrap();
        for (name, used) in [("start", 40.0), ("end", 41.5)] {
            std::fs::write(
                folder.join(format!("meter/{name}.json")),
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

    fn challenge_root(&self) -> PathBuf {
        self.home.join("daycare/challenges")
    }

    fn record(&self) -> Value {
        serde_json::from_slice(
            &std::fs::read(self.challenge_root().join("c-1/.daycare-record.json")).unwrap(),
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

/// Answers in order, and every question it was asked.
struct Recording {
    answers: Vec<Option<&'static str>>,
    asked: Vec<String>,
}

impl Prompt for Recording {
    fn ask(&mut self, question: &str) -> Option<String> {
        self.asked.push(question.to_string());
        if self.answers.is_empty() {
            return None;
        }
        self.answers.remove(0).map(|answer| format!("{answer}\n"))
    }
}

struct Run {
    result: daycare_runner::Result<submit::Submitted>,
    screen: String,
    asked: Vec<String>,
}

fn submit(
    folder: &Folder,
    platform: &MockPlatform,
    full: bool,
    answers: Vec<Option<&'static str>>,
) -> Run {
    let client = PlatformClient::new(&platform.base_url);
    let uploader = SignedUploader::new();
    let located =
        ChallengeFolder::locate(Some("c-1"), &folder.challenge_root(), Path::new("/")).unwrap();
    let secrets = folder.secrets();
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

/// The declaration the platform was sent, from the one submission POST.
fn sent_declaration(platform: &MockPlatform) -> Value {
    let posts: Vec<RecordedRequest> = platform
        .requests()
        .into_iter()
        .filter(|r| r.method == "POST" && r.path.ends_with("/submissions"))
        .collect();
    assert_eq!(posts.len(), 1, "{} submission POSTs", posts.len());
    posts[0].json()["declaration"].clone()
}

/// Every request but the challenge record: what a submit sent.
fn sent(platform: &MockPlatform) -> Vec<String> {
    platform
        .requests()
        .into_iter()
        .filter(|r| !(r.method == "GET" && r.path == "/api/daycare/challenges/c-1"))
        .map(|r| format!("{} {}", r.method, r.path))
        .collect()
}

#[test]
fn a_practice_run_asks_only_for_yes_and_sends_the_fixed_declaration() {
    let folder = Folder::new("practice-submit-yes", true);
    let (platform, _world) = platform(true);
    let run = submit(&folder, &platform, false, vec![Some("yes")]);
    run.result
        .as_ref()
        .unwrap_or_else(|e| panic!("{e}\n{}", run.screen));
    assert_eq!(
        run.asked,
        ["Type yes to send these 1 file(s) as your entry: "],
        "{}",
        run.screen
    );
    // Exactly this, and no meter, though meter/ holds two readings.
    assert_eq!(
        sent_declaration(&platform),
        json!({"direction": "not asked (practice run)", "tools": []})
    );
    assert_eq!(PRACTICE_DIRECTION, "not asked (practice run)");
    // The listing and the scan are the same as for any entry.
    for needle in [
        "These 1 file(s), 14 bytes in all, will be sent. Each line is path, bytes, sha256:",
        "  entry.html 14 ",
        "The local secret scan found nothing.",
        "This is a practice run, so there are no questions about how the work was done.",
        "Sent: version 1 of your entry is confirmed (1 file(s)).",
    ] {
        assert!(run.screen.contains(needle), "{needle:?} in {}", run.screen);
    }
    for absent in [
        "How much did you direct",
        "Which tools",
        "usage readings",
        "meter",
    ] {
        assert!(!run.screen.contains(absent), "{absent:?} in {}", run.screen);
    }
    // The record keeps what was sent, and no readings.
    let record = folder.record();
    assert!(record.get("meter").is_none(), "{record}");
    assert_eq!(record["submissions"][0]["direction"], PRACTICE_DIRECTION);
    assert_eq!(record["submissions"][0]["tools"], json!([]));
}

/// The folder's record says practice; the platform says this challenge is a
/// real one. The platform wins: every question, and the readings.
#[test]
fn a_record_that_claims_practice_on_a_real_challenge_still_gets_the_questions() {
    let folder = Folder::new("practice-submit-claimed", true);
    let (platform, _world) = platform(false);
    let run = submit(
        &folder,
        &platform,
        false,
        vec![Some("light"), Some("Claude Code"), Some("yes")],
    );
    run.result
        .as_ref()
        .unwrap_or_else(|e| panic!("{e}\n{}", run.screen));
    assert_eq!(run.asked.len(), 3, "{:?}", run.asked);
    assert!(run.asked[0].starts_with("Type none, light or heavy"));
    assert!(run.asked[1].starts_with("Which tools did it use?"));
    let declaration = sent_declaration(&platform);
    assert_eq!(declaration["direction"], "light");
    assert_eq!(declaration["tools"], json!(["Claude Code"]));
    assert_eq!(declaration["meter"]["start"]["used_percentage"], 40.0);
    assert!(!run.screen.contains("practice run"), "{}", run.screen);
    assert!(folder.record().get("meter").is_some());
}

#[test]
fn a_practice_run_without_a_typed_yes_sends_nothing() {
    for answer in [Some("no"), Some(""), None] {
        let folder = Folder::new("practice-submit-no", true);
        let (platform, _world) = platform(true);
        let run = submit(&folder, &platform, false, vec![answer]);
        let error = run.result.unwrap_err();
        assert!(
            error
                .message()
                .starts_with("you did not type yes, so nothing was sent"),
            "{answer:?}: {error}"
        );
        assert_eq!(run.asked.len(), 1, "{answer:?}: {:?}", run.asked);
        assert!(
            sent(&platform).is_empty(),
            "{answer:?}: {:?}",
            sent(&platform)
        );
        assert!(!run.screen.contains("Sent:"), "{}", run.screen);
        let record = folder.record();
        assert!(record.get("submissions").is_none(), "{record}");
        assert!(record.get("meter").is_none(), "{record}");
    }
}

/// `--full` keeps today's run for a practice challenge: the questions, and
/// the readings `meter/` holds.
#[test]
fn full_asks_the_questions_on_a_practice_challenge_too() {
    let folder = Folder::new("practice-submit-full", true);
    let (platform, _world) = platform(true);
    let run = submit(
        &folder,
        &platform,
        true,
        vec![Some("none"), Some(""), Some("yes")],
    );
    run.result
        .as_ref()
        .unwrap_or_else(|e| panic!("{e}\n{}", run.screen));
    assert_eq!(run.asked.len(), 3, "{:?}", run.asked);
    let declaration = sent_declaration(&platform);
    assert_eq!(declaration["direction"], "none");
    assert_eq!(declaration["tools"], json!([]));
    assert_eq!(declaration["meter"]["end"]["used_percentage"], 41.5);
    assert!(run
        .screen
        .contains("Your usage readings go with your entry, self-reported: before the session 40%, after the session 41.5%."));
}
