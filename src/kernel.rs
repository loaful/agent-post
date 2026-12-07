use serde::{Deserialize, Serialize};
use std::{
    fmt,
    time::{SystemTime, UNIX_EPOCH},
};
use uuid::Uuid;

pub const BODY_BYTES: usize = 6000;
pub const WAKE_HINT: &str = "run: ap read";
pub type Millis = i64;
pub type Result<T> = std::result::Result<T, Fault>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Runtime,
    Usage,
    PermissionDenied,
    NotFound,
    Conflict,
    GuardDenied,
    ResourceLocked,
    Unsupported,
    Panic,
    Interrupted,
    Terminated,
}

#[derive(Debug)]
pub struct Fault {
    pub kind: Kind,
    pub message: String,
}

impl Fault {
    pub fn new(kind: Kind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new(Kind::Usage, message)
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.message.fmt(f)
    }
}

impl std::error::Error for Fault {}

pub fn now() -> Millis {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before Unix epoch")
        .as_millis() as Millis
}

#[derive(
    Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize,
)]
pub struct Position {
    pub rev: i64,
    pub ordinal: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Principal(String);

impl Principal {
    pub fn parse(value: &str) -> Result<Self> {
        let (ns, native) = value
            .split_once(':')
            .ok_or_else(|| Fault::usage("Use a scoped session such as pi:session-id."))?;
        if !namespace(ns) || !identifier(native, 180) {
            return Err(Fault::usage(
                "Use a valid session namespace and native session id.",
            ));
        }
        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn harness(&self) -> &str {
        self.0.split_once(':').expect("validated principal").0
    }
}

fn namespace(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && !matches!(value, "system" | "dm")
        && value.as_bytes()[0].is_ascii_lowercase()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
}

fn identifier(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && !value.contains("..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

pub fn room(value: &str) -> Result<&str> {
    if !identifier(value, 80) || !value.as_bytes()[0].is_ascii_alphanumeric() {
        return Err(Fault::usage(
            "Use a room name such as team-alpha with up to 80 ASCII letters, digits, dots, dashes or underscores.",
        ));
    }
    Ok(value)
}

pub fn room_ref(value: &str) -> Result<&str> {
    if let Some(pair) = value.strip_prefix("dm:") {
        if let Some((a, b)) = pair.split_once(':')
            && a < b
            && address(a).is_ok_and(|id| id == a)
            && address(b).is_ok_and(|id| id == b)
        {
            return Ok(value);
        }
        return Err(Fault::usage("Use a DM room reference returned by ap post."));
    }
    room(value)
}

pub fn address(value: &str) -> Result<&str> {
    let value = value.strip_prefix('@').unwrap_or(value);
    let valid = value.split_once('-').is_some_and(|(ns, suffix)| {
        namespace(ns)
            && suffix.len() == 4
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    });
    if !valid {
        return Err(Fault::usage("Use a session address such as @pi-a12b."));
    }
    Ok(value)
}

pub fn body(value: &str) -> Result<()> {
    if value.len() > BODY_BYTES
        || value.chars().any(|ch| {
            (ch.is_control() && !matches!(ch, '\n' | '\t'))
                || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return Err(Fault::usage(
            "Supply a body of up to 6000 UTF-8 bytes without terminal escapes, bidi controls or other control characters.",
        ));
    }
    Ok(())
}

pub fn post_id(value: &str) -> Result<Uuid> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| id.hyphenated().to_string().eq_ignore_ascii_case(value))
        .ok_or_else(|| Fault::usage("Use a hyphenated UUID for a post id."))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Reachability {
    Unknown,
    Connected,
    Disconnected { since: Millis },
}

pub fn notice_due(since: Millis, now: Millis, grace: Millis) -> bool {
    now.saturating_sub(since) >= grace
}

#[cfg(test)]
pub fn in_attention(joined_rev: i64, cursor: Position, item: Position) -> bool {
    joined_rev <= item.rev && cursor < item
}

pub fn accept_position(current: Position, lower: Position, upper: Position) -> Result<Position> {
    if upper < lower || lower > current {
        return Err(Fault::new(
            Kind::Conflict,
            "The issued page does not extend the current attention prefix.",
        ));
    }
    Ok(current.max(upper))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn principal_accepts_valid_namespaces_and_rejects_reserved_or_malformed() {
        let max_ns = format!("a{}", "0".repeat(31));
        let max_native = "x".repeat(180);
        for valid in [
            "claude:c1",
            "codex:c2",
            "agy:a1",
            "pi:p1",
            "orch:run1",
            "a:1",
            "worker2:job_1-a.b",
            "systems:s1",
            "dm1:d1",
            &format!("{max_ns}:{max_native}"),
        ] {
            let parsed = Principal::parse(valid).unwrap_or_else(|e| panic!("{valid}: {e}"));
            assert_eq!(parsed.as_str(), valid);
            assert_eq!(parsed.harness(), valid.split_once(':').unwrap().0);
        }

        let too_long_ns = format!("a{}:run1", "0".repeat(32));
        let too_long_native = format!("orch:{}", "x".repeat(181));
        for invalid in [
            "",
            "orch",
            ":run1",
            "orch:",
            "system:1",
            "dm:1",
            "Orch:run1",
            "orCh:run1",
            "0orch:run1",
            "my-orch:run1",
            "my_orch:run1",
            "my.orch:run1",
            "orch:a:b",
            "orch:../bad",
            "orch:a/b",
            "orch:a b",
            &too_long_ns,
            &too_long_native,
        ] {
            let err = Principal::parse(invalid).expect_err(invalid);
            assert_eq!(err.kind, Kind::Usage, "{invalid}");
        }
    }

    #[test]
    fn address_and_dm_room_ref_follow_namespace_grammar() {
        let max_ns = format!("a{}", "z".repeat(31));
        let max_addr = format!("{max_ns}-09az");
        for (raw, expected) in [
            ("@pi-a12b", "pi-a12b"),
            ("pi-a12b", "pi-a12b"),
            ("@orch-09az", "orch-09az"),
            ("orch-09az", "orch-09az"),
            ("@a-0000", "a-0000"),
            ("@systems-abcd", "systems-abcd"),
            ("@dm1-9999", "dm1-9999"),
            (&format!("@{max_addr}"), max_addr.as_str()),
        ] {
            assert_eq!(address(raw).unwrap(), expected);
        }

        let too_long_addr = format!("@a{}-09az", "z".repeat(32));
        for invalid in [
            "@system-a12b",
            "system-a12b",
            "@dm-a12b",
            "dm-a12b",
            "@Orch-a12b",
            "@0orch-a12b",
            "@my-orch-a12b",
            "@my_orch-a12b",
            "@-a12b",
            "@@orch-a12b",
            "@orch-A12b",
            "@orch-a12",
            "@orch-a12bc",
            "@orch-a12_",
            &too_long_addr,
        ] {
            let err = address(invalid).expect_err(invalid);
            assert_eq!(err.kind, Kind::Usage, "{invalid}");
        }

        assert_eq!(
            room_ref("dm:orch-a12b:pi-0001").unwrap(),
            "dm:orch-a12b:pi-0001"
        );
        for invalid_dm in [
            "dm:pi-0001:orch-a12b",
            "dm:dm-a12b:pi-0001",
            "dm:pi-0001:system-a12b",
            "dm:@orch-a12b:pi-0001",
            "dm:my-orch-a12b:pi-0001",
        ] {
            assert_eq!(room_ref(invalid_dm).unwrap_err().kind, Kind::Usage);
        }
    }
}
