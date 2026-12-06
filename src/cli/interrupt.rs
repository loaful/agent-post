use crate::kernel::{Fault, Kind, Result};
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    flag,
};
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicUsize, Ordering},
};

static SIGNAL: OnceLock<Arc<AtomicUsize>> = OnceLock::new();

pub fn install() -> Result<()> {
    let state = SIGNAL.get_or_init(|| Arc::new(AtomicUsize::new(0)));
    flag::register_usize(SIGINT, state.clone(), 130).map_err(crate::runtime::runtime_fault)?;
    flag::register_usize(SIGTERM, state.clone(), 143).map_err(crate::runtime::runtime_fault)?;
    Ok(())
}

pub fn exit_code() -> Option<u8> {
    SIGNAL
        .get()
        .map(|state| state.load(Ordering::Relaxed) as u8)
        .filter(|&code| code != 0)
}

pub fn check() -> Result<()> {
    if let Some(code) = exit_code() {
        Err(Fault::new(
            if code == 130 {
                Kind::Interrupted
            } else {
                Kind::Terminated
            },
            "The command was interrupted.",
        ))
    } else {
        Ok(())
    }
}
