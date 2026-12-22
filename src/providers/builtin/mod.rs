//! Providers compiled into jig. Each is a command template defined in Rust, run by the same
//! template provider as user-written ones.

mod agent;
pub mod deploy;
mod dotenv_file;
pub mod templates;
mod toolchain;

use super::Provider;

pub use templates::STACKS;

pub fn all() -> Vec<Box<dyn Provider>> {
    let mut v = deploy::all();
    v.extend(agent::all());
    v.extend(templates::all());
    v.extend(toolchain::all());
    v.push(Box::new(dotenv_file::DotenvFile));
    v
}
