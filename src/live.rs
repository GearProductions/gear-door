//! Where the open windows let agents in: each writes a live entry, `<data folder>/live/<pid>-<port>.json`, with its
//! port, token, process, app, when it opened and a label (its project), so clients find it.
//!
//! One file a window, not one shared file: two windows of an app open at once each keep their own entry, none reads,
//! changes and writes back another's (no lock needed), and a window that crashed leaves only its own file behind,
//! which the next client that lists the entries finds dead (nothing listens on its port) and removes. A client picks
//! the window by port or process, else takes the only one ([`crate::Target::find`]).
//!
//! The entries hold the token: they are in the user's own folder (`%APPDATA%` on Windows, readable by the user
//! alone), written owner-only elsewhere. Each is written beside its place and renamed over it: a client never reads
//! one half written.

use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::App;

/// A window's live entry.
#[derive(Clone, Debug, PartialEq)]
pub struct Live {
    pub port: u16,
    pub token: String,
    pub pid: u32,
    /// The app's name ("Gear Recon").
    pub app: String,
    /// When the door opened, as `2026-11-13T10:22:01Z`, and in milliseconds since 1970 (to order windows).
    pub started: String,
    pub started_ms: u64,
    /// What the window holds, for a person choosing between windows (its project's name); may be empty.
    pub label: String,
}

/// The folder of an app's live entries.
pub fn dir(app: &App) -> PathBuf {
    app.data_dir().join("live")
}

impl Live {
    /// A new entry for this process's door on `port`.
    pub fn new(app: &App, port: u16, token: &str, label: &str) -> Live {
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        Live { port, token: token.to_string(), pid: std::process::id(), app: app.name.to_string(), started: crate::now_utc(), started_ms: ms, label: label.to_string() }
    }

    /// Its file in `dir`.
    pub fn path_in(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{}-{}.json", self.pid, self.port))
    }

    pub fn to_json(&self) -> Value {
        json!({"port": self.port, "token": self.token, "pid": self.pid, "app": self.app, "started": self.started, "started_ms": self.started_ms, "label": self.label})
    }

    pub fn from_json(v: &Value) -> Option<Live> {
        Some(Live {
            port: u16::try_from(v["port"].as_u64()?).ok()?,
            token: v["token"].as_str()?.to_string(),
            pid: v["pid"].as_u64().unwrap_or(0) as u32,
            app: v["app"].as_str().unwrap_or_default().to_string(),
            started: v["started"].as_str().unwrap_or_default().to_string(),
            started_ms: v["started_ms"].as_u64().unwrap_or(0),
            label: v["label"].as_str().unwrap_or_default().to_string(),
        })
    }

    /// What a listing shows of it: all but the token.
    pub fn public(&self) -> Value {
        let mut v = self.to_json();
        if let Some(o) = v.as_object_mut() {
            o.remove("token");
        }
        v
    }

    /// The window in a refusal's words: enough to tell it from another.
    pub fn told(&self) -> String {
        format!("process {}, \"{}\", opened {}", self.pid, self.label, self.started)
    }

    /// Written into `dir` (created): beside its place, then renamed over it. Its path.
    pub fn write_in(&self, dir: &Path) -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(dir)?;
        let path = self.path_in(dir);
        let tmp = dir.join(format!(".{}-{}.tmp", self.pid, self.port));
        write_private(&tmp, serde_json::to_string_pretty(&self.to_json()).unwrap_or_default().as_bytes())?;
        std::fs::rename(&tmp, &path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
        Ok(path)
    }

    /// Something listens on its port (a window that crashed left an entry nobody answers).
    pub fn alive(&self) -> bool {
        TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], self.port)), Duration::from_millis(500)).is_ok()
    }
}

/// A file only its owner reads (Unix: mode 600; Windows: the user's own folder already is).
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// Every entry in `dir`, alive or not, with its file.
pub fn read_dir(dir: &Path) -> Vec<(PathBuf, Live)> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let Some(l) = std::fs::read_to_string(&p).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| Live::from_json(&v)) else { continue };
        out.push((p, l));
    }
    out
}

/// The app's windows that let agents in, the last opened first. Entries nothing answers on are removed (a window that
/// crashed), unless they are this process's own.
pub fn list(app: &App) -> Vec<Live> {
    let mut alive: Vec<Live> = Vec::new();
    for (path, l) in read_dir(&dir(app)) {
        if l.alive() {
            alive.push(l);
        } else if l.pid != std::process::id() {
            let _ = std::fs::remove_file(path);
        }
    }
    alive.sort_by_key(|l| std::cmp::Reverse((l.started_ms, l.pid)));
    alive
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_written_whole_listed_and_the_dead_removed() {
        let (app, home) = crate::testing::scratch("GEAR_DOOR_T_LIVE");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut a = Live::new(&app, port, "tok", "gardena");
        a.started_ms -= 5000;
        let path = a.write_in(&dir(&app)).unwrap();
        assert_eq!(Live::from_json(&serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()).unwrap(), a);
        assert!(!a.public().to_string().contains("tok"));
        // A second window, opened later: listed first.
        let l2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let b = Live { pid: a.pid.wrapping_add(1), ..Live::new(&app, l2.local_addr().unwrap().port(), "t2", "furka") };
        b.write_in(&dir(&app)).unwrap();
        // A dead one (another process's, nothing on its port): removed by the listing.
        let gone = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = Live { pid: a.pid.wrapping_add(2), ..Live::new(&app, gone.local_addr().unwrap().port(), "t3", "") };
        drop(gone);
        let dead_path = dead.write_in(&dir(&app)).unwrap();
        let l = list(&app);
        assert_eq!(l.iter().map(|x| x.label.as_str()).collect::<Vec<_>>(), ["furka", "gardena"]);
        assert!(!dead_path.exists());
        assert_eq!(l[0].told(), format!("process {}, \"furka\", opened {}", b.pid, b.started));
        // No temporary file is left beside them.
        assert!(std::fs::read_dir(dir(&app)).unwrap().flatten().all(|e| e.path().extension().is_some_and(|x| x == "json")));
        drop((listener, l2));
        std::fs::remove_dir_all(&home).ok();
    }
}
