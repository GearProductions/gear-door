//! The MCP relay: an MCP server over stdio (JSON-RPC 2.0, one message a line) whose tools are the open window's,
//! each call relayed to its door. `claude mcp add <server> -- <app>-ctl mcp` points Claude Code at it; an in-app
//! assistant starts it with its own window's port and token ([`crate::assistant`]).
//!
//! The window is looked for at each call (it may open, or let agents in, after the relay started), and each call has
//! a connection of its own: nothing is ever sent twice. While no window answers, `tools/list` gives the app's own
//! list (the relay's copy) and a call says how to let agents in; once a window answers with another list, the
//! client is told the list changed. So too when the window's tools change (a tool saved, [`crate::Door::set_tools`]):
//! after each call the relay asks the window's revision (`hello`) and, when it moved, reads the list again and sends
//! `notifications/tools/list_changed` if what it lists differs. A refusal's hint is in the text the model reads.
//!
//! Several windows open and none named: the calls are refused (one may be the user's own), and the relay lists a tool
//! of its own beside the app's, [`PICK`], which names the window for the calls after.

use std::io::{BufRead, Write};

use serde_json::{Value, json};

use crate::client::{self, CallError, Pick, Target};
use crate::live::{self, Live};
use crate::server::{Tool, Tools, object};
use crate::{App, mcp_name};

/// The protocol versions known, the latest first: the client's is taken when it is one of them, else the latest.
pub const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// The relay's own tool, listed while there are windows to choose from: `{pid}` names the one the next calls go to.
pub const PICK: &str = "window.pick";

/// Where the relay's calls go. One that wraps another (a shorter list of tools over [`Window`], say) forwards every
/// method, those with a default too: without `choices` and `pick`, [`PICK`] is never listed, while the refusal of a call
/// that names no window tells the agent to use it.
pub trait Backend {
    /// The window's tools (`tools`).
    fn tools(&mut self) -> Result<Tools, CallError>;
    /// One call.
    fn call(&mut self, cmd: &str, args: Value) -> Result<Value, CallError>;
    /// The tools' revision (`hello`'s): it moves when they change. None (the default) when the backend keeps none or
    /// cannot say: the relay then reads the tools again after each call and compares.
    fn revision(&mut self) -> Option<u64> {
        None
    }
    /// The windows to choose from, when there is a choice to make (none by default: [`PICK`] is not listed then).
    fn choices(&mut self) -> Vec<Live> {
        Vec::new()
    }
    /// The window of process `pid` takes the calls from now on.
    fn pick(&mut self, pid: u32) -> Result<Live, CallError> {
        Err(CallError::Refused { error: format!("no window of process {pid} to choose"), hint: None })
    }
}

/// The window `pick` names, found again at each call.
pub struct Window {
    pub app: App,
    pub pick: Pick,
}

impl Backend for Window {
    fn tools(&mut self) -> Result<Tools, CallError> {
        let t = Target::find(&self.app, &self.pick)?;
        Ok(Tools::from_description(&client::call(&self.app, &t, "tools", json!({}))?))
    }

    fn call(&mut self, cmd: &str, args: Value) -> Result<Value, CallError> {
        let t = Target::find(&self.app, &self.pick)?;
        client::call(&self.app, &t, cmd, args)
    }

    fn revision(&mut self) -> Option<u64> {
        let t = Target::find(&self.app, &self.pick).ok()?;
        client::call(&self.app, &t, "hello", json!({})).ok()?["revision"].as_u64()
    }

    /// Named by port (an in-app assistant's own window): nothing to choose. Else all of them, unless the one open is
    /// the one meant.
    fn choices(&mut self) -> Vec<Live> {
        if self.pick.port.is_some() {
            return Vec::new();
        }
        let w = live::list(&self.app);
        let clear = w.len() == 1 && self.pick.pid.is_none_or(|p| p == w[0].pid);
        if clear { Vec::new() } else { w }
    }

    fn pick(&mut self, pid: u32) -> Result<Live, CallError> {
        let w = live::list(&self.app);
        let Some(l) = w.iter().find(|l| l.pid == pid) else {
            let each: Vec<String> = w.iter().map(Live::told).collect();
            return Err(CallError::Refused { error: format!("no {} window of process {pid} lets agents in", self.app.name), hint: Some(format!("open: {}", each.join("; "))) });
        };
        self.pick = Pick { pid: Some(pid), ..Pick::default() };
        Ok(l.clone())
    }
}

/// A result as MCP content: its JSON as text (a text as itself), and a picture it carries (`png_base64`) as an image
/// the model sees.
pub fn content_of(mut v: Value) -> Value {
    let png = v.as_object_mut().and_then(|o| o.remove("png_base64"));
    let text = match &v {
        Value::String(s) => s.clone(),
        v => v.to_string(),
    };
    match png {
        Some(Value::String(data)) => json!([{"type": "image", "data": data, "mimeType": "image/png"}, {"type": "text", "text": text}]),
        _ => json!([{"type": "text", "text": text}]),
    }
}

/// A failed call as the model reads it: the error, and the fix on a line of its own when the window gave one.
pub fn refusal_text(e: &CallError) -> String {
    e.to_string()
}

/// The relay's session.
pub struct Relay<B: Backend> {
    app: App,
    instructions: String,
    pub backend: B,
    /// The app's own list, given while no window answers.
    offline: Tools,
    /// The list last given, whether it was the window's, and its revision.
    listed: Option<Tools>,
    from_window: bool,
    revision: Option<u64>,
    /// [`PICK`] is listed.
    choosing: bool,
}

impl<B: Backend> Relay<B> {
    pub fn new(app: &App, instructions: &str, backend: B, offline: Tools) -> Relay<B> {
        Relay { app: *app, instructions: instructions.to_string(), backend, offline, listed: None, from_window: false, revision: None, choosing: false }
    }

    /// The window's tools, else the relay's own. (The revision is asked first: a change between the two is seen at
    /// the next look.)
    fn refresh(&mut self) -> &Tools {
        let revision = self.backend.revision();
        let (tools, from_window) = match self.backend.tools() {
            Ok(t) => (t, true),
            Err(_) => (self.offline.clone(), false),
        };
        self.from_window = from_window;
        self.revision = revision.filter(|_| from_window);
        self.choosing = tools.get(PICK).is_none() && !self.backend.choices().is_empty();
        let tools = if self.choosing {
            let t = Tool::new(PICK, "{pid}: several windows are open; the calls after go to this process's. Name the one you started, not the user's.");
            tools.with(t.args(object(json!({"pid": {"type": "integer"}}), &["pid"])))
        } else {
            tools
        };
        self.listed.insert(tools)
    }

    /// What the client is shown of a list: each tool offered, as it is described.
    fn shown(t: Option<&Tools>) -> Vec<Value> {
        t.map(|t| t.iter().filter(|t| t.listed).map(Tool::describe).collect()).unwrap_or_default()
    }

    /// After a call: the list read again when the window's revision moved (or when no revision says, or no window
    /// had answered), and the client told when what it is shown changed.
    fn look_again(&mut self, after: &mut Vec<Value>) {
        if self.from_window && self.revision.is_some() && self.backend.revision() == self.revision {
            return;
        }
        let before = Self::shown(self.listed.as_ref());
        self.refresh();
        if (self.from_window || self.choosing) && Self::shown(self.listed.as_ref()) != before {
            after.push(json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}));
        }
    }

    /// One message: its answer (None for a notification), and notifications to send after it.
    pub fn handle(&mut self, m: &Value) -> (Option<Value>, Vec<Value>) {
        let Some(id) = m.get("id").filter(|i| !i.is_null()).cloned() else { return (None, Vec::new()) };
        let p = &m["params"];
        let mut after = Vec::new();
        let result = match m["method"].as_str().unwrap_or_default() {
            "initialize" => {
                let asked = p["protocolVersion"].as_str().unwrap_or_default();
                let version = PROTOCOLS.iter().find(|v| **v == asked).unwrap_or(&PROTOCOLS[0]);
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {"listChanged": true}},
                    "serverInfo": {"name": self.app.server, "title": self.app.name, "version": env!("CARGO_PKG_VERSION")},
                    "instructions": self.instructions,
                })
            }
            "ping" => json!({}),
            "tools/list" => {
                let tools = self.refresh();
                json!({"tools": tools.iter().filter(|t| t.listed).map(|t| json!({
                    "name": mcp_name(&t.name),
                    "title": t.name,
                    "description": format!("`{}` {}", t.name, t.description),
                    "inputSchema": t.schema,
                    "annotations": {"readOnlyHint": t.read_only},
                })).collect::<Vec<_>>()})
            }
            "resources/list" => json!({"resources": []}),
            "resources/templates/list" => json!({"resourceTemplates": []}),
            "prompts/list" => json!({"prompts": []}),
            "tools/call" => {
                let name = p["name"].as_str().unwrap_or_default();
                let args = if p["arguments"].is_object() { p["arguments"].clone() } else { json!({}) };
                if self.listed.as_ref().is_none_or(|l| l.get(name).is_none()) {
                    self.refresh();
                }
                let cmd = self.listed.as_ref().and_then(|l| l.get(name)).filter(|t| t.listed).map(|t| t.name.clone());
                match cmd {
                    None => json!({"content": [{"type": "text", "text": format!("unknown tool: {name} (tools/list has them)")}], "isError": true}),
                    Some(cmd) => {
                        let r = if self.choosing && cmd == PICK {
                            // (another window's list may have the same revision: read again whatever it says)
                            self.revision = None;
                            match args["pid"].as_u64().and_then(|p| u32::try_from(p).ok()) {
                                Some(pid) => self.backend.pick(pid).map(|l| json!({"window": l.public()})),
                                None => Err(CallError::Refused { error: format!("{}: pid is a process id", mcp_name(PICK)), hint: None }),
                            }
                        } else {
                            self.backend.call(&cmd, args)
                        };
                        // (the call may have changed the tools, a window may have opened since the list was given)
                        self.look_again(&mut after);
                        match r {
                            Ok(v) => json!({"content": content_of(v), "isError": false}),
                            Err(e) => json!({"content": [{"type": "text", "text": refusal_text(&e)}], "isError": true}),
                        }
                    }
                }
            }
            other => return (Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("unknown method: {other}")}})), after),
        };
        (Some(json!({"jsonrpc": "2.0", "id": id, "result": result})), after)
    }

    /// A line from the client: what to write back, a message a line. A batch (a list of messages, as JSON-RPC 2.0 and
    /// MCP's 2025-03-26 allow) is answered with the list of its answers; anything that is not a message gets an error
    /// (unanswered, the client would wait for ever).
    pub fn answer(&mut self, line: &str) -> Vec<Value> {
        let error = |code: i32, message: &str| json!({"jsonrpc": "2.0", "id": null, "error": {"code": code, "message": message}});
        let mut after = Vec::new();
        let mut one = |m: &Value| -> Option<Value> {
            if !m.is_object() {
                return Some(error(-32600, "invalid request: a message is an object"));
            }
            let (a, n) = self.handle(m);
            after.extend(n);
            a
        };
        let mut out = match serde_json::from_str::<Value>(line) {
            Ok(Value::Array(list)) if list.is_empty() => vec![error(-32600, "invalid request: an empty batch")],
            Ok(Value::Array(list)) => {
                let answers: Vec<Value> = list.iter().filter_map(&mut one).collect();
                if answers.is_empty() { Vec::new() } else { vec![Value::Array(answers)] }
            }
            Ok(m) => one(&m).into_iter().collect(),
            Err(_) => vec![error(-32700, "invalid JSON")],
        };
        out.extend(after);
        out
    }

    /// Messages from `input`, answers to `output`, until the input ends.
    pub fn serve(&mut self, input: impl BufRead, mut output: impl Write) -> std::io::Result<()> {
        for line in input.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            for a in self.answer(&line) {
                let mut text = a.to_string();
                text.push('\n');
                output.write_all(text.as_bytes())?;
            }
            output.flush()?;
        }
        Ok(())
    }
}

/// The relay on stdin and stdout, to the window `pick` names (with the environment's choice under it), `offline`
/// listed while none answers.
pub fn serve_stdio(app: &App, instructions: &str, pick: Pick, offline: Tools) -> std::io::Result<()> {
    let pick = Pick::from_env(app).or(pick);
    let mut relay = Relay::new(app, instructions, Window { app: *app, pick }, offline);
    relay.serve(std::io::stdin().lock(), std::io::stdout().lock())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{Tool, object};

    /// A window that answers `status` and refuses the rest, or none at all; with a revision when `rev` is set, and
    /// the times its tools were read.
    struct Fake {
        up: bool,
        tools: Tools,
        rev: Option<u64>,
        reads: usize,
    }

    fn fake(up: bool, tools: Tools) -> Fake {
        Fake { up, tools, rev: None, reads: 0 }
    }

    impl Backend for Fake {
        fn tools(&mut self) -> Result<Tools, CallError> {
            self.reads += 1;
            if self.up { Ok(self.tools.clone()) } else { Err(CallError::Unreachable("no window".into())) }
        }
        fn revision(&mut self) -> Option<u64> {
            self.rev.filter(|_| self.up)
        }
        fn call(&mut self, cmd: &str, args: Value) -> Result<Value, CallError> {
            match (self.up, cmd) {
                (false, _) => Err(CallError::Unreachable("no window: let agents in".into())),
                (true, "status") => Ok(json!({"busy": null, "args": args})),
                (true, "look") => Ok(json!({"png_base64": "iVBORw0KGgo=", "width": 4})),
                (true, "photos.add") => Err(CallError::Refused { error: "no path".into(), hint: Some("photos.add path=…".into()) }),
                (true, c) => Err(CallError::Refused { error: format!("refused {c}"), hint: None }),
            }
        }
    }

    fn tools() -> Tools {
        Tools::new().with(Tool::new("status", "what runs").read_only()).with(Tool::new("photos.add", "{path}").args(object(json!({"path": {"type": "string"}}), &["path"]))).with(Tool::new("look", "")).with(Tool::new("quit", "").unlisted())
    }

    #[test]
    fn tools_are_listed_called_and_pictures_shown() {
        let app = crate::testing::app("GEAR_DOOR_T_MCP");
        let mut r = Relay::new(&app, "use them", fake(true, tools()), Tools::new());
        let (init, _) = r.handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}));
        let init = init.unwrap();
        assert_eq!((init["result"]["protocolVersion"].as_str(), init["result"]["serverInfo"]["name"].as_str()), (Some("2025-06-18"), Some("gear-test")));
        assert_eq!(init["result"]["instructions"], "use them");
        // An unknown version: the latest.
        let (init, _) = r.handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2099-01-01"}}));
        assert_eq!(init.unwrap()["result"]["protocolVersion"], PROTOCOLS[0]);
        assert!(r.handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).0.is_none());
        let list = r.handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).0.unwrap();
        let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["status", "photos_add", "look"]);
        assert_eq!(list["result"]["tools"][0]["annotations"]["readOnlyHint"], true);
        assert_eq!(list["result"]["tools"][1]["inputSchema"]["required"], json!(["path"]));
        let call = |r: &mut Relay<Fake>, name: &str, args: Value| r.handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": name, "arguments": args}})).0.unwrap()["result"].clone();
        let a = call(&mut r, "status", json!({"x": 1}));
        assert_eq!(a["isError"], false);
        assert_eq!(serde_json::from_str::<Value>(a["content"][0]["text"].as_str().unwrap()).unwrap(), json!({"busy": null, "args": {"x": 1}}));
        let a = call(&mut r, "photos_add", json!({}));
        assert_eq!((a["isError"].as_bool(), a["content"][0]["text"].as_str()), (Some(true), Some("no path\nhint: photos.add path=…")));
        let a = call(&mut r, "status_x", json!({}));
        assert_eq!(a["content"][0]["text"], "unknown tool: status_x (tools/list has them)");
        let a = call(&mut r, "look", json!({}));
        assert_eq!(a["content"][0], json!({"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"}));
        assert!(!a["content"][1]["text"].as_str().unwrap().contains("iVBOR"));
        // An unlisted tool is not a tool; nor is a name nobody has.
        assert_eq!(call(&mut r, "quit", json!({}))["isError"], true);
        assert_eq!(call(&mut r, "nope", json!({}))["isError"], true);
        assert_eq!(r.handle(&json!({"jsonrpc": "2.0", "id": 5, "method": "nope"})).0.unwrap()["error"]["code"], -32601);
    }

    /// Without a window: the relay's own list, and calls that say how to let agents in. The window opens: its call
    /// goes through, and the client is told the list changed.
    #[test]
    fn a_window_that_opens_later_is_found() {
        let app = crate::testing::app("GEAR_DOOR_T_MCP2");
        let offline = Tools::new().with(Tool::new("status", "what runs"));
        let mut r = Relay::new(&app, "", fake(false, tools()), offline);
        let list = r.handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).0.unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 1);
        let (a, after) = r.handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "status"}}));
        assert_eq!(a.unwrap()["result"]["content"][0]["text"], "no window: let agents in");
        assert!(after.is_empty());
        r.backend.up = true;
        let (a, after) = r.handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "status"}}));
        assert_eq!(a.unwrap()["result"]["isError"], false);
        assert_eq!(after, [json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})]);
    }

    /// A batch is answered with the list of its answers (its notifications without one), and a line that is not a
    /// message with an error.
    #[test]
    fn batches_and_strays_are_answered() {
        let app = crate::testing::app("GEAR_DOOR_T_MCP3");
        let mut r = Relay::new(&app, "", fake(true, tools()), Tools::new());
        let line = r#"[{"jsonrpc": "2.0", "id": 1, "method": "ping"}, {"jsonrpc": "2.0", "method": "notifications/initialized"}, {"jsonrpc": "2.0", "id": "b", "method": "tools/call", "params": {"name": "status"}}, 7]"#;
        let out = r.answer(line);
        assert_eq!(out.len(), 1);
        let list = out[0].as_array().unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!((&list[0]["id"], &list[0]["result"]), (&json!(1), &json!({})));
        assert_eq!((&list[1]["id"], &list[1]["result"]["isError"]), (&json!("b"), &json!(false)));
        assert_eq!(list[2]["error"]["code"], -32600);
        assert!(r.answer(r#"[{"jsonrpc": "2.0", "method": "notifications/initialized"}]"#).is_empty());
        for stray in ["[]", "5", r#""ping""#] {
            assert_eq!(r.answer(stray)[0]["error"]["code"], -32600, "{stray}");
        }
        assert_eq!(r.answer("{oops")[0]["error"]["code"], -32700);
        assert_eq!(r.answer(r#"{"jsonrpc": "2.0", "id": 9, "method": "ping"}"#), [json!({"jsonrpc": "2.0", "id": 9, "result": {}})]);
    }

    /// With a revision, the list is read again only when it moves; then the client is told if what it is shown
    /// changed (a tool added), and not when only an unlisted tool came.
    #[test]
    fn the_list_is_read_again_when_its_revision_moves() {
        let app = crate::testing::app("GEAR_DOOR_T_MCP4");
        let mut r = Relay::new(&app, "", Fake { rev: Some(1), ..fake(true, tools()) }, Tools::new());
        let list_changed = json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"});
        let call = |r: &mut Relay<Fake>| r.handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "status"}})).1;
        r.handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}));
        assert_eq!(r.backend.reads, 1);
        assert!(call(&mut r).is_empty());
        assert_eq!(r.backend.reads, 1, "the revision did not move: the list is not read again");
        r.backend.tools.add(Tool::new("hidden", "").unlisted());
        r.backend.rev = Some(2);
        assert!(call(&mut r).is_empty(), "only an unlisted tool came");
        assert_eq!(r.backend.reads, 2);
        r.backend.tools.add(Tool::new("tool.twice", "saved"));
        r.backend.rev = Some(3);
        assert_eq!(call(&mut r), [list_changed]);
        assert!(call(&mut r).is_empty());
        assert_eq!(r.backend.reads, 3);
    }
}
