#![cfg(unix)] // setup commands are sh

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

const GIT_ENV: [(&str, &str); 6] = [
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_AUTHOR_NAME", "t"),
    ("GIT_AUTHOR_EMAIL", "t@t"),
    ("GIT_COMMITTER_NAME", "t"),
    ("GIT_COMMITTER_EMAIL", "t@t"),
];

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(dir)
        .envs(GIT_ENV)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
}

struct Fx {
    tmp: tempfile::TempDir,
    repo: PathBuf,
}

impl Fx {
    fn new(jig_toml: Option<&str>, config: &str) -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("proj");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("a.txt"), "a").unwrap();
        if let Some(t) = jig_toml {
            fs::write(repo.join("jig.toml"), t).unwrap();
        }
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        fs::write(tmp.path().join("config.toml"), config).unwrap();
        Fx { tmp, repo }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_jig"));
        // The server starts outside the repo: tools find it through `cwd`.
        c.current_dir(self.tmp.path())
            .envs(GIT_ENV)
            .env("JIG_STATE_DIR", self.tmp.path().join("state"))
            .env("JIG_CONFIG", self.tmp.path().join("config.toml"))
            .env("JIG_DATA_DIR", self.tmp.path().join("data"))
            .env_remove("JIG_CD_FILE");
        c
    }

    fn server(&self) -> Server {
        let mut child = self
            .cmd()
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // A wedged server fails the test instead of hanging it.
        let pid = child.id().to_string();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(60));
            let _ = Command::new("kill").args(["-9", &pid]).status();
        });
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut s = Server {
            child,
            stdin,
            stdout,
            next: 0,
        };
        let init = s.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" }
            }),
        );
        assert!(
            init["result"]["capabilities"]["tools"].is_object(),
            "{init}"
        );
        s.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        s
    }
}

struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Server {
    fn send(&mut self, v: Value) {
        writeln!(self.stdin, "{v}").unwrap();
        self.stdin.flush().unwrap();
    }

    /// Send a request and return its response; every stdout line on the way must be JSON-RPC.
    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "server closed stdout"
            );
            let v: Value = serde_json::from_str(&line)
                .unwrap_or_else(|e| panic!("non-JSON on stdout ({e}): {line:?}"));
            assert_eq!(v["jsonrpc"], "2.0", "not JSON-RPC: {line}");
            if v["id"] == id {
                return v;
            }
        }
    }

    fn tool_names(&mut self) -> Vec<String> {
        let r = self.request("tools/list", json!({}));
        r["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    fn call(&mut self, name: &str, args: Value) -> Value {
        let r = self.request("tools/call", json!({"name": name, "arguments": args}));
        assert!(r.get("error").is_none(), "protocol error: {r}");
        r["result"].clone()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The JSON document in a tool result's text content.
fn doc(result: &Value) -> Value {
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

const READ_TOOLS: [&str; 6] = ["status", "wt_ls", "agent_ls", "ports", "doctor", "sys"];
const WRITE_TOOLS: [&str; 3] = ["save", "wt_new", "agent_new"];

#[test]
fn lists_read_tools_and_runs_status_in_cwd() {
    let fx = Fx::new(None, "");
    fs::write(fx.repo.join("b.txt"), "b").unwrap();
    let mut s = fx.server();
    let names = s.tool_names();
    for t in READ_TOOLS {
        assert!(names.contains(&t.to_string()), "{t} missing: {names:?}");
    }
    for t in WRITE_TOOLS {
        assert!(
            !names.contains(&t.to_string()),
            "{t} listed without allow_writes"
        );
    }
    let r = s.call("status", json!({"cwd": fx.repo}));
    assert_eq!(r["isError"], false, "{r}");
    let d = doc(&r);
    assert_eq!(d["branch"], "main");
    assert_eq!(d["changes"][0]["path"], "b.txt");
    assert_eq!(r["structuredContent"], d);

    // Read tools still answer after one fails, and errors are tool results with a code.
    let r = s.call("status", json!({"cwd": fx.tmp.path().join("nope")}));
    assert_eq!(r["isError"], true);
    assert_eq!(doc(&r)["error"]["code"], "usage");
    let r = s.call("wt_ls", json!({"cwd": fx.repo}));
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(doc(&r)["worktrees"][0]["main"], true);
    // A relative cwd is taken from the server's directory (it starts in the temp dir).
    let r = s.call("status", json!({"cwd": "proj"}));
    assert_eq!(doc(&r)["branch"], "main", "{r}");
}

#[test]
fn every_read_tool_answers_with_json_rpc_only() {
    let fx = Fx::new(None, "");
    let scan = fx.tmp.path().join("scan");
    fs::create_dir(&scan).unwrap();
    fs::write(
        fx.tmp.path().join("config.toml"),
        format!("[sys]\nscan_roots = [{:?}]\n", scan.to_str().unwrap()),
    )
    .unwrap();
    let mut s = fx.server();
    let r = s.call("agent_ls", json!({"cwd": fx.repo}));
    assert_eq!(r["isError"], false, "{r}");
    assert!(doc(&r)["agents"].is_array(), "{r}");
    let r = s.call("ports", json!({"cwd": fx.repo, "all": true}));
    assert_eq!(r["isError"], false, "{r}");
    assert!(doc(&r)["listeners"].is_array(), "{r}");
    let r = s.call("sys", json!({"cwd": fx.repo}));
    assert_eq!(r["isError"], false, "{r}");
    let root = PathBuf::from(doc(&r)["clutter"]["roots"][0].as_str().unwrap());
    assert_eq!(root.canonicalize().unwrap(), scan.canonicalize().unwrap());
    // A failing check is a non-zero exit: isError, with the document still there.
    fs::write(fx.repo.join(".tool-versions"), "go 999.0.0\n").unwrap();
    let r = s.call("doctor", json!({"cwd": fx.repo}));
    let d = doc(&r);
    assert_eq!(d["ok"], false, "{r}");
    assert!(
        d["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "go"),
        "{r}"
    );
    assert_eq!(r["isError"], true, "{r}");
}

#[test]
fn write_tools_are_listed_only_with_allow_writes() {
    let fx = Fx::new(None, "[mcp]\nallow_writes = true\n");
    let mut s = fx.server();
    let names = s.tool_names();
    for t in WRITE_TOOLS {
        assert!(names.contains(&t.to_string()), "{t} missing: {names:?}");
    }
}

#[test]
fn write_tools_never_trust_or_confirm() {
    let fx = Fx::new(
        Some("worktree.setup = [\"touch marker\"]\n"),
        "[mcp]\nallow_writes = true\n",
    );
    let mut s = fx.server();
    let r = s.call("wt_new", json!({"cwd": fx.repo, "name": "x"}));
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(doc(&r)["error"]["code"], "untrusted");
    // A disabled tool is refused even when a client calls it by name.
    let fx2 = Fx::new(None, "");
    let mut s2 = fx2.server();
    let r = s2.call("save", json!({"cwd": fx2.repo, "message": "m"}));
    assert_eq!(r["isError"], true);
    assert_eq!(doc(&r)["error"]["code"], "writes_disabled");
}

#[test]
fn child_output_and_stdin_stay_off_the_protocol() {
    // Setup prints on stdout and reads stdin: neither may touch the protocol channel.
    let fx = Fx::new(
        Some("worktree.setup = [\"sh -c 'echo noise; cat > got.txt'\"]\n"),
        "[mcp]\nallow_writes = true\n",
    );
    let out = fx
        .cmd()
        .current_dir(&fx.repo)
        .args(["trust", "--yes"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let mut s = fx.server();
    let r = s.call("wt_new", json!({"cwd": fx.repo, "name": "x"}));
    assert_eq!(r["isError"], false, "{r}");
    let d = doc(&r);
    assert_eq!(d["name"], "x");
    let path = PathBuf::from(d["path"].as_str().unwrap());
    assert_eq!(fs::read_to_string(path.join("got.txt")).unwrap(), "");
    // The server is still in step after the child ran.
    let r = s.call("save", json!({"cwd": path, "message": "--all"}));
    assert_eq!(r["isError"], false, "{r}");
    assert_eq!(doc(&r)["committed"], false);
}

#[test]
fn agent_new_refuses_a_task_that_looks_like_a_flag() {
    let fx = Fx::new(
        None,
        "[mcp]\nallow_writes = true\n[agent]\ndefault = \"claude\"\n",
    );
    let mut s = fx.server();
    let r = s.call(
        "agent_new",
        json!({"cwd": fx.repo, "task": "--dangerously-skip-permissions"}),
    );
    assert_eq!(r["isError"], true, "{r}");
    assert_eq!(doc(&r)["error"]["code"], "usage");
    assert!(!fx.tmp.path().join("proj.worktrees").exists());
}
