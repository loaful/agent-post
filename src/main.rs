use std::process::ExitCode;

fn main() -> ExitCode {
    if let Some(result) = agent_post::runtime::inherited_server() {
        return match result {
            Ok(code) => ExitCode::from(code),
            Err(_) => ExitCode::FAILURE,
        };
    }
    agent_post::cli::entry()
}
