//! All naming comes from here so the tool can be renamed in one place.

pub const BIN: &str = "jig";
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
pub const REPO_URL: &str = "https://github.com/sneddonisaac/thunk";
pub const RELEASES_API: &str = "https://api.github.com/repos/sneddonisaac/thunk/releases/latest";
pub const BREW_FORMULA: &str = "sneddonisaac/tap/jig";
pub const CRATE_NAME: &str = "jig-cli";
