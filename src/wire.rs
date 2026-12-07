use crate::kernel::{Fault, Kind, Principal, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::io::{self, BufRead};

pub const FRAME_BYTES: usize = 512 * 1024;
pub const GENERATION: u32 = 1;
pub const MCP_VERSION: &str = "2026-07-28";
pub const EVENTS: &str = "io.modelcontextprotocol/events";
pub const SUBSCRIPTION_ID: &str = "io.modelcontextprotocol/subscriptionId";

#[derive(Clone, Copy, Deserialize, Serialize, Debug, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    Cli,
    AgentMcp,
    Operator,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    #[serde(default)]
    pub generation: Option<u32>,
    pub role: Role,
    #[serde(default)]
    pub client: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub store: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Peer {
    pub role: Role,
    pub principal: Option<Principal>,
}

impl Hello {
    pub fn bind(self, store: &str) -> Result<Peer> {
        if self
            .generation
            .is_some_and(|generation| generation != GENERATION)
            || self
                .store
                .as_ref()
                .is_some_and(|identity| identity != store)
        {
            return Err(Fault::new(
                Kind::Conflict,
                "The socket serves a different store or protocol generation.",
            ));
        }
        if self
            .client
            .as_ref()
            .is_some_and(|client| client.len() > 128 || client.chars().any(char::is_control))
        {
            return Err(Fault::usage(
                "The hello client label must be short and printable.",
            ));
        }
        if self.session.is_some() && self.role != Role::Cli {
            return Err(Fault::usage(
                "Only a CLI connection binds its session in hello.",
            ));
        }
        let principal = self.session.as_deref().map(Principal::parse).transpose()?;
        Ok(Peer {
            role: self.role,
            principal,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Id {
    Text(String),
    Number(i64),
}

pub struct Request {
    pub id: Option<Id>,
    pub method: String,
    pub params: Value,
}

impl Request {
    pub fn decode(line: &[u8]) -> std::result::Result<Self, Value> {
        let raw: Value = serde_json::from_slice(line)
            .map_err(|_| protocol_error(None, -32700, "Parse error"))?;
        let id = raw
            .get("id")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| protocol_error(None, -32600, "Invalid Request"))?;
        let method = raw
            .get("method")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty() && name.len() <= 128);
        if raw.get("jsonrpc") != Some(&json!("2.0")) || method.is_none() {
            return Err(protocol_error(id.as_ref(), -32600, "Invalid Request"));
        }
        let params = raw.get("params").cloned().unwrap_or_else(|| json!({}));
        Ok(Self {
            id,
            method: method.expect("validated method").into(),
            params,
        })
    }
}

pub fn params<T: DeserializeOwned>(value: Value) -> Result<T> {
    serde_json::from_value(value)
        .map_err(|_| Fault::usage("Invalid parameters for this method. See rpc.discover."))
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","method":method,"params":params})
}

pub fn result(id: &Id, data: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":data})
}

pub fn protocol_error(id: Option<&Id>, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

pub fn fault(id: &Id, error: &Fault, event: bool) -> Value {
    let code = match error.kind {
        Kind::Usage => -32602,
        Kind::PermissionDenied if event => -32024,
        Kind::NotFound if event => -32023,
        Kind::Unsupported if event => -32026,
        Kind::Runtime | Kind::Panic | Kind::Interrupted | Kind::Terminated => -32603,
        Kind::PermissionDenied => -32003,
        Kind::NotFound => -32004,
        Kind::Conflict => -32005,
        Kind::GuardDenied => -32006,
        Kind::ResourceLocked => -32007,
        Kind::Unsupported => -32601,
    };
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":error.message,"data":{"kind":error.kind}}})
}

pub fn from_error(error: &Value) -> Fault {
    let kind = error
        .pointer("/data/kind")
        .and_then(Value::as_str)
        .and_then(|kind| match kind {
            "usage" => Some(Kind::Usage),
            "permission_denied" => Some(Kind::PermissionDenied),
            "not_found" => Some(Kind::NotFound),
            "conflict" => Some(Kind::Conflict),
            "guard_denied" => Some(Kind::GuardDenied),
            "resource_locked" => Some(Kind::ResourceLocked),
            "unsupported" => Some(Kind::Unsupported),
            _ => None,
        })
        .unwrap_or(Kind::Runtime);
    Fault::new(
        kind,
        error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Invalid response from the daemon."),
    )
}

pub fn read_frame(reader: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<bool> {
    line.clear();
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return if line.is_empty() {
                Ok(false)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        let end = buf.iter().position(|&byte| byte == b'\n');
        let size = end.map_or(buf.len(), |index| index + 1);
        append_frame(line, &buf[..size])?;
        reader.consume(size);
        if end.is_some() {
            return Ok(true);
        }
    }
}

pub(crate) fn append_frame(line: &mut Vec<u8>, input: &[u8]) -> io::Result<()> {
    if line.len() + input.len() > FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "JSON-RPC frame exceeds the byte limit",
        ));
    }
    line.extend_from_slice(input);
    Ok(())
}

struct Method {
    name: &'static str,
    summary: &'static str,
    fields: &'static [&'static str],
}

const METHODS: &[Method] = &[
    Method {
        name: "hello",
        summary: "Bind the native peer role and CLI identity",
        fields: &["generation", "role!", "client", "session", "store"],
    },
    Method {
        name: "rpc.discover",
        summary: "Read the method and type inventory",
        fields: &[],
    },
    Method {
        name: "ap.join",
        summary: "Join a named team room",
        fields: &["room!", "dry_run"],
    },
    Method {
        name: "ap.leave",
        summary: "Leave a team room",
        fields: &["room!", "dry_run"],
    },
    Method {
        name: "ap.who",
        summary: "List current members and reachability",
        fields: &["room", "offset", "limit"],
    },
    Method {
        name: "ap.post",
        summary: "Commit an immutable post",
        fields: &[
            "id!", "target!", "body!", "mentions", "reply_to", "watch", "dry_run",
        ],
    },
    Method {
        name: "ap.watch",
        summary: "Toggle a standing departure watch",
        fields: &["target!", "off", "dry_run"],
    },
    Method {
        name: "ap.peek",
        summary: "Issue one contiguous attention page",
        fields: &["limit", "cursor"],
    },
    Method {
        name: "ap.accept",
        summary: "Accept the issued attention prefix",
        fields: &["token!"],
    },
    Method {
        name: "ap.get",
        summary: "Read visible posts by immutable ID",
        fields: &["ids!", "offset", "limit"],
    },
    Method {
        name: "ap.history",
        summary: "Read a room history page",
        fields: &["room!", "after", "limit"],
    },
    Method {
        name: "ap.unread",
        summary: "Read the caller's current attention count",
        fields: &[],
    },
    Method {
        name: "ap.status",
        summary: "Inspect reachability and unread state",
        fields: &[],
    },
    Method {
        name: "ap.snapshot",
        summary: "Read a consistent operator snapshot",
        fields: &["limit", "page_cursor"],
    },
    Method {
        name: "ap.stop",
        summary: "Stop the local daemon",
        fields: &["dry_run"],
    },
    Method {
        name: "server/discover",
        summary: "Discover MCP server capabilities",
        fields: &["_meta"],
    },
    Method {
        name: "events/list",
        summary: "List allowed event types",
        fields: &["cursor", "_meta"],
    },
    Method {
        name: "events/poll",
        summary: "Poll for occurrences after a cursor",
        fields: &[
            "name!",
            "arguments",
            "cursor",
            "maxAgeMs",
            "maxEvents",
            "_meta",
        ],
    },
    Method {
        name: "events/stream",
        summary: "Open a SEP-3415 push subscription",
        fields: &[
            "name!",
            "arguments",
            "cursor",
            "maxAgeMs",
            "heartbeatMs",
            "_meta",
        ],
    },
    Method {
        name: "events/subscribe",
        summary: "Webhook delivery is unsupported",
        fields: &[],
    },
    Method {
        name: "events/unsubscribe",
        summary: "Webhook delivery is unsupported",
        fields: &[],
    },
];

pub fn openrpc() -> Value {
    let methods = METHODS.iter().map(|method| {
        let params: Vec<_> = method.fields.iter().map(|field| {
            let name = field.trim_end_matches('!');
            let schema = match (method.name, name) {
                ("ap.snapshot", "limit") => json!({"type":"integer","minimum":1,"maximum":256}),
                (_, "dry_run" | "watch" | "off") => json!({"type":"boolean"}),
                (
                    _,
                    "offset" | "limit" | "after" | "heartbeatMs" | "maxAgeMs" | "maxEvents"
                    | "generation",
                ) => json!({"type":"integer","minimum":0}),
                (_, "arguments" | "_meta") => json!({"type":"object"}),
                (_, "mentions" | "ids") => json!({"type":"array","items":{"type":"string"}}),
                (_, "cursor" | "page_cursor") => json!({"type":["string","null"]}),
                _ => json!({"type":"string"}),
            };
            json!({"name":name,"required":field.ends_with('!'),"schema":schema})
        }).collect();
        json!({"name":method.name,"summary":method.summary,"paramStructure":"by-name","params":params,"result":{"name":"result","schema":{"type":"object"}}})
    }).collect::<Vec<_>>();
    json!({"openrpc":"1.3.2","info":{"title":"agent-post","version":env!("CARGO_PKG_VERSION")},"methods":methods})
}
