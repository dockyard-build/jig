//! All naming comes from here so the tool can be renamed in one place.

pub const BIN: &str = "jig";
/// The short name `jig init` defines alongside the wrapper, when nothing else owns it.
pub const SHORT: &str = "j";
pub const PLUGIN_PREFIX: &str = "jig-";
pub const PROVIDER_PREFIX: &str = "jig-provider-";
pub const ENV_PREFIX: &str = "JIG_";
pub const DIR: &str = "jig";
pub const PROJECT_FILE: &str = "jig.toml";
/// The manifest a template directory may carry.
pub const TEMPLATE_FILE: &str = "jig-template.toml";
/// The argument that asks a plugin or provider executable to describe itself.
pub const DESCRIBE_FLAG: &str = "--jig-describe";
/// Where releases live. Update when the repo is renamed.
pub const REPO_URL: &str = "https://github.com/dockyard-build/jig";
pub const RELEASES_API: &str = "https://api.github.com/repos/dockyard-build/jig/releases/latest";
pub const BREW_FORMULA: &str = "dockyard-build/tap/jig";
pub const CRATE_NAME: &str = "jig-cli";
