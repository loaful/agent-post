mod cli;
mod daemon;
mod kernel;
mod runtime;
mod store;
mod wire;

use std::process::ExitCode;

fn main() -> ExitCode {
    if let Some(result) = runtime::inherited_server() {
        return match result {
            Ok(code) => ExitCode::from(code),
            Err(_) => ExitCode::FAILURE,
        };
    }
    cli::entry()
}

#[cfg(test)]
mod tests {
    mod domain_model;
    mod store_properties;
}
