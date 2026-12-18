//! The `dotenv-file` secrets provider: copies the requested keys out of another dotenv file,
//! named by the global-only config `secrets.dotenv-file.path`.

use std::path::PathBuf;

use anyhow::Result;
use serde_json::{Value, json};

use super::super::{Kind, Provider, Request, unsupported};
use crate::brand;
use crate::config::Config;
use crate::dotenv;
use crate::output::{JigError, hint};
use crate::paths::{self, Project};
use crate::worktree::expand_tilde;

const KEY: &str = "secrets.dotenv-file.path";

pub struct DotenvFile;

impl DotenvFile {
    fn path(req: &Request) -> Result<PathBuf> {
        let project = paths::project(&req.context.project_root)?;
        // Global keys only: skipping the project file avoids repeating its warnings.
        let cfg = Config::load(&Project {
            config: None,
            ..project
        })?;
        let Some(p) = cfg.get_global_str(KEY) else {
            return Err(hint(
                JigError::new("config_missing", format!("`{KEY}` is not set")).into(),
                format!("{} config set {KEY} <file>", brand::BIN),
            ));
        };
        Ok(req.context.project_root.join(expand_tilde(&p)))
    }
}

impl Provider for DotenvFile {
    fn kind(&self) -> Kind {
        Kind::Secrets
    }

    fn name(&self) -> &str {
        "dotenv-file"
    }

    fn ops(&self) -> Vec<String> {
        vec!["pull".into(), "list".into()]
    }

    fn call(&self, req: &Request) -> Result<Value> {
        if req.op != "pull" && req.op != "list" {
            return Err(unsupported(Kind::Secrets, self.name(), &req.op));
        }
        let path = Self::path(req)?;
        let all = dotenv::read(&path)?.ok_or_else(|| {
            JigError::new("not_found", format!("{} does not exist", path.display()))
        })?;
        if req.op == "list" {
            return Ok(json!({ "keys": all.keys().collect::<Vec<_>>() }));
        }
        let wanted: Vec<&str> = req.params["keys"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let values: serde_json::Map<String, Value> = wanted
            .into_iter()
            .filter_map(|k| all.get(k).map(|v| (k.to_string(), json!(v))))
            .collect();
        Ok(json!({ "values": values }))
    }
}
