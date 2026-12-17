//! Providers compiled into jig. Each is a command template defined in Rust, run by the same
//! template provider as user-written ones.

mod deploy;

use super::Provider;

pub fn all() -> Vec<Box<dyn Provider>> {
    deploy::all()
}
