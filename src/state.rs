//! Small JSON state files under the state dir, guarded by one lock file.

use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;

use anyhow::{Context, Result};
use fs4::FileExt;
use serde::{Serialize, de::DeserializeOwned};

use crate::paths;

fn file(name: &str) -> Result<PathBuf> {
    Ok(paths::state_dir()?.join(format!("{name}.json")))
}

fn load<T: DeserializeOwned + Default>(path: &std::path::Path) -> Result<T> {
    match fs::read_to_string(path) {
        Ok(s) => serde_json::from_str(&s).with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Read `<state>/<name>.json`, or the default when it doesn't exist yet.
pub fn read<T: DeserializeOwned + Default>(name: &str) -> Result<T> {
    load(&file(name)?)
}

/// Read-modify-write `<state>/<name>.json` under an exclusive lock, replacing the file atomically.
pub fn update<T, R>(name: &str, f: impl FnOnce(&mut T) -> Result<R>) -> Result<R>
where
    T: Serialize + DeserializeOwned + Default,
{
    let dir = paths::state_dir()?;
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let lock: File = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("lock"))
        .context("opening state lock")?;
    FileExt::lock(&lock).context("locking state")?;
    let result = (|| {
        let path = file(name)?;
        let mut value: T = load(&path)?;
        let out = f(&mut value)?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(&value)? + "\n")
            .with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
        Ok(out)
    })();
    let _ = FileExt::unlock(&lock);
    result
}
