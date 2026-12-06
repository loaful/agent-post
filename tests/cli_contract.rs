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
        let mut cmd = Command::new(AP);
        cmd.env_clear()
            .env("AGENT_POST_HOME", self.state())
            .env("AGENT_POST_RUNTIME_DIR", self.root.path().join("rt"))
            .env("PI_SESSION_ID", who)
            .env("AGENT_POST_IDLE_MS", "1000")
            .args(args)
            .stdin(Stdio::null());
        cmd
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
            .any(|cmd| cmd["name"] == "post" && cmd["confirmation_tier"] == "outward")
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
    let guarded = assert_json(
        ap.command(
            "alice",
            &["post", "team", "--confirm", "team", "--body", "x"],
        )
        .env("AP_UNATTENDED", "1")
        .output()
        .unwrap(),
        6,
    );
    assert_eq!(guarded["error"]["code"], "guard_denied");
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
    assert_eq!(
        assert_json(
            ap.command("alice", &["post", "--input", &request])
                .output()
                .unwrap(),
            2
        )["error"]["code"],
        "confirmation_required"
    );
    let posted = ap.run("alice", &["post", "--input", &request, "--confirm", "team"]);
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
            "--confirm",
            "team",
        ],
    );
    assert_eq!(duplicate["data"]["duplicate"], true);
    let mismatch = assert_json(
        ap.command(
            "alice",
            &[
                "post",
                "--confirm",
                "team",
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
    assert_eq!(consumed["meta"]["unread_after_accept"], 0);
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
    let posted = ap.run(
        "alice",
        &[
            "post",
            "team",
            "--confirm",
            "team",
            "--to",
            &bob,
            "--",
            "--literal",
        ],
    );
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
