//! The door's server: a window's tools on 127.0.0.1.
//!
//! The app gives its [`Tools`] (each a name, a description, a JSON schema of its arguments and how it is answered)
//! and opens a [`Door`]. A tool with a [`Tool::direct`] handler is answered on its connection's thread; any other is
//! handed to the app as a [`Call`] through the door's channel ([`Door::calls`]), for its UI thread to run between two
//! frames (an egui app polls it each frame; [`Config::wake`] asks for the frame). The app answers through the call's
//! [`Reply`], at once or later (a capture answered once the frame is drawn): the caller waits on its connection, not
//! on the app. The door answers `tools`, `hello` and `busy` itself, unknown tools with the nearest name, and arguments
//! given as text where the schema wants a number, a boolean, a list or an object are read as what they say.
//!
//! A refusal may carry its fix ([`Refusal`]: "did you mean curve.line?", "run doc.save first"), sent as the answer's
//! `hint` beside its `error` ([`Call::refuse`], [`Call::answer_hinted`], [`Tool::direct_hinted`]). The tools may
//! change while the door is open ([`Door::set_tools`]): each change moves the revision `hello` and `tools` give, so a
//! client (the MCP relay) knows to read them again. `busy` says which call the app has not answered yet, and since
//! when, without waiting for the app's thread.
//!
//! Hardening: 127.0.0.1 only; the token is compared in constant time; at most [`Limits::connections`] connections
//! are served at once (one more is told "busy" and closed); the first line must arrive whole within
//! [`Limits::read_deadline`] of connecting and carry the token, any later line within that time of its first byte,
//! and a connection that says nothing for [`Limits::idle`] is closed; a line is at most [`Limits::max_line`] bytes.
//! A slow or silent client cannot hold a thread. A dropped `Door` stops listening and removes its live entry.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::client::CallError;
use crate::live::Live;
use crate::{App, mcp_name, same_token};

/// Where a call's answer goes: its result, or why not. Kept and sent later is fine. (A refusal's hint goes with the
/// call, [`Call::refuse`]: a reply kept alone sends the error only.)
pub type Reply = mpsc::Sender<Result<Value, String>>;

/// Asks the app's thread for a frame (it sleeps between events) when a call has arrived.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

type Handler = Arc<dyn Fn(&Value) -> Result<Value, Refusal> + Send + Sync>;

/// Why a call was refused, as the app says it: the error, and the fix when it knows one ("did you mean curve.line?",
/// "run doc.save first"). On the wire, the answer's `error` and `hint`; a client reads it back as
/// [`CallError::Refused`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub error: String,
    pub hint: Option<String>,
}

impl Refusal {
    pub fn new(error: impl Into<String>) -> Refusal {
        Refusal { error: error.into(), hint: None }
    }

    /// With its fix.
    pub fn with_hint(mut self, hint: impl Into<String>) -> Refusal {
        self.hint = Some(hint.into());
        self
    }

    /// As the door sends it: `{"ok": false, "error": …, "hint": …}`.
    pub fn to_answer(&self) -> Value {
        failure(self.error.clone(), self.hint.as_deref())
    }
}

impl From<String> for Refusal {
    fn from(error: String) -> Refusal {
        Refusal::new(error)
    }
}

impl From<&str> for Refusal {
    fn from(error: &str) -> Refusal {
        Refusal::new(error)
    }
}

/// A call refused further on (a relay's backend, a window asked in turn) keeps its hint; any other failure is the
/// error.
impl From<CallError> for Refusal {
    fn from(e: CallError) -> Refusal {
        match e {
            CallError::Refused { error, hint } => Refusal { error, hint },
            e => Refusal::new(e.to_string()),
        }
    }
}

impl From<Refusal> for CallError {
    fn from(r: Refusal) -> CallError {
        CallError::Refused { error: r.error, hint: r.hint }
    }
}

/// The error, then `hint: …` on a line of its own, as [`CallError`] shows a refusal.
impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.hint {
            Some(h) => write!(f, "{}\nhint: {h}", self.error),
            None => f.write_str(&self.error),
        }
    }
}

impl std::error::Error for Refusal {}

/// A call for the app's thread: the tool (its dotted name, even when called by its MCP name), its arguments (an
/// object, read as the tool's schema says) and where its answer goes.
pub struct Call {
    pub cmd: String,
    pub args: Value,
    pub reply: Reply,
    /// A refusal's hint, set before its error is sent on `reply` (the caller reads it once the error has come).
    hint: Arc<Mutex<Option<String>>>,
}

impl Call {
    /// A call made by the app itself (one it hands to its own thread), and where its answer comes.
    pub fn new(cmd: impl Into<String>, args: Value) -> (Call, Pending) {
        let (reply, rx) = mpsc::channel();
        let hint = Arc::new(Mutex::new(None));
        (Call { cmd: cmd.into(), args, reply, hint: hint.clone() }, Pending { rx, hint })
    }

    /// Answers it (a caller gone meanwhile is no error).
    pub fn answer(&self, r: Result<Value, String>) {
        let _ = self.reply.send(r);
    }

    /// Answers it, a refusal with its hint.
    pub fn answer_hinted(&self, r: Result<Value, Refusal>) {
        match r {
            Ok(v) => self.answer(Ok(v)),
            Err(Refusal { error, hint }) => {
                *self.hint.lock().unwrap_or_else(|p| p.into_inner()) = hint;
                self.answer(Err(error));
            }
        }
    }

    /// Refuses it, with the fix when there is one: `refuse("no curve `c3`", Some("list shows the curves"))`.
    pub fn refuse(&self, error: impl Into<String>, hint: Option<&str>) {
        self.answer_hinted(Err(Refusal { error: error.into(), hint: hint.map(str::to_string) }));
    }
}

/// Where a [`Call`]'s answer comes.
pub struct Pending {
    rx: mpsc::Receiver<Result<Value, String>>,
    hint: Arc<Mutex<Option<String>>>,
}

impl Pending {
    /// The answer, waiting up to `timeout` for it: a refusal with its hint.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Result<Value, Refusal>, mpsc::RecvTimeoutError> {
        let r = self.rx.recv_timeout(timeout)?;
        Ok(r.map_err(|error| Refusal { error, hint: self.hint.lock().unwrap_or_else(|p| p.into_inner()).take() }))
    }
}

/// The schema of an object's arguments: `props` (each a JSON schema) and those required. Others are let through: the
/// app checks them and says what is wrong.
pub fn object(props: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": props, "required": required, "additionalProperties": true})
}

/// One tool of the app's.
#[derive(Clone)]
pub struct Tool {
    /// Dotted (`stage.run`): its MCP name has `_` for each dot.
    pub name: String,
    pub description: String,
    /// The JSON schema of its arguments (an object).
    pub schema: Value,
    /// It changes nothing (MCP's readOnlyHint).
    pub read_only: bool,
    /// Offered to agents as an MCP tool (the door takes it either way).
    pub listed: bool,
    handler: Option<Handler>,
}

impl Tool {
    /// A tool answered by the app's thread, taking any object.
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Tool {
        Tool { name: name.into(), description: description.into(), schema: object(json!({}), &[]), read_only: false, listed: true, handler: None }
    }

    /// Its arguments' schema (see [`object`]).
    pub fn args(mut self, schema: Value) -> Tool {
        self.schema = schema;
        self
    }

    pub fn read_only(mut self) -> Tool {
        self.read_only = true;
        self
    }

    /// Not offered as an MCP tool (a list of commands, closing the window).
    pub fn unlisted(mut self) -> Tool {
        self.listed = false;
        self
    }

    /// Answered on the connection's thread by `f`: for what needs none of the app's state.
    pub fn direct(self, f: impl Fn(&Value) -> Result<Value, String> + Send + Sync + 'static) -> Tool {
        self.direct_hinted(move |a| f(a).map_err(Refusal::from))
    }

    /// As [`Tool::direct`], a refusal with its hint.
    pub fn direct_hinted(mut self, f: impl Fn(&Value) -> Result<Value, Refusal> + Send + Sync + 'static) -> Tool {
        self.handler = Some(Arc::new(f));
        self
    }

    pub fn is_direct(&self) -> bool {
        self.handler.is_some()
    }

    /// Its MCP name.
    pub fn tool_name(&self) -> String {
        mcp_name(&self.name)
    }

    /// As `tools` lists it.
    pub fn describe(&self) -> Value {
        json!({"name": self.name, "tool": self.tool_name(), "description": self.description, "schema": self.schema, "read_only": self.read_only, "listed": self.listed})
    }

    /// One entry of a `tools` listing back (a relay's copy: no handler).
    pub fn from_description(v: &Value) -> Option<Tool> {
        let name = v["name"].as_str()?.to_string();
        let schema = if v["schema"].is_object() { v["schema"].clone() } else { object(json!({}), &[]) };
        Some(Tool { name, description: v["description"].as_str().unwrap_or_default().to_string(), schema, read_only: v["read_only"] == true, listed: v["listed"] != false, handler: None })
    }
}

impl std::fmt::Debug for Tool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tool").field("name", &self.name).field("read_only", &self.read_only).field("listed", &self.listed).field("direct", &self.is_direct()).finish()
    }
}

/// The names the door answers itself.
pub const BUILT_IN: [&str; 3] = ["tools", "hello", "busy"];

/// An app's tools.
#[derive(Clone, Default, Debug)]
pub struct Tools {
    list: Vec<Tool>,
}

impl Tools {
    pub fn new() -> Tools {
        Tools::default()
    }

    /// One more. Two tools of one name (or one MCP name), or one named as the door's own, is the app's mistake: it
    /// panics, so the app's first test says so.
    pub fn add(&mut self, t: Tool) -> &mut Tools {
        assert!(!BUILT_IN.contains(&t.name.as_str()), "gear-door: `{}` is the door's own", t.name);
        assert!(!self.list.iter().any(|o| o.name == t.name || o.tool_name() == t.tool_name()), "gear-door: two tools named `{}`", t.name);
        self.list.push(t);
        self
    }

    pub fn with(mut self, t: Tool) -> Tools {
        self.add(t);
        self
    }

    /// The tool of that name, dotted or as an MCP tool.
    pub fn get(&self, name: &str) -> Option<&Tool> {
        self.list.iter().find(|t| t.name == name).or_else(|| self.list.iter().find(|t| t.tool_name() == name))
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Tool> {
        self.list.iter()
    }

    pub fn len(&self) -> usize {
        self.list.len()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// What `tools` answers.
    pub fn describe(&self) -> Value {
        json!({"tools": self.list.iter().map(Tool::describe).collect::<Vec<_>>()})
    }

    /// A `tools` answer read back.
    pub fn from_description(v: &Value) -> Tools {
        Tools { list: v["tools"].as_array().into_iter().flatten().filter_map(Tool::from_description).collect() }
    }

    /// The name nearest `name` (a typo, a dot for an underscore), if one is near.
    pub fn suggest(&self, name: &str) -> Option<&str> {
        let (best, d) = self.list.iter().map(|t| (t.name.as_str(), distance(name, &t.name).min(distance(name, &t.tool_name())))).min_by_key(|x| x.1)?;
        (d <= (name.chars().count() / 3).max(2)).then_some(best)
    }

    /// The arguments with what was sent as text read as what the tool's schema says: `"yaw": "30"` a number,
    /// `"cameras": "true"` a boolean, `"steps": "[{...}]"` a list, `"at": "{...}"` an object (a model told "any
    /// object" sends numbers and lists as text). Others are left for the app to refuse.
    pub fn coerce(&self, name: &str, args: &Value) -> Value {
        let Some(props) = self.get(name).and_then(|t| t.schema.get("properties")).and_then(Value::as_object) else { return args.clone() };
        let mut a = args.clone();
        if let Some(o) = a.as_object_mut() {
            for (k, v) in o.iter_mut() {
                let ty = props.get(k).and_then(|p| p.get("type")).and_then(Value::as_str).unwrap_or_default();
                let Some(s) = v.as_str().map(str::trim) else { continue };
                let read = match ty {
                    "number" => s.parse::<f64>().ok().filter(|x| x.is_finite()).map(Value::from),
                    "integer" => s.parse::<i64>().ok().map(Value::from),
                    "boolean" => match s.to_ascii_lowercase().as_str() {
                        "true" | "1" | "yes" | "on" => Some(Value::Bool(true)),
                        "false" | "0" | "no" | "off" => Some(Value::Bool(false)),
                        _ => None,
                    },
                    "array" => serde_json::from_str::<Value>(s).ok().filter(Value::is_array),
                    "object" => serde_json::from_str::<Value>(s).ok().filter(Value::is_object),
                    _ => None,
                };
                if let Some(r) = read {
                    *v = r;
                }
            }
        }
        a
    }
}

/// Edit distance (insertions, deletions, substitutions), for suggestions.
fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut prev = row[0];
        row[0] = i;
        for j in 1..=b.len() {
            let cur = row[j];
            row[j] = (prev + usize::from(a[i - 1] != b[j - 1])).min(row[j] + 1).min(row[j - 1] + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

/// What a door accepts.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Connections served at once; one more is told "busy" and closed.
    pub connections: usize,
    /// The first line must arrive whole within this time of connecting, any other within this time of its first byte
    /// (not per read: a byte every few seconds does not keep a connection).
    pub read_deadline: Duration,
    /// A connection that sends nothing for this long is closed (silently: the client reconnects).
    pub idle: Duration,
    /// The longest line, in bytes.
    pub max_line: usize,
    /// How long a call waits for the app's answer (long jobs answer at once and go on).
    pub answer_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { connections: 32, read_deadline: Duration::from_secs(30), idle: Duration::from_secs(600), max_line: 64 << 20, answer_timeout: Duration::from_secs(900) }
    }
}

/// How a door opens.
#[derive(Clone)]
pub struct Config {
    /// 0: a free port.
    pub port: u16,
    /// None: a new random one (32 bytes).
    pub token: Option<String>,
    /// Write a live entry, so clients find the window (a door private to one client, the assistant's own, writes none).
    pub live: bool,
    /// What the window holds (its project), shown in the entry; [`Door::set_label`] changes it.
    pub label: String,
    pub limits: Limits,
    /// Called when a call is handed to the app.
    pub wake: Option<Wake>,
}

impl Default for Config {
    fn default() -> Config {
        Config { port: 0, token: None, live: true, label: String::new(), limits: Limits::default(), wake: None }
    }
}

/// What the connections share.
struct Shared {
    app: App,
    port: u16,
    token: String,
    /// The tools and their revision, changed together.
    tools: RwLock<(Arc<Tools>, u64)>,
    tx: mpsc::Sender<Call>,
    wake: Option<Wake>,
    limits: Limits,
    label: Mutex<String>,
    /// The calls handed to the app and not answered yet, the oldest first: a number of their own, the tool, since when.
    flight: Mutex<Vec<(u64, String, Instant)>>,
    next_call: AtomicU64,
}

impl Shared {
    fn tools(&self) -> (Arc<Tools>, u64) {
        let g = self.tools.read().unwrap_or_else(|p| p.into_inner());
        (g.0.clone(), g.1)
    }

    fn flight(&self) -> std::sync::MutexGuard<'_, Vec<(u64, String, Instant)>> {
        self.flight.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// What `busy` answers: the oldest call not answered yet (the one the app is most likely running), how long ago
    /// it was handed over, and how many more wait.
    fn busy(&self) -> Value {
        let f = self.flight();
        match f.first() {
            Some((_, cmd, since)) => json!({"busy": cmd, "since_ms": since.elapsed().as_millis() as u64, "waiting": f.len() - 1}),
            None => json!({"busy": null, "since_ms": null, "waiting": 0}),
        }
    }
}

/// A call handed to the app, until its answer came (or the wait ended).
struct InFlight<'a>(&'a Shared, u64);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.flight().retain(|c| c.0 != self.1);
    }
}

/// An open door. Dropped, it stops listening (callers then find nobody there) and removes its live entry.
pub struct Door {
    shared: Arc<Shared>,
    calls: mpsc::Receiver<Call>,
    closed: Arc<AtomicBool>,
    listening: Option<std::thread::JoinHandle<()>>,
    live: Option<(PathBuf, Live)>,
}

impl Door {
    /// Listens on 127.0.0.1 (the port asked, else a free one) and, when asked, writes the live entry.
    pub fn open(app: &App, tools: Tools, config: Config) -> std::io::Result<Door> {
        let listener = TcpListener::bind(("127.0.0.1", config.port))?;
        let port = listener.local_addr()?.port();
        let token = config.token.unwrap_or_else(crate::new_token);
        let (tx, calls) = mpsc::channel();
        let shared = Arc::new(Shared {
            app: *app,
            port,
            token,
            tools: RwLock::new((Arc::new(tools), 1)),
            tx,
            wake: config.wake,
            limits: config.limits,
            label: Mutex::new(config.label.clone()),
            flight: Mutex::new(Vec::new()),
            next_call: AtomicU64::new(1),
        });
        let closed = Arc::new(AtomicBool::new(false));
        let listening = {
            let (shared, closed) = (shared.clone(), closed.clone());
            let active = Arc::new(AtomicUsize::new(0));
            std::thread::Builder::new().name(format!("{}-door", app.server)).spawn(move || {
                for s in listener.incoming() {
                    if closed.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(s) = s else { continue };
                    // (one more than allowed: told so at once, and closed)
                    if active.fetch_add(1, Ordering::SeqCst) >= shared.limits.connections {
                        active.fetch_sub(1, Ordering::SeqCst);
                        let _ = s.set_write_timeout(Some(Duration::from_secs(1)));
                        let busy = failure(format!("{} is busy: {} connections are served already", shared.app.name, shared.limits.connections), Some("try again in a moment"));
                        let _ = send_line(&s, &busy);
                        continue;
                    }
                    let (shared, slot) = (shared.clone(), Slot(active.clone()));
                    let spawned = std::thread::Builder::new().name(format!("{}-door-conn", shared.app.server)).spawn(move || {
                        let _slot = slot;
                        serve(s, &shared);
                    });
                    drop(spawned);
                }
            })?
        };
        let mut door = Door { shared, calls, closed, listening: Some(listening), live: None };
        if config.live {
            let entry = Live::new(app, port, &door.shared.token, &config.label);
            let path = entry.write_in(&crate::live::dir(app))?;
            door.live = Some((path, entry));
        }
        Ok(door)
    }

    pub fn port(&self) -> u16 {
        self.shared.port
    }

    pub fn token(&self) -> &str {
        &self.shared.token
    }

    /// The tools now (a later [`Door::set_tools`] does not change this copy).
    pub fn tools(&self) -> Arc<Tools> {
        self.shared.tools().0
    }

    /// The tools from now on, for calls that arrive after (a tool the user saved, a plugin loaded): connections stay
    /// open, and the revision `hello` and `tools` give moves, so a client reads the list again. The new revision.
    pub fn set_tools(&self, tools: Tools) -> u64 {
        let mut g = self.shared.tools.write().unwrap_or_else(|p| p.into_inner());
        *g = (Arc::new(tools), g.1 + 1);
        g.1
    }

    /// The tools' revision: 1 when the door opened, one more at each [`Door::set_tools`].
    pub fn revision(&self) -> u64 {
        self.shared.tools().1
    }

    /// The oldest call handed to the app and not answered yet, how long ago, and how many more wait (as `busy` says).
    pub fn busy(&self) -> Option<(String, Duration, usize)> {
        let f = self.shared.flight();
        f.first().map(|(_, cmd, since)| (cmd.clone(), since.elapsed(), f.len() - 1))
    }

    /// The live entry's file, when the door wrote one.
    pub fn live_path(&self) -> Option<&std::path::Path> {
        self.live.as_ref().map(|(p, _)| p.as_path())
    }

    /// The calls waiting (never blocks).
    pub fn calls(&self) -> mpsc::TryIter<'_, Call> {
        self.calls.try_iter()
    }

    /// The next call, waiting up to `timeout` for one.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<Call> {
        self.calls.recv_timeout(timeout).ok()
    }

    /// What the window holds now (its project): `hello` says it, and the live entry is written again with it.
    pub fn set_label(&mut self, label: &str) {
        *self.shared.label.lock().unwrap_or_else(|p| p.into_inner()) = label.to_string();
        if let Some((path, entry)) = &mut self.live
            && entry.label != label
        {
            entry.label = label.to_string();
            if let Some(dir) = path.parent() {
                let _ = entry.write_in(dir);
            }
        }
    }
}

impl Drop for Door {
    fn drop(&mut self) {
        // (the listener waits on its next connection: one wakes it, and it sees it must stop; joined then, so the port
        // is closed once dropped, never waited on if it was not woken)
        self.closed.store(true, Ordering::SeqCst);
        let woken = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], self.shared.port)), Duration::from_secs(1));
        if let (Ok(_), Some(t)) = (woken, self.listening.take()) {
            let _ = t.join();
        }
        if let Some((path, _)) = self.live.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// A connection's place among those served; given back when its thread ends, however it ends.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `{"ok": true, "result": …}`.
pub fn success(result: Value) -> Value {
    json!({"ok": true, "result": result})
}

/// `{"ok": false, "error": …, "hint": …}` (no hint when there is none).
pub fn failure(error: impl Into<String>, hint: Option<&str>) -> Value {
    let mut v = json!({"ok": false, "error": error.into()});
    if let Some(h) = hint {
        v["hint"] = json!(h);
    }
    v
}

/// One JSON line in one write: written piece by piece (a number, a comma, a quote), a 7 MB answer went out as many
/// packets and took 20 s where the work took 0.4.
pub(crate) fn send_line(out: &TcpStream, v: &Value) -> std::io::Result<()> {
    let mut out = out;
    let mut text = v.to_string();
    text.push('\n');
    out.write_all(text.as_bytes())?;
    out.flush()
}

/// A connection's lines, read against the deadlines.
struct Lines<'a> {
    s: &'a TcpStream,
    buf: Vec<u8>,
    limits: Limits,
}

impl Lines<'_> {
    /// The next line: its first byte by `first_by`, the whole of it within the read deadline of its first byte and by
    /// `whole_by` when given. None: the client closed, or said nothing by `first_by` and `quiet` (closed silently).
    fn next(&mut self, first_by: Instant, whole_by: Option<Instant>, quiet: bool) -> Result<Option<String>, String> {
        let deadline = self.limits.read_deadline;
        let late = || format!("call not received whole within {} s: closing", deadline.as_secs_f64());
        let mut line_by = (!self.buf.is_empty()).then(|| Instant::now() + deadline);
        let mut chunk = [0u8; 16 << 10];
        loop {
            if let Some(k) = self.buf.iter().position(|b| *b == b'\n') {
                if k > self.limits.max_line {
                    return Err(too_long(self.limits.max_line));
                }
                let line: Vec<u8> = self.buf.drain(..=k).collect();
                return String::from_utf8(line[..k].to_vec()).map(Some).map_err(|_| "a line that is not UTF-8: closing".to_string());
            }
            if self.buf.len() > self.limits.max_line {
                return Err(too_long(self.limits.max_line));
            }
            let until = match (line_by, whole_by) {
                (Some(l), Some(w)) => l.min(w),
                (Some(l), None) => l,
                (None, _) => first_by,
            };
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return if line_by.is_none() && quiet { Ok(None) } else { Err(late()) };
            }
            let _ = self.s.set_read_timeout(Some(left.max(Duration::from_millis(1))));
            let mut r: &TcpStream = self.s;
            match r.read(&mut chunk) {
                Ok(0) if self.buf.is_empty() => return Ok(None),
                // (the last line without its newline)
                Ok(0) => {
                    let line = std::mem::take(&mut self.buf);
                    return String::from_utf8(line).map(Some).map_err(|_| "a line that is not UTF-8: closing".to_string());
                }
                Ok(n) => {
                    line_by.get_or_insert_with(|| Instant::now() + deadline);
                    self.buf.extend_from_slice(&chunk[..n]);
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted) => {}
                Err(e) => return Err(e.to_string()),
            }
        }
    }
}

fn too_long(max: usize) -> String {
    format!("a line longer than {} bytes: closing", max)
}

/// A request read from a line.
struct Request {
    id: Option<Value>,
    cmd: String,
    args: Value,
}

/// A line's request, or the refusal to send (and whether to close after it).
fn parse(line: &str, token: &str, app: &App) -> Result<Request, (Value, bool)> {
    let not_cmd = || (failure("not a command: closing", Some("one JSON object a line: {\"cmd\": \"tools\", \"args\": {}, \"token\": \"…\"}")), true);
    let v: Value = serde_json::from_str(line.trim()).map_err(|_| not_cmd())?;
    let o = v.as_object().ok_or_else(not_cmd)?;
    let cmd = ["cmd", "tool", "command"].iter().find_map(|k| o.get(*k).and_then(Value::as_str)).ok_or_else(not_cmd)?.to_string();
    let id = o.get("id").filter(|i| !i.is_null()).cloned();
    let with_id = |mut r: Value| {
        if let Some(i) = &id {
            r["id"] = i.clone();
        }
        r
    };
    if !same_token(o.get("token").and_then(Value::as_str).unwrap_or_default(), token) {
        let hint = format!("read the port and token from the window's live entry in {}", crate::live::dir(app).display());
        return Err((with_id(failure("wrong or missing token: closing", Some(&hint))), true));
    }
    let args = match o.get("args") {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(a) if a.is_object() => a.clone(),
        Some(_) => return Err((with_id(failure("args is an object: {\"key\": value, …}", None)), false)),
    };
    Ok(Request { id, cmd, args })
}

fn serve(s: TcpStream, sh: &Shared) {
    let _ = s.set_nodelay(true);
    // (a client that does not read its answers does not hold the thread either)
    let _ = s.set_write_timeout(Some(sh.limits.read_deadline.max(Duration::from_secs(5))));
    let opened = Instant::now();
    let mut lines = Lines { s: &s, buf: Vec::new(), limits: sh.limits };
    let mut trusted = false;
    loop {
        // (before the token: the first line whole within the deadline of connecting; after: as long as it is not idle)
        let next = if trusted { lines.next(Instant::now() + sh.limits.idle, None, true) } else {
            let by = opened + sh.limits.read_deadline;
            lines.next(by, Some(by), false)
        };
        let line = match next {
            Ok(Some(l)) => l,
            Ok(None) => return,
            Err(e) => {
                let _ = send_line(&s, &failure(e, None));
                return;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let req = match parse(&line, &sh.token, &sh.app) {
            Ok(r) => r,
            Err((refusal, close)) => {
                if send_line(&s, &refusal).is_err() || close {
                    return;
                }
                continue;
            }
        };
        trusted = true;
        let mut answer = answer(sh, &req.cmd, req.args);
        if let Some(id) = req.id {
            answer["id"] = id;
        }
        if send_line(&s, &answer).is_err() {
            return;
        }
    }
}

/// A request's answer line.
fn answer(sh: &Shared, cmd: &str, args: Value) -> Value {
    let (tools, revision) = sh.tools();
    match cmd {
        "tools" => {
            let mut list = tools.describe();
            list["revision"] = json!(revision);
            return success(list);
        }
        "hello" => {
            let label = sh.label.lock().unwrap_or_else(|p| p.into_inner()).clone();
            return success(json!({"app": sh.app.name, "server": sh.app.server, "pid": std::process::id(), "port": sh.port, "label": label, "tools": tools.len(), "revision": revision, "door": env!("CARGO_PKG_VERSION")}));
        }
        "busy" => return success(sh.busy()),
        _ => {}
    }
    let Some(tool) = tools.get(cmd) else {
        let hint = match tools.suggest(cmd) {
            Some(s) => format!("did you mean {s}? (`tools` lists them)"),
            None => "`tools` lists them".to_string(),
        };
        return failure(format!("no tool `{cmd}`"), Some(&hint));
    };
    let args = tools.coerce(&tool.name, &args);
    if let Some(h) = &tool.handler {
        return match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h(&args))) {
            Ok(Ok(v)) => success(v),
            Ok(Err(r)) => r.to_answer(),
            Err(_) => failure(format!("{} failed inside", tool.name), None),
        };
    }
    let (call, pending) = Call::new(tool.name.clone(), args);
    let id = sh.next_call.fetch_add(1, Ordering::SeqCst);
    sh.flight().push((id, tool.name.clone(), Instant::now()));
    let _in_flight = InFlight(sh, id);
    if sh.tx.send(call).is_err() {
        return failure(format!("{} is closing", sh.app.name), None);
    }
    if let Some(w) = &sh.wake {
        w();
    }
    match pending.recv_timeout(sh.limits.answer_timeout) {
        Ok(Ok(v)) => success(v),
        Ok(Err(r)) => r.to_answer(),
        Err(mpsc::RecvTimeoutError::Timeout) => failure(format!("{} did not answer within {} s", sh.app.name, sh.limits.answer_timeout.as_secs_f64()), Some("long jobs answer at once and go on: ask how they go (status)")),
        Err(mpsc::RecvTimeoutError::Disconnected) => failure(format!("{} let the call go without an answer", sh.app.name), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_parse_and_anything_else_is_refused() {
        let app = crate::testing::app("GEAR_DOOR_T_PARSE");
        let r = parse(r#"{"cmd": "x", "args": {"a": 1}, "token": "t", "id": 7}"#, "t", &app).ok().unwrap();
        assert_eq!((r.id, r.cmd.as_str(), r.args), (Some(json!(7)), "x", json!({"a": 1})));
        let r = parse(r#"{"tool": "y", "token": "t"}"#, "t", &app).ok().unwrap();
        assert_eq!((r.id, r.cmd.as_str(), r.args), (None, "y", json!({})));
        // A browser's POST: its request line, its headers. No command, no token, the wrong one: refused and closed.
        for line in ["POST / HTTP/1.1", "Content-Type: text/plain", r#"{"args": {}}"#, "[1, 2]", r#"{"cmd": "status"}"#, r#"{"cmd": "status", "token": "nope"}"#] {
            let (refusal, close) = parse(line, "t", &app).err().unwrap();
            assert!(close && refusal["ok"] == false, "{line}");
        }
        // Arguments that are not an object: refused, the connection kept.
        let (refusal, close) = parse(r#"{"cmd": "x", "args": [1], "token": "t", "id": "a"}"#, "t", &app).err().unwrap();
        assert!(!close);
        assert_eq!(refusal["id"], "a");
    }

    #[test]
    fn tools_are_found_by_either_name_suggested_and_coerced() {
        let tools = Tools::new()
            .with(Tool::new("view.camera_set", "").args(object(json!({"yaw": {"type": "number"}, "target": {"type": "array"}, "on": {"type": "boolean"}, "n": {"type": "integer"}, "at": {"type": "object"}}), &[])))
            .with(Tool::new("photos.add", "").args(object(json!({"path": {"type": "string"}}), &["path"])))
            .with(Tool::new("status", "").read_only());
        assert_eq!(tools.get("view_camera_set").unwrap().name, "view.camera_set");
        assert_eq!(tools.get("status").unwrap().tool_name(), "status");
        assert!(tools.get("nope").is_none());
        assert_eq!(tools.suggest("photos.ad"), Some("photos.add"));
        assert_eq!(tools.suggest("stauts"), Some("status"));
        assert_eq!(tools.suggest("something.else.entirely"), None);
        let a = tools.coerce("view.camera_set", &json!({"yaw": "30", "target": "[0, 1, 2]", "on": "off", "n": "4", "at": "{\"x\": 1}", "other": "5"}));
        assert_eq!(a, json!({"yaw": 30.0, "target": [0, 1, 2], "on": false, "n": 4, "at": {"x": 1}, "other": "5"}));
        assert_eq!(tools.coerce("photos.add", &json!({"path": "12"})), json!({"path": "12"}));
        let back = Tools::from_description(&tools.describe());
        assert_eq!(back.len(), 3);
        assert!(back.get("status").unwrap().read_only && !back.get("photos.add").unwrap().read_only);
    }

    /// A refusal from a text, from a call refused further on, and back; a call's hint is its own.
    #[test]
    fn refusals_keep_their_hint() {
        let r = Refusal::new("no curve `c3`").with_hint("list shows the curves");
        assert_eq!(r.to_string(), "no curve `c3`\nhint: list shows the curves");
        assert_eq!(r.to_answer(), json!({"ok": false, "error": "no curve `c3`", "hint": "list shows the curves"}));
        assert_eq!(Refusal::from(CallError::from(r.clone())), r);
        assert_eq!(Refusal::from(CallError::Unreachable("gone".into())), Refusal::from("gone"));
        assert_eq!(Refusal::from(String::from("x")).to_answer(), json!({"ok": false, "error": "x"}));
        let (call, pending) = Call::new("doc.export", json!({}));
        call.refuse("nothing saved", Some("doc.save first"));
        assert_eq!(pending.recv_timeout(Duration::from_secs(1)).unwrap(), Err(Refusal::new("nothing saved").with_hint("doc.save first")));
        let (call, pending) = Call::new("doc.export", json!({}));
        call.answer(Err("plain".into()));
        assert_eq!(pending.recv_timeout(Duration::from_secs(1)).unwrap(), Err(Refusal::new("plain")));
        drop(call);
        assert!(pending.recv_timeout(Duration::from_millis(10)).is_err());
    }

    #[test]
    #[should_panic(expected = "two tools")]
    fn two_tools_of_one_name_are_a_mistake() {
        let _ = Tools::new().with(Tool::new("a.b", "")).with(Tool::new("a_b", ""));
    }

    #[test]
    #[should_panic(expected = "the door's own")]
    fn the_doors_own_names_are_taken() {
        let _ = Tools::new().with(Tool::new("tools", ""));
    }
}
