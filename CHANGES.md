# Changes

## 0.4.0

- `<app>-ctl` prints every failed call as a window does: `{"ok": false, "error", "hint"}` on standard output, the hint
  null when there is none. No window, several and none named, and a connection that broke were text on standard error.
  The exit codes are the same (1 refused, 3 no window answers); bad usage (2) stays on standard error.
  `CallError::answer` gives that JSON.
- `CallError` and `Refusal` show their hint on a line of its own (`error`, then `hint: …`), as the MCP relay writes it;
  it was `error (hint)`. A refusal made text by an app reads the same everywhere now.
- `mcp::Backend`'s documentation says that a backend wrapping another forwards `choices` and `pick`: one that does not
  compiles, and never lists `window_pick`.

Moving from 0.3.0: nothing to compile. A script that read the ctl's failures from standard error reads standard output;
a test that expects `error (hint)` expects `error\nhint: …`.

## 0.3.0

- Several windows of an app open and none named: a client no longer takes the one opened last, which may be the user's
  own. `Target::find` (so `<app>-ctl` and the MCP relay) refuses (`CallError::Refused`; the ctl exits 1) and its hint
  lists them: process, label, when it opened. One window open is taken as before. Name yours with `--pid N`,
  `--port P` or `<ENV>_CONTROL_PID`.
- The MCP relay, which is not told a window in the middle of a session, lists a tool of its own while there is a choice
  to make: `window_pick {pid}` (`mcp::PICK`) names the window for the calls after. It goes when one window is left.
  A `mcp::Backend` may offer the same (`choices`, `pick`; by default there is no choice). An in-app assistant's relay
  is given its window's port: nothing changes for it.
- `live::newest` is gone (take `live::list`, the last opened first, and choose); `Live::told` says a window in words.

Moving from 0.2.0: nothing, unless the app calls `live::newest` or matches a refusal of `Target::find`. An agent's
instructions should say to start the window and keep its process id.

## 0.2.0

- A refusal carries its fix: `Refusal { error, hint }` (from a `String` or `&str`, shown as `error (hint)`), sent as
  the answer's `hint` beside its `error`, as the door's own refusals already were. `Call::refuse(error, Some(hint))`,
  `Call::answer_hinted(Result<Value, Refusal>)` and `Tool::direct_hinted` give one; `Call::answer` and `Tool::direct`
  take `Result<Value, String>` as before (no hint). `client::CallError::Refused` reads it back; the MCP relay puts it
  on a line of its own in the text the model reads (`error` then `hint: …`, `mcp::refusal_text`). An app's fix had
  to be folded into its error text.
- Tools that change while the door is open: `Door::set_tools(Tools)` (takes `&self`: callable while answering a
  call) replaces them for the calls that come after, connections staying open, and moves a revision (1 at opening)
  that `hello` and `tools` now give (`revision`). `Door::tools()` gives an `Arc<Tools>` (was `&Tools`), `Door::revision`
  the revision. The MCP relay asks the window's revision after each call and, when it moved, reads the list again and
  sends `notifications/tools/list_changed` if what it lists changed (it said so only when a window was first reached).
  A `mcp::Backend` may say its revision (`Backend::revision`, default None: the relay then reads the list again after
  each call and compares).
- `busy`, answered by the door at once while the app's thread runs a long call: `{"busy": "<tool>" | null,
  "since_ms": …, "waiting": n}`, the oldest call handed to the app and not answered yet, and how many more wait
  (direct tools are not counted). `Door::busy()` gives the same. `busy` is now the door's own name, like `tools` and
  `hello` (`server::BUILT_IN` has three): an app's tool of that name panics at `Tools::add`.
- `hello` says the door's version (`door: "0.2.0"`), so a client knows `busy` and `revision` are there.
- `ctl::main` no longer panics when its standard output is closed (`<app>-ctl tools | head` ended with exit 101): what
  it prints goes through `ctl::put`, which takes a reader gone as no error, and the exit code still says how the call
  went; `mcp` whose client closed its end exits 0.
- The data folder (and so the live entries' paths) uses the system's separator throughout: `<ENV>_HOME=E:/scratch`
  gave `E:/scratch\live\…` on Windows.
- `Call::new(cmd, args)` makes a call by hand, with a `Pending` that receives its answer, hint included. `Call` has a
  private field now (the hint's place): a `Call { cmd, args, reply }` literal no longer compiles.

Moving from 0.1.0: nothing for an app that answers through `Call::answer`, keeps a call's `Reply` to answer it later,
uses `Tool::direct`, `Door::tools()` in an expression, the client, `ctl::main` or the relay. Two things break:

- A `Call` built by hand (`Call { cmd, args, reply }`): `let (call, pending) =
  Call::new(cmd, args)`, then `pending.recv_timeout(wait)`, whose refusal is a `Refusal` (`.to_string()` for the old
  text).
- A tool of the app's named `busy`: rename it (an app that filters out `server::BUILT_IN` need not).

What an app can drop once on 0.2.0: an error text with its hint folded in (`error (hint)`: answer with
`Call::refuse` or `answer_hinted`), opening the door again to change its tools (`Door::set_tools`), a relay wrapper
that sends `list_changed` itself, its own answer to "what runs" while its thread is busy (`busy`), and its own
guard against a closed standard output around `ctl::main`.

## 0.1.0

- The assistant finds and starts Claude Code installed by npm (`claude.cmd`, no `claude.exe` beside it): it said
  Claude Code was not installed, then, found, nothing but that a batch file's arguments are invalid. Through a batch
  file what it is told and its MCP servers go in files of the app's `assistant` folder, removed when the request
  ends; stopped, the program the batch file started stops too (it kept answering).
- A repository of its own.
- `gear-door`: the control door, one crate for the Gear apps: a tools registry with JSON schemas, a constant-time 32-byte token, at most 32
  connections, 30 s to send a line, 10 minutes idle, 64 MB a line, calls handed to the app's thread and answered when
  it will; a live entry per window in the app's data folder; `Client` and `Target`; `ctl::main` (a tool, `wait`,
  `tools`, `windows`, `mcp`); the MCP relay (2025-11-25 and older); the assistant's Claude Code (`assistant::start`).
