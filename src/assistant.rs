//! An in-app assistant through Claude Code, with the user's own Claude account (logged in on this computer with
//! `claude auth login`): no key in the app.
//!
//! Each message runs `claude -p` (no window), the conversation going on from one message to the next
//! (`--session-id`, then `--resume`). Claude Code gets no tool of its own (`--tools ""`, `--restricted`, every
//! built-in refused): only the window's, through an MCP server that is the app's relay ([`crate::mcp`]), told its
//! window's port and token (`<ENV>_CONTROL_PORT`, `_TOKEN`) so another window of the app is never picked. Nothing is
//! ever asked for permission: what is not one of the window's tools is refused. Its own folder is its working
//! folder: no project instructions or files of the user's.

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};

use serde_json::{Value, json};

use crate::App;

/// Claude Code's built-in tools, refused anyway (none is given).
pub const DENIED: [&str; 18] =
    ["Bash", "PowerShell", "Read", "Edit", "Write", "MultiEdit", "NotebookEdit", "WebFetch", "WebSearch", "Task", "Agent", "Glob", "Grep", "TodoWrite", "KillShell", "BashOutput", "SlashCommand", "Skill"];

/// The models offered (Claude Code's aliases, each the latest of its family) and the one used first.
pub const MODELS: [(&str, &str); 4] = [("fable", "Fable"), ("opus", "Opus"), ("sonnet", "Sonnet"), ("haiku", "Haiku")];
pub const DEFAULT_MODEL: &str = "opus";

/// Claude Code's program: on the PATH, else where its installer puts it.
pub fn claude_exe() -> Option<PathBuf> {
    find_claude(std::env::var_os("PATH"), std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")))
}

/// Claude Code's program in the folders of `path`, then in `home`'s `.local/bin`. On Windows an npm install is a batch
/// file, `claude.cmd`, with no `claude.exe` beside it: taken too (it read as Claude Code not installed).
fn find_claude(path: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let names: &[&str] = if cfg!(windows) { &["claude.exe", "claude.cmd"] } else { &["claude"] };
    path.into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .chain(home.map(|h| PathBuf::from(h).join(".local").join("bin")))
        .flat_map(|d| names.iter().map(move |n| d.join(n)))
        .find(|p| p.is_file())
}

/// Whether the program is a batch file (npm's `claude.cmd`): Windows runs it through cmd.exe, which takes no argument
/// with a line break in it (Rust refuses to start it) and leaves the program it started running when it is killed.
fn is_batch(exe: &Path) -> bool {
    cfg!(windows) && exe.extension().is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}

/// No console window for a program the app starts (Windows).
pub fn hidden(c: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

/// The account line from `claude auth status --json`: who is logged in and the plan, or why it cannot be used.
pub fn account_of(status: &[u8]) -> Result<String, String> {
    let v: Value = serde_json::from_slice(status).map_err(|_| "Claude Code: account status unreadable".to_string())?;
    if v["loggedIn"] != true {
        return Err("Claude Code is not logged in: run `claude auth login` in a terminal".into());
    }
    Ok(format!("{} ({})", v["email"].as_str().unwrap_or("logged in"), v["subscriptionType"].as_str().unwrap_or("?")))
}

/// The account Claude Code is logged in with (asks the program: a second or so; call it on a thread).
pub fn account() -> Result<String, String> {
    let exe = claude_exe().ok_or("Claude Code is not installed on this computer (claude.com/claude-code)")?;
    let out = hidden(Command::new(exe).args(["auth", "status", "--json"]).env_remove("ANTHROPIC_API_KEY")).output().map_err(|e| format!("Claude Code: {e}"))?;
    account_of(&out.stdout)
}

/// Claude Code's sign-in (`claude auth login`) in a console window of its own (the page's link and code stay
/// readable); the window closes once signed in. The child tells when it is over.
pub fn login(dir: &Path) -> Result<Child, String> {
    let exe = claude_exe().ok_or("Claude Code is not installed on this computer (claude.com/claude-code)")?;
    let mut c = Command::new(exe);
    c.args(["auth", "login"]).current_dir(dir).env_remove("ANTHROPIC_API_KEY");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0000_0010); // CREATE_NEW_CONSOLE
    }
    c.spawn().map_err(|e| format!("Claude Code: {e}"))
}

/// What a running request says.
#[derive(Clone, Debug, PartialEq)]
pub enum Ev {
    /// A text block of the answer.
    Text(String),
    /// The model asked for a tool (the window's come through its door as well; anything else is refused).
    Tool { id: String, name: String, input: Value },
    /// A tool's answer went back to the model.
    ToolDone { id: String, ok: bool },
    /// Something the user should know (the window's tools did not reach Claude Code).
    Note(String),
    /// The request ended: the session to resume next time, or the error.
    Done(Result<String, String>),
}

/// Reads Claude Code's `--output-format stream-json` lines.
#[derive(Default)]
pub struct Stream {
    /// The MCP server's name and the app's, to tell when the window's tools did not connect.
    pub server: String,
    pub app: String,
    /// The conversation's id, once a line named it.
    pub session: Option<String>,
    /// The `result` line: how the request ended.
    pub result: Option<Result<(), String>>,
}

impl Stream {
    pub fn new(app: &App) -> Stream {
        Stream { server: app.server.to_string(), app: app.name.to_string(), ..Stream::default() }
    }

    /// One line of the stream: what it says. Lines that are not JSON, and kinds not known here, say nothing.
    pub fn line(&mut self, l: &str) -> Vec<Ev> {
        let Ok(v) = serde_json::from_str::<Value>(l.trim()) else { return Vec::new() };
        if let Some(s) = v["session_id"].as_str().filter(|s| !s.is_empty()) {
            self.session = Some(s.to_string());
        }
        let blocks = || v["message"]["content"].as_array().into_iter().flatten();
        let mut out = Vec::new();
        match v["type"].as_str() {
            Some("system") if v["subtype"] == "init" => {
                for s in v["mcp_servers"].as_array().into_iter().flatten() {
                    if s["name"] == self.server.as_str() && s["status"] != "connected" {
                        out.push(Ev::Note(format!("{}'s tools did not reach Claude Code ({}): it can talk, not act", self.app, s["status"].as_str().unwrap_or("not connected"))));
                    }
                }
            }
            Some("assistant") => {
                for b in blocks() {
                    match b["type"].as_str() {
                        Some("text") => {
                            if let Some(t) = b["text"].as_str().filter(|t| !t.trim().is_empty()) {
                                out.push(Ev::Text(t.trim().to_string()));
                            }
                        }
                        Some("tool_use") => out.push(Ev::Tool { id: b["id"].as_str().unwrap_or_default().to_string(), name: b["name"].as_str().unwrap_or_default().to_string(), input: b["input"].clone() }),
                        _ => {}
                    }
                }
            }
            Some("user") => {
                for b in blocks() {
                    if b["type"] == "tool_result" {
                        out.push(Ev::ToolDone { id: b["tool_use_id"].as_str().unwrap_or_default().to_string(), ok: b["is_error"] != true });
                    }
                }
            }
            Some("result") => {
                let ok = v["is_error"] != true && v["subtype"].as_str().unwrap_or("success") == "success";
                self.result = Some(if ok { Ok(()) } else { Err(v["result"].as_str().filter(|s| !s.is_empty()).or(v["subtype"].as_str()).unwrap_or("error").to_string()) });
            }
            _ => {}
        }
        out
    }
}

/// A tool's name as the window knows it, from the one Claude Code shows (`mcp__gear-recon__photos_add` is
/// `photos_add`); None for a tool that is not the window's.
pub fn tool_of<'a>(app: &App, name: &'a str) -> Option<&'a str> {
    name.strip_prefix("mcp__").and_then(|n| n.strip_prefix(app.server)).and_then(|n| n.strip_prefix("__"))
}

/// Claude Code's MCP configuration: one server, the app's relay (`relay` with `args`), pointed at the window's door.
pub fn mcp_config(app: &App, relay: &Path, args: &[&str], port: u16, token: &str) -> Value {
    let env = json!({format!("{}_CONTROL_PORT", app.env): port.to_string(), format!("{}_CONTROL_TOKEN", app.env): token});
    json!({"mcpServers": {app.server: {"type": "stdio", "command": relay.to_string_lossy(), "args": args, "env": env}}})
}

/// The arguments Claude Code is started with (after the program's name).
pub fn arguments(app: &App, session: &str, resume: bool, model: &str, system: &str, mcp: &Value) -> Vec<String> {
    arguments_with(app, session, resume, model, ("--system-prompt", system), &mcp.to_string())
}

/// The same, what it is told given as a flag and its value (the text, or the file it is in) and the MCP servers as
/// written (the JSON, or the file it is in).
fn arguments_with(app: &App, session: &str, resume: bool, model: &str, system: (&str, &str), mcp: &str) -> Vec<String> {
    let mut a: Vec<String> = ["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", system.0, system.1, "--restricted", "--tools", "", "--allowedTools"].map(String::from).to_vec();
    a.push(format!("mcp__{}", app.server));
    a.push("--disallowedTools".into());
    a.extend(DENIED.map(String::from));
    a.extend(["--permission-mode", "dontAsk", "--permission-prompts", "none", "--mcp-config"].map(String::from));
    a.push(mcp.to_string());
    a.extend(["--strict-mcp-config", "--disable-slash-commands", "--no-chrome"].map(String::from));
    a.extend([if resume { "--resume" } else { "--session-id" }.to_string(), session.to_string()]);
    if !model.trim().is_empty() {
        a.extend(["--model".to_string(), model.trim().to_string()]);
    }
    a
}

/// Claude Code's command for a request, run in `dir`, and the files written for it (removed once it has ended).
/// Through a batch file what it is told and its MCP servers go in files in `dir`: a line break cannot pass through
/// cmd.exe (Rust refuses to start one with such an argument: the assistant answered nothing but that error), and
/// JSON's quotes are not safe there. The files are named after this process: another window of the app writes its own.
fn command(exe: &Path, dir: &Path, r: &Request) -> Result<(Command, Vec<PathBuf>), String> {
    let mcp = mcp_config(r.app, r.relay, r.relay_args, r.port, r.token);
    let mut c = Command::new(exe);
    c.current_dir(dir);
    if !is_batch(exe) {
        c.args(arguments(r.app, r.session, r.resume, r.model, r.system, &mcp));
        return Ok((c, Vec::new()));
    }
    let id = std::process::id();
    let (prompt, servers) = (dir.join(format!("system-prompt-{id}.md")), dir.join(format!("mcp-{id}.json")));
    std::fs::write(&prompt, r.system).and_then(|_| std::fs::write(&servers, mcp.to_string())).map_err(|e| format!("Claude Code: {} ({e})", dir.display()))?;
    c.args(arguments_with(r.app, r.session, r.resume, r.model, ("--system-prompt-file", &prompt.to_string_lossy()), &servers.to_string_lossy()));
    Ok((c, vec![prompt, servers]))
}

/// A request being answered. Dropped, it stops Claude Code.
pub struct Run {
    pub events: mpsc::Receiver<Ev>,
    child: Arc<Mutex<Option<Child>>>,
    /// Started through cmd.exe (a batch file): what it started is stopped with it.
    tree: bool,
}

impl Run {
    /// Stops it (what the tools already did stays done).
    pub fn kill(&self) {
        if let Some(c) = self.child.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            kill(c, self.tree);
        }
    }
}

/// Stops a child, and with `tree` the programs it started (cmd.exe's: killing cmd.exe alone left Claude Code running,
/// and its answer kept coming).
fn kill(c: &mut Child, tree: bool) {
    if tree {
        let taskkill = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from("taskkill"), |r| PathBuf::from(r).join("System32").join("taskkill.exe"));
        let _ = hidden(Command::new(taskkill).args(["/T", "/F", "/PID", &c.id().to_string()]).stdout(Stdio::null()).stderr(Stdio::null())).status();
    }
    let _ = c.kill();
}

impl Drop for Run {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A message for Claude Code.
pub struct Request<'a> {
    pub app: &'a App,
    /// The user's words.
    pub text: &'a str,
    /// The conversation: a new one (`resume` false, its id from [`crate::new_session`]) or the next message of one.
    pub session: &'a str,
    pub resume: bool,
    /// A model alias ([`MODELS`]); empty: Claude Code's choice.
    pub model: &'a str,
    /// What it is told about the app.
    pub system: &'a str,
    /// The relay: a program and its arguments (the app's own exe with `--mcp`, or its ctl with `mcp`).
    pub relay: &'a Path,
    pub relay_args: &'a [&'a str],
    /// The window's door (one private to the assistant: no live entry).
    pub port: u16,
    pub token: &'a str,
}

/// Sends a message to Claude Code. `wake` is called whenever something arrived.
pub fn start(r: Request, wake: impl Fn() + Send + 'static) -> Result<Run, String> {
    let exe = claude_exe().ok_or("Claude Code is not installed on this computer: install it (claude.com/claude-code) and log in with `claude auth login`")?;
    let dir = r.app.data_dir().join("assistant");
    let _ = std::fs::create_dir_all(&dir);
    let tree = is_batch(&exe);
    let (mut c, files) = command(&exe, &dir, &r)?;
    // (the account's login, never a key from the environment)
    c.env_remove("ANTHROPIC_API_KEY").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = hidden(&mut c).spawn().map_err(|e| format!("Claude Code: {e}"))?;
    if let Some(mut i) = child.stdin.take() {
        // (one user message, then the end of the input)
        let line = json!({"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": r.text}]}});
        i.write_all(format!("{line}\n").as_bytes()).map_err(|e| e.to_string())?;
    }
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let child = Arc::new(Mutex::new(Some(child)));
    let (tx, rx) = mpsc::channel();
    let errs = Arc::new(Mutex::new(String::new()));
    if let Some(e) = err {
        let errs = errs.clone();
        std::thread::spawn(move || {
            for l in BufReader::new(e).lines().map_while(Result::ok) {
                let mut s = errs.lock().unwrap_or_else(|p| p.into_inner());
                if s.len() < 8000 {
                    s.push_str(&l);
                    s.push('\n');
                }
            }
        });
    }
    let ch = child.clone();
    let fallback = r.session.to_string();
    let mut stream = Stream::new(r.app);
    std::thread::spawn(move || {
        if let Some(o) = out {
            for l in BufReader::new(o).lines().map_while(Result::ok) {
                for ev in stream.line(&l) {
                    let _ = tx.send(ev);
                }
                wake();
            }
        }
        // (its output closed: it has ended. Waited for outside the lock, so `kill` never waits on it.)
        let taken = ch.lock().unwrap_or_else(|p| p.into_inner()).take();
        let status = taken.map(|mut c| c.wait());
        for f in &files {
            let _ = std::fs::remove_file(f);
        }
        let done = match stream.result {
            Some(Ok(())) => Ok(stream.session.unwrap_or(fallback)),
            Some(Err(e)) => Err(e),
            None => {
                let e = errs.lock().unwrap_or_else(|p| p.into_inner()).trim().to_string();
                let code = status.and_then(|s| s.ok()).map(|s| s.to_string()).unwrap_or_default();
                Err(if e.is_empty() { format!("Claude Code stopped ({code})") } else { format!("Claude Code: {}", e.lines().last().unwrap_or_default()) })
            }
        };
        let _ = tx.send(Ev::Done(done));
        wake();
    });
    Ok(Run { events: rx, child, tree })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        crate::testing::app("GEAR_DOOR_T_ASSIST")
    }

    /// Lines as Claude Code 2.1 writes them with `--output-format stream-json --verbose` (shortened).
    const CANNED: &str = r#"{"type":"system","subtype":"init","cwd":"C:\\x","session_id":"3f6c1a52-8d0b-4c7e-9a41-5e2b7c9d0f13","tools":["mcp__gear-test__status"],"mcp_servers":[{"name":"gear-test","status":"connected"}],"model":"claude-opus","permissionMode":"dontAsk"}
{"type":"assistant","message":{"id":"msg_1","role":"assistant","content":[{"type":"thinking","thinking":"count","signature":"x"}]},"session_id":"3f6c1a52-8d0b-4c7e-9a41-5e2b7c9d0f13"}
{"type":"assistant","message":{"id":"msg_1","role":"assistant","content":[{"type":"text","text":"Let me check.\n"},{"type":"tool_use","id":"toolu_01","name":"mcp__gear-test__status","input":{}}]},"session_id":"3f6c1a52-8d0b-4c7e-9a41-5e2b7c9d0f13"}
{"type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_01","type":"tool_result","content":[{"type":"text","text":"{\"busy\":null}"}]}]},"session_id":"3f6c1a52-8d0b-4c7e-9a41-5e2b7c9d0f13"}
not json at all
{"type":"assistant","message":{"id":"msg_2","role":"assistant","content":[{"type":"tool_use","id":"toolu_02","name":"Bash","input":{"command":"dir"}}]},"session_id":"3f6c1a52-8d0b-4c7e-9a41-5e2b7c9d0f13"}
{"type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_02","type":"tool_result","content":"No such tool available: Bash","is_error":true}]},"session_id":"3f6c1a52-8d0b-4c7e-9a41-5e2b7c9d0f13"}
{"type":"assistant","message":{"id":"msg_3","role":"assistant","content":[{"type":"text","text":"Nothing runs."},{"type":"text","text":"  "}]},"session_id":"3f6c1a52-8d0b-4c7e-9a41-5e2b7c9d0f13"}
{"type":"result","subtype":"success","is_error":false,"duration_ms":4211,"num_turns":3,"result":"Nothing runs.","session_id":"3f6c1a52-8d0b-4c7e-9a41-5e2b7c9d0f13"}"#;

    #[test]
    fn the_stream_is_read_line_by_line() {
        let a = app();
        let mut s = Stream::new(&a);
        let evs: Vec<Ev> = CANNED.lines().flat_map(|l| s.line(l)).collect();
        assert_eq!(
            evs,
            [
                Ev::Text("Let me check.".into()),
                Ev::Tool { id: "toolu_01".into(), name: "mcp__gear-test__status".into(), input: json!({}) },
                Ev::ToolDone { id: "toolu_01".into(), ok: true },
                Ev::Tool { id: "toolu_02".into(), name: "Bash".into(), input: json!({"command": "dir"}) },
                Ev::ToolDone { id: "toolu_02".into(), ok: false },
                Ev::Text("Nothing runs.".into()),
            ]
        );
        assert_eq!(s.session.as_deref(), Some("3f6c1a52-8d0b-4c7e-9a41-5e2b7c9d0f13"));
        assert_eq!(s.result, Some(Ok(())));
        assert_eq!(tool_of(&a, "mcp__gear-test__status"), Some("status"));
        assert_eq!((tool_of(&a, "Bash"), tool_of(&a, "mcp__gear-testy__x")), (None, None));
    }

    #[test]
    fn errors_and_tools_that_did_not_connect_are_said() {
        let a = app();
        let mut s = Stream::new(&a);
        let evs = s.line(r#"{"type":"system","subtype":"init","session_id":"a","mcp_servers":[{"name":"gear-test","status":"failed"},{"name":"other","status":"failed"}]}"#);
        assert!(matches!(&evs[..], [Ev::Note(n)] if n.contains("Gear Test") && n.contains("failed")), "{evs:?}");
        assert!(s.line(r#"{"type":"result","subtype":"error_max_turns","is_error":true,"session_id":"a"}"#).is_empty());
        assert_eq!(s.result, Some(Err("error_max_turns".into())));
        let mut s = Stream::new(&a);
        s.line(r#"{"type":"result","subtype":"success","is_error":true,"result":"Invalid API key · Please run /login"}"#);
        assert_eq!(s.result, Some(Err("Invalid API key · Please run /login".into())));
    }

    #[test]
    fn the_account_line_reads_the_login() {
        assert_eq!(account_of(br#"{"loggedIn":true,"authMethod":"claude.ai","email":"artist@example.com","subscriptionType":"max"}"#).unwrap(), "artist@example.com (max)");
        assert!(account_of(br#"{"loggedIn":false}"#).unwrap_err().contains("claude auth login"));
        assert!(account_of(b"Not logged in").is_err());
    }

    #[test]
    fn claude_code_is_started_with_the_windows_tools_only() {
        let a = app();
        let mcp = mcp_config(&a, Path::new("C:/Gear/gear-test.exe"), &["--mcp"], 51234, "tok");
        assert_eq!(
            mcp["mcpServers"]["gear-test"],
            json!({"type": "stdio", "command": "C:/Gear/gear-test.exe", "args": ["--mcp"], "env": {"GEAR_DOOR_T_ASSIST_CONTROL_PORT": "51234", "GEAR_DOOR_T_ASSIST_CONTROL_TOKEN": "tok"}})
        );
        let args = arguments(&a, "3f6c1a52-8d0b-4c7e-9a41-5e2b7c9d0f13", false, "opus", "You are its assistant.", &mcp);
        let at = |flag: &str| args.iter().position(|x| x == flag).unwrap_or_else(|| panic!("{flag} missing"));
        assert_eq!(args[0], "-p");
        assert_eq!((args[at("--input-format") + 1].as_str(), args[at("--output-format") + 1].as_str()), ("stream-json", "stream-json"));
        assert_eq!(args[at("--system-prompt") + 1], "You are its assistant.");
        // No built-in tool, only the window's; nothing is asked, what is not allowed is refused.
        assert_eq!((args[at("--tools") + 1].as_str(), args[at("--allowedTools") + 1].as_str()), ("", "mcp__gear-test"));
        let denied = &args[at("--disallowedTools") + 1..at("--permission-mode")];
        assert_eq!(denied.len(), DENIED.len());
        assert_eq!((args[at("--permission-mode") + 1].as_str(), args[at("--permission-prompts") + 1].as_str()), ("dontAsk", "none"));
        for flag in ["--restricted", "--strict-mcp-config", "--disable-slash-commands", "--no-chrome", "--verbose"] {
            at(flag);
        }
        assert_eq!(serde_json::from_str::<Value>(&args[at("--mcp-config") + 1]).unwrap(), mcp);
        // A new conversation names its id; the next message resumes it. No key is ever passed.
        assert_eq!(args[at("--session-id") + 1], "3f6c1a52-8d0b-4c7e-9a41-5e2b7c9d0f13");
        assert_eq!(args[at("--model") + 1], "opus");
        let b = arguments(&a, "s", true, " ", "s", &mcp);
        assert!(b.contains(&"--resume".to_string()) && !b.contains(&"--session-id".to_string()) && !b.contains(&"--model".to_string()));
        assert!(!args.iter().chain(&b).any(|x| x.to_lowercase().contains("api-key") || x.contains("ANTHROPIC")));
        assert!(MODELS.iter().any(|m| m.0 == DEFAULT_MODEL));
    }

    /// An npm install of Claude Code is a batch file, `claude.cmd`: it is found (it read as not installed), and a
    /// request starts through it with what cannot pass through cmd.exe (the system prompt's line breaks, the MCP
    /// servers' JSON) in files: Rust refused to start it. Stopped, the program the batch file started stops too.
    #[cfg(windows)]
    #[test]
    fn claude_installed_by_npm_is_found_started_and_stopped() {
        let a = app();
        let dir = std::env::temp_dir().join(format!("gear-door-claude-cmd-{}", std::process::id()));
        let (npm, run) = (dir.join("npm"), dir.join("a run"));
        for d in [&npm, &run] {
            std::fs::create_dir_all(d).unwrap();
        }
        // (a stand-in that says what it was given)
        std::fs::write(npm.join("claude.cmd"), "@echo off\r\necho %*\r\n").unwrap();
        let found = find_claude(Some(npm.clone().into_os_string()), None);
        assert_eq!(found.as_deref(), Some(npm.join("claude.cmd").as_path()));
        // (a claude.exe beside it comes first; so does one in a folder earlier on the PATH)
        std::fs::write(npm.join("claude.exe"), b"").unwrap();
        assert_eq!(find_claude(Some(npm.clone().into_os_string()), None), Some(npm.join("claude.exe")));
        std::fs::remove_file(npm.join("claude.exe")).unwrap();
        assert_eq!(find_claude(None, Some(dir.clone().into_os_string())), None);
        let exe = found.unwrap();
        assert!(is_batch(&exe) && !is_batch(Path::new("C:/x/claude.exe")));

        let system = "You are its assistant.\nTwo lines, a \"quote\" and 100 %.";
        let relay = Path::new("C:\\a folder\\gear-test.exe");
        let mcp = mcp_config(&a, relay, &["--mcp"], 51234, "tok");
        let r = Request { app: &a, text: "hello", session: "s1", resume: false, model: "opus", system, relay, relay_args: &["--mcp"], port: 51234, token: "tok" };
        let (mut c, files) = command(&exe, &run, &r).unwrap();
        let out = c.output().expect("started through the batch file");
        let said = String::from_utf8_lossy(&out.stdout);
        assert!(said.contains("--system-prompt-file") && !said.contains("--system-prompt ") && said.contains("--session-id s1") && said.contains("--model opus"), "{said}");
        assert!(said.contains("--strict-mcp-config") && said.contains("--disallowedTools Bash") && said.contains("mcp__gear-test"), "{said}");
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|f| said.contains(&*f.to_string_lossy())), "{said}");
        assert_eq!(std::fs::read_to_string(&files[0]).unwrap(), system);
        assert_eq!(serde_json::from_str::<Value>(&std::fs::read_to_string(&files[1]).unwrap()).unwrap(), mcp);
        // (a program that is not a batch file is given both as before, and no file)
        let (c, none) = command(Path::new("C:/x/claude.exe"), &run, &Request { resume: true, model: "", ..r }).unwrap();
        let args: Vec<String> = c.get_args().map(|x| x.to_string_lossy().into_owned()).collect();
        assert_eq!(args, arguments(&a, "s1", true, "", system, &mcp));
        assert!(none.is_empty());

        // (a stand-in that starts a program and waits for it, as claude.cmd starts node: stopped with it)
        std::fs::write(npm.join("claude.cmd"), "@echo off\r\nping -n 60 127.0.0.1 >nul\r\n").unwrap();
        let mut child = hidden(Command::new(&exe).stdout(Stdio::piped())).spawn().unwrap();
        let mut out = child.stdout.take().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(500));
        let at = std::time::Instant::now();
        kill(&mut child, true);
        // (its output closes once nothing holds it: ping is gone, well before its minute)
        let _ = std::io::Read::read_to_end(&mut out, &mut Vec::new());
        let _ = child.wait();
        assert!(at.elapsed() < std::time::Duration::from_secs(20), "{:?}", at.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
