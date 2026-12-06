use crate::kernel::{Fault, Kind, Principal, Result};
use serde_json::Value;
use std::{env, ffi::OsString};

const SESSION_ENV: &[(&str, &str)] = &[
    ("claude", "CLAUDE_CODE_SESSION_ID"),
    ("codex", "CODEX_THREAD_ID"),
    ("pi", "PI_SESSION_ID"),
    ("agy", "ANTIGRAVITY_CONVERSATION_ID"),
];

fn denied(message: &str) -> Fault {
    Fault::new(Kind::PermissionDenied, message)
}

pub(super) fn resolve() -> Result<Option<Principal>> {
    from_env(|name| env::var_os(name))
}

fn from_env(get: impl Fn(&str) -> Option<OsString>) -> Result<Option<Principal>> {
    let mut candidates = SESSION_ENV.iter().filter_map(|(harness, var)| {
        get(var)
            .filter(|value| !value.is_empty())
            .map(|value| (*harness, value))
    });
    let Some((harness, native)) = candidates.next() else {
        return Ok(None);
    };
    if candidates.next().is_some() {
        return Err(denied(
            "Several harness session variables are set. Keep only the active harness identity.",
        ));
    }
    let mut native = native
        .into_string()
        .map_err(|_| denied("The harness session id must use UTF-8."))?;
    if harness == "agy"
        && let Some(source) = get("ANTIGRAVITY_SOURCE_METADATA").filter(|value| !value.is_empty())
    {
        if source.len() > 65_536 {
            return Err(denied("Antigravity source metadata exceeds 64 KiB."));
        }
        let raw = source
            .into_string()
            .map_err(|_| denied("Antigravity source metadata must use UTF-8."))?;
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|_| denied("Antigravity source metadata must be a JSON object."))?;
        let metadata = parsed
            .as_object()
            .ok_or_else(|| denied("Antigravity source metadata must be a JSON object."))?;
        if let Some(root) = metadata.get("rootConversationId") {
            native = root
                .as_str()
                .ok_or_else(|| denied("Antigravity rootConversationId must be a session id."))?
                .to_owned();
        }
    }
    Principal::parse(&format!("{harness}:{native}"))
        .map(Some)
        .map_err(|_| denied("The active harness supplied an invalid session id."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(values: &[(&str, &str)]) -> Result<Option<Principal>> {
        from_env(|name| {
            values
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        })
    }

    #[test]
    fn identity_is_bound_to_one_harness_and_uses_agy_roots() {
        assert_eq!(
            identity(&[("PI_SESSION_ID", "p1")])
                .unwrap()
                .unwrap()
                .as_str(),
            "pi:p1"
        );
        assert_eq!(
            identity(&[("PI_SESSION_ID", "p1"), ("CODEX_THREAD_ID", "c1")])
                .unwrap_err()
                .kind,
            Kind::PermissionDenied
        );
        assert_eq!(
            identity(&[
                ("ANTIGRAVITY_CONVERSATION_ID", "child"),
                (
                    "ANTIGRAVITY_SOURCE_METADATA",
                    r#"{"rootConversationId":"parent","other":"kept"}"#
                )
            ])
            .unwrap()
            .unwrap()
            .as_str(),
            "agy:parent"
        );
        assert_eq!(
            identity(&[("PI_SESSION_ID", "../hostile")])
                .unwrap_err()
                .kind,
            Kind::PermissionDenied
        );
        assert!(identity(&[("PI_SESSION_ID", "")]).unwrap().is_none());
    }
}
