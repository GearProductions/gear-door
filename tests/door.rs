//! The door end to end, without a window: the server and its clients in one process, an app thread answering.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use gear_door::client::{self, CallError, Client, Pick, Target};
use gear_door::mcp::{Relay, Window};
use gear_door::server::object;
use gear_door::{App, Config, Door, Limits, Refusal, Tool, Tools, live};
use serde_json::{Value, json};

/// A test's app, its data folder a scratch one of its own.
fn app(env: &'static str) -> (App, PathBuf) {
    let d = std::env::temp_dir().join(format!("gear-door-it-{}-{}-{}", env.to_lowercase(), std::process::id(), &gear_door::new_token()[..8]));
    std::fs::create_dir_all(&d).unwrap();
    // SAFETY: each test names its own variable, read by that test alone.
    unsafe { std::env::set_var(format!("{env}_HOME"), &d) };
    (App { name: "Gear Test", folder: "GearTest", env, server: "gear-test", unreachable: "open Gear Test and let agents in" }, d)
}

fn tools() -> Tools {
    Tools::new()
        .with(Tool::new("status", "what runs").read_only())
        .with(Tool::new("view.set", "{yaw}").args(object(json!({"yaw": {"type": "number"}}), &["yaw"])))
        .with(Tool::new("later", "answered after the next call"))
        .with(Tool::new("fail", "refused"))
        .with(Tool::new("look", "a picture"))
        .with(Tool::new("version", "answered by the door's thread").read_only().direct(|_| Ok(json!("1.2.3"))))
        .with(Tool::new("quit", "").unlisted())
}

/// The app's thread: answers each call as an app would, `later` only once the call after it came.
fn owner(door: Door) -> std::thread::JoinHandle<Door> {
    std::thread::spawn(move || {
        let mut kept: Vec<gear_door::Reply> = Vec::new();
        while let Some(c) = door.recv_timeout(Duration::from_secs(20)) {
            match c.cmd.as_str() {
                "later" => {
                    kept.push(c.reply);
                    continue;
                }
                "status" => c.answer(Ok(json!({"busy": null, "args": c.args}))),
                "view.set" => c.answer(Ok(json!({"yaw": c.args["yaw"]}))),
                "look" => c.answer(Ok(json!({"png_base64": "iVBORw0KGgo=", "size": [1, 1]}))),
                "quit" => {
                    c.answer(Ok(json!("bye")));
                    break;
                }
                other => c.answer(Err(format!("refused {other}"))),
            }
            for r in kept.drain(..) {
                let _ = r.send(Ok(json!("done later")));
            }
        }
        door
    })
}

/// The answer a raw connection gets after sending `bytes` (then waiting, without closing).
fn raw(port: u16, bytes: &[u8]) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(bytes).unwrap();
    let mut line = String::new();
    let _ = BufReader::new(s).read_line(&mut line);
    line
}

#[test]
fn calls_go_through_and_the_live_entry_goes_with_the_door() {
    let (app, home) = app("GEAR_DOOR_IT_CALLS");
    let woken = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let w = woken.clone();
    let door = Door::open(&app, tools(), Config { label: "gardena".into(), wake: Some(std::sync::Arc::new(move || { w.fetch_add(1, std::sync::atomic::Ordering::SeqCst); })), ..Config::default() }).unwrap();
    let (port, token) = (door.port(), door.token().to_string());
    assert_eq!(token.len(), 64);
    let entry = door.live_path().unwrap().to_path_buf();
    assert!(entry.starts_with(live::dir(&app)));
    // The client finds it through its live entry.
    let t = Target::find(&app, &Pick::default()).unwrap();
    assert_eq!((t.port, t.token.as_str(), t.label.as_str()), (port, token.as_str(), "gardena"));
    let owner = owner(door);
    let mut c = Client::find(&app, &Pick::default()).unwrap();
    assert_eq!(c.call("status", json!({"x": 1})).unwrap(), json!({"busy": null, "args": {"x": 1}}));
    // By its MCP name too; text read as the schema's number.
    assert_eq!(c.call("view_set", json!({"yaw": "30"})).unwrap(), json!({"yaw": 30.0}));
    // The door's own: the list, hello; a direct tool, answered without the app.
    let list = c.call("tools", json!({})).unwrap();
    assert_eq!(list["tools"].as_array().unwrap().len(), 7);
    assert_eq!(list["tools"][1]["tool"], "view_set");
    let hello = c.call("hello", json!({})).unwrap();
    assert_eq!((hello["app"].as_str(), hello["port"].as_u64(), hello["label"].as_str()), (Some("Gear Test"), Some(port as u64), Some("gardena")));
    assert_eq!(c.call("version", json!({})).unwrap(), "1.2.3");
    // The id is given back; errors carry their hint.
    let a = c.request("fail", json!({})).unwrap();
    assert_eq!((a["ok"].clone(), a["error"].clone(), a["id"].clone()), (json!(false), json!("refused fail"), json!(6)));
    match c.call("stauts", json!({})) {
        Err(CallError::Refused { error, hint }) => assert_eq!((error.as_str(), hint.as_deref()), ("no tool `stauts`", Some("did you mean status? (`tools` lists them)"))),
        other => panic!("{other:?}"),
    }
    // An answer given later, from the app's thread: the caller just waits.
    let t2 = t.clone();
    let a2 = app;
    let late = std::thread::spawn(move || client::call(&a2, &t2, "later", json!({})));
    std::thread::sleep(Duration::from_millis(200));
    assert!(c.call("fail", json!({})).is_err());
    assert_eq!(late.join().unwrap().unwrap(), "done later");
    assert!(woken.load(std::sync::atomic::Ordering::SeqCst) >= 5);
    // Arguments that are not an object: refused, the connection kept.
    assert!(c.request("status", json!([1])).unwrap()["error"].as_str().unwrap().contains("object"));
    assert!(c.call("status", json!({})).is_ok());
    c.call("quit", json!({})).unwrap();
    let door = owner.join().unwrap();
    drop(door);
    // The window closed: a connection still open is told so, not left waiting.
    assert!(c.call("status", json!({})).unwrap_err().to_string().contains("closing"));
    assert!(!entry.exists(), "the live entry goes with the door");
    assert!(matches!(Target::find(&app, &Pick::default()), Err(CallError::Unreachable(_))));
    assert!(client::call(&app, &t, "status", json!({})).unwrap_err().to_string().contains("Gear Test unreachable"));
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn a_wrong_token_and_strangers_are_turned_away() {
    let (app, home) = app("GEAR_DOOR_IT_TOKEN");
    let door = Door::open(&app, tools(), Config { live: false, ..Config::default() }).unwrap();
    let port = door.port();
    assert!(door.live_path().is_none() && live::list(&app).is_empty());
    let _owner = owner(door);
    let mut bad = Client::connect(&app, port, "nope").unwrap();
    match bad.call("status", json!({})) {
        Err(CallError::Refused { error, hint }) => assert!(error.contains("wrong or missing token") && hint.unwrap().contains("live")),
        other => panic!("{other:?}"),
    }
    // and closed after it
    assert!(matches!(bad.call("status", json!({})), Err(CallError::Door(_))));
    // A web page's POST to localhost: not a command, closed.
    let a = raw(port, b"POST /cmd HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: text/plain\r\n\r\n{\"cmd\":\"status\"}\n");
    assert!(a.contains("not a command"), "{a}");
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn too_many_slow_and_silent_clients_hold_nothing() {
    let (app, home) = app("GEAR_DOOR_IT_LIMITS");
    let limits = Limits { connections: 3, read_deadline: Duration::from_millis(600), idle: Duration::from_millis(800), max_line: 1024, ..Limits::default() };
    let door = Door::open(&app, tools(), Config { live: false, limits, ..Config::default() }).unwrap();
    let (port, token) = (door.port(), door.token().to_string());
    let _owner = owner(door);
    // Three silent connections hold the three places: one more is told "busy" at once.
    let silent: Vec<TcpStream> = (0..3).map(|_| TcpStream::connect(("127.0.0.1", port)).unwrap()).collect();
    std::thread::sleep(Duration::from_millis(100));
    let busy = raw(port, b"");
    assert!(busy.contains("busy: 3 connections"), "{busy}");
    // The silent ones are cut off at the deadline, with the reason.
    for s in silent {
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut line = String::new();
        let t0 = Instant::now();
        let _ = BufReader::new(&s).read_line(&mut line);
        assert!(line.contains("not received whole within 0.6 s"), "{line}");
        assert!(t0.elapsed() < Duration::from_secs(3));
    }
    // A slow client, a byte every 100 ms: its line never completes.
    let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let t0 = Instant::now();
    let call = format!("{}\n", json!({"token": token, "cmd": "status"}));
    let mut w = s.try_clone().unwrap();
    let writer = std::thread::spawn(move || {
        for byte in call.into_bytes() {
            if w.write_all(&[byte]).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    let mut got = String::new();
    let _ = BufReader::new(&s).read_line(&mut got);
    assert!(got.contains("not received whole"), "{got}");
    assert!(t0.elapsed() < Duration::from_secs(3));
    let _ = s.shutdown(std::net::Shutdown::Both);
    let _ = writer.join();
    // A line longer than allowed.
    let long = raw(port, format!("{{\"cmd\": \"status\", \"token\": \"{token}\", \"pad\": \"{}\"}}\n", "x".repeat(4000)).as_bytes());
    assert!(long.contains("longer than"), "{long}");
    // A client that called once may wait between calls, but not past the idle time: closed silently then.
    let mut c = Client::connect(&app, port, &token).unwrap();
    c.call("status", json!({})).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    c.call("status", json!({})).unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(matches!(c.call("status", json!({})), Err(CallError::Door(_))));
    // The places are free again.
    assert!(Client::connect(&app, port, &token).unwrap().call("status", json!({})).is_ok());
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn two_windows_each_have_their_entry() {
    let (app, home) = app("GEAR_DOOR_IT_TWO");
    let a = Door::open(&app, tools(), Config { label: "first".into(), ..Config::default() }).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    let mut b = Door::open(&app, tools(), Config { label: "second".into(), ..Config::default() }).unwrap();
    let w = live::list(&app);
    assert_eq!(w.iter().map(|l| l.label.as_str()).collect::<Vec<_>>(), ["second", "first"]);
    // None named: refused, both told (one may be the user's). Each by its port.
    let Err(CallError::Refused { error, hint: Some(hint) }) = Target::find(&app, &Pick::default()) else { panic!("picked one of two") };
    assert!(error.contains("2 ") && hint.contains("\"first\"") && hint.contains("\"second\"") && hint.contains(&std::process::id().to_string()), "{error} / {hint}");
    assert_eq!(Target::find(&app, &Pick { port: Some(b.port()), ..Pick::default() }).unwrap().token, b.token());
    assert_eq!(Target::find(&app, &Pick { port: Some(a.port()), ..Pick::default() }).unwrap().token, a.token());
    b.set_label("renamed");
    assert_eq!(live::list(&app)[0].label, "renamed");
    drop(b);
    assert_eq!(live::list(&app).iter().map(|l| l.label.as_str()).collect::<Vec<_>>(), ["first"]);
    // The only one left: taken.
    assert_eq!(Target::find(&app, &Pick::default()).unwrap().port, a.port());
    drop(a);
    std::fs::remove_dir_all(&home).ok();
}

/// Two windows and a relay told of neither: its calls reach none, until one is named by its process.
#[test]
fn the_mcp_relay_asks_which_of_two_windows() {
    let (app, home) = app("GEAR_DOOR_IT_WHICH");
    let mine = Door::open(&app, tools(), Config { label: "mine".into(), ..Config::default() }).unwrap();
    let (pid, mine_port) = (std::process::id(), mine.port());
    let _owner = owner(mine);
    let mut relay = Relay::new(&app, "", Window { app, pick: Pick::default() }, Tools::new());
    let names = |r: &mut Relay<Window>| -> Vec<String> {
        let a = r.handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).0.unwrap();
        a["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect()
    };
    let call = |r: &mut Relay<Window>, name: &str, args: Value| {
        let (a, after) = r.handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": name, "arguments": args}}));
        let a = a.unwrap()["result"].clone();
        (a["isError"] == false, a["content"][0]["text"].as_str().unwrap_or_default().to_string(), !after.is_empty())
    };
    // One window: no choice to make.
    assert!(!names(&mut relay).contains(&"window_pick".to_string()));
    assert!(call(&mut relay, "view_set", json!({"yaw": 1})).0);
    // Another process's window opens after it (a listener stands for it: nothing may be sent there).
    let theirs = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut entry = live::list(&app)[0].clone();
    (entry.pid, entry.port, entry.label, entry.started_ms) = (pid.wrapping_add(1), theirs.local_addr().unwrap().port(), "theirs".into(), entry.started_ms + 5000);
    let path = entry.write_in(&live::dir(&app)).unwrap();
    let (ok, text, changed) = call(&mut relay, "view_set", json!({"yaw": 2}));
    assert!(!ok && text.contains("\"mine\"") && text.contains("\"theirs\"") && text.contains("window_pick"), "{text}");
    assert!(changed && names(&mut relay).contains(&"window_pick".to_string()));
    // Named: a process that has none, no process at all, then its own.
    assert!(!call(&mut relay, "window_pick", json!({"pid": 1})).0);
    assert!(!call(&mut relay, "window_pick", json!({})).0);
    let (ok, text, changed) = call(&mut relay, "window_pick", json!({"pid": pid}));
    assert!(ok && changed && text.contains(&mine_port.to_string()) && !text.contains("token"), "{text}");
    assert!(call(&mut relay, "view_set", json!({"yaw": 3})).0);
    // The other gone: nothing left to choose.
    drop(theirs);
    std::fs::remove_file(path).ok();
    assert!(!names(&mut relay).contains(&"window_pick".to_string()));
    assert!(call(&mut relay, "view_set", json!({"yaw": 4})).0);
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn the_mcp_relay_drives_the_window() {
    let (app, home) = app("GEAR_DOOR_IT_MCP");
    let door = Door::open(&app, tools(), Config::default()).unwrap();
    let _owner = owner(door);
    let mut relay = Relay::new(&app, "use the tools", Window { app, pick: Pick::default() }, Tools::new());
    let lines = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "view_set", "arguments": {"yaw": "45"}}}),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "look", "arguments": {}}}),
        json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "fail"}}),
    ];
    let input: String = lines.iter().map(|l| format!("{l}\n")).collect();
    let mut out = Vec::new();
    relay.serve(input.as_bytes(), &mut out).unwrap();
    let answers: Vec<Value> = String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(answers.len(), 5);
    assert_eq!(answers[0]["result"]["serverInfo"]["name"], "gear-test");
    let names: Vec<&str> = answers[1]["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["status", "view_set", "later", "fail", "look", "version"]);
    assert_eq!(serde_json::from_str::<Value>(answers[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap(), json!({"yaw": 45.0}));
    assert_eq!(answers[3]["result"]["content"][0]["type"], "image");
    assert_eq!((answers[4]["id"].as_u64(), answers[4]["result"]["isError"].as_bool()), (Some(5), Some(true)));
    // `wait`: status until nothing is busy.
    let mut c = Client::find(&app, &Pick::default()).unwrap();
    assert_eq!(gear_door::ctl::wait(&mut c, 5.0).unwrap()["result"]["busy"], Value::Null);
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn a_call_nobody_answers_times_out() {
    let (app, home) = app("GEAR_DOOR_IT_TIMEOUT");
    let limits = Limits { answer_timeout: Duration::from_millis(300), ..Limits::default() };
    let door = Door::open(&app, tools(), Config { live: false, limits, ..Config::default() }).unwrap();
    let (port, token) = (door.port(), door.token().to_string());
    // (the app's thread never polls: the door holds the call, then says so)
    let (_keep_tx, keep) = mpsc::channel::<()>();
    let held = std::thread::spawn(move || {
        let _ = keep.recv_timeout(Duration::from_secs(5));
        drop(door);
    });
    let e = Client::connect(&app, port, &token).unwrap().call("status", json!({})).unwrap_err().to_string();
    assert!(e.contains("did not answer within"), "{e}");
    drop(_keep_tx);
    held.join().unwrap();
    std::fs::remove_dir_all(&home).ok();
}

/// 0.2's door: a refusal's hint reaches the client and the model, from the app's thread and from a direct tool; a tool
/// added while the door is open is a tool at once, on connections already open, and the relay tells its client the
/// list changed; `busy` names the call the app has not answered, without waiting for it.
#[test]
fn hints_tools_that_change_and_busy() {
    let (app, home) = app("GEAR_DOOR_IT_V2");
    let tools = Tools::new()
        .with(Tool::new("curve.line", "a line"))
        .with(Tool::new("doc.export", "refused until saved"))
        .with(Tool::new("slow", "answered when the test says"))
        .with(Tool::new("probe", "the door's thread").direct_hinted(|_| Err(Refusal::new("nothing to probe").with_hint("open a document first"))))
        .with(Tool::new("tool.save", "adds tool.twice"))
        .with(Tool::new("quit", "").unlisted());
    let door = Door::open(&app, tools.clone(), Config { live: false, ..Config::default() }).unwrap();
    let (port, token) = (door.port(), door.token().to_string());
    assert_eq!((door.revision(), door.busy()), (1, None));
    let (go, release) = mpsc::channel::<()>();
    let owner = std::thread::spawn(move || {
        let mut held: Option<gear_door::Call> = None;
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(30) {
            if release.try_recv().is_ok()
                && let Some(c) = held.take()
            {
                c.answer(Ok(json!("done")));
            }
            let Some(c) = door.recv_timeout(Duration::from_millis(20)) else { continue };
            match c.cmd.as_str() {
                "curve.line" => c.answer(Ok(json!({"length": 10}))),
                "doc.export" => c.refuse("nothing saved yet", Some("run doc.save first")),
                "slow" => held = Some(c),
                "tool.save" => {
                    let rev = door.set_tools(tools.clone().with(Tool::new("tool.twice", "a saved tool: twice x").read_only()));
                    c.answer(Ok(json!({"saved": "tool.twice", "revision": rev})));
                }
                "tool.twice" => c.answer_hinted(Err(Refusal::new("x is a number").with_hint("tool.twice x=4"))),
                "quit" => {
                    c.answer(Ok(json!("bye")));
                    break;
                }
                other => c.answer(Err(format!("refused {other}"))),
            }
        }
        door
    });
    // The hint, as the client reads it: from the app's thread, and from a direct tool.
    let mut c = Client::connect(&app, port, &token).unwrap();
    let refused = |r: Result<Value, CallError>| match r {
        Err(CallError::Refused { error, hint }) => (error, hint),
        other => panic!("{other:?}"),
    };
    assert_eq!(refused(c.call("doc.export", json!({}))), ("nothing saved yet".into(), Some("run doc.save first".into())));
    assert_eq!(refused(c.call("probe", json!({}))), ("nothing to probe".into(), Some("open a document first".into())));
    // Not a tool yet.
    assert_eq!(refused(c.call("tool.twice", json!({}))).0, "no tool `tool.twice`");
    // `busy`: the call the app holds, asked on another connection while the first waits.
    let (p, t, a) = (port, token.clone(), app);
    let slow = std::thread::spawn(move || Client::connect(&a, p, &t).unwrap().call("slow", json!({})));
    let t0 = Instant::now();
    let held = loop {
        let b = c.call("busy", json!({})).unwrap();
        if b["busy"] == "slow" {
            break b;
        }
        assert!(t0.elapsed() < Duration::from_secs(10), "{b}");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(held["since_ms"].is_u64() && held["waiting"] == 0, "{held}");
    go.send(()).unwrap();
    assert_eq!(slow.join().unwrap().unwrap(), "done");
    assert_eq!(c.call("busy", json!({})).unwrap(), json!({"busy": null, "since_ms": null, "waiting": 0}));
    let hello = c.call("hello", json!({})).unwrap();
    assert_eq!((hello["revision"].as_u64(), hello["door"].as_str()), (Some(1), Some(env!("CARGO_PKG_VERSION"))));
    // The relay: the hint is in the text the model reads.
    let mut relay = Relay::new(&app, "", Window { app, pick: Pick { port: Some(port), token: Some(token.clone()), pid: None } }, Tools::new());
    let mut send = |m: Value| {
        let (a, after) = relay.handle(&m);
        (a.unwrap(), after)
    };
    let names = |list: &Value| list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let call = |name: &str| json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": name, "arguments": {}}});
    send(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25"}}));
    let (list, _) = send(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}));
    assert_eq!(names(&list), ["curve_line", "doc_export", "slow", "probe", "tool_save"]);
    let (a, after) = send(call("doc_export"));
    assert_eq!((a["result"]["isError"].as_bool(), a["result"]["content"][0]["text"].as_str()), (Some(true), Some("nothing saved yet\nhint: run doc.save first")));
    assert!(after.is_empty());
    let (a, after) = send(call("curve_line"));
    assert_eq!((a["result"]["isError"].as_bool(), after.len()), (Some(false), 0));
    // A tool saved: the relay sees the revision move and tells its client; the list has it.
    let (a, after) = send(call("tool_save"));
    assert_eq!(a["result"]["isError"], false);
    assert_eq!(after, [json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})]);
    let (list, _) = send(json!({"jsonrpc": "2.0", "id": 4, "method": "tools/list"}));
    assert_eq!(names(&list), ["curve_line", "doc_export", "slow", "probe", "tool_save", "tool_twice"]);
    assert_eq!(list["result"]["tools"][5]["annotations"]["readOnlyHint"], true);
    let (a, after) = send(call("tool_twice"));
    assert_eq!(a["result"]["content"][0]["text"], "x is a number\nhint: tool.twice x=4");
    assert!(after.is_empty(), "nothing changed: {after:?}");
    // The connection opened before the change is still open, and has the new tool; the revision moved.
    assert_eq!(refused(c.call("tool.twice", json!({}))), ("x is a number".into(), Some("tool.twice x=4".into())));
    let list = c.call("tools", json!({})).unwrap();
    assert_eq!((list["revision"].as_u64(), list["tools"].as_array().unwrap().len()), (Some(2), 7));
    assert_eq!(c.call("hello", json!({})).unwrap()["revision"], 2);
    c.call("quit", json!({})).unwrap();
    let door = owner.join().unwrap();
    assert_eq!((door.revision(), door.tools().len()), (2, 7));
    drop(door);
    std::fs::remove_dir_all(&home).ok();
}
