use crate::kernel::{Fault, Kind, Principal, Result};
use serde_json::Value;
use std::{env, ffi::OsString};

const SESSION_ENV: &[(&str, &str)] = &[
    ("claude", "CLAUDE_CODE_SESSION_ID"),
    ("codex", "CODEX_THREAD_ID"),
    ("pi", "PI_SESSION_ID"),
    ("agy", "ANTIGRAVITY_CONVERSATION_ID"),
];
const GENERIC_SESSION_ENV: &str = "AGENT_POST_SESSION";

enum Source {
    Harness(&'static str, OsString),
    Generic(OsString),
}

fn denied(message: &str) -> Fault {
    Fault::new(Kind::PermissionDenied, message)
}

pub(super) fn resolve() -> Result<Option<Principal>> {
    from_env(|name| env::var_os(name))
}

fn from_env(get: impl Fn(&str) -> Option<OsString>) -> Result<Option<Principal>> {
    let mut candidates = SESSION_ENV
        .iter()
        .filter_map(|(harness, var)| {
            get(var)
                .filter(|value| !value.is_empty())
                .map(|value| Source::Harness(harness, value))
        })
        .chain(
            get(GENERIC_SESSION_ENV)
                .filter(|value| !value.is_empty())
                .map(Source::Generic),
        );
    let Some(source) = candidates.next() else {
        return Ok(None);
    };
    if candidates.next().is_some() {
        return Err(denied(
            "Multiple session identity variables are set. Keep only one active session variable.",
        ));
    }
    match source {
        Source::Harness(harness, native) => resolve_harness(harness, native, &get),
        Source::Generic(raw) => resolve_generic(raw),
    }
}

fn resolve_harness(
    harness: &str,
    native: OsString,
    get: &impl Fn(&str) -> Option<OsString>,
) -> Result<Option<Principal>> {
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

fn resolve_generic(raw: OsString) -> Result<Option<Principal>> {
    let raw = raw
        .into_string()
        .map_err(|_| denied("AGENT_POST_SESSION must use UTF-8."))?;
    let principal = Principal::parse(&raw).map_err(|_| {
        denied(
            "AGENT_POST_SESSION must use <namespace>:<native-id> with a valid non-reserved namespace.",
        )
    })?;
    if SESSION_ENV
        .iter()
        .any(|(harness, _)| *harness == principal.harness())
    {
        return Err(denied(
            "AGENT_POST_SESSION cannot use a built-in harness namespace; set that harness's native session variable instead.",
        ));
    }
    Ok(Some(principal))
}

fn session_env_vars() -> impl Iterator<Item = &'static str> {
    SESSION_ENV
        .iter()
        .map(|(_, var)| *var)
        .chain(std::iter::once(GENERIC_SESSION_ENV))
}

pub(super) fn ensure_no_session() -> Result<()> {
    ensure_no_session_in(|name| env::var_os(name))
}

fn ensure_no_session_in(get: impl Fn(&str) -> Option<OsString>) -> Result<()> {
    if session_env_vars().any(|var| get(var).is_some_and(|value| !value.is_empty())) {
        return Err(denied(
            "Operator mode requires no session identity variables in the environment. Unset session identity variables before running ap operator.",
        ));
    }
    Ok(())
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

    #[test]
    fn generic_session_resolves_custom_namespaces_and_treats_empty_as_absent() {
        assert!(identity(&[("AGENT_POST_SESSION", "")]).unwrap().is_none());
        assert_eq!(
            identity(&[("AGENT_POST_SESSION", "orch:run1")])
                .unwrap()
                .unwrap()
                .as_str(),
            "orch:run1"
        );
        assert_eq!(
            identity(&[
                ("PI_SESSION_ID", ""),
                ("CLAUDE_CODE_SESSION_ID", ""),
                ("AGENT_POST_SESSION", "worker2:job_1-a.b"),
                (
                    "ANTIGRAVITY_SOURCE_METADATA",
                    r#"{"rootConversationId":"ignored-for-generic"}"#
                )
            ])
            .unwrap()
            .unwrap()
            .as_str(),
            "worker2:job_1-a.b"
        );
        assert_eq!(
            identity(&[("PI_SESSION_ID", "p1"), ("AGENT_POST_SESSION", "")])
                .unwrap()
                .unwrap()
                .as_str(),
            "pi:p1"
        );
    }

    #[test]
    fn generic_session_fails_closed_on_conflicts_and_disallowed_namespaces() {
        for (var, value, generic) in [
            ("CLAUDE_CODE_SESSION_ID", "c1", "orch:run1"),
            ("CODEX_THREAD_ID", "t1", "orch:run1"),
            ("PI_SESSION_ID", "p1", "orch:run1"),
            ("ANTIGRAVITY_CONVERSATION_ID", "a1", "orch:run1"),
            ("PI_SESSION_ID", "p1", "pi:p1"),
            ("CLAUDE_CODE_SESSION_ID", "c1", "claude:c1"),
        ] {
            let err = identity(&[(var, value), ("AGENT_POST_SESSION", generic)]).unwrap_err();
            assert_eq!(err.kind, Kind::PermissionDenied, "{var}+{generic}");
        }

        for rejected in [
            "claude:c1",
            "codex:t1",
            "agy:a1",
            "pi:p1",
            "system:1",
            "dm:1",
            "Orch:run1",
            "my-orch:run1",
            "0orch:run1",
            "orch",
            ":run1",
            "orch:",
            "orch:../hostile",
            "orch:a:b",
            " ",
        ] {
            let err = identity(&[("AGENT_POST_SESSION", rejected)]).unwrap_err();
            assert_eq!(err.kind, Kind::PermissionDenied, "{rejected}");
        }

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let non_utf8 = OsString::from(std::ffi::OsStr::from_bytes(b"orch:\xff"));
            let err = from_env(|name| (name == GENERIC_SESSION_ENV).then(|| non_utf8.clone()))
                .unwrap_err();
            assert_eq!(err.kind, Kind::PermissionDenied);
        }
    }

    #[test]
    fn operator_env_vetoes_any_non_empty_session_variable() {
        let check = |values: &[(&str, OsString)]| {
            ensure_no_session_in(|name| {
                values
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| value.clone())
            })
        };

        assert!(check(&[]).is_ok());
        assert!(
            check(&[
                ("CLAUDE_CODE_SESSION_ID", OsString::from("")),
                ("CODEX_THREAD_ID", OsString::from("")),
                ("PI_SESSION_ID", OsString::from("")),
                ("ANTIGRAVITY_CONVERSATION_ID", OsString::from("")),
                ("AGENT_POST_SESSION", OsString::from("")),
            ])
            .is_ok()
        );

        for var in session_env_vars() {
            assert_eq!(
                check(&[(var, OsString::from("valid-id"))])
                    .unwrap_err()
                    .kind,
                Kind::PermissionDenied,
                "expected {var} to veto operator mode"
            );
            assert_eq!(
                check(&[(var, OsString::from("../malformed"))])
                    .unwrap_err()
                    .kind,
                Kind::PermissionDenied,
                "expected malformed {var} to veto operator mode"
            );
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStringExt;
                assert_eq!(
                    check(&[(var, OsString::from_vec(vec![0xff]))])
                        .unwrap_err()
                        .kind,
                    Kind::PermissionDenied,
                    "expected non-UTF-8 {var} to veto operator mode"
                );
            }
        }

        assert_eq!(
            check(&[
                ("PI_SESSION_ID", OsString::from("a")),
                ("AGENT_POST_SESSION", OsString::from("orch:1")),
            ])
            .unwrap_err()
            .kind,
            Kind::PermissionDenied
        );
    }
}
