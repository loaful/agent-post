use super::{
    output::read_file_bounded,
    registry::{self, Args},
};
use crate::{
    kernel::{self, Fault, Result},
    runtime::runtime_fault,
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    env,
    fs::OpenOptions,
    io::{self, BufRead, BufReader, IsTerminal, Read, Write},
    path::Path,
    time::{Duration, Instant},
};
use uuid::Uuid;

const JSON_BYTES: usize = 65_536;
const INPUT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
struct Structured {
    target: Option<String>,
    to: Option<AddressList>,
    reply_to: Option<String>,
    watch: Option<bool>,
    body: Option<String>,
    file: Option<String>,
    confirm: Option<String>,
    idempotency_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum AddressList {
    Csv(String),
    Items(Vec<String>),
}

impl AddressList {
    fn csv(self) -> String {
        match self {
            Self::Csv(value) => value,
            Self::Items(values) => values.join(","),
        }
    }
}

pub struct Post {
    pub target: String,
    pub confirmation: Option<String>,
    pub body: Body,
    mentions: Vec<String>,
    reply_to: Option<Uuid>,
    watch: bool,
    key: Uuid,
    preview: bool,
}

pub enum Body {
    Text(String),
    File(String),
    Stdin,
    Prompt,
}

fn file(path: &str, max: usize) -> Result<Vec<u8>> {
    read_file_bounded(Path::new(path), max)?
        .ok_or_else(|| Fault::new(kernel::Kind::NotFound, "The input file was not found."))
}

fn stdin(max: usize) -> Result<Vec<u8>> {
    let deadline = Instant::now() + INPUT_TIMEOUT;
    let mut bytes = Vec::new();
    let mut reader = io::stdin().lock();
    let mut remaining = max + 1;
    while remaining > 0 {
        readable(libc::STDIN_FILENO, deadline)?;
        let chunk = reader.fill_buf().map_err(runtime_fault)?;
        let size = chunk.len().min(remaining);
        if size == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..size]);
        reader.consume(size);
        remaining -= size;
    }
    if bytes.len() > max {
        return Err(Fault::usage(format!("Input exceeds {max} bytes.")));
    }
    Ok(bytes)
}

fn readable(fd: i32, deadline: Instant) -> Result<()> {
    loop {
        super::interrupt::check()?;
        let millis = deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(100) as i32;
        if millis == 0 {
            return Err(Fault::usage("Input timed out. Use --body or --file."));
        }
        let mut descriptor = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // The descriptor and its stack buffer stay live through poll.
        let ready = unsafe { libc::poll(&mut descriptor, 1, millis) };
        if ready > 0 {
            return Ok(());
        }
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(runtime_fault(error));
            }
        }
    }
}

fn body_prompt() -> Result<String> {
    use std::os::fd::AsRawFd;
    let tty = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(runtime_fault)?;
    let mut reader = BufReader::new(tty);
    reader
        .get_mut()
        .write_all(b"Post body (one line): ")
        .map_err(runtime_fault)?;
    readable(
        reader.get_ref().as_raw_fd(),
        Instant::now() + Duration::from_secs(30),
    )?;
    let mut line = String::new();
    reader
        .take(kernel::BODY_BYTES as u64 + 2)
        .read_line(&mut line)
        .map_err(runtime_fault)?;
    if line.trim_end_matches(['\r', '\n']).is_empty() {
        return Err(Fault::usage("Supply a body with --body or --file."));
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

impl Body {
    fn load(self) -> Result<String> {
        let bytes = match self {
            Self::Text(body) => return Ok(body),
            Self::File(path) => file(&path, kernel::BODY_BYTES)?,
            Self::Stdin => stdin(kernel::BODY_BYTES)?,
            Self::Prompt => return body_prompt(),
        };
        if bytes.is_empty() {
            return Err(Fault::usage(
                "Supply a post body using --body, --file, --input, or piped stdin.",
            ));
        }
        let body = String::from_utf8(bytes)
            .map_err(|_| Fault::usage("The post body must be valid UTF-8."))?;
        let body = body.replace("\r\n", "\n");
        kernel::body(&body)?;
        Ok(body)
    }
}

fn scalar(args: &Args, flag: &str, input: Option<String>) -> Result<Option<String>> {
    if let Some(input) = input {
        if args.has(flag) {
            return Err(Fault::usage(format!(
                "Supply {flag} either in --input or as a flag."
            )));
        }
        registry::validate_post_input_key(flag, &input)?;
        Ok(Some(input))
    } else {
        Ok(args.get(flag).map(str::to_owned))
    }
}

fn data(args: &Args) -> Result<Structured> {
    let Some(input) = args.get("input") else {
        return Ok(Structured::default());
    };
    let bytes = if let Some(path) = input.strip_prefix('@') {
        file(path, JSON_BYTES)?
    } else if input == "-" {
        if io::stdin().is_terminal() {
            return Err(Fault::usage(
                "Pipe a JSON object into --input -, or use --input @file.",
            ));
        }
        stdin(JSON_BYTES)?
    } else {
        input.as_bytes().to_vec()
    };
    if bytes.len() > JSON_BYTES {
        return Err(Fault::usage("The JSON object exceeds 64 KiB."));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| Fault::usage("Supply one JSON object with the post keys from ap schema post."))
}

impl Post {
    pub fn validate_source(&self) -> Result<()> {
        if matches!(self.body, Body::Stdin) {
            // A regular empty descriptor (including /dev/null) has no implicit body.
            // Pipes may report a zero size before their producer writes.
            use std::{mem::MaybeUninit, os::fd::AsRawFd};
            let mut attributes = MaybeUninit::<libc::stat>::uninit();
            let fd = io::stdin().as_raw_fd();
            // fstat initializes attributes on success.
            if unsafe { libc::fstat(fd, attributes.as_mut_ptr()) } == 0 {
                let attributes = unsafe { attributes.assume_init() };
                let kind = attributes.st_mode & libc::S_IFMT;
                if attributes.st_size == 0 && matches!(kind, libc::S_IFCHR | libc::S_IFREG) {
                    return Err(Fault::usage(
                        "Supply a post body using --body, --file, --input, or piped stdin.",
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn parse(args: &mut Args) -> Result<Self> {
        let structured = data(args)?;
        if structured.target.is_some() && !args.positionals.is_empty() {
            return Err(Fault::usage(
                "Supply target as one positional or in --input.",
            ));
        }
        let target = structured
            .target
            .or_else(|| args.positionals.first().cloned())
            .ok_or_else(|| Fault::usage("Supply a team room or @address for the post."))?;
        registry::validate_post_input_key("target", &target)?;
        let mentions = scalar(args, "to", structured.to.map(AddressList::csv))?
            .map_or_else(Vec::new, |value| {
                value.split(',').map(str::to_owned).collect()
            });
        let reply_to = scalar(args, "reply-to", structured.reply_to)?
            .as_deref()
            .map(kernel::post_id)
            .transpose()?;
        let key = scalar(args, "idempotency-key", structured.idempotency_key)?
            .as_deref()
            .map(kernel::post_id)
            .transpose()?
            .unwrap_or_else(Uuid::new_v4);
        let confirmation = scalar(args, "confirm", structured.confirm)?;
        if args.has("watch") && structured.watch.is_some() {
            return Err(Fault::usage("Supply watch either in --input or as a flag."));
        }
        let watch = args.has("watch") || structured.watch.unwrap_or_default();
        let body = scalar(args, "body", structured.body)?;
        let path = scalar(args, "file", structured.file)?;
        let literal = args.literal_body.take();
        let selected = [body.is_some(), path.is_some(), literal.is_some()]
            .into_iter()
            .filter(|selected| *selected)
            .count();
        if selected > 1 {
            return Err(Fault::usage(
                "Choose one body source: --body, --file, or literal text after --.",
            ));
        }
        let body = match (body.or(literal), path) {
            (Some(body), None) => Body::Text(body),
            (None, Some(path)) => Body::File(path),
            (None, None) if args.has("input") => {
                return Err(Fault::usage("Provide body or file in the post request."));
            }
            (None, None) if io::stdin().is_terminal() => {
                if args.has("no-input") || env::var_os("CI").is_some() {
                    return Err(Fault::usage(
                        "Supply --body or --file for a noninteractive post.",
                    ));
                }
                Body::Prompt
            }
            (None, None) => Body::Stdin,
            _ => unreachable!("one body source"),
        };
        Ok(Self {
            target,
            confirmation,
            body,
            mentions,
            reply_to,
            watch,
            key,
            preview: args.has("dry-run"),
        })
    }

    pub fn request(self) -> Result<(Value, Option<String>)> {
        let prompted = matches!(self.body, Body::Prompt);
        let body = self.body.load()?;
        kernel::body(&body)?;
        let after_prompt = if prompted {
            Some(format!(
                "ap post {}{} --body {}",
                self.target,
                self.confirmation
                    .as_ref()
                    .map_or_else(String::new, |room| format!(" --confirm {room}")),
                shell_quote(&body)
            ))
        } else {
            None
        };
        Ok((
            serde_json::json!({"id":self.key,"target":self.target,"body":body,"mentions":self.mentions,
            "reply_to":self.reply_to,"watch":self.watch,"dry_run":self.preview}),
            after_prompt,
        ))
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
