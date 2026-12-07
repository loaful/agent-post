mod identity;
mod input;
mod interrupt;
mod output;
mod read;
mod registry;
mod skill;

use crate::{
    kernel::{Fault, Kind, Principal, Result},
    runtime::{self, Client, Paths},
    wire::{self, Role},
};
use output::{Meta, Response};
use registry::{Args, Invocation, Verb};
use serde_json::{Value, json};
use std::{
    process::ExitCode,
    time::{Duration, Instant},
};

pub fn entry() -> ExitCode {
    output::entry()
}

pub enum Action {
    Reply {
        response: Response,
        accept: Option<Box<Acceptance>>,
    },
    Raw(u8),
}

pub struct Acceptance {
    client: Client,
    paths: Paths,
    owner: Principal,
    token: String,
}

impl Acceptance {
    fn commit(mut self) -> Result<()> {
        let params = json!({"token":self.token});
        match self.client.call("ap.accept", params.clone()) {
            Ok(_) => Ok(()),
            Err(error) if error.kind == Kind::Runtime => {
                interrupt::check()?;
                let mut client = connect(&self.paths, Role::Cli, Some(&self.owner), true)?
                    .expect("spawn connected");
                client.call("ap.accept", params)?;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}

fn structured(response: Response, args: &Args) -> Action {
    let mut response = response;
    output::project(&mut response.data, args.get("fields"));
    Action::Reply {
        response,
        accept: None,
    }
}

fn response(data: Value, args: &Args) -> Action {
    structured(Response::data(data), args)
}

fn wrap_schema() -> Value {
    let mut schema = wire::openrpc();
    schema["cli"] = json!({"name":"ap","version":1,"error_stream":"stdout_json_envelope","human_error_stream":"stderr",
        "commands":registry::COMMANDS.iter().map(registry::Command::schema).collect::<Vec<_>>(),
        "attention_read":{"acceptance":"flush_then_accept","emitted_unconfirmed_exit":1,"reconcile":"ap status"}});
    schema
}

pub fn dispatch(invocation: Invocation, meta: &mut Meta) -> Result<Action> {
    let Invocation { command, mut args } = invocation;
    let Some(command) = command.filter(|_| !args.has("help")) else {
        return Ok(structured(
            Response::text("help", registry::help(command)),
            &args,
        ));
    };
    match command.verb {
        Verb::Schema => return Ok(response(wrap_schema(), &args)),
        Verb::SchemaErrors => return Ok(response(output::errors(), &args)),
        Verb::SchemaCommand => {
            let name = &args.positionals[0];
            let command = registry::by_name(name).ok_or_else(|| {
                Fault::new(
                    Kind::NotFound,
                    "The command was not found. Run ap schema to list commands.",
                )
            })?;
            return Ok(response(command.schema(), &args));
        }
        Verb::Skill | Verb::SkillShow => {
            return Ok(structured(
                Response::text("content", skill::render()),
                &args,
            ));
        }
        Verb::Mcp => {
            runtime::stdio_relay(Role::AgentMcp)?;
            return Ok(Action::Raw(0));
        }
        Verb::Operator => {
            identity::ensure_no_session()?;
            runtime::stdio_relay(Role::Operator)?;
            return Ok(Action::Raw(0));
        }
        Verb::Daemon if args.has("foreground") && !args.has("dry-run") => {
            return runtime::foreground_server().map(Action::Raw);
        }
        _ => {}
    }
    let owner = identity::resolve()?;
    let required = matches!(
        command.verb,
        Verb::Join | Verb::Leave | Verb::Post | Verb::Watch | Verb::Wait | Verb::Read
    );
    if required && owner.is_none() {
        return Err(Fault::new(
            Kind::PermissionDenied,
            "The active harness session was not found in the environment.",
        ));
    }
    if command.verb == Verb::Read {
        read::validate(&args)?;
    }
    interrupt::install()?;
    let post = if command.verb == Verb::Post {
        let post = input::Post::parse(&mut args)?;
        post.validate_source()?;
        Some(post.request()?)
    } else {
        None
    };
    interrupt::check()?;
    let paths = Paths::load()?;
    let role = if command.verb == Verb::Who && owner.is_none() {
        Role::Operator
    } else {
        Role::Cli
    };
    let preview = args.has("dry-run");
    if command.verb == Verb::SkillInstall {
        let data = skill::install(&paths, preview)?;
        if let Ok(Some(mut client)) = connect(&paths, Role::Cli, owner.as_ref(), false) {
            let _ = observe(&mut client, meta);
        }
        return Ok(response(data, &args));
    }
    let prior = connect(&paths, role, owner.as_ref(), false)?;
    let was_running = prior.is_some();
    let existing_store = paths.home.join("post.db").exists();
    let operational = matches!(
        command.verb,
        Verb::Join | Verb::Leave | Verb::Who | Verb::Post | Verb::Read | Verb::Watch | Verb::Wait
    );
    let cold_start = !preview && matches!(command.verb, Verb::Join | Verb::Wait | Verb::Daemon);
    let client = match prior {
        Some(client) => Some(client),
        None if cold_start || (operational && existing_store) => {
            connect(&paths, role, owner.as_ref(), true)?
        }
        None => None,
    };
    let Some(mut client) = client else {
        return offline(
            command.verb,
            &args,
            post.as_ref().map(|(request, _)| request),
            meta,
            &paths,
        );
    };
    observe(&mut client, meta)?;
    let data=match command.verb {
        Verb::Join | Verb::Leave=>{
            let name=if command.verb==Verb::Join {"ap.join"} else {"ap.leave"};
            client.call(name,json!({"room":args.positionals[0],"dry_run":preview}))?
        }
        Verb::Who=>client.call("ap.who",json!({"room":args.positionals.first(),"limit":args.integer("limit"),"offset":args.integer("cursor")}))?,
        Verb::Post=>{
            let (request,printed)=post.expect("post request was validated");
            let mut result=match client.call("ap.post",request.clone()) {
                Ok(result)=>result,
                Err(error) if error.kind==Kind::Runtime=>{
                    interrupt::check()?;
                    client=connect(&paths,Role::Cli,owner.as_ref(),true)?.expect("spawn connected");
                    client.call("ap.post",request)?
                }
                Err(error)=>return Err(error),
            };
            if let Some(printed)=printed { result["command"]=json!(printed); }
            result
        }
        Verb::Watch=>client.call("ap.watch",json!({"target":args.positionals[0],"off":args.has("off"),"dry_run":preview}))?,
        Verb::Status=>client.call("ap.status",json!({}))?,
        Verb::Daemon=>json!({"changed":!was_running,"daemon":"running","dry_run":preview}),
        Verb::DaemonStop=>{
            let result=client.call("ap.stop",json!({"dry_run":preview}))?;
            if !preview { wait_stopped(&paths)?; }
            return Ok(response(result,&args));
        }
        Verb::Wait=>{
            wait(&mut client,owner.as_ref().expect("required wait identity"),&args,meta)?
        }
        Verb::Read=>return read::run(client,paths,owner.expect("required read identity"),&args,meta),
        _=>unreachable!("local verbs returned before IPC dispatch"),
    };
    if command.verb != Verb::Wait {
        let _ = observe(&mut client, meta);
    }
    Ok(response(data, &args))
}

fn connect(
    paths: &Paths,
    role: Role,
    owner: Option<&Principal>,
    spawn: bool,
) -> Result<Option<Client>> {
    for attempt in 0..2 {
        match Client::open(paths, role, owner, spawn) {
            Err(error) if error.kind == Kind::Runtime && attempt == 0 => {
                interrupt::check()?;
                std::thread::sleep(Duration::from_millis(10));
            }
            outcome => return outcome,
        }
    }
    unreachable!("second IPC attempt returns")
}

fn observe(client: &mut Client, meta: &mut Meta) -> Result<()> {
    meta.unread = client.call("ap.unread", json!({}))?["unread"].as_i64();
    Ok(())
}

fn offline(
    verb: Verb,
    args: &Args,
    post: Option<&Value>,
    meta: &mut Meta,
    paths: &Paths,
) -> Result<Action> {
    if paths.home.join("post.db").exists() {
        return offline_existing(verb, args, meta);
    }
    meta.unread = Some(0);
    let preview = args.has("dry-run");
    let absent = || {
        Fault::new(
            Kind::PermissionDenied,
            "Join the room before performing this operation.",
        )
    };
    let data = match verb {
        Verb::Who | Verb::Read => {
            if verb == Verb::Read && !args.positionals.is_empty() {
                return Err(Fault::new(
                    Kind::NotFound,
                    "The requested post was not found.",
                ));
            }
            if args.has("room") || verb == Verb::Who && !args.positionals.is_empty() {
                return Err(absent());
            }
            json!({"items":[],"total":0,"truncated":false,"changed":false,"dry_run":preview})
        }
        Verb::Join if preview => {
            json!({"room":args.positionals[0],"changed":true,"address_provisional":true,"dry_run":true})
        }
        Verb::Leave => json!({"room":args.positionals[0],"changed":false,"dry_run":preview}),
        Verb::Post => {
            let target = &post.expect("validated")["target"];
            if target
                .as_str()
                .is_some_and(|target| target.starts_with('@'))
            {
                return Err(Fault::new(Kind::NotFound, "The address was not found."));
            }
            return Err(absent());
        }
        Verb::Watch => return Err(Fault::new(Kind::NotFound, "The address was not found.")),
        Verb::Daemon if preview => json!({"changed":true,"daemon":"stopped","dry_run":true}),
        Verb::DaemonStop => json!({"changed":false,"daemon":"stopped","dry_run":preview}),
        Verb::Status => json!({"daemon":"stopped","store":"uninitialized","unread":0}),
        _ => return Err(Fault::new(Kind::Runtime, "The daemon is unavailable.")),
    };
    Ok(response(data, args))
}

fn offline_existing(verb: Verb, args: &Args, meta: &mut Meta) -> Result<Action> {
    meta.unread = None;
    let data = match verb {
        Verb::Status => json!({"daemon":"stopped","store":"sqlite","unread":null}),
        Verb::Daemon if args.has("dry-run") => {
            json!({"changed":true,"daemon":"stopped","dry_run":true})
        }
        Verb::DaemonStop => {
            json!({"changed":false,"daemon":"stopped","dry_run":args.has("dry-run")})
        }
        _ => {
            return Err(Fault::new(
                Kind::Runtime,
                "The store exists but the daemon is stopped. Start it with ap daemon.",
            ));
        }
    };
    Ok(response(data, args))
}

fn wait_stopped(paths: &Paths) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(4);
    while paths.socket.exists() {
        interrupt::check()?;
        if Instant::now() >= deadline {
            return Err(Fault::new(
                Kind::Runtime,
                "The daemon did not finish stopping before the deadline.",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn wait(client: &mut Client, owner: &Principal, args: &Args, meta: &mut Meta) -> Result<Value> {
    let timeout = args
        .get("timeout")
        .map(registry::duration)
        .transpose()?
        .unwrap_or(Duration::from_secs(30));
    let deadline = Instant::now() + timeout;
    if meta.unread.is_some_and(|count| count > 0) {
        return Ok(json!({"ready":true,"timed_out":false}));
    }
    let subscription = client.request(
        "events/stream",
        json!({"name":"wake","arguments":{"session":owner.as_str()},"cursor":null}),
    )?;
    loop {
        interrupt::check()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(json!({"ready":false,"timed_out":true}));
        }
        let Some(frame) = client.read_with_timeout(remaining.min(Duration::from_millis(100)))?
        else {
            continue;
        };
        if frame.get("id") == Some(&json!(subscription))
            && let Some(error) = frame.get("error")
        {
            return Err(wire::from_error(error));
        }
        if matches!(
            frame.get("method").and_then(Value::as_str),
            Some("notifications/events/active" | "notifications/events/event")
        ) {
            observe(client, meta)?;
            if meta.unread.is_some_and(|count| count > 0) {
                return Ok(json!({"ready":true,"timed_out":false}));
            }
        }
    }
}
