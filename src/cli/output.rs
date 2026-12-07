use super::registry::{self, Args};
use crate::{
    kernel::{Fault, Kind},
    runtime::Paths,
};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    panic::{self, AssertUnwindSafe},
    process::ExitCode,
};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Json,
    Pretty,
}

impl Format {
    pub fn configured(args: &Args, tty: bool) -> Self {
        if args.has("json") || args.get("output") == Some("json") {
            Self::Json
        } else if args.has("pretty") || args.get("output") == Some("pretty") || tty {
            Self::Pretty
        } else {
            Self::Json
        }
    }

    pub fn fallback(tokens: &[String], tty: bool) -> Self {
        let mut args = tokens
            .iter()
            .map(String::as_str)
            .take_while(|token| *token != "--");
        while let Some(token) = args.next() {
            match token {
                "--json" | "--output=json" | "-o=json" => return Self::Json,
                "--pretty" | "--output=pretty" | "-o=pretty" => return Self::Pretty,
                "--output" | "-o" => {
                    if let Some(format) = args.next() {
                        if format == "json" {
                            return Self::Json;
                        }
                        if format == "pretty" {
                            return Self::Pretty;
                        }
                    }
                }
                "--body" | "--file" | "--input" | "--to" => {
                    args.next();
                }
                _ => {}
            }
        }
        if tty { Self::Pretty } else { Self::Json }
    }
}

#[derive(Default)]
pub struct Meta {
    pub unread: Option<i64>,
    pub expected_unread_after_accept: Option<i64>,
}

impl Meta {
    fn json(&self, trace_id: Option<&str>) -> Value {
        let mut meta =
            json!({"unread":self.unread.unwrap_or_default(),"unread_known":self.unread.is_some()});
        if let Some(unread) = self.expected_unread_after_accept {
            meta["expected_unread_after_accept"] = json!(unread);
        }
        if let Some(trace_id) = trace_id {
            meta["trace_id"] = json!(trace_id);
        }
        meta
    }
}

pub struct Response {
    pub data: Value,
    pub human: Option<String>,
}

impl Response {
    pub fn data(data: Value) -> Self {
        Self { data, human: None }
    }
    pub fn text(key: &str, content: String) -> Self {
        Self {
            data: json!({key:content}),
            human: Some(content),
        }
    }
}

const EXITS: &[(u8, &str)] = &[
    (0, "ok"),
    (1, "runtime"),
    (2, "usage"),
    (3, "permission"),
    (4, "not_found"),
    (5, "conflict"),
    (6, "guard_refusal"),
    (130, "sigint"),
    (143, "sigterm"),
];
const ERROR_KINDS: &[Kind] = &[
    Kind::Runtime,
    Kind::Usage,
    Kind::PermissionDenied,
    Kind::NotFound,
    Kind::Conflict,
    Kind::GuardDenied,
    Kind::ResourceLocked,
    Kind::Unsupported,
    Kind::Panic,
    Kind::Interrupted,
    Kind::Terminated,
];

pub fn exit_for(kind: Kind) -> u8 {
    match kind {
        Kind::Runtime | Kind::ResourceLocked | Kind::Panic => 1,
        Kind::Usage | Kind::Unsupported => 2,
        Kind::PermissionDenied => 3,
        Kind::NotFound => 4,
        Kind::Conflict => 5,
        Kind::GuardDenied => 6,
        Kind::Interrupted => 130,
        Kind::Terminated => 143,
    }
}

pub fn errors() -> Value {
    let mut map = serde_json::Map::new();
    for (exit, label) in EXITS {
        map.insert(exit.to_string(), json!(label));
    }
    map.insert(
        "error_codes".into(),
        Value::Object(
            ERROR_KINDS
                .iter()
                .map(|&kind| {
                    let name = serde_json::to_value(kind).expect("serializable error kind");
                    (
                        name.as_str().expect("error kind is a string").into(),
                        json!(exit_for(kind)),
                    )
                })
                .collect(),
        ),
    );
    Value::Object(map)
}

fn hint(kind: Kind, verb: Option<&str>) -> (&'static str, Option<String>, bool, Value) {
    let help = || {
        Some(verb.map_or_else(
            || "ap --help".into(),
            |verb| format!("ap {} --help", verb.replace('.', " ")),
        ))
    };
    match kind {
        Kind::Usage | Kind::Unsupported => (
            "Inspect the command's supported arguments.",
            help(),
            false,
            json!({}),
        ),
        Kind::PermissionDenied => (
            "Check the current harness identity and room membership.",
            Some("ap status".into()),
            false,
            json!({}),
        ),
        Kind::NotFound => (
            "Refresh room membership or obtain the current post id.",
            Some("ap who".into()),
            false,
            json!({}),
        ),
        Kind::Conflict => (
            "Check the target and previous result before retrying.",
            Some("ap status".into()),
            false,
            json!({}),
        ),
        Kind::GuardDenied => (
            "Preview the command with --dry-run.",
            Some("ap post --help".into()),
            false,
            json!({}),
        ),
        Kind::ResourceLocked => (
            "Retry the same command after 100 milliseconds.",
            None,
            true,
            json!({"retry_after_ms":100}),
        ),
        Kind::Runtime | Kind::Panic | Kind::Interrupted | Kind::Terminated => (
            "Check daemon status and retry only if the intended operation is safe to repeat.",
            Some("ap status".into()),
            false,
            json!({}),
        ),
    }
}

pub fn emit(
    result: std::result::Result<Response, &Fault>,
    format: Format,
    meta: &Meta,
    trace_id: Option<&str>,
    verb: Option<&str>,
) -> io::Result<()> {
    let distinguish = meta.json(trace_id);
    let (mut content, diagnostic) = match (format, result) {
        (Format::Json, Ok(response)) => (
            serde_json::to_vec(
                &json!({"ok":true,"v":1,"data":response.data,"meta":distinguish,"warnings":[]}),
            )?,
            false,
        ),
        (Format::Json, Err(fault)) => {
            let (hint, next_action, retryable, details) = hint(fault.kind, verb);
            (
                serde_json::to_vec(
                    &json!({"ok":false,"v":1,"error":{"code":fault.kind,"message":fault.message,"retryable":retryable,
                "hint":hint,"next_action":next_action,"details":details},"meta":distinguish}),
                )?,
                false,
            )
        }
        (Format::Pretty, Ok(response)) => {
            let content = match response.human {
                Some(text) => text,
                None => serde_json::to_string_pretty(&response.data)?,
            };
            (
                format!("{}\n{}", content.trim_end(), unread_text(meta)).into_bytes(),
                false,
            )
        }
        (Format::Pretty, Err(fault)) => {
            let (hint, next, _, _) = hint(fault.kind, verb);
            let next = next.map_or_else(String::new, |cmd| format!("\nNext action: {cmd}"));
            (
                format!("ap: {}\n{hint}{next}\n{}", fault.message, unread_text(meta)).into_bytes(),
                true,
            )
        }
    };
    if format == Format::Pretty && content.iter().any(|byte| *byte == 27 || *byte == 127) {
        content.retain(|byte| *byte != 27 && *byte != 127);
    }
    content.push(b'\n');
    if diagnostic {
        let mut err = io::stderr().lock();
        err.write_all(&content)?;
        err.flush()
    } else {
        let mut out = io::stdout().lock();
        out.write_all(&content)?;
        out.flush()
    }
}

fn unread_text(meta: &Meta) -> String {
    let unread = meta
        .unread
        .map_or_else(|| "unknown".into(), |n| n.to_string());
    let after = meta
        .expected_unread_after_accept
        .map_or_else(String::new, |count| {
            format!(" ({count} expected after acceptance)")
        });
    format!("Unread: {unread}{after}")
}

pub fn terminal_stdout() -> bool {
    // isatty accepts any numeric descriptor and safely rejects closed stdout.
    unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 }
}

pub fn trace_id() -> Option<String> {
    ["AGENT_POST_TRACE_ID", "AGENT_TRACE_ID"]
        .iter()
        .find_map(|name| {
            env::var(name).ok().filter(|value| {
                !value.is_empty()
                    && value.len() <= 128
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
        })
}

fn crash_dump(trace: Option<&str>) -> io::Result<()> {
    let paths = Paths::load().map_err(io::Error::other)?;
    let id = Uuid::new_v4();
    let path = paths
        .private_subdir("crashes")
        .map_err(io::Error::other)?
        .join(format!("{id}.json"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    serde_json::to_writer(
        &mut file,
        &json!({"v":1,"kind":"panic","trace_id":trace,"dump_id":id}),
    )?;
    file.write_all(b"\n")?;
    file.sync_all()
}

pub fn entry() -> ExitCode {
    panic::set_hook(Box::new(|_| {}));
    let tokens: Vec<_> = match env::args_os()
        .skip(1)
        .map(|arg| arg.into_string())
        .collect::<Result<_, _>>()
    {
        Ok(tokens) => tokens,
        Err(_) => {
            let error = Fault::usage("Command arguments must be valid UTF-8.");
            let _ = emit(
                Err(&error),
                Format::Json,
                &Meta::default(),
                trace_id().as_deref(),
                None,
            );
            return ExitCode::from(2);
        }
    };
    run(tokens, super::dispatch)
}

fn run(
    tokens: Vec<String>,
    dispatch: impl FnOnce(registry::Invocation, &mut Meta) -> crate::kernel::Result<super::Action>,
) -> ExitCode {
    let tty = terminal_stdout();
    let trace = trace_id();
    let mut format = Format::fallback(&tokens, tty);
    let mut meta = Meta::default();
    let mut verb = None;
    let mut emitted = false;
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
        let invocation = registry::parse(&tokens)?;
        format = Format::configured(&invocation.args, tty);
        verb = invocation.command.map(|cmd| cmd.name);
        if matches!(verb, Some("mcp" | "operator"))
            && !invocation.args.has("help")
            && !invocation.args.has("json")
            && invocation.args.get("output") != Some("json")
        {
            format = Format::Pretty;
        }
        match dispatch(invocation, &mut meta)? {
            super::Action::Raw(code) => Ok(code),
            super::Action::Reply { response, accept } => {
                super::interrupt::check()?;
                emit(Ok(response), format, &meta, trace.as_deref(), verb)
                    .map_err(crate::runtime::runtime_fault)?;
                emitted = true;
                if let Some(accept) = accept {
                    accept.commit()?;
                }
                Ok(0)
            }
        }
    }));
    let error = match outcome {
        Ok(Ok(code)) => return ExitCode::from(code),
        Ok(Err(error)) => error,
        Err(_) => {
            let _ = crash_dump(trace.as_deref());
            format = Format::Json;
            Fault::new(
                Kind::Panic,
                "The command panicked. Crash details were redacted.",
            )
        }
    };
    if emitted && format == Format::Json {
        // An emitted attention page cannot be recalled or followed by a second envelope.
        return ExitCode::from(1);
    }
    if !emitted || format == Format::Pretty {
        let _ = emit(Err(&error), format, &meta, trace.as_deref(), verb);
    }
    ExitCode::from(exit_for(error.kind))
}

pub fn project(data: &mut Value, fields: Option<&str>) {
    let Some(fields) = fields else {
        return;
    };
    let keys: Vec<_> = fields.split(',').collect();
    if let Some(items) = data.get_mut("items").and_then(Value::as_array_mut) {
        items
            .iter_mut()
            .filter_map(Value::as_object_mut)
            .for_each(|map| map.retain(|key, _| keys.contains(&key.as_str())));
    } else if let Some(map) = data.as_object_mut() {
        map.retain(|key, _| keys.contains(&key.as_str()));
    }
}

pub fn read_file_bounded(
    path: &std::path::Path,
    max: usize,
) -> crate::kernel::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(crate::runtime::runtime_fault(error)),
    };
    if !file
        .metadata()
        .map_err(crate::runtime::runtime_fault)?
        .is_file()
    {
        return Err(Fault::usage("Use a regular file for input."));
    }
    let mut data = Vec::new();
    file.take(max as u64 + 1)
        .read_to_end(&mut data)
        .map_err(crate::runtime::runtime_fault)?;
    if data.len() > max {
        return Err(Fault::usage(format!("The input file exceeds {max} bytes.")));
    }
    Ok(Some(data))
}

pub fn atomic_file(
    dir: &std::path::Path,
    path: &std::path::Path,
    bytes: &[u8],
) -> crate::kernel::Result<()> {
    let tmp = dir.join(format!(".ap-{}", Uuid::new_v4()));
    let write_result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    write_result.map_err(crate::runtime::runtime_fault)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn panic_uses_one_redacted_json_error_and_private_dump() {
        const CHILD: &str = "AP_TEST_PANIC_CHILD";
        if env::var_os(CHILD).is_some() {
            panic::set_hook(Box::new(|_| {}));
            std::process::exit(
                if run(vec!["status".into()], |_, _| {
                    panic!("private body sentinel")
                }) == ExitCode::from(1)
                {
                    1
                } else {
                    99
                },
            );
        }
        let tmp = tempfile::Builder::new()
            .prefix("ap-panic-")
            .tempdir_in("/tmp")
            .unwrap();
        let state = tmp.path().join("db");
        let result = Command::new(env::current_exe().unwrap())
            .env_clear()
            .env(CHILD, "1")
            .env("AGENT_POST_HOME", &state)
            .env("AGENT_POST_RUNTIME_DIR", tmp.path().join("rt"))
            .env("AGENT_POST_TRACE_ID", "fixture-trace")
            .stdin(Stdio::null())
            .args([
                "--exact",
                "cli::output::tests::panic_uses_one_redacted_json_error_and_private_dump",
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert!(result.stderr.is_empty());
        let output = String::from_utf8(result.stdout).unwrap();
        let envelopes: Vec<Value> = output
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        assert_eq!(envelopes.len(), 1);
        assert_eq!(envelopes[0]["error"]["code"], "panic");
        assert_eq!(envelopes[0]["meta"]["trace_id"], "fixture-trace");
        assert!(!output.contains("private body sentinel"));
        let files: Vec<_> = fs::read_dir(state.join("crashes"))
            .unwrap()
            .map(|file| file.unwrap())
            .collect();
        assert_eq!(files.len(), 1);
        let dump = fs::read_to_string(files[0].path()).unwrap();
        assert!(!dump.contains("private body sentinel"));
        assert!(dump.contains("fixture-trace"));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            files[0].metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!tmp.path().join("rt").exists());
    }
}
