//! The control door the Gear apps open to agents, one crate for all of them.
//!
//! A window that lets agents in listens on 127.0.0.1 (never another interface) on a free port, with a token of 32
//! random bytes, and takes one JSON object a line, answering each with one:
//!
//! ```text
//! → {"cmd": "stage.run", "args": {"stage": "terrain"}, "token": "…", "id": 7}
//! ← {"id": 7, "ok": true, "result": {…}}
//! → {"cmd": "stage.rnu", "args": {}, "token": "…"}
//! ← {"ok": false, "error": "no tool `stage.rnu`", "hint": "did you mean stage.run? (`tools` lists them)"}
//! ```
//!
//! `tool` and `command` are taken for `cmd`; `id` is optional and given back. A line that is not a command (a web
//! page's POST to localhost: its header lines are not JSON) or has the wrong token is answered with an error and
//! closes the connection. The door answers `tools` (the registry: names, descriptions, JSON schemas, its revision),
//! `hello` and `busy` (the call the app has not answered yet) itself; every other tool is the app's ([`server`]). An
//! app's refusal carries its fix as `hint` too ([`Refusal`]), and its tools may change while the door is open
//! ([`Door::set_tools`]).
//!
//! The window writes its port and token to a live entry in its data folder ([`live`]), one file per window, so
//! clients find it: the library client ([`client`]), each app's `*-ctl` (a few lines over [`ctl`]) and the MCP relay
//! Claude Code starts ([`mcp`]). [`assistant`] is the plumbing of an in-app assistant that runs Claude Code with the
//! window's tools and nothing else.

pub mod assistant;
pub mod client;
pub mod ctl;
pub mod live;
pub mod mcp;
pub mod server;
mod token;

use std::path::PathBuf;

pub use client::{CallError, Client, Pick, Target};
pub use live::Live;
pub use server::{Call, Config, Door, Limits, Pending, Refusal, Reply, Tool, Tools, Wake};
pub use token::{new_session, new_token, same_token};

/// Who the app is: its folder, its environment variables and its MCP server's name follow.
#[derive(Clone, Copy, Debug)]
pub struct App {
    /// As the user reads it: "Gear Recon".
    pub name: &'static str,
    /// Its folder under `%APPDATA%` (elsewhere `$XDG_CONFIG_HOME` or `~/.config`): "GearRecon".
    pub folder: &'static str,
    /// Its variables' prefix: "GEAR_RECON" gives `GEAR_RECON_HOME` (the data folder), `GEAR_RECON_CONTROL_PORT` and
    /// `GEAR_RECON_CONTROL_TOKEN` (the window a client talks to).
    pub env: &'static str,
    /// The MCP server's name: its tools are `mcp__<server>__<tool>` in Claude Code. "gear-recon".
    pub server: &'static str,
    /// What a client says when no window lets it in: how the user lets agents in.
    pub unreachable: &'static str,
}

impl App {
    /// The app's data folder: `<ENV>_HOME`, else `%APPDATA%\<folder>`, else `$XDG_CONFIG_HOME/<folder>` or
    /// `~/.config/<folder>`, else one in the temporary folder. Read from the environment each time, so a test points
    /// it at a scratch folder. Its separators are the system's own throughout (`<ENV>_HOME=E:/scratch` gave live
    /// entries at `E:/scratch\live\…` on Windows).
    pub fn data_dir(&self) -> PathBuf {
        let d = if let Some(d) = self.var("HOME") {
            PathBuf::from(d)
        } else {
            let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
            if let Some(a) = env("APPDATA") {
                a.join(self.folder)
            } else if let Some(x) = env("XDG_CONFIG_HOME") {
                x.join(self.folder)
            } else {
                match env("HOME") {
                    Some(h) => h.join(".config").join(self.folder),
                    None => std::env::temp_dir().join(self.folder),
                }
            }
        };
        // (put back together from its parts: each joined with the system's separator)
        d.components().collect()
    }

    /// `<ENV>_<suffix>`, when set and not empty.
    pub fn var(&self, suffix: &str) -> Option<String> {
        std::env::var(format!("{}_{suffix}", self.env)).ok().filter(|v| !v.is_empty())
    }
}

/// A tool's name as an MCP tool: no dots (`stage.run` is `stage_run`).
pub fn mcp_name(tool: &str) -> String {
    tool.replace('.', "_")
}

/// Now, as `2026-11-13T10:22:01Z`.
pub fn now_utc() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // (civil from days: Howard Hinnant's algorithm)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem / 60 % 60, rem % 60)
}

#[cfg(test)]
pub(crate) mod testing {
    use super::App;

    /// A test's app, its data folder a scratch one of its own (`<ENV>_HOME`, set by [`scratch`]).
    pub fn app(env: &'static str) -> App {
        App { name: "Gear Test", folder: "GearTest", env, server: "gear-test", unreachable: "open Gear Test and let agents in" }
    }

    /// A scratch data folder for the app whose prefix is `env`.
    pub fn scratch(env: &'static str) -> (App, std::path::PathBuf) {
        let d = std::env::temp_dir().join(format!("gear-door-{}-{}-{}", env.to_lowercase(), std::process::id(), &crate::new_token()[..8]));
        std::fs::create_dir_all(&d).unwrap();
        // SAFETY: each test names its own variable (its own prefix), read by that test alone.
        unsafe { std::env::set_var(format!("{env}_HOME"), &d) };
        (app(env), d)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_and_times() {
        assert_eq!(super::mcp_name("photos.add"), "photos_add");
        let t = super::now_utc();
        assert_eq!(t.len(), 20, "{t}");
        assert!(t.starts_with("20") && t.ends_with('Z'));
    }

    #[test]
    fn the_data_folder_follows_the_environment() {
        let (app, d) = super::testing::scratch("GEAR_DOOR_T_DIR");
        assert_eq!(app.data_dir(), d);
        assert_eq!(app.var("HOME").map(std::path::PathBuf::from), Some(d.clone()));
        std::fs::remove_dir_all(&d).ok();
    }

    /// A data folder named with `/` on Windows: its live entries' paths use `\` alone.
    #[cfg(windows)]
    #[test]
    fn the_data_folders_separators_are_the_systems() {
        let app = super::testing::app("GEAR_DOOR_T_SEP");
        // SAFETY: this test's own variable.
        unsafe { std::env::set_var("GEAR_DOOR_T_SEP_HOME", "C:/scratch/gear test/") };
        assert_eq!(super::live::dir(&app).to_str(), Some(r"C:\scratch\gear test\live"));
    }
}
