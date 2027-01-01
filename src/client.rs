//! The client: finds the window ([`Target`]) and calls its tools ([`Client`], [`call`]).

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use serde_json::{Value, json};

use crate::server::Limits;
use crate::{App, live};

/// Why a call gave no result.
#[derive(Clone, Debug, PartialEq)]
pub enum CallError {
    /// The window answered with an error.
    Refused { error: String, hint: Option<String> },
    /// No window to talk to, or nobody there.
    Unreachable(String),
    /// The connection broke, or its answer was unreadable.
    Door(String),
}

impl CallError {
    /// As a window answers a refused call: `{"ok": false, "error", "hint"}`, the hint null when there is none.
    pub fn answer(&self) -> Value {
        match self {
            CallError::Refused { error, hint } => json!({"ok": false, "error": error, "hint": hint}),
            CallError::Unreachable(e) | CallError::Door(e) => json!({"ok": false, "error": e, "hint": null}),
        }
    }
}

/// The error, and its fix on a line of its own (`hint: …`).
impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Refused { error, hint: Some(h) } => write!(f, "{error}\nhint: {h}"),
            CallError::Refused { error, hint: None } => f.write_str(error),
            CallError::Unreachable(e) | CallError::Door(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for CallError {}

/// Which window: by port (and token), by process, else the only one open (several: [`Target::find`] refuses).
#[derive(Clone, Debug, Default)]
pub struct Pick {
    pub port: Option<u16>,
    pub token: Option<String>,
    pub pid: Option<u32>,
}

impl Pick {
    /// As the environment says: `<ENV>_CONTROL_PORT`, `<ENV>_CONTROL_TOKEN`, `<ENV>_CONTROL_PID` (an in-app
    /// assistant's relay is told its own window so; a terminal may name one).
    pub fn from_env(app: &App) -> Pick {
        Pick { port: app.var("CONTROL_PORT").and_then(|p| p.trim().parse().ok()), token: app.var("CONTROL_TOKEN"), pid: app.var("CONTROL_PID").and_then(|p| p.trim().parse().ok()) }
    }

    /// `other`'s choices over these.
    pub fn or(self, other: Pick) -> Pick {
        Pick { port: other.port.or(self.port), token: other.token.or(self.token), pid: other.pid.or(self.pid) }
    }
}

/// A window to talk to.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub port: u16,
    pub token: String,
    /// From its live entry (none when named by port and token alone).
    pub pid: Option<u32>,
    pub label: String,
}

impl Target {
    /// The window `pick` names: its port (the token given, else its live entry's), its process, else the only one that
    /// lets agents in. Several open and none named: refused, with the list. One of them may be the user's own, where
    /// they work, and nothing says which one the caller means.
    pub fn find(app: &App, pick: &Pick) -> Result<Target, CallError> {
        let of = |l: live::Live| Target { port: l.port, token: l.token, pid: Some(l.pid), label: l.label };
        if let Some(port) = pick.port {
            if let Some(token) = &pick.token {
                return Ok(Target { port, token: token.clone(), pid: None, label: String::new() });
            }
            return live::list(app).into_iter().find(|l| l.port == port).map(of).ok_or_else(|| {
                CallError::Unreachable(format!("no {} window lets agents in on 127.0.0.1:{port} (no live entry: give its token, or {})", app.name, app.unreachable))
            });
        }
        let windows = live::list(app);
        if let Some(pid) = pick.pid {
            return windows.into_iter().find(|l| l.pid == pid).map(of).ok_or_else(|| CallError::Unreachable(format!("no {} window of process {pid} lets agents in: {}", app.name, app.unreachable)));
        }
        if windows.len() > 1 {
            let each: Vec<String> = windows.iter().map(live::Live::told).collect();
            return Err(CallError::Refused {
                error: format!("{} {} windows let agents in, and none is named", windows.len(), app.name),
                hint: Some(format!("name the one you started by its process (ctl: --pid N, MCP: window_pick): {}", each.join("; "))),
            });
        }
        windows.into_iter().next().map(of).ok_or_else(|| CallError::Unreachable(format!("no {} window lets agents in: {}", app.name, app.unreachable)))
    }
}

/// How long a client waits for an answer: the door's own wait, and some.
pub fn answer_wait() -> Duration {
    Limits::default().answer_timeout + Duration::from_secs(60)
}

/// A connection to a window: one call after another.
pub struct Client {
    app: App,
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    token: String,
    port: u16,
    next_id: u64,
}

impl Client {
    pub fn connect(app: &App, port: u16, token: &str) -> Result<Client, CallError> {
        let s = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(3))
            .map_err(|e| CallError::Unreachable(format!("{} unreachable on 127.0.0.1:{port} ({e}): {}", app.name, app.unreachable)))?;
        let _ = s.set_nodelay(true);
        let _ = s.set_read_timeout(Some(answer_wait()));
        let writer = s.try_clone().map_err(|e| CallError::Door(e.to_string()))?;
        Ok(Client { app: *app, reader: BufReader::new(s), writer, token: token.to_string(), port, next_id: 1 })
    }

    /// The window `pick` names, connected.
    pub fn find(app: &App, pick: &Pick) -> Result<Client, CallError> {
        let t = Target::find(app, pick)?;
        Client::connect(app, t.port, &t.token)
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// How long a call waits for its answer (None: for ever).
    pub fn set_timeout(&self, wait: Option<Duration>) {
        let _ = self.reader.get_ref().set_read_timeout(wait);
    }

    /// The whole answer: `{"id", "ok", "result" | "error", "hint"}`.
    pub fn request(&mut self, cmd: &str, args: Value) -> Result<Value, CallError> {
        let id = self.next_id;
        self.next_id += 1;
        let mut text = json!({"cmd": cmd, "args": args, "token": self.token, "id": id}).to_string();
        text.push('\n');
        let name = self.app.name;
        self.writer.write_all(text.as_bytes()).and_then(|_| self.writer.flush()).map_err(|e| CallError::Door(format!("could not send to {name}: {e}")))?;
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).map_err(|e| CallError::Door(format!("no answer from {name}: {e}")))?;
        if n == 0 {
            return Err(CallError::Door(format!("{name} closed the connection")));
        }
        serde_json::from_str(&line).map_err(|e| CallError::Door(format!("unreadable answer from {name} ({e})")))
    }

    /// A tool's result, or why not.
    pub fn call(&mut self, cmd: &str, args: Value) -> Result<Value, CallError> {
        result_of(self.request(cmd, args)?)
    }
}

/// An answer's result, or its error.
pub fn result_of(a: Value) -> Result<Value, CallError> {
    if a["ok"] == true {
        Ok(a.get("result").cloned().unwrap_or(Value::Null))
    } else {
        Err(CallError::Refused { error: a["error"].as_str().unwrap_or("error").to_string(), hint: a["hint"].as_str().map(str::to_string) })
    }
}

/// One call on a connection of its own: nothing is sent twice, whatever happens to the connection.
pub fn call(app: &App, target: &Target, cmd: &str, args: Value) -> Result<Value, CallError> {
    Client::connect(app, target.port, &target.token)?.call(cmd, args)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The client's own failures read as a window's answers do, and come back as they were.
    #[test]
    fn a_failure_is_an_answer() {
        let e = CallError::Refused { error: "two open".into(), hint: Some("name one".into()) };
        assert_eq!(e.answer(), json!({"ok": false, "error": "two open", "hint": "name one"}));
        assert_eq!(result_of(e.answer()), Err(e.clone()));
        assert_eq!(e.to_string(), "two open\nhint: name one");
        assert_eq!(CallError::Unreachable("none open".into()).answer(), json!({"ok": false, "error": "none open", "hint": null}));
        assert_eq!(CallError::Door("cut".into()).answer(), json!({"ok": false, "error": "cut", "hint": null}));
    }
}
