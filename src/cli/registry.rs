use crate::kernel::{self, Fault, Kind as FaultKind, Result};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    Join,
    Leave,
    Who,
    Post,
    Read,
    Watch,
    Wait,
    Status,
    Schema,
    SchemaErrors,
    SchemaCommand,
    Skill,
    SkillShow,
    SkillInstall,
    Mcp,
    Daemon,
    DaemonStop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Switch,
    Room,
    RoomRef,
    Address,
    Addresses,
    Target,
    PostId,
    Body,
    Path,
    Input,
    Fields,
    Limit,
    Bytes,
    Offset,
    Cursor,
    Duration,
    Word,
    Format,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Switch => "boolean",
            Self::Room | Self::RoomRef => "room",
            Self::Address => "address",
            Self::Addresses => "addresses",
            Self::Target => "target",
            Self::PostId => "uuid",
            Self::Body => "body",
            Self::Path => "path",
            Self::Input => "input",
            Self::Fields => "fields",
            Self::Limit | Self::Bytes | Self::Offset => "integer",
            Self::Cursor => "cursor",
            Self::Duration => "duration",
            Self::Word => "name",
            Self::Format => "format",
        }
    }

    pub fn validate(self, value: &str) -> Result<()> {
        match self {
            Self::Room => {
                kernel::room(value)?;
            }
            Self::RoomRef => {
                kernel::room_ref(value)?;
            }
            Self::Address => {
                kernel::address(value)?;
            }
            Self::Addresses => {
                for address in value.split(',') {
                    kernel::address(address)?;
                }
            }
            Self::Target => {
                if value.starts_with('@') {
                    kernel::address(value)?;
                } else {
                    kernel::room(value)?;
                }
            }
            Self::PostId => {
                kernel::post_id(value)?;
            }
            Self::Body => kernel::body(value)?,
            Self::Path => {
                text(value)?;
                if value.len() > 4096 {
                    return Err(Fault::usage("Use a path of at most 4096 bytes."));
                }
            }
            Self::Input => {
                if let Some(path) = value.strip_prefix('@') {
                    Self::Path.validate(path)?;
                } else if value != "-" && !value.trim_start().starts_with('{') {
                    return Err(Fault::usage(
                        "Use --input @file, --input -, or a JSON object.",
                    ));
                }
            }
            Self::Fields => {
                for field in value.split(',') {
                    if field.is_empty()
                        || field.len() > 64
                        || !field
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                    {
                        return Err(Fault::usage(
                            "Use comma-separated field names, such as --fields id,room,body.",
                        ));
                    }
                }
            }
            Self::Limit => {
                number(value, 1, 32)?;
            }
            Self::Bytes => {
                number(value, 0, 64 * 1024)?;
            }
            Self::Offset => {
                number(value, 0, i64::MAX)?;
            }
            Self::Cursor => {
                if value.len() == 86
                    && value
                        .bytes()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-'))
                {
                    return Ok(());
                }
                number(value, 0, i64::MAX)?;
            }
            Self::Duration => {
                duration(value)?;
            }
            Self::Word => {
                if value.is_empty()
                    || value.len() > 128
                    || !value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
                {
                    return Err(Fault::usage(
                        "Use one command name such as post or daemon.stop.",
                    ));
                }
            }
            Self::Format if !matches!(value, "json" | "pretty") => {
                return Err(Fault::usage("Use --output json or --output pretty."));
            }
            Self::Switch | Self::Format => {}
        }
        Ok(())
    }
}

fn text(value: &str) -> Result<()> {
    if value.is_empty() || value.chars().any(|ch|ch.is_control() || matches!(ch,'\u{200b}'..='\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2060}'|'\u{2066}'..='\u{2069}'|'\u{feff}')) {
        return Err(Fault::usage("Use a printable path without control characters."));
    }
    Ok(())
}

pub fn duration(value: &str) -> Result<std::time::Duration> {
    let (digits, multiplier) = if let Some(number) = value.strip_suffix("ms") {
        (number, 1)
    } else if let Some(number) = value.strip_suffix('s') {
        (number, 1000)
    } else if let Some(number) = value.strip_suffix('m') {
        (number, 60_000)
    } else {
        (value, 1000)
    };
    let millis = number(digits, 1, 3_600_000)?
        .checked_mul(multiplier)
        .filter(|n| *n <= 3_600_000)
        .ok_or_else(|| Fault::usage("Use a timeout between 1ms and 60m."))?;
    Ok(std::time::Duration::from_millis(millis as u64))
}

fn number(value: &str, min: i64, max: i64) -> Result<i64> {
    value
        .parse::<i64>()
        .ok()
        .filter(|n| (min..=max).contains(n) && value.bytes().all(|c| c.is_ascii_digit()))
        .ok_or_else(|| Fault::usage(format!("Use a whole number between {min} and {max}.")))
}

#[derive(Clone, Copy)]
pub struct Argument {
    name: &'static str,
    kind: Kind,
    text: &'static str,
    required: bool,
    repeated: bool,
}

impl Argument {
    const fn flag(name: &'static str, kind: Kind, text: &'static str) -> Self {
        Self {
            name,
            kind,
            text,
            required: false,
            repeated: false,
        }
    }
    const fn pos(
        name: &'static str,
        kind: Kind,
        text: &'static str,
        required: bool,
        repeated: bool,
    ) -> Self {
        Self {
            name,
            kind,
            text,
            required,
            repeated,
        }
    }
    fn schema(&self) -> Value {
        json!({"name":self.name,"kind":self.kind.label(),"description":self.text,"required":self.required,"repeated":self.repeated})
    }
}

#[derive(Clone, Copy)]
pub enum Effect {
    ReadOnly,
    Undoable,
    Recoverable,
    Outward,
}

impl Effect {
    fn tier(self) -> &'static str {
        match self {
            Self::ReadOnly => "none",
            Self::Undoable => "undoable",
            Self::Recoverable => "recoverable",
            Self::Outward => "outward",
        }
    }
}

pub struct Command {
    pub verb: Verb,
    pub name: &'static str,
    pub syntax: &'static str,
    pub summary: &'static str,
    pub examples: &'static [&'static str],
    positional: Option<Argument>,
    local: &'static [Argument],
    pub effect: Effect,
    idempotent: bool,
    preview: bool,
}

const GLOBAL: &[Argument] = &[
    Argument::flag("help", Kind::Switch, "Show help."),
    Argument::flag("json", Kind::Switch, "Emit a single JSON envelope."),
    Argument::flag(
        "pretty",
        Kind::Switch,
        "Render human-readable data and diagnostics.",
    ),
    Argument::flag("output", Kind::Format, "Select json or pretty (-o)."),
    Argument::flag(
        "fields",
        Kind::Fields,
        "Select comma-separated keys from data or list items.",
    ),
    Argument::flag("no-input", Kind::Switch, "Disable interactive input."),
];
const DRY_RUN: Argument = Argument::flag(
    "dry-run",
    Kind::Switch,
    "Preview the resolved operation without committing it.",
);
const LIMIT: Argument = Argument::flag("limit", Kind::Limit, "Page size (1–32, default 20).");
const CURSOR: Argument = Argument::flag("cursor", Kind::Offset, "Continue a list or history page.");
const READ_CURSOR: Argument = Argument::flag(
    "cursor",
    Kind::Cursor,
    "Continue a history page or a nondestructive attention peek.",
);
const ROOM: Argument = Argument::pos("room", Kind::Room, "Named team room.", true, false);
const TARGET: Argument = Argument::pos(
    "target",
    Kind::Target,
    "Team room or @address.",
    true,
    false,
);

macro_rules! command {
    ($verb:ident, $name:literal, $syntax:literal, $description:literal, $pos:expr, $flags:expr, $effect:ident, $idempotent:literal, $preview:literal, [$($example:literal),+]) => {
        Command {verb:Verb::$verb,name:$name,syntax:$syntax,summary:$description,positional:$pos,local:$flags,effect:Effect::$effect,idempotent:$idempotent,preview:$preview,examples:&[$($example),+]}
    };
}

pub const COMMANDS: &[Command] = &[
    command!(
        Join,
        "join",
        "join <room>",
        "Join or create a team room.",
        Some(ROOM),
        &[],
        Undoable,
        true,
        true,
        ["ap join team-alpha", "ap join team-alpha --dry-run"]
    ),
    command!(
        Leave,
        "leave",
        "leave <room>",
        "Leave a team room and notify eligible members.",
        Some(ROOM),
        &[],
        Recoverable,
        true,
        true,
        ["ap leave team-alpha --dry-run", "ap leave team-alpha"]
    ),
    command!(
        Who,
        "who",
        "who [<room>]",
        "List visible peers and their reachability.",
        Some(Argument::pos(
            "room",
            Kind::RoomRef,
            "Limit the view to a room you can see.",
            false,
            false
        )),
        &[LIMIT, CURSOR],
        ReadOnly,
        true,
        false,
        ["ap who", "ap who team-alpha --fields address,reachability"]
    ),
    command!(
        Post,
        "post",
        "post <room|@address>",
        "Send a post. Use --confirm <room> for room sends.",
        Some(TARGET),
        &[
            Argument::flag(
                "to",
                Kind::Addresses,
                "Mention current members by address, separated by commas."
            ),
            Argument::flag(
                "reply-to",
                Kind::PostId,
                "Reference an existing post in the same room."
            ),
            Argument::flag(
                "watch",
                Kind::Switch,
                "Watch each addressed peer for departure."
            ),
            Argument::flag("body", Kind::Body, "Supply the message body directly."),
            Argument::flag("file", Kind::Path, "Read the body from a UTF-8 file."),
            Argument::flag(
                "input",
                Kind::Input,
                "Read a JSON object from @file, -, or inline."
            ),
            Argument::flag(
                "idempotency-key",
                Kind::PostId,
                "Reuse this UUID for the same send intent."
            ),
            Argument::flag(
                "confirm",
                Kind::Target,
                "Confirm the exact team room receiving the post."
            ),
        ],
        Outward,
        false,
        true,
        [
            "ap post @pi-1234 --body 'Ready for review'",
            "ap post team-alpha --confirm team-alpha --to @pi-1234 --body 'Ready for review'",
            "cat request.json | ap post --input - --dry-run"
        ]
    ),
    command!(
        Read,
        "read",
        "read [<post-id>...]",
        "Emit and accept attention, or read a history page or explicit posts.",
        Some(Argument::pos(
            "post-id",
            Kind::PostId,
            "Post ID from a previous result.",
            false,
            true
        )),
        &[
            Argument::flag(
                "room",
                Kind::RoomRef,
                "Read visible room history without accepting attention."
            ),
            Argument::flag("peek", Kind::Switch, "Emit attention without accepting it."),
            Argument::flag(
                "after",
                Kind::Offset,
                "Start room history after this sequence."
            ),
            Argument::flag(
                "limit-bytes",
                Kind::Bytes,
                "Maximum unfenced UTF-8 bytes per body (default 16384)."
            ),
            LIMIT,
            READ_CURSOR,
        ],
        Recoverable,
        false,
        true,
        [
            "ap read --peek",
            "ap read --room team-alpha --after 12",
            "ap read --limit 1"
        ]
    ),
    command!(
        Watch,
        "watch",
        "watch <address>",
        "Toggle a watch for a peer's departure.",
        Some(Argument::pos(
            "address",
            Kind::Address,
            "Address of a peer in a shared room.",
            true,
            false
        )),
        &[Argument::flag("off", Kind::Switch, "Remove the watch.")],
        Undoable,
        true,
        true,
        ["ap watch @pi-1234", "ap watch @pi-1234 --off"]
    ),
    command!(
        Wait,
        "wait",
        "wait",
        "Wait for pending attention without accepting any posts.",
        None,
        &[Argument::flag(
            "timeout",
            Kind::Duration,
            "Wait budget, default 30s (1ms–60m)."
        )],
        ReadOnly,
        true,
        false,
        ["ap wait", "ap wait --timeout 3s"]
    ),
    command!(
        Status,
        "status",
        "status",
        "Inspect local daemon status and unread attention.",
        None,
        &[],
        ReadOnly,
        true,
        false,
        ["ap status", "ap status --fields daemon,unread"]
    ),
    command!(
        Schema,
        "schema",
        "schema",
        "Print the offline OpenRPC and CLI contracts.",
        None,
        &[],
        ReadOnly,
        true,
        false,
        ["ap schema", "ap schema post"]
    ),
    command!(
        SchemaErrors,
        "schema.errors",
        "schema errors",
        "Publish the exit-code and error-code maps.",
        None,
        &[],
        ReadOnly,
        true,
        false,
        ["ap schema errors", "ap schema errors --output json"]
    ),
    command!(
        SchemaCommand,
        "schema.command",
        "schema <command>",
        "Inspect one command's arguments and effects.",
        Some(Argument::pos(
            "name",
            Kind::Word,
            "Name such as post or daemon.stop.",
            true,
            false
        )),
        &[],
        ReadOnly,
        true,
        false,
        ["ap schema read", "ap schema daemon.stop"]
    ),
    command!(
        Skill,
        "skill",
        "skill",
        "Print the embedded agent skill.",
        None,
        &[],
        ReadOnly,
        true,
        false,
        ["ap skill", "ap skill show"]
    ),
    command!(
        SkillShow,
        "skill.show",
        "skill show",
        "Print the embedded agent skill.",
        None,
        &[],
        ReadOnly,
        true,
        false,
        ["ap skill show", "ap skill show -o json"]
    ),
    command!(
        SkillInstall,
        "skill.install",
        "skill install",
        "Install the embedded skill in the agent-post state directory.",
        None,
        &[],
        Undoable,
        true,
        true,
        ["ap skill install --dry-run", "ap skill install"]
    ),
    command!(
        Mcp,
        "mcp",
        "mcp",
        "Relay raw newline-delimited MCP JSON-RPC over stdio.",
        None,
        &[],
        ReadOnly,
        true,
        false,
        ["ap mcp", "ap mcp --help"]
    ),
    command!(
        Daemon,
        "daemon",
        "daemon",
        "Start the local daemon.",
        None,
        &[Argument::flag(
            "foreground",
            Kind::Switch,
            "Run until stopped in the foreground."
        )],
        Undoable,
        true,
        true,
        ["ap daemon", "ap daemon --foreground"]
    ),
    command!(
        DaemonStop,
        "daemon.stop",
        "daemon stop",
        "Stop the running local daemon.",
        None,
        &[],
        Recoverable,
        true,
        true,
        ["ap daemon stop --dry-run", "ap daemon stop"]
    ),
];

impl Command {
    fn flags(&self) -> impl Iterator<Item = &Argument> {
        GLOBAL
            .iter()
            .chain(self.local)
            .chain(self.preview.then_some(&DRY_RUN))
    }

    pub fn schema(&self) -> Value {
        json!({"name":self.name,"usage":self.syntax,"description":self.summary,
            "arguments":self.positional.map(|argument|vec![argument.schema()]).unwrap_or_default(),
            "flags":self.flags().map(Argument::schema).collect::<Vec<_>>(),"examples":self.examples,
            "mutating":!matches!(self.effect,Effect::ReadOnly),"idempotent":self.idempotent,
            "supports_dry_run":self.preview,"confirmation_tier":self.effect.tier()})
    }

    pub fn guard(&self, args: &Args, target: &str, confirm: Option<&str>) -> Result<()> {
        if !matches!(self.effect, Effect::Outward) || args.has("dry-run") {
            return Ok(());
        }
        if ["AP_UNATTENDED", "ME_UNATTENDED"]
            .iter()
            .any(|name| std::env::var(name).as_deref() == Ok("1"))
        {
            return Err(Fault::new(
                FaultKind::GuardDenied,
                "An unattended process may preview an outward post with --dry-run.",
            ));
        }
        if (!target.starts_with('@') || confirm.is_some()) && confirm != Some(target) {
            return Err(Fault::new(
                FaultKind::ConfirmationRequired,
                "Use --confirm followed by the exact room name to send a room post.",
            ));
        }
        Ok(())
    }
}

pub fn by_name(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|command| command.name == name)
}

#[derive(Default)]
pub struct Args {
    pub positionals: Vec<String>,
    pub literal_body: Option<String>,
    flags: BTreeMap<String, String>,
}

impl Args {
    pub fn get(&self, flag: &str) -> Option<&str> {
        self.flags.get(flag).map(String::as_str)
    }
    pub fn has(&self, flag: &str) -> bool {
        self.get(flag).is_some()
    }
    pub fn integer(&self, flag: &str) -> Option<i64> {
        self.get(flag)
            .map(|value| value.parse().expect("validated integer"))
    }
    fn set(&mut self, key: &str, value: String) -> Result<()> {
        if self.flags.insert(key.into(), value).is_some() {
            return Err(Fault::usage(format!("Supply --{key} only once.")));
        }
        Ok(())
    }
}

pub struct Invocation {
    pub command: Option<&'static Command>,
    pub args: Args,
}

fn flag(command: Option<&Command>, name: &str) -> Option<Argument> {
    match command {
        Some(command) => command.flags().find(|arg| arg.name == name),
        None => GLOBAL.iter().find(|arg| arg.name == name),
    }
    .copied()
}

pub fn parse(tokens: &[String]) -> Result<Invocation> {
    let mut args = Args::default();
    let mut command = None;
    let mut literal = false;
    let mut input = tokens.iter().map(String::as_str).peekable();
    while let Some(token) = input.next() {
        if !literal && token == "--" {
            literal = true;
            continue;
        }
        if !literal && token.starts_with('-') && token != "-" {
            let (key, inline) = token
                .split_once('=')
                .map_or((token, None), |(key, value)| (key, Some(value)));
            let key = match key {
                "-h" => "help",
                "-o" => "output",
                _ => key.strip_prefix("--").unwrap_or(key),
            };
            let definition = flag(command, key).ok_or_else(|| {
                Fault::usage("Unknown option. Use ap <command> --help for valid flags.")
            })?;
            let value = if definition.kind == Kind::Switch {
                if inline.is_some() {
                    return Err(Fault::usage(format!(
                        "--{key} is a switch and takes no value."
                    )));
                }
                "true"
            } else {
                inline
                    .or_else(|| input.next())
                    .ok_or_else(|| Fault::usage(format!("Supply a value for --{key}.")))?
            };
            definition.kind.validate(value)?;
            args.set(key, value.into())?;
        } else if let Some(selected) = command {
            let compound = format!("{}.{}", selected.name, token);
            if !literal
                && args.positionals.is_empty()
                && let Some(sub) = by_name(&compound)
            {
                command = Some(sub);
            } else if selected.verb == Verb::Schema && args.positionals.is_empty() {
                command = by_name("schema.command");
                args.positionals.push(token.into());
            } else if literal && selected.verb == Verb::Post && !args.positionals.is_empty() {
                let body = std::iter::once(token)
                    .chain(input.by_ref())
                    .collect::<Vec<_>>()
                    .join(" ");
                Kind::Body.validate(&body)?;
                args.literal_body = Some(body);
            } else {
                args.positionals.push(token.into());
            }
        } else {
            command = by_name(token).filter(|cmd| !cmd.name.contains('.'));
            if command.is_none() {
                return Err(Fault::usage(
                    "Unknown command. Use ap --help to list commands.",
                ));
            }
        }
    }
    if args.has("json") && (args.has("pretty") || args.get("output") == Some("pretty"))
        || args.has("pretty") && args.get("output") == Some("json")
    {
        return Err(Fault::usage("Choose one output format."));
    }
    for key in args.flags.keys() {
        if flag(command, key).is_none() {
            return Err(Fault::usage(format!(
                "--{key} is unavailable for this command."
            )));
        }
    }
    if let Some(command) = command
        && !args.has("help")
    {
        match command.positional {
            Some(pos) => {
                if !pos.repeated && args.positionals.len() > 1 {
                    return Err(Fault::usage(format!("Use ap {}.", command.syntax)));
                }
                if pos.required
                    && args.positionals.is_empty()
                    && !(command.verb == Verb::Post && args.has("input"))
                {
                    return Err(Fault::usage(format!(
                        "Supply {}. Use ap {}.",
                        pos.name, command.syntax
                    )));
                }
                for value in &args.positionals {
                    pos.kind.validate(value)?;
                }
            }
            None if !args.positionals.is_empty() => {
                return Err(Fault::usage(format!("Use ap {}.", command.syntax)));
            }
            None => {}
        }
    }
    Ok(Invocation { command, args })
}

pub fn help(command: Option<&Command>) -> String {
    let mut text = String::new();
    if let Some(command) = command {
        text.push_str(&format!("ap {}\n\n{}\n\n", command.syntax, command.summary));
        for sub in COMMANDS.iter().filter(|sub| {
            sub.name
                .strip_prefix(command.name)
                .is_some_and(|suffix| suffix.starts_with('.'))
        }) {
            text.push_str(&format!("  ap {:<24} {}\n", sub.syntax, sub.summary));
        }
        for flag in command.flags() {
            text.push_str(&format!("  --{:<18} {}\n", flag.name, flag.text));
        }
        text.push_str("\nExamples\n");
        for example in command.examples {
            text.push_str(&format!("  {example}\n"));
        }
    } else {
        text.push_str("ap <command> [options]\n\nLocal rooms, posts and session attention\n\n");
        for command in COMMANDS
            .iter()
            .filter(|command| !command.name.contains('.'))
        {
            text.push_str(&format!("  {:<25} {}\n", command.syntax, command.summary));
        }
    }
    text.push_str("\nRun ap schema or ap schema <command> for the machine-readable contract.");
    text
}

pub fn validate_post_input_key(key: &str, value: &str) -> Result<()> {
    let command = by_name("post").expect("post command");
    let definition = if key == "target" {
        command.positional
    } else {
        command
            .local
            .iter()
            .find(|definition| definition.name == key)
            .copied()
    };
    definition
        .ok_or_else(|| Fault::usage("Use keys listed by ap schema post."))?
        .kind
        .validate(value)
}
