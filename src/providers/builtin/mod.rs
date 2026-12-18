//! Providers compiled into jig. Each is a command template defined in Rust, run by the same
//! template provider as user-written ones.

mod agent;
mod deploy;
mod toolchain;

use super::Provider;

pub fn all() -> Vec<Box<dyn Provider>> {
    let mut v = deploy::all();
    v.extend(agent::all());
    v.extend(toolchain::all());
    v
}
