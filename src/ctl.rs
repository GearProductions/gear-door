//! The pieces of an app's `*-ctl` program: its `main` is [`main`] with the app's [`Ctl`].
//!
//! ```text
//! <ctl> [--port P [--token T] | --pid N] <tool> [key=value ... | '{json}']   one call, its answer (JSON)
//! <ctl> [...] wait [--timeout S]                                           until status's busy is null (or false)
//! <ctl> [...] tools                                                        the window's tools (none open: the app's own)
//! <ctl> windows                                                            the windows that let agents in
//! <ctl> [...] mcp                                                          the MCP relay on stdio (also --mcp)
//! ```
//!
//! `key=value`: a value that reads as JSON (numbers, true / false, `[…]`, `{…}`) is taken so, anything else as text.
//! Without `--port` or `--pid`: `<ENV>_CONTROL_PORT` / `_TOKEN` / `_PID`, else the only window open; several, the call is
//! refused and they are listed. Exit code 0 on an ok answer, 1 when refused, 2 on bad usage, 3 when no window answers.
//! A call that reaches no window prints what a window would, `{"ok": false, "error", "hint"}` on standard output; bad
//! usage is told on standard error.

use std::io::Write;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::client::{CallError, Client, Pick};
use crate::server::Tools;
use crate::{App, live};

/// An app's ctl.
pub struct Ctl<'a> {
    pub app: &'a App,
    /// The program's name, for its usage ("gear-recon-ctl").
    pub bin: &'a str,
    /// What an agent is told about the app (the MCP relay's instructions).
    pub instructions: &'a str,
    /// The app's own tools, listed while no window answers.
    pub offline: Tools,
}

fn usage(bin: &str) -> String {
    format!(
        "usage:
  {bin} [--port P [--token T] | --pid N] <tool> [key=value ... | '{{json}}']
  {bin} [...] wait [--timeout S]
  {bin} [...] tools
  {bin} windows
  {bin} [...] mcp"
    )
}

/// `--flag value`, taken out of `args`.
fn take(args: &mut Vec<String>, flag: &str) -> Result<Option<String>, String> {
    let Some(k) = args.iter().position(|a| a == flag) else { return Ok(None) };
    if k + 1 >= args.len() {
        return Err(format!("{flag} needs a value"));
    }
    let v = args.remove(k + 1);
    args.remove(k);
    Ok(Some(v))
}

/// `key=value` pairs (a value JSON when it reads as JSON) or one JSON object.
pub fn parse_args(a: &[String]) -> Result<Value, String> {
    if let [one] = a
        && one.trim_start().starts_with('{')
    {
        return serde_json::from_str::<Value>(one).map_err(|e| format!("the arguments: {e}")).and_then(|v| if v.is_object() { Ok(v) } else { Err("the arguments: an object".into()) });
    }
    let mut m = Map::new();
    for kv in a {
        let (k, v) = kv.split_once('=').ok_or_else(|| format!("not key=value: {kv}"))?;
        m.insert(k.to_string(), serde_json::from_str(v).unwrap_or_else(|_| Value::String(v.to_string())));
    }
    Ok(Value::Object(m))
}

/// `text` and a newline on `out`. A reader gone (`<ctl> tools | head`) is no error: what is left is not wanted, and the
/// exit code still says how the call went (`println!` panicked, exit 101).
pub fn put(mut out: impl Write, text: &str) -> std::io::Result<()> {
    match out.write_all(text.as_bytes()).and_then(|_| out.write_all(b"\n")).and_then(|_| out.flush()) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        r => r,
    }
}

/// A line on standard output; a failure to write it said on standard error.
fn say(text: &str) {
    if let Err(e) = put(std::io::stdout().lock(), text) {
        complain(&format!("standard output: {e}"));
    }
}

/// A line on standard error (closed too, nothing to be done: `eprintln!` would panic).
fn complain(text: &str) {
    let _ = put(std::io::stderr().lock(), text);
}

fn print(v: &Value) {
    say(&serde_json::to_string_pretty(v).unwrap_or_default());
}

/// A call that got no answer, printed as one: its exit code.
fn failed(e: &CallError) -> ExitCode {
    print(&e.answer());
    ExitCode::from(if matches!(e, CallError::Refused { .. }) { 1 } else { 3 })
}

/// The ctl's main: its exit code.
pub fn main(ctl: Ctl, args: Vec<String>) -> ExitCode {
    let mut args = args;
    let bin = ctl.bin;
    if args.first().is_some_and(|a| a == "--version") {
        say(&format!("{bin} {}", env!("CARGO_PKG_VERSION")));
        return ExitCode::SUCCESS;
    }
    if args.first().is_some_and(|a| a == "-h" || a == "--help") {
        say(&usage(bin));
        return ExitCode::SUCCESS;
    }
    let opts = (|| -> Result<(Pick, f64), String> {
        let port = take(&mut args, "--port")?.map(|p| p.parse::<u16>().map_err(|_| format!("--port {p}: not a port"))).transpose()?;
        let pid = take(&mut args, "--pid")?.map(|p| p.parse::<u32>().map_err(|_| format!("--pid {p}: not a process id"))).transpose()?;
        let token = take(&mut args, "--token")?;
        let timeout = take(&mut args, "--timeout")?.map(|t| t.parse::<f64>().map_err(|_| format!("--timeout {t}: seconds"))).transpose()?.unwrap_or(600.0);
        Ok((Pick::from_env(ctl.app).or(Pick { port, token, pid }), timeout))
    })();
    let (pick, timeout) = match opts {
        Ok(o) => o,
        Err(e) => {
            complain(&format!("{bin}: {e}\n{}", usage(bin)));
            return ExitCode::from(2);
        }
    };
    if let Some(k) = args.iter().position(|a| a == "--mcp") {
        args[k] = "mcp".into();
    }
    let Some(cmd) = args.first().cloned() else {
        complain(&usage(bin));
        return ExitCode::from(2);
    };
    match cmd.as_str() {
        "mcp" => match crate::mcp::serve_stdio(ctl.app, ctl.instructions, pick, ctl.offline) {
            Ok(()) => ExitCode::SUCCESS,
            // (the client closed its end)
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
            Err(e) => {
                complain(&format!("{bin} mcp: {e}"));
                ExitCode::from(3)
            }
        },
        "windows" => {
            let w = live::list(ctl.app);
            print(&json!({"folder": live::dir(ctl.app).display().to_string(), "windows": w.iter().map(live::Live::public).collect::<Vec<_>>()}));
            if w.is_empty() { ExitCode::from(3) } else { ExitCode::SUCCESS }
        }
        _ => {
            let mut client = match Client::find(ctl.app, &pick) {
                Ok(c) => c,
                // (no window: the app's own list still answers `tools`)
                Err(e) if cmd == "tools" => {
                    print(&json!({"ok": true, "result": ctl.offline.describe(), "window": null, "note": e.to_string()}));
                    return ExitCode::SUCCESS;
                }
                Err(e) => return failed(&e),
            };
            let answer = if cmd == "wait" {
                wait(&mut client, timeout)
            } else {
                match parse_args(&args[1..]) {
                    Ok(a) => client.request(&cmd, a),
                    Err(e) => {
                        complain(&format!("{bin}: {e}\n{}", usage(bin)));
                        return ExitCode::from(2);
                    }
                }
            };
            match answer {
                Ok(mut v) => {
                    if let Some(o) = v.as_object_mut() {
                        o.remove("id");
                    }
                    print(&v);
                    if v["ok"] == true { ExitCode::SUCCESS } else { ExitCode::from(1) }
                }
                Err(e) => failed(&e),
            }
        }
    }
}

/// `status` asked until its `busy` is null or false (nothing runs): its last answer.
pub fn wait(c: &mut Client, timeout: f64) -> Result<Value, CallError> {
    let t0 = Instant::now();
    loop {
        let v = c.request("status", json!({}))?;
        let busy = &v["result"]["busy"];
        if v["ok"] != true || busy.is_null() || *busy == false {
            return Ok(v);
        }
        if t0.elapsed().as_secs_f64() > timeout {
            return Ok(json!({"ok": false, "error": format!("still busy after {timeout:.0} s: {busy}"), "hint": "raise --timeout, or ask status"}));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_read_as_json_or_text() {
        let a = |s: &[&str]| parse_args(&s.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        assert_eq!(a(&["path=C:/a b", "n=3", "on=true", "at=[1,2]", "o={\"k\":1}"]).unwrap(), json!({"path": "C:/a b", "n": 3, "on": true, "at": [1, 2], "o": {"k": 1}}));
        assert_eq!(a(&[r#"{"x": [1]}"#]).unwrap(), json!({"x": [1]}));
        assert_eq!(a(&[]).unwrap(), json!({}));
        assert!(a(&["nokey"]).is_err());
        assert!(a(&["{oops"]).is_err());
    }

    /// A reader that has gone: nothing more is written, and that is no error. Another failure is one.
    #[test]
    fn a_closed_output_is_no_error() {
        struct Gone(std::io::ErrorKind);
        impl Write for Gone {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(self.0.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        assert!(put(Gone(std::io::ErrorKind::BrokenPipe), "{}").is_ok());
        assert!(put(Gone(std::io::ErrorKind::PermissionDenied), "{}").is_err());
        let mut v = Vec::new();
        put(&mut v, "a").unwrap();
        assert_eq!(v, b"a\n");
    }

    #[test]
    fn flags_are_taken_out() {
        let mut v: Vec<String> = ["--port", "5", "status", "x=1"].iter().map(|s| s.to_string()).collect();
        assert_eq!(take(&mut v, "--port").unwrap().as_deref(), Some("5"));
        assert_eq!(v, ["status", "x=1"]);
        assert!(take(&mut vec!["--port".to_string()], "--port").is_err());
    }
}
