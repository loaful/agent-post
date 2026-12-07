use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    os::fd::AsRawFd,
    os::unix::net::UnixStream,
    path::PathBuf,
    process::{Child, ChildStdout, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

const BINARY: &str = env!("CARGO_BIN_EXE_ap");
const SUB: &str = "io.modelcontextprotocol/subscriptionId";
const THRESHOLD: Duration = Duration::from_secs(3);

struct Service {
    child: Option<Child>,
    tmp: tempfile::TempDir,
}

impl Service {
    fn new() -> Self {
        let mut service = Self::stopped();
        service.start();
        service
    }

    fn stopped() -> Self {
        Self {
            child: None,
            tmp: tempfile::Builder::new()
                .prefix("ap-s2-")
                .tempdir_in("/tmp")
                .unwrap(),
        }
    }

    fn command(&self, name: &str) -> Command {
        let mut command = Command::new(BINARY);
        command
            .env_clear()
            .env("AGENT_POST_HOME", self.tmp.path().join("db"))
            .env("AGENT_POST_RUNTIME_DIR", self.tmp.path().join("rt"))
            .env("AGENT_POST_GRACE_MS", "350")
            .env("AGENT_POST_IDLE_MS", "800")
            .arg(name);
        command
    }

    fn socket(&self) -> PathBuf {
        self.tmp.path().join("rt/post.sock")
    }

    fn start(&mut self) {
        let child = self
            .command("daemon")
            .arg("--foreground")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        self.child = Some(child);
        let deadline = Instant::now() + THRESHOLD;
        loop {
            if UnixStream::connect(self.socket()).is_ok() {
                break;
            }
            assert!(
                self.child.as_mut().unwrap().try_wait().unwrap().is_none(),
                "daemon quit while starting"
            );
            assert!(Instant::now() < deadline, "daemon never listened");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn cli(&self, name: &str) -> Peer<UnixStream> {
        self.peer("cli", Some(name))
    }

    fn peer(&self, role: &str, who: Option<&str>) -> Peer<UnixStream> {
        let socket = UnixStream::connect(self.socket()).unwrap();
        socket.set_read_timeout(Some(THRESHOLD)).unwrap();
        socket.set_write_timeout(Some(THRESHOLD)).unwrap();
        let mut peer = Peer {
            reader: BufReader::new(socket.try_clone().unwrap()),
            writer: Box::new(socket),
            next: 1,
        };
        let mut params = json!({"role":role,"generation":1,"client":"conformance"});
        if let Some(who) = who {
            params["session"] = json!(who);
        }
        assert_eq!(peer.call("hello", params)["role"], role);
        peer
    }

    fn relay(&self) -> Relay {
        self.relay_command(self.command("mcp"))
    }

    fn relay_command(&self, mut command: Command) -> Relay {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = child.stdout.take().unwrap();
        Relay {
            child,
            peer: Peer {
                reader: BufReader::new(BoundedPipe(output)),
                writer: Box::new(input),
                next: 1,
            },
        }
    }

    fn crash(&mut self) {
        if let Some(mut child) = self.child.take() {
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.crash();
    }
}

struct Relay {
    child: Child,
    peer: Peer<BoundedPipe>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Peer<R> {
    reader: BufReader<R>,
    writer: Box<dyn Write>,
    next: i64,
}

impl<R: std::io::Read> Peer<R> {
    fn send(&mut self, frame: Value) {
        serde_json::to_writer(&mut self.writer, &frame).unwrap();
        self.writer.write_all(b"\n").unwrap();
        self.writer.flush().unwrap();
    }

    fn request(&mut self, id: Value, method: &str, params: Value) {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
    }

    fn next(&mut self) -> Value {
        let mut line = String::new();
        assert!(
            self.reader.read_line(&mut line).unwrap() > 0,
            "peer closed before its JSON-RPC frame"
        );
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["jsonrpc"], "2.0");
        frame
    }

    fn response(&mut self, method: &str, params: Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.request(json!(id), method, params);
        loop {
            let message = self.next();
            if message["id"] == id {
                return message;
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let response = self.response(method, params);
        assert!(
            response.get("error").is_none(),
            "{method} failed: {response}"
        );
        response["result"].clone()
    }

    fn stream(&mut self, id: Value, who: &str, cursor: Value) -> Value {
        self.request(
            id.clone(),
            "events/stream",
            json!({"name":"wake","arguments":{"session":who},"cursor":cursor,"heartbeatMs":100}),
        );
        self.event(&id, "active")
    }

    fn event(&mut self, id: &Value, name: &str) -> Value {
        let expected = format!("notifications/events/{name}");
        for _ in 0..30 {
            let frame = self.next();
            assert!(frame.get("error").is_none(), "{frame}");
            if frame["method"] == expected && frame["params"]["_meta"][SUB] == *id {
                return frame["params"].clone();
            }
        }
        panic!("missing {expected} for {id}")
    }

    fn cancel(&mut self, id: Value) {
        self.send(
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}}),
        );
    }
}

fn join<R: std::io::Read>(peer: &mut Peer<R>, room: &str) -> String {
    peer.call("ap.join", json!({"room":room}))["address"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn post<R: std::io::Read>(peer: &mut Peer<R>, room: &str, recipient: &str, body: &str) -> Value {
    peer.call(
        "ap.post",
        json!({"id":Uuid::new_v4(),"target":room,"mentions":[recipient],"body":body}),
    )
}

#[test]
fn sep3415_stdio_discovery_binding_replay_and_cancellation() {
    let service = Service::new();
    let mut alice = service.cli("pi:alice");
    let mut bob = service.cli("pi:bob");
    let mut another = service.cli("pi:another");
    let mut host = service.relay();
    let alice_address = join(&mut alice, "team");
    let bob_address = join(&mut bob, "team");
    join(&mut another, "team");
    let discovery = host.peer.call("server/discover", json!({}));
    assert_eq!(discovery["resultType"], "complete");
    assert_eq!(discovery["supportedVersions"], json!(["2026-07-28"]));
    assert_eq!(
        discovery["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "agent-post"
    );
    let unsupported = host.peer.response(
        "events/list",
        json!({"_meta":{"io.modelcontextprotocol/protocolVersion":"2025-11-25"}}),
    );
    assert_eq!(unsupported["error"]["code"], -32022);
    assert_eq!(
        unsupported["error"]["data"]["supported"],
        json!(["2026-07-28"])
    );
    assert_eq!(
        discovery["capabilities"]["extensions"]["io.modelcontextprotocol/events"],
        json!({})
    );
    assert!(discovery["capabilities"].get("tools").is_none());
    eprintln!("MCP discover <- {discovery}");

    assert_eq!(
        host.peer.response("initialize", json!({}))["error"]["code"],
        -32601
    );
    let descriptor = host.peer.call("events/list", json!({}));
    assert_eq!(descriptor["resultType"], "complete");
    assert_eq!(descriptor["events"].as_array().unwrap().len(), 1);
    assert_eq!(descriptor["events"][0]["name"], "wake");
    eprintln!("MCP list <- {descriptor}");
    assert_eq!(
        descriptor["events"][0]["payloadSchema"]["properties"]["hint"]["const"],
        "run: ap read"
    );
    assert_eq!(
        host.peer.response("events/subscribe", json!({}))["error"]["code"],
        -32026
    );
    assert_eq!(
        host.peer.response("events/stream", json!({"name":"wake"}))["error"]["code"],
        -32602
    );
    assert_eq!(
        host.peer.response("events/poll", json!({"name":"fact"}))["error"]["code"],
        -32024
    );
    assert_eq!(
        host.peer.response("ap.peek", json!({}))["error"]["code"],
        -32003
    );
    let baseline = post(
        &mut alice,
        "team",
        &bob_address,
        "pending before cold start",
    );
    let beta = json!("wake-bob");
    let unrelated = json!(90);
    let duplicate = json!(91);
    let active = host.peer.stream(beta.clone(), "pi:bob", Value::Null);
    eprintln!(
        "MCP stream -> {{\"name\":\"wake\",\"arguments\":{{\"session\":\"pi:bob\"}},\"cursor\":null}}"
    );
    eprintln!("MCP active <- {active}");
    assert_eq!(active["truncated"], false);
    assert_eq!(bob.call("ap.status", json!({}))["unread"], 1);
    host.peer
        .stream(unrelated.clone(), "pi:another", Value::Null);
    host.peer.stream(duplicate.clone(), "pi:bob", Value::Null);
    let sent = post(
        &mut alice,
        "team",
        &bob_address,
        "body sentinel never on wake",
    );
    let mut received = std::collections::HashMap::new();
    for _ in 0..30 {
        let frame = host.peer.next();
        if frame["method"] != "notifications/events/event" {
            continue;
        }
        let params = &frame["params"];
        let id = params["_meta"][SUB].clone();
        assert!(
            id == beta || id == duplicate,
            "wake crossed session boundary: {params}"
        );
        assert_eq!(params["name"], "wake");
        assert_eq!(params["data"], json!({"hint":"run: ap read"}));
        assert!(params["timestamp"].as_str().unwrap().ends_with('Z'));
        assert!(!params.to_string().contains("body sentinel"));
        received.insert(id.to_string(), params.clone());
        if received.len() == 2 {
            break;
        }
    }
    assert_eq!(received.len(), 2);
    let event = &received[&beta.to_string()];
    eprintln!("MCP event <- {event}");
    assert_eq!(
        received[&duplicate.to_string()]["eventId"],
        event["eventId"]
    );
    let heartbeat = host.peer.event(&beta, "heartbeat");
    eprintln!("MCP heartbeat <- {heartbeat}");
    assert!(heartbeat["cursor"].is_string());
    let reset = host.peer.call(
        "events/poll",
        json!({"name":"wake","arguments":{"session":"pi:another"},"cursor":active["cursor"]}),
    );
    assert_eq!(reset["truncated"], true);
    assert_eq!(reset["events"], json!([]));
    eprintln!("MCP foreign cursor poll <- {reset}");
    let replay = host.peer.call(
        "events/poll",
        json!({"name":"wake","arguments":{"session":"pi:bob"},"cursor":active["cursor"]}),
    );
    assert_eq!(replay["events"][0]["eventId"], event["eventId"]);
    assert_eq!(replay["events"].as_array().unwrap().len(), 1);
    assert_eq!(replay["hasMore"], false);
    host.peer.cancel(beta.clone());
    eprintln!("MCP cancel -> {{\"requestId\":{beta}}}");
    let rebound = host.peer.stream(beta.clone(), "pi:alice", Value::Null);
    eprintln!("MCP active (same ID, new session) <- {rebound}");
    post(
        &mut bob,
        "team",
        &alice_address,
        "same request id, new principal",
    );
    let next = host.peer.event(&beta, "event");
    assert_ne!(next["eventId"], event["eventId"]);
    assert_eq!(next["data"], json!({"hint":"run: ap read"}));
    let page = bob.call("ap.peek", json!({"limit":1}));
    assert_eq!(page["items"][0]["id"], baseline["id"]);
    assert_eq!(page["total"], 2);
    assert_eq!(
        another.response("ap.accept", json!({"token":page["token"]}))["error"]["code"],
        -32003
    );
    assert_eq!(
        bob.call("ap.accept", json!({"token":page["token"]}))["changed"],
        true
    );
    assert_eq!(
        bob.call("ap.accept", json!({"token":page["token"]}))["changed"],
        false
    );
    assert_eq!(bob.call("ap.peek", json!({}))["items"][0]["id"], sent["id"]);
    eprintln!(
        "stdio SEP-3415: discover → wake-only list → reject unscoped/fact/webhook → two bound occurrences → scoped replay/foreign reset → cancel and reuse → isolated accept"
    );
}

#[test]
fn operator_snapshot_replay_and_restart_preserve_scopes() {
    let mut service = Service::new();
    let mut alice = service.cli("pi:alice");
    let mut bob = service.cli("pi:bob");
    let mut op = service.peer("operator", None);
    let mut host = service.peer("agent-mcp", None);
    join(&mut alice, "team");
    let bob_address = join(&mut bob, "team");
    let snapshot = op.call("ap.snapshot", json!({}));
    assert_eq!(snapshot["rooms"][0]["id"], "team");
    assert_eq!(snapshot["truncated"], false);
    assert!(snapshot["next_page_cursor"].is_null());
    assert_eq!(
        op.call("events/list", json!({}))["events"][0]["name"],
        "fact"
    );
    assert_eq!(
        op.response("ap.leave", json!({"room":"team"}))["error"]["code"],
        -32003
    );
    assert_eq!(
        alice.response("ap.snapshot", json!({}))["error"]["code"],
        -32003
    );
    let id = json!("bob");
    let active = host.stream(id.clone(), "pi:bob", Value::Null);
    post(
        &mut alice,
        "team",
        &bob_address,
        "body omitted from operator events",
    );
    let wake = host.event(&id, "event");
    let page = bob.call("ap.peek", json!({"limit":1}));
    let token = page["token"].clone();
    assert!(token.is_string());
    let facts = op.call(
        "events/poll",
        json!({"name":"fact","cursor":snapshot["cursor"],"maxEvents":1}),
    );
    assert_eq!(facts["hasMore"], true);
    assert_eq!(facts["events"].as_array().unwrap().len(), 1);
    let more = op.call(
        "events/poll",
        json!({"name":"fact","cursor":facts["cursor"]}),
    );
    assert!(
        more["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["data"]["kind"] == "post")
    );
    assert!(!more.to_string().contains("body omitted"));
    service.crash();
    drop(host);
    service.start();
    let mut restarted = service.peer("agent-mcp", None);
    let replay = restarted.call(
        "events/poll",
        json!({"name":"wake","arguments":{"session":"pi:bob"},"cursor":active["cursor"]}),
    );
    assert_eq!(replay["truncated"], false);
    assert_eq!(replay["events"][0]["eventId"], wake["eventId"]);
    let aged = restarted.call("events/poll",json!({"name":"wake","arguments":{"session":"pi:bob"},"cursor":active["cursor"],"maxAgeMs":0}));
    assert_eq!(aged["truncated"], true);
    assert_eq!(aged["events"], json!([]));
    let mut bob = service.cli("pi:bob");
    let mut tampered = token.as_str().unwrap().to_owned();
    tampered.replace_range(..1, if tampered.starts_with('A') { "B" } else { "A" });
    assert_eq!(
        bob.response("ap.accept", json!({"token":tampered}))["error"]["code"],
        -32003
    );
    assert_eq!(bob.call("ap.peek", json!({}))["total"], 1);
    assert_eq!(
        bob.call("ap.accept", json!({"token":token}))["changed"],
        true
    );
    assert_eq!(
        bob.call("ap.accept", json!({"token":token}))["changed"],
        false
    );
    eprintln!(
        "native operator and restart: snapshot watermark → ref-only paginated fact → real crash/restart → stable wake ID → maxAge truncation"
    );
}

#[test]
fn presence_is_host_only_and_boot_departure_is_reported_once() {
    let mut service = Service::new();
    let mut alice = service.cli("pi:alice");
    let mut bob = service.cli("pi:bob");
    join(&mut alice, "team");
    let bob_address = join(&mut bob, "team");
    bob.stream(json!(61), "pi:bob", Value::Null);
    let first = post(&mut alice, "team", &bob_address, "pending while CLI waits");
    assert_eq!(first["targets"][0]["reachability"]["state"], "unknown");
    let mut host = service.peer("agent-mcp", None);
    host.stream(json!(62), "pi:bob", Value::Null);
    let second = post(
        &mut alice,
        "team",
        &bob_address,
        "pending while host attached",
    );
    assert_eq!(second["targets"][0]["reachability"]["state"], "connected");
    drop(host);
    let mut host = service.peer("agent-mcp", None);
    host.stream(json!(63), "pi:bob", Value::Null);
    assert_eq!(alice.call("ap.status", json!({}))["unread"], 0);
    service.crash();
    drop(host);
    service.start();
    let mut alice = service.cli("pi:alice");
    let deadline = Instant::now() + THRESHOLD;
    while alice.call("ap.status", json!({}))["unread"] == 0 {
        assert!(
            Instant::now() < deadline,
            "boot did not emit a departure notice"
        );
        thread::sleep(Duration::from_millis(15));
    }
    let page = alice.call("ap.peek", json!({}));
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"][0]["author"], "system");
    assert!(
        page["items"][0]["body"]
            .as_str()
            .unwrap()
            .contains("disconnected")
    );
    thread::sleep(Duration::from_millis(400));
    assert_eq!(alice.call("ap.status", json!({}))["unread"], 1);
    eprintln!(
        "presence: CLI wake unknown → host wake connected → reattach during grace → boot reconcile → one notice"
    );
}

#[test]
fn mcp_spawns_one_daemon_and_refuses_a_different_store_on_the_socket() {
    let mut service = Service::new();
    service.crash();
    let mut first = service.relay();
    let mut other = service.relay();
    assert_eq!(
        first.peer.call("server/discover", json!({}))["supportedVersions"],
        json!(["2026-07-28"])
    );
    assert_eq!(
        other.peer.call("events/list", json!({}))["events"][0]["name"],
        "wake"
    );
    let result = service
        .command("mcp")
        .env("AGENT_POST_HOME", service.tmp.path().join("different"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    assert!(!service.tmp.path().join("different").exists());
    let mut cli = service.cli("pi:a");
    cli.call("ap.stop", json!({}));
    let deadline = Instant::now() + THRESHOLD;
    while service.socket().exists() {
        assert!(Instant::now() < deadline, "daemon did not stop");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn custom_namespace_mcp_wake_and_raw_rpc_preserve_builtin_and_custom_scopes() {
    let service = Service::new();
    let mut orch = service.cli("orch:run1");
    let mut claude = service.cli("claude:c1");
    let _codex = service.cli("codex:t1");
    let _agy = service.cli("agy:a1");
    let _pi = service.cli("pi:p1");

    // Raw RPC hello rejects reserved and invalid namespaces.
    for rejected in ["system:1", "dm:1", "Orch:1", "my-orch:1"] {
        let socket = UnixStream::connect(service.socket()).unwrap();
        socket.set_read_timeout(Some(THRESHOLD)).unwrap();
        socket.set_write_timeout(Some(THRESHOLD)).unwrap();
        let mut peer = Peer {
            reader: BufReader::new(socket.try_clone().unwrap()),
            writer: Box::new(socket),
            next: 1,
        };
        let err = peer.response(
            "hello",
            json!({"role":"cli","generation":1,"client":"conformance","session":rejected}),
        );
        assert_eq!(err["error"]["code"], -32602, "{rejected}: {err}");
    }

    let orch_address = join(&mut orch, "team");
    assert!(
        orch_address.starts_with("orch-") && orch_address.len() == "orch-".len() + 4,
        "unexpected address: {orch_address}"
    );
    let claude_address = join(&mut claude, "team");
    assert!(claude_address.starts_with("claude-"));

    let mut host = service.relay();
    // ap mcp wake rejects reserved/invalid namespaces.
    for rejected in ["system:1", "dm:1", "Orch:1", "my-orch:1"] {
        let err = host.peer.response(
            "events/stream",
            json!({"name":"wake","arguments":{"session":rejected},"cursor":null}),
        );
        assert_eq!(err["error"]["code"], -32602, "{rejected}: {err}");
    }

    // ap mcp wake accepts both custom namespaces and built-in harness namespaces.
    let agy_active = host.peer.stream(json!("wake-agy"), "agy:a1", Value::Null);
    assert_eq!(agy_active["truncated"], false);

    let orch_sub = json!("wake-orch");
    let active = host.peer.stream(orch_sub.clone(), "orch:run1", Value::Null);
    assert_eq!(active["truncated"], false);

    let sent = post(
        &mut claude,
        "team",
        &orch_address,
        "custom namespace wake body sentinel",
    );
    assert_eq!(sent["targets"][0]["address"], orch_address);
    assert_eq!(sent["targets"][0]["reachability"]["state"], "connected");

    let event = host.peer.event(&orch_sub, "event");
    assert_eq!(event["name"], "wake");
    assert_eq!(event["data"], json!({"hint":"run: ap read"}));
    assert!(!event.to_string().contains("wake body sentinel"));

    let replay = host.peer.call(
        "events/poll",
        json!({"name":"wake","arguments":{"session":"orch:run1"},"cursor":active["cursor"]}),
    );
    assert_eq!(replay["events"].as_array().unwrap().len(), 1);
    assert_eq!(replay["events"][0]["eventId"], event["eventId"]);
}

#[test]
fn operator_relay_auto_starts_reads_streams_facts_denies_writes_and_supports_one_shot() {
    let service = Service::stopped();
    assert!(!service.socket().exists());

    // Empty session env vars are treated as absent and allow ap operator to connect.
    let mut op_cmd = service.command("operator");
    op_cmd
        .env("PI_SESSION_ID", "")
        .env("AGENT_POST_SESSION", "");
    let mut op = service.relay_command(op_cmd);

    let initial = op.peer.call("ap.snapshot", json!({}));
    assert!(service.socket().exists());
    assert_eq!(initial["rooms"], json!([]));
    assert!(initial["cursor"].is_string());

    let mut alice = service.cli("pi:alice");
    let mut bob = service.cli("pi:bob");
    let alice_addr = join(&mut alice, "team");
    let bob_addr = join(&mut bob, "team");
    let room_post = post(&mut alice, "team", &bob_addr, "room body for operator");
    let dm_post = alice.call(
        "ap.post",
        json!({"id":Uuid::new_v4(),"target":format!("@{bob_addr}"),"mentions":[],"body":"dm body for operator"}),
    );
    let dm_room = dm_post["room"].as_str().unwrap().to_owned();
    let bob_page = bob.call("ap.peek", json!({"limit":1}));
    let bob_token = bob_page["token"].as_str().unwrap().to_owned();

    // Operator reads: ap.snapshot, ap.who, ap.history (room + DM), ap.get (room + DM).
    let snap = op.peer.call("ap.snapshot", json!({}));
    assert!(
        snap["rooms"]
            .as_array()
            .unwrap()
            .iter()
            .any(|room| room["id"] == "team")
    );
    assert!(
        snap["rooms"]
            .as_array()
            .unwrap()
            .iter()
            .any(|room| room["id"] == dm_room)
    );
    let who_all = op.peer.call("ap.who", json!({}));
    assert_eq!(who_all["total"], 2);
    let who_team = op.peer.call("ap.who", json!({"room":"team"}));
    assert_eq!(who_team["total"], 2);
    let team_history = op.peer.call("ap.history", json!({"room":"team"}));
    assert_eq!(team_history["items"][0]["body"], "room body for operator");
    let dm_history = op.peer.call("ap.history", json!({"room":dm_room}));
    assert_eq!(dm_history["items"][0]["body"], "dm body for operator");
    let fetched = op
        .peer
        .call("ap.get", json!({"ids":[room_post["id"], dm_post["id"]]}));
    assert_eq!(fetched["total"], 2);
    assert_eq!(fetched["items"][0]["body"], "room body for operator");
    assert_eq!(fetched["items"][1]["body"], "dm body for operator");

    // Operator event discovery, poll, and live stream for `fact`.
    let listed = op.peer.call("events/list", json!({}));
    assert_eq!(listed["events"].as_array().unwrap().len(), 1);
    assert_eq!(listed["events"][0]["name"], "fact");
    let polled = op.peer.call(
        "events/poll",
        json!({"name":"fact","cursor":initial["cursor"]}),
    );
    assert!(
        polled["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["data"]["kind"] == "post")
    );
    assert!(!polled.to_string().contains("room body for operator"));
    assert!(!polled.to_string().contains("dm body for operator"));

    let stream_id = json!("op-facts");
    op.peer.request(
        stream_id.clone(),
        "events/stream",
        json!({"name":"fact","cursor":null,"heartbeatMs":100}),
    );
    let active = op.peer.event(&stream_id, "active");
    assert_eq!(active["truncated"], false);
    let live_post = post(&mut bob, "team", &alice_addr, "live fact body");
    let fact_event = op.peer.event(&stream_id, "event");
    assert_eq!(fact_event["name"], "fact");
    assert_eq!(fact_event["data"]["kind"], "post");
    assert_eq!(fact_event["data"]["ref"], live_post["id"]);
    assert!(!fact_event.to_string().contains("live fact body"));
    op.peer.cancel(stream_id);

    // Operator denies all write methods and `wake` subscriptions.
    assert_eq!(
        op.peer.response(
            "ap.post",
            json!({"id":Uuid::new_v4(),"target":"team","mentions":[],"body":"denied"})
        )["error"]["code"],
        -32003
    );
    assert_eq!(
        op.peer.response("ap.join", json!({"room":"team"}))["error"]["code"],
        -32003
    );
    assert_eq!(
        op.peer.response("ap.leave", json!({"room":"team"}))["error"]["code"],
        -32003
    );
    assert_eq!(
        op.peer.response("ap.accept", json!({"token":bob_token}))["error"]["code"],
        -32003
    );
    assert_eq!(
        op.peer.response("ap.stop", json!({}))["error"]["code"],
        -32003
    );
    assert_eq!(
        op.peer
            .response("ap.watch", json!({"target":format!("@{bob_addr}")}))["error"]["code"],
        -32003
    );
    assert_eq!(
        op.peer.response("ap.peek", json!({}))["error"]["code"],
        -32003
    );
    assert_eq!(
        op.peer.response(
            "events/stream",
            json!({"name":"wake","arguments":{"session":"pi:bob"},"cursor":null})
        )["error"]["code"],
        -32024
    );
    assert_eq!(
        op.peer.response(
            "events/poll",
            json!({"name":"wake","arguments":{"session":"pi:bob"},"cursor":null})
        )["error"]["code"],
        -32024
    );

    // One-shot piped ap.snapshot emits the full response and exits cleanly.
    let mut oneshot = service
        .command("operator")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = oneshot.stdin.take().unwrap();
        stdin
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ap.snapshot\",\"params\":{}}\n")
            .unwrap();
    }
    let output = oneshot.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr={:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8(output.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1);
    let reply: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(reply["jsonrpc"], "2.0");
    assert_eq!(reply["id"], 1);
    assert!(reply["result"]["cursor"].is_string());
    assert!(
        reply["result"]["rooms"]
            .as_array()
            .unwrap()
            .iter()
            .any(|room| room["id"] == "team")
    );

    // ap mcp remains strictly Role::AgentMcp: rejects native ap.* methods and `fact`.
    let mut mcp = service.relay();
    assert_eq!(
        mcp.peer.response("ap.snapshot", json!({}))["error"]["code"],
        -32003
    );
    assert_eq!(
        mcp.peer.response("ap.who", json!({}))["error"]["code"],
        -32003
    );
    assert_eq!(
        mcp.peer.response("ap.history", json!({"room":"team"}))["error"]["code"],
        -32003
    );
    assert_eq!(
        mcp.peer
            .response("ap.get", json!({"ids":[room_post["id"]]}))["error"]["code"],
        -32003
    );
    assert_eq!(
        mcp.peer.response("events/poll", json!({"name":"fact"}))["error"]["code"],
        -32024
    );
    assert_eq!(
        mcp.peer.response("events/stream", json!({"name":"fact"}))["error"]["code"],
        -32024
    );

    drop(op);
    drop(mcp);
    alice.call("ap.stop", json!({}));
    let deadline = Instant::now() + THRESHOLD;
    while service.socket().exists() {
        assert!(Instant::now() < deadline, "daemon did not stop");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn operator_snapshot_paginates_large_store_under_frame_limit_and_detects_conflicts() {
    let mut service = Service::new();
    let mut alice = service.cli("pi:alice");
    let mut bob = service.cli("pi:bob");
    let mut op = service.peer("operator", None);

    let alice_address = join(&mut alice, "seed-team");
    let bob_address = join(&mut bob, "seed-team");
    alice.call("ap.watch", json!({"target": bob_address}));
    bob.call("ap.watch", json!({"target": alice_address}));

    let small = op.call("ap.snapshot", json!({}));
    assert_eq!(small["truncated"], false);
    assert!(small["next_page_cursor"].is_null());
    assert_eq!(
        op.call(
            "events/poll",
            json!({"name": "fact", "cursor": small["cursor"]})
        )["truncated"],
        false
    );

    let discover = op.call("rpc.discover", json!({}));
    let snapshot_method = discover["methods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|method| method["name"] == "ap.snapshot")
        .unwrap();
    let params = snapshot_method["params"].as_array().unwrap();
    let param_names: Vec<_> = params
        .iter()
        .map(|param| param["name"].as_str().unwrap())
        .collect();
    assert_eq!(param_names, vec!["limit", "page_cursor"]);
    assert_eq!(
        params[0]["schema"],
        json!({"type": "integer", "minimum": 1, "maximum": 256})
    );
    assert_eq!(params[1]["schema"], json!({"type": ["string", "null"]}));

    drop(op);
    drop(bob);
    drop(alice);
    service.crash();

    // Seed 3,000 distinct room joins plus extra sessions and watches so unpaginated
    // ap.snapshot {} exceeds the 512 KiB wire frame cap.
    const EXTRA_ROOMS: usize = 3_000;
    const EXTRA_SESSIONS: usize = 20;
    const EXTRA_WATCHES: usize = 20;
    {
        let db = rusqlite::Connection::open(service.tmp.path().join("db/post.db")).unwrap();
        let tx = db.unchecked_transaction().unwrap();
        let mut rev: i64 = tx
            .query_row("SELECT rev FROM state", [], |row| row.get(0))
            .unwrap();
        for index in 0..EXTRA_SESSIONS {
            let session_id = format!("pi:bulk-{index:04}");
            let address = format!("pi-z{:03}", index);
            tx.execute(
                "INSERT INTO session(id, address) VALUES (?1, ?2)",
                rusqlite::params![session_id, address],
            )
            .unwrap();
        }
        for index in 0..EXTRA_ROOMS {
            rev += 1;
            let room_id =
                format!("bulk-room-exceeding-single-frame-snapshot-limit-section-{index:04}");
            let session_id = format!("pi:bulk-{:04}", index % EXTRA_SESSIONS);
            tx.execute(
                "INSERT INTO room(id, kind) VALUES (?1, 'team')",
                rusqlite::params![room_id],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO member(room, session, joined_rev, left_rev) VALUES (?1, ?2, ?3, NULL)",
                rusqlite::params![room_id, session_id, rev],
            )
            .unwrap();
        }
        for index in 0..EXTRA_WATCHES {
            let watcher = format!("pi:bulk-{index:04}");
            let target = format!("pi:bulk-{:04}", (index + 1) % EXTRA_SESSIONS);
            tx.execute(
                "INSERT INTO watch(watcher, target) VALUES (?1, ?2)",
                rusqlite::params![watcher, target],
            )
            .unwrap();
        }
        rev += 1;
        tx.execute("UPDATE state SET rev = ?1", rusqlite::params![rev])
            .unwrap();
        tx.execute(
            "INSERT INTO change(rev, ordinal, kind, room, ref, at) VALUES (?1, 1, 'join', 'seed-team', ?2, 1000)",
            rusqlite::params![rev, alice_address],
        )
        .unwrap();
        tx.commit().unwrap();
    }

    service.start();
    let mut op = service.peer("operator", None);
    let mut alice = service.cli("pi:alice");

    let unpaged = op.response("ap.snapshot", json!({}));
    assert_eq!(unpaged["error"]["code"], -32602);
    assert!(
        unpaged["error"]["message"]
            .as_str()
            .unwrap()
            .contains("frame limit"),
        "expected frame limit error on unpaginated 2,700+ membership snapshot, got: {unpaged}"
    );

    let mut all_sessions = Vec::new();
    let mut all_rooms = Vec::new();
    let mut all_members = Vec::new();
    let mut all_watches = Vec::new();
    let mut page_cursor: Option<String> = None;
    let mut watermark: Option<Value> = None;
    let mut fact_cursor: Option<String> = None;
    let mut pages = 0usize;
    let mut max_frame_bytes = 0usize;
    let mut first_page_token = None;

    loop {
        let params = match (&page_cursor, pages) {
            (None, _) => json!({"limit": 256}),
            // Verify omitting limit on a continuation call uses the bounded default.
            (Some(token), 1) => json!({"page_cursor": token}),
            (Some(token), _) => json!({"limit": 256, "page_cursor": token}),
        };
        let response = op.response("ap.snapshot", params);
        assert!(
            response.get("error").is_none(),
            "paginated snapshot failed on page {pages}: {response}"
        );
        let frame_bytes = serde_json::to_vec(&response).unwrap().len();
        max_frame_bytes = max_frame_bytes.max(frame_bytes);
        assert!(
            frame_bytes < 512 * 1024,
            "page {pages} exceeded 512 KiB frame limit: {frame_bytes}"
        );

        let result = &response["result"];
        let page_sessions = result["sessions"].as_array().unwrap();
        let page_rooms = result["rooms"].as_array().unwrap();
        let page_members = result["members"].as_array().unwrap();
        let page_watches = result["watches"].as_array().unwrap();
        let page_rows =
            page_sessions.len() + page_rooms.len() + page_members.len() + page_watches.len();
        assert!(
            (1..=256).contains(&page_rows),
            "unexpected row count {page_rows} on page {pages}"
        );

        if let Some(expected) = &watermark {
            assert_eq!(&result["watermark"], expected);
        } else {
            watermark = Some(result["watermark"].clone());
        }
        let cursor = result["cursor"].as_str().unwrap().to_owned();
        if let Some(expected) = &fact_cursor {
            assert_eq!(&cursor, expected);
        } else {
            fact_cursor = Some(cursor);
        }

        all_sessions.extend(page_sessions.iter().cloned());
        all_rooms.extend(page_rooms.iter().cloned());
        all_members.extend(page_members.iter().cloned());
        all_watches.extend(page_watches.iter().cloned());
        pages += 1;

        if result["truncated"] == true {
            let next = result["next_page_cursor"].as_str().unwrap().to_owned();
            if first_page_token.is_none() {
                first_page_token = Some(next.clone());
            }
            page_cursor = Some(next);
        } else {
            assert_eq!(result["truncated"], false);
            assert!(result["next_page_cursor"].is_null());
            break;
        }
    }

    assert!(pages > 10, "expected multi-page scan, got {pages}");
    assert_eq!(all_sessions.len(), 2 + EXTRA_SESSIONS);
    assert_eq!(all_rooms.len(), 1 + EXTRA_ROOMS);
    assert_eq!(all_members.len(), 2 + EXTRA_ROOMS);
    assert_eq!(all_watches.len(), 2 + EXTRA_WATCHES);

    let session_keys: std::collections::BTreeSet<_> = all_sessions
        .iter()
        .map(|row| row["address"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(session_keys.len(), all_sessions.len());
    assert!(
        all_sessions
            .windows(2)
            .all(|pair| pair[0]["address"].as_str() < pair[1]["address"].as_str())
    );

    let room_keys: std::collections::BTreeSet<_> = all_rooms
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(room_keys.len(), all_rooms.len());
    assert!(
        all_rooms
            .windows(2)
            .all(|pair| pair[0]["id"].as_str() < pair[1]["id"].as_str())
    );

    let member_keys: std::collections::BTreeSet<_> = all_members
        .iter()
        .map(|row| {
            (
                row["room"].as_str().unwrap().to_owned(),
                row["address"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(member_keys.len(), all_members.len());
    assert!(all_members.windows(2).all(|pair| {
        (pair[0]["room"].as_str(), pair[0]["address"].as_str())
            < (pair[1]["room"].as_str(), pair[1]["address"].as_str())
    }));

    let watch_keys: std::collections::BTreeSet<_> = all_watches
        .iter()
        .map(|row| {
            (
                row["watcher"].as_str().unwrap().to_owned(),
                row["target"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(watch_keys.len(), all_watches.len());
    assert!(all_watches.windows(2).all(|pair| {
        (pair[0]["watcher"].as_str(), pair[0]["target"].as_str())
            < (pair[1]["watcher"].as_str(), pair[1]["target"].as_str())
    }));

    // Verify invalid limits, unknown fields, malformed/tampered/cross-domain/foreign tokens.
    let valid_token = first_page_token.unwrap();
    let fact_cursor = fact_cursor.unwrap();
    for bad_params in [
        json!({"limit": 0}),
        json!({"limit": -1}),
        json!({"limit": 257}),
        json!({"cursor": valid_token}),
        json!({"page_cursor": ""}),
        json!({"page_cursor": "not-a-valid-token"}),
        json!({"page_cursor": fact_cursor}),
    ] {
        let err = op.response("ap.snapshot", bad_params);
        assert_eq!(err["error"]["code"], -32602, "expected -32602 for {err}");
        assert_eq!(err["error"]["data"]["kind"], "usage");
    }

    let mut tampered = valid_token.clone();
    tampered.replace_range(..1, if tampered.starts_with('A') { "B" } else { "A" });
    let tampered_err = op.response("ap.snapshot", json!({"page_cursor": tampered}));
    assert_eq!(tampered_err["error"]["code"], -32602);
    assert_eq!(tampered_err["error"]["data"]["kind"], "usage");

    let other_service = Service::new();
    let mut other_cli = other_service.cli("pi:other");
    join(&mut other_cli, "other-room");
    let mut other_op = other_service.peer("operator", None);
    let foreign_page = other_op.call("ap.snapshot", json!({"limit": 1}));
    let foreign_token = foreign_page["next_page_cursor"].as_str().unwrap();
    let foreign_err = op.response("ap.snapshot", json!({"page_cursor": foreign_token}));
    assert_eq!(foreign_err["error"]["code"], -32602);
    assert_eq!(foreign_err["error"]["data"]["kind"], "usage");

    // Verify fact cursor from paginated snapshot works with events/poll(name="fact").
    let before_poll = op.call(
        "events/poll",
        json!({"name": "fact", "cursor": fact_cursor}),
    );
    assert_eq!(before_poll["truncated"], false);
    assert_eq!(before_poll["events"], json!([]));

    // Concurrent mutation between pages must return Conflict (-32005), and restarting succeeds.
    let stale_page_1 = op.call("ap.snapshot", json!({"limit": 256}));
    let stale_token = stale_page_1["next_page_cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    let old_rev = stale_page_1["watermark"]["rev"].as_i64().unwrap();

    join(&mut alice, "after-page-one");
    post(&mut alice, "seed-team", &bob_address, "concurrent write");

    let conflict = op.response(
        "ap.snapshot",
        json!({"limit": 256, "page_cursor": stale_token}),
    );
    assert_eq!(conflict["error"]["code"], -32005);
    assert_eq!(conflict["error"]["data"]["kind"], "conflict");
    assert!(
        conflict["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Restart"),
        "expected restart message in conflict: {conflict}"
    );

    let after_poll = op.call(
        "events/poll",
        json!({"name": "fact", "cursor": fact_cursor}),
    );
    assert_eq!(after_poll["truncated"], false);
    assert!(
        after_poll["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["data"]["kind"] == "post")
    );

    // Restarting from page 1 scans cleanly to completion at the new watermark.
    let mut restarted_rooms = Vec::new();
    let mut next = None;
    let mut new_rev = None;
    loop {
        let params = match &next {
            None => json!({"limit": 256}),
            Some(token) => json!({"limit": 256, "page_cursor": token}),
        };
        let page = op.call("ap.snapshot", params);
        let rev = page["watermark"]["rev"].as_i64().unwrap();
        assert!(rev > old_rev);
        if let Some(expected) = new_rev {
            assert_eq!(rev, expected);
        } else {
            new_rev = Some(rev);
        }
        restarted_rooms.extend(
            page["rooms"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["id"].as_str().unwrap().to_owned()),
        );
        if page["truncated"] == true {
            next = Some(page["next_page_cursor"].as_str().unwrap().to_owned());
        } else {
            break;
        }
    }
    assert_eq!(restarted_rooms.len(), 2 + EXTRA_ROOMS);
    assert!(restarted_rooms.iter().any(|id| id == "after-page-one"));
    eprintln!(
        "paginated snapshot: {pages} pages, max frame {max_frame_bytes} bytes (< 524288), {} memberships, conflict + restart verified",
        all_members.len()
    );
}

struct BoundedPipe(ChildStdout);

impl Read for BoundedPipe {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let mut fd = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // The descriptor and pollfd remain live for this read.
        match unsafe { libc::poll(&mut fd, 1, THRESHOLD.as_millis() as i32) } {
            ..=-1 => Err(io::Error::last_os_error()),
            0 => Err(io::ErrorKind::TimedOut.into()),
            _ => self.0.read(buffer),
        }
    }
}
