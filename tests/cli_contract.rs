use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::PathBuf,
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const AP: &str = env!("CARGO_BIN_EXE_ap");

struct Sandboxed {
    root: tempfile::TempDir,
    daemon: Option<Child>,
}

impl Sandboxed {
    fn new() -> Self {
        Self {
            root: tempfile::Builder::new()
                .prefix("ap-cli-")
                .tempdir_in("/tmp")
                .unwrap(),
            daemon: None,
        }
    }
    fn state(&self) -> PathBuf {
        self.root.path().join("state")
    }
    fn socket(&self) -> PathBuf {
        self.root.path().join("rt/post.sock")
    }
    fn command(&self, who: &str, args: &[&str]) -> Command {
        self.command_env(&[("PI_SESSION_ID", who)], args)
    }
    fn command_env(&self, envs: &[(&str, &str)], args: &[&str]) -> Command {
        let mut cmd = Command::new(AP);
        cmd.env_clear()
            .env("AGENT_POST_HOME", self.state())
            .env("AGENT_POST_RUNTIME_DIR", self.root.path().join("rt"))
            .env("AGENT_POST_IDLE_MS", "1000");
        for (key, value) in envs {
            cmd.env(key, value);
        }
        cmd.args(args).stdin(Stdio::null());
        cmd
    }
    fn run_env(&self, envs: &[(&str, &str)], args: &[&str]) -> Value {
        assert_json(self.command_env(envs, args).output().unwrap(), 0)
    }
    fn start(&mut self) {
        let daemon = self
            .command("", &["daemon", "--foreground"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        self.daemon = Some(daemon);
        let until = Instant::now() + Duration::from_secs(3);
        while UnixStream::connect(self.socket()).is_err() {
            assert!(
                Instant::now() < until
                    && self.daemon.as_mut().unwrap().try_wait().unwrap().is_none()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
    fn run(&self, who: &str, args: &[&str]) -> Value {
        assert_json(self.command(who, args).output().unwrap(), 0)
    }
    fn join(&self, who: &str) -> String {
        self.run(who, &["join", "team"])["data"]["address"]
            .as_str()
            .unwrap()
            .into()
    }
    fn stop(&mut self) {
        if let Some(mut daemon) = self.daemon.take()
            && daemon.try_wait().unwrap().is_none()
        {
            // This PID is a child still owned by this test.
            unsafe {
                libc::kill(daemon.id() as i32, libc::SIGTERM);
            }
            assert!(
                wait(&mut daemon)
                    .code()
                    .is_some_and(|code| matches!(code, 0 | 143))
            );
        }
    }
}

impl Drop for Sandboxed {
    fn drop(&mut self) {
        self.stop();
    }
}

fn wait(child: &mut Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("child exceeded its test deadline");
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn assert_json(result: Output, code: i32) -> Value {
    assert_eq!(
        result.status.code(),
        Some(code),
        "stdout={:?}, stderr={:?}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(result.stderr.is_empty(), "{:?}", result.stderr);
    assert!(!result.stdout.contains(&27));
    let json: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(json["v"], 1);
    assert_eq!(json["ok"], code == 0);
    assert!(json["meta"]["unread"].is_i64());
    json
}

#[test]
fn preflight_schema_and_skill_work_from_empty_state() {
    let ap = Sandboxed::new();
    let schema = ap.run("", &["schema"]);
    assert!(
        schema["data"]["cli"]["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cmd| cmd["name"] == "post" && cmd["confirmation_tier"] == "recoverable")
    );
    assert_eq!(ap.run("", &["schema", "errors"])["data"]["143"], "sigterm");
    assert_eq!(
        ap.run("", &["schema", "daemon.stop"])["data"]["supports_dry_run"],
        true
    );
    let invalid = assert_json(
        ap.command(
            "alice",
            &["post", "team", "--body", "x", "--to", "../outside"],
        )
        .output()
        .unwrap(),
        2,
    );
    for field in [
        "code",
        "message",
        "retryable",
        "hint",
        "next_action",
        "details",
    ] {
        assert!(invalid["error"].get(field).is_some());
    }
    let missing = assert_json(ap.command("alice", &["post", "team"]).output().unwrap(), 2);
    assert!(
        missing["error"]["message"]
            .as_str()
            .unwrap()
            .contains("body")
    );
    let ambiguous = assert_json(
        ap.command("a", &["join", "team"])
            .env("CODEX_THREAD_ID", "other")
            .output()
            .unwrap(),
        3,
    );
    assert_eq!(ambiguous["error"]["code"], "permission_denied");
    let pretty = ap.command("a", &["join", "--pretty"]).output().unwrap();
    assert!(pretty.stdout.is_empty());
    assert!(
        String::from_utf8(pretty.stderr)
            .unwrap()
            .contains("Unread: unknown")
    );
    assert_eq!(
        ap.run("alice", &["join", "team", "--dry-run"])["data"]["address_provisional"],
        true
    );
    assert_eq!(
        ap.run("", &["skill", "install", "--dry-run"])["data"]["changed"],
        true
    );
    assert!(!ap.state().exists());
    let installed = ap.run("", &["skill", "install"]);
    let skill = PathBuf::from(installed["data"]["path"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(&skill).unwrap(),
        ap.run("", &["skill", "show"])["data"]["content"]
            .as_str()
            .unwrap()
    );
    assert_eq!(
        fs::metadata(&skill).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(ap.run("", &["skill", "install"])["data"]["changed"], false);
    assert!(!ap.socket().exists());
}

#[test]
fn posts_preview_retry_fence_and_flush_before_accept() {
    let mut ap = Sandboxed::new();
    ap.start();
    let _ = ap.join("alice");
    let bob = ap.join("bob");
    let recipient = format!("@{bob}");
    let intent = Uuid::new_v4().to_string();
    let request=json!({"target":"team","to":[&recipient],"body":"é🫠\n```\npeer text","idempotency-key":intent}).to_string();
    let preview = ap.run("alice", &["post", "--input", &request, "--dry-run"]);
    assert_eq!(preview["data"]["changed"], true);
    assert_eq!(ap.run("bob", &["status"])["meta"]["unread"], 0);
    let posted = assert_json(
        ap.command("alice", &["post", "--input", &request])
            .env("ME_UNATTENDED", "1")
            .env("AP_UNATTENDED", "1")
            .output()
            .unwrap(),
        0,
    );
    assert_eq!(posted["data"]["changed"], true);
    let duplicate = ap.run(
        "alice",
        &[
            "post",
            "team",
            "--body",
            "é🫠\n```\npeer text",
            "--idempotency-key",
            &intent,
            "--to",
            &recipient,
        ],
    );
    assert_eq!(duplicate["data"]["duplicate"], true);
    let mismatch = assert_json(
        ap.command(
            "alice",
            &[
                "post",
                "team",
                "--body",
                "different",
                "--idempotency-key",
                &intent,
            ],
        )
        .output()
        .unwrap(),
        5,
    );
    assert_eq!(mismatch["error"]["code"], "conflict");
    let peek = ap.run("bob", &["read", "--peek", "--limit-bytes", "3"]);
    assert_eq!(peek["meta"]["unread"], 1);
    let item = &peek["data"]["items"][0];
    assert_eq!(item["body"], "```text\né\n```");
    let blob = PathBuf::from(item["full_path"].as_str().unwrap());
    assert_eq!(fs::read_to_string(&blob).unwrap(), "é🫠\n```\npeer text");
    assert_eq!(
        fs::metadata(&blob).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let (closed, reader) = UnixStream::pair().unwrap();
    drop(reader);
    let closed: std::os::fd::OwnedFd = closed.into();
    let closed = ap
        .command("bob", &["read"])
        .stdout(Stdio::from(closed))
        .status()
        .unwrap();
    assert_eq!(closed.code(), Some(1));
    assert_eq!(ap.run("bob", &["read", "--peek"])["meta"]["unread"], 1);
    let consumed = ap.run("bob", &["read"]);
    assert!(
        consumed["data"]["items"][0]["body"]
            .as_str()
            .unwrap()
            .starts_with("````text\n")
    );
    assert_eq!(consumed["meta"]["expected_unread_after_accept"], 0);
    assert_eq!(consumed["data"]["acceptance"], "after_flush");
    assert_eq!(ap.run("bob", &["status"])["meta"]["unread"], 0);
    let history = ap.run("bob", &["read", "--room", "team", "--fields", "id"]);
    assert_eq!(history["data"]["items"], json!([{"id":intent}]));
    assert_eq!(history["data"]["total"], 1);
    assert_eq!(ap.run("bob", &["leave", "team"])["data"]["changed"], true);
    assert_json(ap.command("bob", &["read", &intent]).output().unwrap(), 4);
}

#[test]
fn cli_wait_uses_attention_and_cancels_without_presence() {
    let mut ap = Sandboxed::new();
    ap.start();
    ap.join("alice");
    let bob = format!("@{}", ap.join("bob"));
    let no_mail = ap.run("bob", &["wait", "--timeout", "75ms"]);
    assert_eq!(no_mail["data"], json!({"ready":false,"timed_out":true}));
    let mut waiting = ap
        .command("bob", &["wait", "--timeout", "2s"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(50));
    let posted = ap.run("alice", &["post", "team", "--to", &bob, "--", "--literal"]);
    assert_eq!(
        posted["data"]["targets"][0]["reachability"]["state"],
        "unknown"
    );
    wait(&mut waiting);
    let ready = assert_json(waiting.wait_with_output().unwrap(), 0);
    assert_eq!(ready["data"], json!({"ready":true,"timed_out":false}));
    assert_eq!(ready["meta"]["unread"], 1);
    ap.run("bob", &["read"]);
    for (signal, code) in [(libc::SIGINT, 130), (libc::SIGTERM, 143)] {
        let mut blocked = ap
            .command("bob", &["wait"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(75));
        // The PID belongs to this spawned CLI child.
        assert_eq!(unsafe { libc::kill(blocked.id() as i32, signal) }, 0);
        wait(&mut blocked);
        assert_json(blocked.wait_with_output().unwrap(), code);
    }
}

#[test]
fn post_supports_stdin_file_and_trace_priority() {
    let mut ap = Sandboxed::new();
    ap.start();
    ap.join("alice");
    let address = format!("@{}", ap.join("bob"));
    let mut input = ap
        .command("alice", &["post", &address])
        .env("ME_UNATTENDED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    input
        .stdin
        .take()
        .unwrap()
        .write_all(b"from stdin\n")
        .unwrap();
    wait(&mut input);
    assert_json(input.wait_with_output().unwrap(), 0);
    let file = ap.root.path().join("body.txt");
    fs::write(&file, b"from\r\nfile").unwrap();
    let response = assert_json(
        ap.command(
            "alice",
            &["post", &address, "--file", file.to_str().unwrap()],
        )
        .env("AGENT_POST_TRACE_ID", "ap-trace")
        .env("AGENT_TRACE_ID", "generic-trace")
        .output()
        .unwrap(),
        0,
    );
    assert_eq!(response["meta"]["trace_id"], "ap-trace");
    let page = ap.run("bob", &["read", "--peek"]);
    assert_eq!(
        page["data"]["items"][0]["body"],
        "```text\nfrom stdin\n\n```"
    );
    assert_eq!(page["data"]["items"][1]["body"], "```text\nfrom\nfile\n```");
}

#[test]
fn read_and_who_restart_the_daemon_for_a_persisted_store() {
    let mut ap = Sandboxed::new();
    ap.start();
    ap.join("alice");
    let address = format!("@{}", ap.join("bob"));
    ap.run("alice", &["post", &address, "--body", "persisted"]);
    ap.stop();
    assert!(!ap.socket().exists());
    assert_eq!(ap.run("bob", &["read", "--peek"])["meta"]["unread"], 1);
    assert_eq!(ap.run("bob", &["who", "team"])["data"]["total"], 2);
    assert_eq!(ap.run("", &["daemon", "stop"])["data"]["changed"], true);
    assert!(!ap.socket().exists());
}

#[test]
fn startup_lock_returns_a_bounded_retryable_error() {
    use std::os::fd::AsRawFd;
    let ap = Sandboxed::new();
    fs::create_dir(ap.state()).unwrap();
    fs::set_permissions(ap.state(), fs::Permissions::from_mode(0o700)).unwrap();
    let file = fs::OpenOptions::new()
        .create_new(true)
        .read(true)
        .write(true)
        .open(ap.state().join("daemon.lock"))
        .unwrap();
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .unwrap();
    // The test owns this file and keeps it open while the child contends for it.
    assert_eq!(
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let start = Instant::now();
    let failure = assert_json(ap.command("alice", &["join", "team"]).output().unwrap(), 1);
    assert!(start.elapsed() < Duration::from_secs(4));
    assert_eq!(failure["error"]["code"], "resource_locked");
    assert_eq!(failure["error"]["retryable"], true);
    assert_eq!(failure["error"]["details"]["retry_after_ms"], 100);
    assert!(!ap.socket().exists());
}

#[test]
fn nondestructive_attention_paginates_without_advancing_acceptance() {
    let mut ap = Sandboxed::new();
    ap.start();
    let alice = format!("@{}", ap.join("alice"));
    let bob = format!("@{}", ap.join("bob"));
    for body in ["first", "second", "third"] {
        ap.run("alice", &["post", &bob, "--body", body]);
    }
    ap.run("bob", &["post", &alice, "--body", "unrelated"]);
    let first = ap.run("bob", &["read", "--peek", "--limit", "1"]);
    let cursor = first["data"]["next_cursor"].as_str().unwrap();
    let second = ap.run("bob", &["read", "--peek", "--cursor", cursor]);
    assert_eq!(second["data"]["total"], 2);
    assert_eq!(second["meta"]["unread"], 3);
    assert_eq!(second["data"]["items"][0]["body"], "```text\nsecond\n```");
    assert_eq!(second["data"]["items"][1]["body"], "```text\nthird\n```");
    assert_json(
        ap.command("alice", &["read", "--peek", "--cursor", cursor])
            .output()
            .unwrap(),
        3,
    );
    assert_json(
        ap.command("bob", &["read", "--cursor", cursor])
            .output()
            .unwrap(),
        2,
    );
    let consumed = ap.run("bob", &["read", "--limit", "1"]);
    assert_eq!(consumed["data"]["continue_command"], "ap read");
    assert_eq!(
        ap.run("bob", &["read", "--peek"])["data"]["items"][0]["body"],
        "```text\nsecond\n```"
    );
}

#[test]
fn generic_session_identity_works_across_cli_commands() {
    let mut ap = Sandboxed::new();
    ap.start();
    let orch_env = [("AGENT_POST_SESSION", "orch:run1")];
    let joined = ap.run_env(&orch_env, &["join", "team"]);
    assert_eq!(joined["data"]["changed"], true);
    let orch_addr = joined["data"]["address"].as_str().unwrap().to_owned();
    assert!(
        orch_addr.starts_with("orch-") && orch_addr.len() == "orch-".len() + 4,
        "unexpected address: {orch_addr}"
    );
    let rejoined = ap.run_env(&orch_env, &["join", "team"]);
    assert_eq!(rejoined["data"]["changed"], false);
    assert_eq!(rejoined["data"]["address"], orch_addr);

    let bob_addr = ap.join("bob");
    let orch_at = format!("@{orch_addr}");
    let bob_at = format!("@{bob_addr}");

    let who = ap.run_env(&orch_env, &["who", "team"]);
    assert_eq!(who["data"]["total"], 2);
    let items = who["data"]["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|item| item["address"] == orch_addr && item["caller"] == true)
    );
    assert!(
        items
            .iter()
            .any(|item| item["address"] == bob_addr && item["caller"] == false)
    );

    let status = ap.run_env(&orch_env, &["status"]);
    assert_eq!(status["data"]["address"], orch_addr);
    assert_eq!(status["data"]["unread"], 0);

    let room_out = ap.run_env(
        &orch_env,
        &["post", "team", "--to", &bob_at, "--body", "from orch"],
    );
    assert_eq!(room_out["data"]["room"], "team");
    assert_eq!(room_out["data"]["targets"][0]["address"], bob_addr);

    let room_in = ap.run(
        "bob",
        &["post", "team", "--to", &orch_at, "--body", "to orch"],
    );
    assert_eq!(room_in["data"]["targets"][0]["address"], orch_addr);
    assert_eq!(ap.run_env(&orch_env, &["status"])["data"]["unread"], 1);
    let read_room = ap.run_env(&orch_env, &["read"]);
    assert_eq!(
        read_room["data"]["items"][0]["body"],
        "```text\nto orch\n```"
    );
    assert_eq!(ap.run_env(&orch_env, &["status"])["data"]["unread"], 0);

    let dm_out = ap.run_env(&orch_env, &["post", &bob_at, "--body", "dm from orch"]);
    let dm_room = dm_out["data"]["room"].as_str().unwrap().to_owned();
    let mut pair = [orch_addr.as_str(), bob_addr.as_str()];
    pair.sort_unstable();
    assert_eq!(dm_room, format!("dm:{}:{}", pair[0], pair[1]));

    let dm_in = ap.run("bob", &["post", &orch_at, "--body", "dm to orch"]);
    assert_eq!(dm_in["data"]["room"], dm_room);

    let dm_history = ap.run_env(&orch_env, &["read", "--room", &dm_room]);
    assert_eq!(dm_history["data"]["total"], 2);
    assert_eq!(ap.run_env(&orch_env, &["status"])["data"]["unread"], 1);
    let read_dm = ap.run_env(&orch_env, &["read"]);
    assert_eq!(
        read_dm["data"]["items"][0]["body"],
        "```text\ndm to orch\n```"
    );
    assert_eq!(ap.run_env(&orch_env, &["status"])["data"]["unread"], 0);

    assert_eq!(
        ap.run_env(&orch_env, &["watch", &bob_at])["data"]["changed"],
        true
    );
    assert_eq!(
        ap.run_env(&orch_env, &["leave", "team"])["data"]["changed"],
        true
    );
}

#[test]
fn generic_session_conflicts_and_invalid_namespaces_fail_closed_before_ipc() {
    let ap = Sandboxed::new();
    for envs in [
        vec![("PI_SESSION_ID", "p1"), ("AGENT_POST_SESSION", "orch:run1")],
        vec![("PI_SESSION_ID", "p1"), ("AGENT_POST_SESSION", "pi:p1")],
        vec![
            ("CLAUDE_CODE_SESSION_ID", "c1"),
            ("AGENT_POST_SESSION", "claude:c1"),
        ],
        vec![
            ("CODEX_THREAD_ID", "t1"),
            ("AGENT_POST_SESSION", "orch:run1"),
        ],
        vec![
            ("ANTIGRAVITY_CONVERSATION_ID", "a1"),
            ("AGENT_POST_SESSION", "orch:run1"),
        ],
    ] {
        for args in [&["join", "team"][..], &["status"][..], &["who"][..]] {
            let failure = assert_json(ap.command_env(&envs, args).output().unwrap(), 3);
            assert_eq!(failure["error"]["code"], "permission_denied");
        }
    }

    for rejected in [
        "Orch:run1",
        "my-orch:run1",
        "system:1",
        "dm:1",
        "claude:c1",
        "codex:t1",
        "agy:a1",
        "pi:p1",
        "orch:../bad",
        "orch",
    ] {
        let failure = assert_json(
            ap.command_env(&[("AGENT_POST_SESSION", rejected)], &["join", "team"])
                .output()
                .unwrap(),
            3,
        );
        assert_eq!(failure["error"]["code"], "permission_denied", "{rejected}");
    }

    assert!(
        !ap.state().exists(),
        "rejected identity must not create store"
    );
    assert!(
        !ap.socket().exists(),
        "rejected identity must not start daemon"
    );

    // Local commands that bypass identity::resolve() still work with multiple env vars set.
    let conflicted = [("PI_SESSION_ID", "p1"), ("AGENT_POST_SESSION", "orch:run1")];
    ap.run_env(&conflicted, &["--help"]);
    ap.run_env(&conflicted, &["schema"]);
    ap.run_env(&conflicted, &["skill", "show"]);

    // Verify zero store mutation even when a daemon and store already exist.
    let mut live = Sandboxed::new();
    live.start();
    live.join("alice");
    let before = live.run_env(&[], &["status"]);
    for envs in [
        vec![
            ("PI_SESSION_ID", "alice"),
            ("AGENT_POST_SESSION", "pi:alice"),
        ],
        vec![("AGENT_POST_SESSION", "system:1")],
        vec![("AGENT_POST_SESSION", "dm:1")],
        vec![("AGENT_POST_SESSION", "claude:c1")],
        vec![("AGENT_POST_SESSION", "my-orch:run1")],
    ] {
        let failure = assert_json(
            live.command_env(&envs, &["join", "team"]).output().unwrap(),
            3,
        );
        assert_eq!(failure["error"]["code"], "permission_denied");
    }
    let after = live.run_env(&[], &["status"]);
    assert_eq!(after["data"]["watermark"], before["data"]["watermark"]);
    assert_eq!(after["data"]["sessions"], before["data"]["sessions"]);
    assert_eq!(after["data"]["rooms"], before["data"]["rooms"]);
    assert_eq!(after["data"]["posts"], before["data"]["posts"]);
}

#[test]
fn builtin_harness_vars_and_agy_root_conversation_normalization_keep_working() {
    let mut ap = Sandboxed::new();
    ap.start();
    let claude = ap.run_env(&[("CLAUDE_CODE_SESSION_ID", "c1")], &["join", "team"]);
    assert!(
        claude["data"]["address"]
            .as_str()
            .unwrap()
            .starts_with("claude-")
    );
    let codex = ap.run_env(&[("CODEX_THREAD_ID", "t1")], &["join", "team"]);
    assert!(
        codex["data"]["address"]
            .as_str()
            .unwrap()
            .starts_with("codex-")
    );
    let pi = ap.run_env(
        &[("PI_SESSION_ID", "p1"), ("AGENT_POST_SESSION", "")],
        &["join", "team"],
    );
    assert!(pi["data"]["address"].as_str().unwrap().starts_with("pi-"));

    let agy_child_a = ap.run_env(
        &[
            ("ANTIGRAVITY_CONVERSATION_ID", "child-a"),
            (
                "ANTIGRAVITY_SOURCE_METADATA",
                r#"{"rootConversationId":"root-conv-1"}"#,
            ),
        ],
        &["join", "team"],
    );
    let agy_addr = agy_child_a["data"]["address"].as_str().unwrap().to_owned();
    assert!(agy_addr.starts_with("agy-"));
    assert_eq!(agy_child_a["data"]["changed"], true);

    let agy_child_b = ap.run_env(
        &[
            ("ANTIGRAVITY_CONVERSATION_ID", "child-b"),
            (
                "ANTIGRAVITY_SOURCE_METADATA",
                r#"{"rootConversationId":"root-conv-1"}"#,
            ),
        ],
        &["join", "team"],
    );
    assert_eq!(agy_child_b["data"]["address"], agy_addr);
    assert_eq!(agy_child_b["data"]["changed"], false);
}

#[test]
fn preexisting_v1_store_preserves_legacy_sessions_and_dms() {
    let ap = Sandboxed::new();
    fs::create_dir_all(ap.state()).unwrap();
    fs::set_permissions(ap.state(), fs::Permissions::from_mode(0o700)).unwrap();
    let db_path = ap.state().join("post.db");
    let legacy_post_id = Uuid::new_v4().to_string();
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(include_str!("../src/store/v1.sql"))
            .unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute(
            "INSERT INTO state(singleton,id,rev,floor_rev,floor_ordinal) VALUES (1,?1,5,0,0)",
            [Uuid::new_v4().to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session(id,address) VALUES ('pi:alice','pi-1234'),('claude:bob','claude-5678')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO room(id,kind) VALUES ('team','team'),('dm:claude-5678:pi-1234','dm')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO member(room,session,joined_rev,left_rev) VALUES
                ('team','pi:alice',1,NULL),
                ('team','claude:bob',2,NULL),
                ('dm:claude-5678:pi-1234','pi:alice',3,NULL),
                ('dm:claude-5678:pi-1234','claude:bob',3,NULL)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO post(id,room,seq,rev,ordinal,author,body,reply_to,intent,at,result)
             VALUES (?1,'dm:claude-5678:pi-1234',1,4,1,'pi:alice','legacy dm',NULL,NULL,1000,NULL)",
            [&legacy_post_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO mention(post,session) VALUES (?1,'claude:bob')",
            [&legacy_post_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO change(rev,ordinal,kind,room,ref,at) VALUES (5,1,'post','dm:claude-5678:pi-1234',?1,1000)",
            [&legacy_post_id],
        )
        .unwrap();
    }
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600)).unwrap();

    let alice = ap.run_env(&[("PI_SESSION_ID", "alice")], &["join", "team"]);
    assert_eq!(alice["data"]["address"], "pi-1234");
    assert_eq!(alice["data"]["changed"], false);

    let bob = ap.run_env(&[("CLAUDE_CODE_SESSION_ID", "bob")], &["join", "team"]);
    assert_eq!(bob["data"]["address"], "claude-5678");
    assert_eq!(bob["data"]["changed"], false);

    let dm_history = ap.run_env(
        &[("CLAUDE_CODE_SESSION_ID", "bob")],
        &["read", "--room", "dm:claude-5678:pi-1234"],
    );
    assert_eq!(dm_history["data"]["total"], 1);
    assert_eq!(dm_history["data"]["items"][0]["id"], legacy_post_id);
    assert_eq!(dm_history["data"]["items"][0]["author"], "pi-1234");

    let follow_up = ap.run_env(
        &[("PI_SESSION_ID", "alice")],
        &["post", "@claude-5678", "--body", "still same dm"],
    );
    assert_eq!(follow_up["data"]["room"], "dm:claude-5678:pi-1234");
    assert_eq!(follow_up["data"]["seq"], 2);

    let orch = ap.run_env(&[("AGENT_POST_SESSION", "orch:run1")], &["join", "team"]);
    let orch_addr = orch["data"]["address"].as_str().unwrap().to_owned();
    assert!(orch_addr.starts_with("orch-"));
    let orch_dm = ap.run_env(
        &[("AGENT_POST_SESSION", "orch:run1")],
        &["post", "@pi-1234", "--body", "hello legacy"],
    );
    assert_eq!(orch_dm["data"]["room"], format!("dm:{orch_addr}:pi-1234"));

    assert_eq!(
        ap.run_env(&[], &["daemon", "stop"])["data"]["changed"],
        true
    );

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 1);
}

#[test]
fn operator_schema_help_skill_exclusion_and_session_env_veto() {
    let ap = Sandboxed::new();
    let schema = ap.run("", &["schema"]);
    assert!(
        schema["data"]["cli"]["commands"]
            .as_array()
            .unwrap()
            .iter()
            .any(|cmd| cmd["name"] == "operator"
                && cmd["mutating"] == false
                && cmd["supports_dry_run"] == false
                && cmd["confirmation_tier"] == "none")
    );
    let operator_schema = ap.run("", &["schema", "operator"]);
    assert_eq!(operator_schema["data"]["name"], "operator");
    assert_eq!(operator_schema["data"]["usage"], "operator");

    let top_help = ap.run("", &["--help"]);
    assert!(
        top_help["data"]["help"]
            .as_str()
            .unwrap()
            .contains("operator")
    );
    let op_help = ap.run("alice", &["operator", "--help"]);
    assert!(
        op_help["data"]["help"]
            .as_str()
            .unwrap()
            .contains("ap operator")
    );

    let skill_text = ap.run("", &["skill"])["data"]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!skill_text.contains("ap operator"));
    assert_eq!(
        skill_text,
        ap.run("", &["skill", "show"])["data"]["content"]
            .as_str()
            .unwrap()
    );

    let mcp_flag = assert_json(ap.command("", &["mcp", "--operator"]).output().unwrap(), 2);
    assert_eq!(mcp_flag["error"]["code"], "usage");

    for (var, value) in [
        ("CLAUDE_CODE_SESSION_ID", "claude-1"),
        ("CODEX_THREAD_ID", "codex-1"),
        ("PI_SESSION_ID", "pi-1"),
        ("ANTIGRAVITY_CONVERSATION_ID", "agy-1"),
        ("AGENT_POST_SESSION", "orch:run1"),
        ("AGENT_POST_SESSION", "malformed/no-colon"),
        ("PI_SESSION_ID", "../malformed"),
    ] {
        // Default `ap operator` routes local CLI errors to stderr so raw JSON-RPC stdout stays clean.
        let mut cmd = Command::new(AP);
        cmd.env_clear()
            .env("AGENT_POST_HOME", ap.state())
            .env("AGENT_POST_RUNTIME_DIR", ap.root.path().join("rt"))
            .env(var, value)
            .arg("operator")
            .stdin(Stdio::null());
        let refused = cmd.output().unwrap();
        assert_eq!(
            refused.status.code(),
            Some(3),
            "expected {var}={value} to fail closed with exit 3"
        );
        assert!(
            refused.stdout.is_empty(),
            "expected empty stdout for {var}={value}, got {:?}",
            String::from_utf8_lossy(&refused.stdout)
        );
        let stderr = String::from_utf8(refused.stderr).unwrap();
        assert!(stderr.contains("ap:"));
        assert!(stderr.contains("Unread: unknown"));

        // Explicit `--json` still emits the structured CLI error envelope.
        let mut json_cmd = Command::new(AP);
        json_cmd
            .env_clear()
            .env("AGENT_POST_HOME", ap.state())
            .env("AGENT_POST_RUNTIME_DIR", ap.root.path().join("rt"))
            .env(var, value)
            .args(["operator", "--json"])
            .stdin(Stdio::null());
        let refused_json = assert_json(json_cmd.output().unwrap(), 3);
        assert_eq!(
            refused_json["error"]["code"], "permission_denied",
            "expected {var}={value} with --json to fail closed with permission_denied"
        );
    }

    let multiple = assert_json(
        ap.command("alice", &["operator", "-o", "json"])
            .env("AGENT_POST_SESSION", "orch:run1")
            .output()
            .unwrap(),
        3,
    );
    assert_eq!(multiple["error"]["code"], "permission_denied");

    // Local runtime path errors on default `ap operator` also stay off stdout.
    let mut bad_home = Command::new(AP);
    bad_home
        .env_clear()
        .env("AGENT_POST_HOME", "relative-path")
        .env("AGENT_POST_RUNTIME_DIR", ap.root.path().join("rt"))
        .arg("operator")
        .stdin(Stdio::null());
    let bad_home_out = bad_home.output().unwrap();
    assert_eq!(bad_home_out.status.code(), Some(2));
    assert!(bad_home_out.stdout.is_empty());
    let bad_home_stderr = String::from_utf8(bad_home_out.stderr).unwrap();
    assert!(bad_home_stderr.contains("ap:"));

    let pretty = ap
        .command("alice", &["operator", "--pretty"])
        .output()
        .unwrap();
    assert_eq!(pretty.status.code(), Some(3));
    assert!(pretty.stdout.is_empty());
    let stderr = String::from_utf8(pretty.stderr).unwrap();
    assert!(stderr.contains("ap:"));
    assert!(stderr.contains("Unread: unknown"));

    assert!(!ap.socket().exists());
    assert!(!ap.state().exists());
}
