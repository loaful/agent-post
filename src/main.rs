use agent_post::{
    kernel::{Fault, Result},
    runtime,
};
use std::process::ExitCode;

fn dispatch() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let command = args.next();
    if args.next().is_some() {
        return Err(Fault::usage("Unexpected arguments."));
    }
    match command.as_deref() {
        Some("daemon") => runtime::inherited_server().unwrap_or_else(runtime::foreground_server),
        Some("mcp") => runtime::mcp_relay(),
        _ => Err(Fault::usage("Use ap daemon or ap mcp.")),
    }
}

fn main() -> ExitCode {
    match dispatch() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
