# Gear Door

The control door agents drive a Gear app's window through, pure Rust.

- The door: JSON lines on 127.0.0.1 with a random 32-byte token, limits on connections, idle time and line length.
- A tools registry (name, description, JSON schema, handler), answered on the app's own thread.
- Live entries, one per window, so a client finds the window it wants.
- The client, the pieces of an app's `*-ctl` program, the MCP relay over stdio, and the in-app assistant's Claude Code.

An app takes it by git:

```toml
gear-door = { git = "https://github.com/GearProductions/gear-door", tag = "v0.4.0" }
```

and, while working on both at once, points at a local checkout:

```toml
[patch."https://github.com/GearProductions/gear-door"]
gear-door = { path = "../gear-door" }
```

## Several windows

A client that is not told which window it means takes the only one open. With several it refuses and lists them, since
one may be the user's own. An agent starts its window, keeps the process id and gives it: `<app>-ctl --pid N …`,
`<ENV>_CONTROL_PID=N`, or the relay's `window_pick {pid}`, a tool listed only while there is a choice to make.

## Refusals with their fix

A refusal says what is wrong and, when the app knows, how to put it right. Both go on the wire, `{"ok": false,
"error": "nothing saved yet", "hint": "run doc.save first"}`, and come back to a client as
`CallError::Refused { error, hint }`; the MCP relay gives the model the hint on a line of its own.

```rust
call.refuse("nothing saved yet", Some("run doc.save first"));                 // on the app's thread
call.answer_hinted(engine.run(&call.cmd, call.args.clone()).map_err(|e| Refusal { error: e.error, hint: e.hint }));
Tool::new("probe", "…").direct_hinted(|_| Err(Refusal::new("nothing to probe").with_hint("open a document first")))
```

`Call::answer(Err(text))` and `Tool::direct` still take a plain error (no hint).

## Tools that change

`Door::set_tools(tools)` gives the door a new list (a tool the user saved, a plugin loaded) for the calls that come
after; connections stay open. It moves the revision `hello` and `tools` give. The MCP relay asks the revision after
each call and, when it moved, reads the list again and sends `notifications/tools/list_changed` to its client.

```rust
for call in door.calls() {
    let r = engine.run(&call.cmd, call.args.clone());
    if engine.commands_changed() {
        door.set_tools(tools_of(&engine));                                    // before the answer: the caller sees them next
    }
    call.answer_hinted(r);
}
```

## What runs

`busy` is answered by the door itself, at once, while the app's thread is on a long call: `{"busy": "stage.run",
"since_ms": 41250, "waiting": 1}` (the oldest call handed to the app and not answered yet), or `{"busy": null, …}`.

Used by Gear Board, Gear Character, Gear Recon, Gear Shape, Gear View and Gear World. No app's own types in its
interface: what only one app needs stays in that app.

## Contributing

Pure Rust. `cargo test` and `cargo clippy --release --all-targets` stay clean; the code is not formatted with rustfmt.
Every app uses this interface, so a change to it gets a line in `CHANGES.md`.

## Licence

Apache-2.0: see [LICENSE](LICENSE) and [NOTICE](NOTICE), which keeps the Gear names.
