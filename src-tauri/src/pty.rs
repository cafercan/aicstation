//! ConPTY terminal manager. Independent of the webview: output and exit are
//! delivered through plain callbacks; the Tauri commands wrap them in Channels.

use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

pub const MAX_PTYS: usize = 32;
pub const MAX_WRITE: usize = 64 * 1024;
/// One read of terminal output, and the largest message to the webview.
const READ_BUF: usize = 64 * 1024;
/// How long output pieces are gathered into one webview message after the
/// first one arrives (the delay a keystroke's echo can get).
const COALESCE: Duration = Duration::from_millis(4);
/// Output pieces queued for the webview before the reader waits.
const PENDING_CHUNKS: usize = 256;

/// The next message for the webview: the first queued piece plus those that
/// arrive within `window` of it, up to `max` bytes (a piece is never split,
/// so a message may exceed `max` by less than one piece). None once the
/// reader has finished and everything was handed out.
fn next_batch(rx: &mpsc::Receiver<Vec<u8>>, max: usize, window: Duration) -> Option<Vec<u8>> {
    let mut batch = rx.recv().ok()?;
    let deadline = Instant::now() + window;
    while batch.len() < max {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(more) => batch.extend_from_slice(&more),
            Err(_) => break,
        }
    }
    Some(batch)
}
/// Largest text `paste_payload` accepts, in bytes after cleaning.
pub const MAX_PASTE: usize = 32 * 1024;
// A payload (text plus the two 6-byte paste markers) fits one `write`.
const _: () = assert!(MAX_PASTE + 12 <= MAX_WRITE);
const MIN_DIM: u16 = 1;
const MAX_DIM: u16 = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PtyInfo {
    pub id: u32,
    pub pid: u32,
}

struct Entry {
    pid: u32,
    master: Box<dyn MasterPty + Send>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
}

#[derive(Default)]
struct Inner {
    next_id: u32,
    ptys: HashMap<u32, Entry>,
}

#[derive(Default)]
pub struct PtyManager {
    inner: Arc<Mutex<Inner>>,
    /// Session ids held by the terminal that resumed them (see `Resumed`).
    resumed: Arc<Mutex<Resumed>>,
}

/// How long a resumed `claude` may take to appear in the session registry
/// before its hold is dropped (it failed to start).
pub const RESUME_START_GRACE: Duration = Duration::from_secs(30);

struct ResumeHold {
    /// Identifies this hold, so an exiting terminal never drops a newer one.
    token: u64,
    /// The terminal, once the spawn succeeded.
    pty: Option<u32>,
    since: Instant,
    seen_live: bool,
}

/// Sessions resumed by an app terminal. A second resume before the new
/// `claude` registers would run the session twice, so the id is held from
/// the spawn until `claude` has been seen live and then left the live set
/// (the -NoExit shell stays open after it), or until it failed to appear
/// within `RESUME_START_GRACE`, or until the terminal exits.
#[derive(Default)]
struct Resumed {
    next: u64,
    held: HashMap<String, ResumeHold>,
}

impl Resumed {
    /// Atomic insert-or-refuse. Err carries the holding terminal (None while
    /// its spawn is still in flight).
    fn try_hold(&mut self, sid: &str, now: Instant) -> Result<u64, Option<u32>> {
        if let Some(h) = self.held.get(sid) {
            return Err(h.pty);
        }
        self.next += 1;
        self.held.insert(sid.to_string(), ResumeHold { token: self.next, pty: None, since: now, seen_live: false });
        Ok(self.next)
    }

    fn attach(&mut self, sid: &str, token: u64, pty: u32) {
        if let Some(h) = self.held.get_mut(sid).filter(|h| h.token == token) {
            h.pty = Some(pty);
        }
    }

    fn release(&mut self, sid: &str, token: u64) {
        if self.held.get(sid).is_some_and(|h| h.token == token) {
            self.held.remove(sid);
        }
    }

    /// One snapshot's live session ids.
    fn observe(&mut self, live: &HashSet<String>, now: Instant) {
        self.held.retain(|sid, h| {
            if live.contains(sid) {
                h.seen_live = true;
                true
            } else {
                !h.seen_live && now.saturating_duration_since(h.since) < RESUME_START_GRACE
            }
        });
    }

    #[cfg(test)]
    fn holder(&self, sid: &str) -> Option<u32> {
        self.held.get(sid).and_then(|h| h.pty)
    }
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows: rows.clamp(MIN_DIM, MAX_DIM),
        cols: cols.clamp(MIN_DIM, MAX_DIM),
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn unknown(id: u32) -> String {
    crate::errors::with(crate::errors::PTY_UNKNOWN, id)
}

fn spawn_failed(e: impl std::fmt::Display) -> String {
    crate::errors::with(crate::errors::PTY_SPAWN_FAILED, e)
}

fn io_failed(e: impl std::fmt::Display) -> String {
    crate::errors::with(crate::errors::PTY_IO, e)
}

fn resize_failed(e: impl std::fmt::Display) -> String {
    crate::errors::with(crate::errors::PTY_RESIZE_FAILED, e)
}

fn resume_terminal_open(pty: Option<u32>) -> String {
    match pty {
        Some(id) => crate::errors::with(crate::errors::SESSION_RESUME_TERMINAL_OPEN, id),
        None => crate::errors::SESSION_RESUME_TERMINAL_OPEN.into(),
    }
}

fn poisoned<T>(_: T) -> String {
    crate::errors::INTERNAL_LOCK.to_string()
}

#[cfg(windows)]
pub use crate::shell::powershell_exe;

/// Set in every child on Windows: cmd.exe then never runs a program (e.g. a
/// planted `node.exe`) from the current directory, which may be an untrusted
/// folder of a resumed session. (Unix shells never look in the cwd.)
pub const NO_CWD_EXE: &str = "NoDefaultCurrentDirectoryInExePath";

/// Variables a running Claude Code session sets for itself and its children.
/// Inherited, they make `claude` in the terminal act as a child of that
/// session (no transcript, wrong session id), so they are always removed.
const SESSION_MARKERS: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_SESSION_ID",
    "CLAUDE_PID",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SSE_PORT",
    "CLAUDE_CODE_BRIDGE_SESSION_ID",
    "CLAUDE_CODE_SESSION_ATTENDED",
];
const SESSION_MARKER_PREFIXES: &[&str] = &["CLAUDE_CODE_MESSAGING_"];

/// What Claude Code sets in the shells that run its tools: no colors, no git
/// editor or credential prompts. The app started from such a shell (with a
/// session marker) would pass them on and its terminals would lose colors
/// and git prompts, so there they are dropped unless persistent.
const TOOL_SHELL_VARS: &[&str] = &[
    "NO_COLOR",
    "AI_AGENT",
    "GIT_EDITOR",
    "GIT_TERMINAL_PROMPT",
    "GCM_INTERACTIVE",
    "GIT_ASKPASS",
    "COREPACK_ENABLE_AUTO_PIN",
];

fn is_session_marker(upper: &str) -> bool {
    SESSION_MARKERS.contains(&upper) || SESSION_MARKER_PREFIXES.iter().any(|p| upper.starts_with(p))
}

/// The child's environment, from this process's environment. Names are
/// compared case-insensitively, as on Windows; `persistent` holds the
/// uppercased names of the user's and machine's persistent variables.
/// - Session markers are always removed.
/// - Other `CLAUDE_CODE_*` and `CLAUDE_EFFORT` are the user's own settings
///   when persistent (kept), otherwise they were set by a parent Claude Code
///   session (removed).
/// - Inside an AppImage (Unix), what its runtime injected is removed (see
///   [`appimage_cleanup`]).
/// - With a session marker present, Claude Code's tool shell settings
///   ([`TOOL_SHELL_VARS`]) are removed unless persistent.
/// - Everything else is kept, including NO_COLOR / FORCE_COLOR.
/// - On Windows `NoDefaultCurrentDirectoryInExePath=1` is added (see `NO_CWD_EXE`).
pub fn child_env(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    persistent: &HashSet<String>,
) -> Vec<(OsString, OsString)> {
    #[cfg(unix)]
    let vars = appimage_cleanup(vars.into_iter().collect());
    #[cfg(not(unix))]
    let vars: Vec<(OsString, OsString)> = vars.into_iter().collect();
    let from_session = vars.iter().any(|(k, _)| is_session_marker(&k.to_string_lossy().to_ascii_uppercase()));
    let keep = |key: &OsString| {
        let k = key.to_string_lossy().to_ascii_uppercase();
        if is_session_marker(&k) {
            return false;
        }
        if from_session && TOOL_SHELL_VARS.contains(&k.as_str()) {
            return persistent.contains(&k);
        }
        if k == NO_CWD_EXE.to_ascii_uppercase() {
            return false;
        }
        if k.starts_with("CLAUDE_CODE_") || k == "CLAUDE_EFFORT" {
            return persistent.contains(&k);
        }
        true
    };
    #[allow(unused_mut)]
    let mut out: Vec<(OsString, OsString)> = vars.into_iter().filter(|(k, _)| keep(k)).collect();
    #[cfg(windows)]
    out.push((NO_CWD_EXE.into(), "1".into()));
    out
}

/// Variables the AppImage runtime sets about itself.
#[cfg(unix)]
const APPIMAGE_RUNTIME: &[&str] = &["APPDIR", "APPIMAGE", "ARGV0", "OWD"];

/// `vars` without what an AppImage's runtime and AppRun hooks injected, so
/// the programs started from the app (shells, `xdg-open`, the terminal
/// emulator) do not load the app's bundled libraries and modules. Only when
/// both `APPIMAGE` and `APPDIR` are set: the runtime's own variables go, and
/// in every other variable each `:`-separated entry (also space-separated for
/// `LD_PRELOAD`) that is a path inside `APPDIR` is removed; a variable left
/// with no entry goes too. That covers `LD_LIBRARY_PATH`, `LD_PRELOAD`,
/// `GDK_PIXBUF_*`, `GIO_*`, `GST_PLUGIN_*`, `GTK_*` module paths,
/// `PYTHONHOME`/`PYTHONPATH`, `PERLLIB`, `QT_PLUGIN_PATH` and the entries
/// prepended to `PATH`/`XDG_DATA_DIRS`, while the user's own entries stay.
/// Values are handled as bytes, so non-UTF-8 entries survive. An
/// `XDG_DATA_DIRS` left empty or with only the `/usr/share` the hook added
/// becomes the XDG default. An `APPDIR` that is not absolute, or is `/`,
/// removes no entries. Two values that are not paths go too because the
/// AppImage sets them over the user's: `GTK_THEME` when the GTK hook ran
/// (it forces Adwaita on everything started from the app) and
/// `PYTHONDONTWRITEBYTECODE=1` from AppRun.
#[cfg(unix)]
fn appimage_cleanup(vars: Vec<(OsString, OsString)>) -> Vec<(OsString, OsString)> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    const XDG_DATA_DEFAULT: &str = "/usr/local/share:/usr/share";
    let get = |name: &str| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    let (Some(_), Some(appdir)) = (get("APPIMAGE"), get("APPDIR")) else {
        return vars;
    };
    let mut root = appdir.as_bytes();
    while let Some(r) = root.strip_suffix(b"/") {
        root = r;
    }
    let usable = root.starts_with(b"/");
    let inside = |entry: &[u8]| {
        usable && entry.strip_prefix(root).is_some_and(|tail| tail.is_empty() || tail.starts_with(b"/"))
    };
    // Set without looking at the user's values, so never the user's own:
    // the GTK hook (linuxdeploy-plugin-gtk) overwrites GTK_THEME with
    // "Adwaita:<light|dark>" and marks itself by pointing GTK_DATA_PREFIX at
    // APPDIR; AppRun sets PYTHONDONTWRITEBYTECODE=1.
    let gtk_hook = get("GTK_DATA_PREFIX").is_some_and(|p| inside(p.as_bytes()));
    let injected = |k: &OsString, v: &OsString| {
        (gtk_hook && k == "GTK_THEME") || (k == "PYTHONDONTWRITEBYTECODE" && v == "1")
    };
    vars.into_iter()
        .filter(|(k, _)| !APPIMAGE_RUNTIME.iter().any(|r| k == r))
        .filter(|(k, v)| !injected(k, v))
        .filter_map(|(k, v)| {
            let preload = k == "LD_PRELOAD";
            let sep = |b: &u8| *b == b':' || (preload && (*b == b' ' || *b == b'\t'));
            let bytes = v.as_bytes();
            if !bytes.split(sep).any(inside) {
                return Some((k, v));
            }
            let kept: Vec<&[u8]> = bytes.split(sep).filter(|e| !e.is_empty() && !inside(e)).collect();
            let joined = kept.join(&b':');
            if k == "XDG_DATA_DIRS" && (joined.is_empty() || joined == b"/usr/share") {
                return Some((k, OsString::from(XDG_DATA_DEFAULT)));
            }
            (!joined.is_empty()).then(|| (k, OsString::from_vec(joined)))
        })
        .collect()
}

impl PtyManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// A shell (see `integration::launch`) in the home dir.
    /// The shell in `cwd` (a folder the caller checked), else the home folder.
    pub fn spawn_shell(
        &self,
        launch: &crate::integration::Launch,
        cwd: Option<&Path>,
        cols: u16,
        rows: u16,
        on_output: impl Fn(&[u8]) -> bool + Send + 'static,
        on_exit: impl FnOnce(i32) + Send + 'static,
    ) -> Result<PtyInfo, String> {
        let mut cmd = CommandBuilder::new(&launch.program);
        cmd.args(&launch.args);
        if let Some(dir) = cwd.map(Path::to_path_buf).or_else(crate::shell::home_dir) {
            cmd.cwd(dir);
        }
        self.spawn_builder(cmd, &launch.env, cols, rows, on_output, on_exit)
    }

    /// `launch` (built with `resume: session_id`) in `cwd`: runs
    /// `claude --resume <session_id>`, left open afterwards. The caller passes
    /// an already validated id and folder (see `AppState::resume_target`).
    #[allow(clippy::too_many_arguments)] // the size, both channels and the resume target
    pub fn spawn_resume(
        &self,
        launch: &crate::integration::Launch,
        cwd: &Path,
        session_id: &str,
        cols: u16,
        rows: u16,
        on_output: impl Fn(&[u8]) -> bool + Send + 'static,
        on_exit: impl FnOnce(i32) + Send + 'static,
    ) -> Result<PtyInfo, String> {
        self.spawn_resume_in(launch.program.as_os_str(), &launch.args, &launch.env, cwd, session_id, cols, rows, on_output, on_exit)
    }

    /// `spawn_in` guarded by the resumed-session holds (see `Resumed`):
    /// refused with `session_resume_terminal_open[:<terminal>]` while held.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_resume_in(
        &self,
        program: &OsStr,
        args: &[String],
        env: &[(String, String)],
        cwd: &Path,
        session_id: &str,
        cols: u16,
        rows: u16,
        on_output: impl Fn(&[u8]) -> bool + Send + 'static,
        on_exit: impl FnOnce(i32) + Send + 'static,
    ) -> Result<PtyInfo, String> {
        let token = self
            .resumed
            .lock()
            .map_err(poisoned)?
            .try_hold(session_id, Instant::now())
            .map_err(resume_terminal_open)?;
        let release = {
            let resumed = Arc::clone(&self.resumed);
            let sid = session_id.to_string();
            move || {
                if let Ok(mut r) = resumed.lock() {
                    r.release(&sid, token);
                }
            }
        };
        let release_on_exit = release.clone();
        let res = self.spawn_env(program, args, env, cwd, cols, rows, on_output, move |code| {
            release_on_exit();
            on_exit(code);
        });
        match &res {
            Ok(info) => {
                if let Ok(mut r) = self.resumed.lock() {
                    r.attach(session_id, token, info.id);
                }
            }
            Err(_) => release(),
        }
        res
    }

    /// The app terminal holding `session_id` (claude runs or starts there).
    #[cfg(test)]
    pub fn resume_terminal(&self, session_id: &str) -> Option<u32> {
        self.resumed.lock().ok()?.holder(session_id)
    }

    /// `pty_limit:<max>` when no further terminal may be opened now. Lets
    /// `adopt_session` refuse before it ends the outside process; the spawn
    /// itself still checks again.
    pub fn check_capacity(&self) -> Result<(), String> {
        if self.inner.lock().map_err(poisoned)?.ptys.len() >= MAX_PTYS {
            return Err(crate::errors::with(crate::errors::PTY_LIMIT, MAX_PTYS));
        }
        Ok(())
    }

    /// `Err` for a resume of a session held by one of our terminals.
    pub fn check_resume_terminal(&self, session_id: &str) -> Result<(), String> {
        let held = self.resumed.lock().map_err(poisoned)?.held.get(session_id).map(|h| h.pty);
        match held {
            Some(pty) => Err(resume_terminal_open(pty)),
            None => Ok(()),
        }
    }

    /// Feeds one snapshot's live session ids to the resume holds (called by
    /// the snapshot thread after every refresh).
    pub fn observe_live(&self, live: &HashSet<String>) {
        self.observe_live_at(live, Instant::now());
    }

    pub fn observe_live_at(&self, live: &HashSet<String>, now: Instant) {
        if let Ok(mut r) = self.resumed.lock() {
            r.observe(live, now);
        }
    }

    /// `program args` in `cwd` (tests: stub program).
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_in(
        &self,
        program: &OsStr,
        args: &[String],
        cwd: &Path,
        cols: u16,
        rows: u16,
        on_output: impl Fn(&[u8]) -> bool + Send + 'static,
        on_exit: impl FnOnce(i32) + Send + 'static,
    ) -> Result<PtyInfo, String> {
        self.spawn_env(program, args, &[], cwd, cols, rows, on_output, on_exit)
    }

    /// `spawn_in` with extra environment (set after the cleaned one).
    #[allow(clippy::too_many_arguments)]
    fn spawn_env(
        &self,
        program: &OsStr,
        args: &[String],
        env: &[(String, String)],
        cwd: &Path,
        cols: u16,
        rows: u16,
        on_output: impl Fn(&[u8]) -> bool + Send + 'static,
        on_exit: impl FnOnce(i32) + Send + 'static,
    ) -> Result<PtyInfo, String> {
        let mut cmd = CommandBuilder::new(program);
        cmd.args(args);
        cmd.cwd(cwd);
        self.spawn_builder(cmd, env, cols, rows, on_output, on_exit)
    }

    /// Internal / test use only; never exposed as a Tauri command.
    #[allow(dead_code)]
    pub fn spawn_cmd(
        &self,
        program: &str,
        args: &[&str],
        cols: u16,
        rows: u16,
        on_output: impl Fn(&[u8]) -> bool + Send + 'static,
        on_exit: impl FnOnce(i32) + Send + 'static,
    ) -> Result<PtyInfo, String> {
        let mut cmd = CommandBuilder::new(program);
        cmd.args(args);
        self.spawn_builder(cmd, &[], cols, rows, on_output, on_exit)
    }

    fn spawn_builder(
        &self,
        mut cmd: CommandBuilder,
        extra_env: &[(String, String)],
        cols: u16,
        rows: u16,
        on_output: impl Fn(&[u8]) -> bool + Send + 'static,
        on_exit: impl FnOnce(i32) + Send + 'static,
    ) -> Result<PtyInfo, String> {
        let id = {
            let mut g = self.inner.lock().map_err(poisoned)?;
            if g.ptys.len() >= MAX_PTYS {
                return Err(crate::errors::with(crate::errors::PTY_LIMIT, MAX_PTYS));
            }
            g.next_id += 1;
            g.next_id
        };
        cmd.env_clear();
        for (k, v) in child_env(std::env::vars_os(), &crate::platform::persistent_env_names()) {
            cmd.env(k, v);
        }
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");

        let pair = native_pty_system()
            .openpty(size(cols, rows))
            .map_err(spawn_failed)?;
        let mut child = pair.slave.spawn_command(cmd).map_err(spawn_failed)?;
        drop(pair.slave);
        let pid = child.process_id().unwrap_or(0);
        let killer = child.clone_killer();
        let mut reader = pair.master.try_clone_reader().map_err(spawn_failed)?;
        let writer = pair.master.take_writer().map_err(spawn_failed)?;

        {
            let mut g = self.inner.lock().map_err(poisoned)?;
            if g.ptys.len() >= MAX_PTYS {
                let _ = child.kill();
                return Err(crate::errors::with(crate::errors::PTY_LIMIT, MAX_PTYS));
            }
            g.ptys.insert(id, Entry { pid, master: pair.master, writer: Arc::new(Mutex::new(writer)), killer });
        }

        let inner_r = Arc::clone(&self.inner);
        let reader_thread = std::thread::spawn(move || {
            // The pseudo console hands out output in small pieces (often a
            // line or less); one webview message per piece is what costs. A
            // forwarder thread joins the pieces arriving close together into
            // one message.
            let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(PENDING_CHUNKS);
            let forwarder = std::thread::spawn(move || {
                while let Some(batch) = next_batch(&rx, READ_BUF, COALESCE) {
                    if !on_output(&batch) {
                        // Nobody receives the output any more (webview reloaded):
                        // kill the orphan; the wait thread still reports the exit.
                        // Dropped here, not on the reader thread, which keeps
                        // draining so closing the pseudo console cannot block on it.
                        let entry = inner_r.lock().ok().and_then(|mut g| g.ptys.remove(&id));
                        if let Some(mut e) = entry {
                            let _ = e.killer.kill();
                        }
                        break;
                    }
                }
            });
            let mut buf = vec![0u8; READ_BUF];
            let mut forwarding = true;
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    // The bounded queue holds the reader back (and so the
                    // child) while the webview is behind.
                    Ok(n) if forwarding => forwarding = tx.send(buf[..n].to_vec()).is_ok(),
                    Ok(_) => {} // forwarder gone: drain until the console closes
                }
            }
            drop(tx);
            let _ = forwarder.join();
        });

        let inner = Arc::clone(&self.inner);
        std::thread::spawn(move || {
            let code = child.wait().map(|s| s.exit_code() as i32).unwrap_or(-1);
            // Dropping the master closes the pseudo console, which ends the reader.
            let entry = inner.lock().ok().and_then(|mut g| g.ptys.remove(&id));
            drop(entry);
            let _ = reader_thread.join();
            on_exit(code);
        });

        Ok(PtyInfo { id, pid })
    }

    pub fn write(&self, id: u32, data: &str) -> Result<(), String> {
        if data.len() > MAX_WRITE {
            return Err(crate::errors::with(crate::errors::PTY_TOO_LARGE, MAX_WRITE));
        }
        // Release the global lock before the (possibly blocking) write so a
        // stuck child cannot stall kill/resize/list/spawn.
        let writer = {
            let g = self.inner.lock().map_err(poisoned)?;
            Arc::clone(&g.ptys.get(&id).ok_or_else(|| unknown(id))?.writer)
        };
        let mut w = writer.lock().map_err(poisoned)?;
        w.write_all(data.as_bytes()).map_err(io_failed)?;
        w.flush().map_err(io_failed)
    }

    pub fn resize(&self, id: u32, cols: u16, rows: u16) -> Result<(), String> {
        let g = self.inner.lock().map_err(poisoned)?;
        let e = g.ptys.get(&id).ok_or_else(|| unknown(id))?;
        e.master.resize(size(cols, rows)).map_err(resize_failed)
    }

    pub fn kill(&self, id: u32) -> Result<(), String> {
        let entry = {
            let mut g = self.inner.lock().map_err(poisoned)?;
            g.ptys.remove(&id).ok_or_else(|| unknown(id))?
        };
        let mut killer = entry.killer;
        let _ = killer.kill(); // already-dead is fine
        Ok(())
    }

    /// Kill every terminal (app shutdown).
    pub fn kill_all(&self) {
        let entries: Vec<Entry> = match self.inner.lock() {
            Ok(mut g) => g.ptys.drain().map(|(_, e)| e).collect(),
            Err(_) => return,
        };
        for mut e in entries {
            let _ = e.killer.kill();
        }
    }

    /// The terminal whose shell is `pid`.
    pub fn id_for_pid(&self, pid: u32) -> Option<u32> {
        if pid == 0 {
            return None;
        }
        let g = self.inner.lock().ok()?;
        g.ptys.iter().find(|(_, e)| e.pid == pid).map(|(&id, _)| id)
    }

    pub fn list(&self) -> Vec<PtyInfo> {
        let Ok(g) = self.inner.lock() else {
            return Vec::new();
        };
        let mut v: Vec<PtyInfo> = g.ptys.iter().map(|(&id, e)| PtyInfo { id, pid: e.pid }).collect();
        v.sort_by_key(|p| p.id);
        v
    }
}

/// Text from the message box as one bracketed paste (`ESC[200~` .. `ESC[201~`)
/// for Claude Code. Line ends become `\n`; every other control character,
/// ESC included, is dropped, so the text can never end the paste early or
/// carry a terminal escape. White space at the end and blank lines at the
/// start go; spaces leading the first line stay (the indentation of pasted
/// code, the space after an `[Image #n]` already in the input). `send_empty`
/// when nothing is left, `send_too_large` above [`MAX_PASTE`] bytes.
pub fn paste_payload(text: &str) -> Result<String, &'static str> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let clean: String = text.chars().filter(|&c| c == '\n' || c == '\t' || !c.is_control()).collect();
    let clean = clean.trim_end();
    // From the start of the first line with text.
    let first = clean.find(|c: char| !c.is_whitespace()).unwrap_or(clean.len());
    let clean = &clean[clean[..first].rfind('\n').map_or(0, |i| i + 1)..];
    if clean.is_empty() {
        return Err(crate::errors::SEND_EMPTY);
    }
    if clean.len() > MAX_PASTE {
        return Err(crate::errors::SEND_TOO_LARGE);
    }
    Ok(format!("\x1b[200~{clean}\x1b[201~"))
}

/// Platform stand-ins for the tests: a program that sits idle reading the
/// terminal, and one that prints a line and exits.
#[cfg(test)]
pub mod stub {
    #[cfg(windows)]
    pub const IDLE: &str = "cmd.exe";
    #[cfg(windows)]
    pub const IDLE_ARGS: &[&str] = &["/k"];
    #[cfg(unix)]
    pub const IDLE: &str = "/bin/sh";
    #[cfg(unix)]
    pub const IDLE_ARGS: &[&str] = &[];

    /// Arguments for IDLE that run `script` (cmd.exe / sh syntax) and exit.
    pub fn run(script: &str) -> Vec<String> {
        #[cfg(windows)]
        return vec!["/c".into(), script.into()];
        #[cfg(unix)]
        return vec!["-c".into(), script.into()];
    }

    pub fn idle_args() -> Vec<String> {
        IDLE_ARGS.iter().map(|s| s.to_string()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::stub::{IDLE, IDLE_ARGS};
    use super::*;
    use std::collections::HashSet;
    use std::ffi::OsString;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn output_pieces_arriving_together_go_out_as_one_message() {
        let (tx, rx) = mpsc::sync_channel(16);
        for piece in [b"ab".to_vec(), b"cd".to_vec(), b"e".to_vec()] {
            tx.send(piece).unwrap();
        }
        assert_eq!(next_batch(&rx, 1024, Duration::from_millis(50)).unwrap(), b"abcde");
        drop(tx);
        assert!(next_batch(&rx, 1024, Duration::from_millis(50)).is_none(), "reader done");
    }

    #[test]
    fn a_message_stops_at_the_size_limit_between_pieces() {
        let (tx, rx) = mpsc::sync_channel(16);
        for _ in 0..4 {
            tx.send(vec![1u8; 3]).unwrap();
        }
        assert_eq!(next_batch(&rx, 5, Duration::from_secs(5)).unwrap().len(), 6, "never splits a piece");
        assert_eq!(next_batch(&rx, 5, Duration::from_secs(5)).unwrap().len(), 6);
    }

    #[test]
    fn a_lone_piece_waits_only_the_window() {
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(16);
        tx.send(b"x".to_vec()).unwrap();
        let t = Instant::now();
        assert_eq!(next_batch(&rx, 1024, Duration::from_millis(20)).unwrap(), b"x");
        let took = t.elapsed();
        assert!(took >= Duration::from_millis(20) && took < Duration::from_secs(2), "{took:?}");
        drop(tx);
    }

    const T: Duration = Duration::from_secs(20);

    enum Ev {
        Out(Vec<u8>),
        Exit(i32),
    }

    #[test]
    fn spawn_echo_and_exit() {
        let m = PtyManager::new();
        let (tx, rx) = mpsc::channel();
        let tx2 = tx.clone();
        let info = m
            .spawn_cmd(
                IDLE,
                &stub::run("echo station-ok").iter().map(String::as_str).collect::<Vec<_>>(),
                80,
                24,
                move |b| tx.send(Ev::Out(b.to_vec())).is_ok(),
                move |c| {
                    let _ = tx2.send(Ev::Exit(c));
                },
            )
            .unwrap();
        assert!(info.pid > 0);
        let mut text = String::new();
        let code = loop {
            match rx.recv_timeout(T).expect("timed out") {
                Ev::Out(b) => {
                    text.push_str(&String::from_utf8_lossy(&b));
                    // ConPTY asks for the cursor position and waits; a real
                    // terminal (xterm.js) answers, so the test plays that role.
                    if text.contains("\x1b[6n") {
                        text = text.replace("\x1b[6n", "");
                        let _ = m.write(info.id, "\x1b[1;1R");
                    }
                }
                Ev::Exit(c) => break c,
            }
        };
        assert_eq!(code, 0);
        assert!(text.contains("station-ok"), "output: {text:?}");
        assert!(m.list().is_empty());
    }

    #[test]
    fn kill_removes_from_list() {
        let m = PtyManager::new();
        let (tx, rx) = mpsc::channel();
        let info = m
            .spawn_cmd(IDLE, IDLE_ARGS, 80, 24, |_| true, move |c| {
                let _ = tx.send(c);
            })
            .unwrap();
        assert_eq!(m.list(), vec![info]);
        m.kill(info.id).unwrap();
        assert!(m.list().is_empty());
        rx.recv_timeout(T).unwrap(); // on_exit still fires
        assert!(m.kill(info.id).is_err());
    }

    #[test]
    fn unknown_id_is_error() {
        let m = PtyManager::new();
        assert_eq!(m.write(42, "x").unwrap_err(), "pty_unknown:42");
        assert_eq!(m.resize(42, 80, 24).unwrap_err(), "pty_unknown:42");
        assert_eq!(m.kill(42).unwrap_err(), "pty_unknown:42");
    }

    struct BlockingWriter {
        entered: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    }
    impl Write for BlockingWriter {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            let _ = self.entered.send(());
            let _ = self.release.recv_timeout(T);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_does_not_block_other_commands() {
        let m = Arc::new(PtyManager::new());
        let info = m.spawn_cmd(IDLE, IDLE_ARGS, 80, 24, |_| true, |_| {}).unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (rel_tx, rel_rx) = mpsc::channel();
        // The real writer is kept alive: on Unix dropping it sends EOF (^D),
        // which would end the idle shell.
        let _real = {
            let g = m.inner.lock().unwrap();
            let mut w = g.ptys[&info.id].writer.lock().unwrap();
            std::mem::replace(&mut *w, Box::new(BlockingWriter { entered: entered_tx, release: rel_rx }))
        };
        let m2 = Arc::clone(&m);
        let h = std::thread::spawn(move || m2.write(info.id, "x"));
        entered_rx.recv_timeout(T).unwrap(); // writer is now stuck
        let (done_tx, done_rx) = mpsc::channel();
        let m3 = Arc::clone(&m);
        std::thread::spawn(move || {
            let listed = m3.list();
            let killed = m3.kill(info.id);
            let _ = done_tx.send((listed, killed));
        });
        let (listed, killed) = done_rx.recv_timeout(Duration::from_secs(5)).expect("list/kill blocked");
        assert_eq!(listed.len(), 1);
        killed.unwrap();
        let _ = rel_tx.send(());
        h.join().unwrap().unwrap();
    }

    #[test]
    fn write_rejects_oversized_data() {
        let m = PtyManager::new();
        let big = "a".repeat(MAX_WRITE + 1);
        assert!(m.write(1, &big).is_err());
        let info = m.spawn_cmd(IDLE, IDLE_ARGS, 80, 24, |_| true, |_| {}).unwrap();
        assert_eq!(m.write(info.id, &big).unwrap_err(), format!("pty_too_large:{MAX_WRITE}"));
        m.kill(info.id).unwrap();
    }

    #[test]
    fn kill_all_kills_everything() {
        let m = PtyManager::new();
        let (tx, rx) = mpsc::channel();
        for _ in 0..3 {
            let tx = tx.clone();
            m.spawn_cmd(IDLE, IDLE_ARGS, 80, 24, |_| true, move |c| {
                let _ = tx.send(c);
            })
            .unwrap();
        }
        assert_eq!(m.list().len(), 3);
        m.kill_all();
        assert!(m.list().is_empty());
        for _ in 0..3 {
            rx.recv_timeout(T).unwrap();
        }
    }

    #[test]
    fn failed_output_delivery_kills_the_terminal() {
        let m = PtyManager::new();
        let (tx, rx) = mpsc::channel();
        let info = m
            .spawn_cmd(IDLE, IDLE_ARGS, 80, 24, |_| false, move |c| {
                let _ = tx.send(c);
            })
            .unwrap();
        // The first output chunk (ConPTY's ESC[6n) cannot be delivered.
        rx.recv_timeout(T).expect("orphaned terminal must exit");
        assert!(m.list().is_empty());
        assert!(m.kill(info.id).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn explorer_comes_from_the_windows_directory() {
        let exe = crate::platform::explorer_exe();
        assert_eq!(exe, crate::platform::windows_dir().join("explorer.exe"));
        assert!(exe.is_absolute());
        #[cfg(windows)]
        assert!(exe.is_file(), "{exe:?}");
    }

    #[cfg(windows)]
    #[test]
    fn powershell_is_absolute() {
        let p = powershell_exe();
        assert!(p.is_absolute());
        assert!(p.ends_with(Path::new("WindowsPowerShell").join("v1.0").join("powershell.exe")));
    }

    fn kv(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs.iter().map(|(k, v)| (OsString::from(k), OsString::from(v))).collect()
    }

    fn names(v: Vec<(OsString, OsString)>) -> Vec<String> {
        v.into_iter().map(|(k, _)| k.to_string_lossy().into_owned()).collect()
    }

    /// What child_env appends on this platform.
    fn tail(mut v: Vec<&str>) -> Vec<&str> {
        if cfg!(windows) {
            v.push(NO_CWD_EXE);
        }
        v
    }

    fn set(n: &[&str]) -> HashSet<String> {
        n.iter().map(|s| s.to_ascii_uppercase()).collect()
    }

    #[test]
    fn child_env_always_drops_session_markers() {
        let input = kv(&[
            ("PATH", r"C:\Windows"),
            ("CLAUDECODE", "1"),
            ("ClaudeCode", "1"),
            ("CLAUDE_SESSION_ID", "x"),
            ("claude_pid", "42"),
            ("CLAUDE_CODE_ENTRYPOINT", "cli"),
            ("claude_code_session_id", "x"),
            ("CLAUDE_CODE_CHILD_SESSION", "1"),
            ("CLAUDE_CODE_SSE_PORT", "1234"),
            ("CLAUDE_CODE_MESSAGING_SOCKET", "x"),
            ("CLAUDE_CODE_BRIDGE_SESSION_ID", "x"),
            ("CLAUDE_CODE_SESSION_ATTENDED", "1"),
            ("CLAUDECODE_X", "keep"),
            ("CLAUDE_CONFIG_DIR", r"D:\cfg"),
        ]);
        // Even when the user made them persistent, markers never leak.
        let persistent = set(&["CLAUDECODE", "CLAUDE_CODE_SSE_PORT", "CLAUDE_CODE_ENTRYPOINT"]);
        assert_eq!(
            names(child_env(input, &persistent)),
            tail(vec!["PATH", "CLAUDECODE_X", "CLAUDE_CONFIG_DIR"])
        );
    }

    #[test]
    fn child_env_drops_claude_code_tool_shell_settings_when_started_from_a_session() {
        // The app started from a Claude Code tool shell inherits what that
        // shell sets for its commands: no colors, no git editor or prompts.
        let shell = [
            ("CLAUDECODE", "1"),
            ("NO_COLOR", "1"),
            ("AI_AGENT", "claude-code_2-1-328_agent"),
            ("GIT_EDITOR", "true"),
            ("GIT_TERMINAL_PROMPT", "0"),
            ("GCM_INTERACTIVE", "never"),
            ("GIT_ASKPASS", ""),
            ("COREPACK_ENABLE_AUTO_PIN", "0"),
            ("PATH", "x"),
        ];
        assert_eq!(names(child_env(kv(&shell), &HashSet::new())), tail(vec!["PATH"]));
        // The user's own persistent ones stay.
        assert_eq!(
            names(child_env(kv(&shell), &set(&["NO_COLOR", "GIT_EDITOR"]))),
            tail(vec!["NO_COLOR", "GIT_EDITOR", "PATH"])
        );
        // Started any other way they are the user's (a shell profile) and stay.
        let own = [("NO_COLOR", "1"), ("GIT_EDITOR", "vim")];
        assert_eq!(names(child_env(kv(&own), &HashSet::new())), tail(vec!["NO_COLOR", "GIT_EDITOR"]));
    }

    #[test]
    fn child_env_keeps_users_persistent_claude_code_settings() {
        let input = kv(&[
            ("CLAUDE_CODE_GIT_BASH_PATH", r"C:\Git\bin\bash.exe"),
            ("Claude_Code_Use_Bedrock", "1"),
            ("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "8000"),
            ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
            ("CLAUDE_EFFORT", "high"),
            ("CLAUDE_CODE_SOMETHING_THE_PARENT_SET", "x"),
        ]);
        let persistent = set(&[
            "CLAUDE_CODE_GIT_BASH_PATH",
            "claude_code_use_bedrock",
            "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
        ]);
        assert_eq!(
            names(child_env(input.clone(), &persistent)),
            tail(vec![
                "CLAUDE_CODE_GIT_BASH_PATH",
                "Claude_Code_Use_Bedrock",
                "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
            ]),
            "CLAUDE_EFFORT and unknown CLAUDE_CODE_* came from the parent session"
        );
        let with_effort = set(&["CLAUDE_EFFORT"]);
        assert_eq!(names(child_env(input, &with_effort)), tail(vec!["CLAUDE_EFFORT"]));
    }

    #[cfg(unix)]
    fn pairs(v: Vec<(OsString, OsString)>) -> Vec<(String, String)> {
        v.into_iter().map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned())).collect()
    }

    /// The variables an AppImage runtime and its AppRun hooks set, plus the
    /// user's own ones they extend.
    #[cfg(unix)]
    const APPIMAGE_ENV: &[(&str, &str)] = &[
        ("APPDIR", "/tmp/.mount_aicstXyZ"),
        ("APPIMAGE", "/home/u/AI C-Station.AppImage"),
        ("ARGV0", "./AI C-Station.AppImage"),
        ("OWD", "/home/u"),
        ("HOME", "/home/u"),
        ("PATH", "/tmp/.mount_aicstXyZ/usr/bin:/usr/local/bin:/usr/bin"),
        ("LD_LIBRARY_PATH", "/tmp/.mount_aicstXyZ/usr/lib:/opt/mine/lib"),
        ("LD_PRELOAD", "/tmp/.mount_aicstXyZ/usr/lib/libhook.so"),
        ("XDG_DATA_DIRS", "/tmp/.mount_aicstXyZ/usr/share:/usr/share:/usr/local/share"),
        ("GDK_PIXBUF_MODULE_FILE", "/tmp/.mount_aicstXyZ/usr/lib/gdk-pixbuf-2.0/2.10.0/loaders.cache"),
        ("GDK_PIXBUF_MODULEDIR", "/tmp/.mount_aicstXyZ/usr/lib/gdk-pixbuf-2.0/2.10.0/loaders"),
        ("GIO_EXTRA_MODULES", "/tmp/.mount_aicstXyZ/usr/lib/gio/modules"),
        ("GIO_MODULE_DIR", "/tmp/.mount_aicstXyZ/usr/lib/gio/modules"),
        ("GSETTINGS_SCHEMA_DIR", "/tmp/.mount_aicstXyZ//usr/share/glib-2.0/schemas"),
        ("GST_PLUGIN_PATH", "/tmp/.mount_aicstXyZ/usr/lib/gstreamer-1.0"),
        ("GST_PLUGIN_SYSTEM_PATH_1_0", "/tmp/.mount_aicstXyZ/usr/lib/gstreamer-1.0"),
        ("GST_PLUGIN_SCANNER", "/tmp/.mount_aicstXyZ/usr/lib/gstreamer1.0/gst-plugin-scanner"),
        ("GTK_PATH", "/tmp/.mount_aicstXyZ//usr/lib/gtk-3.0"),
        ("GTK_EXE_PREFIX", "/tmp/.mount_aicstXyZ//usr"),
        ("GTK_DATA_PREFIX", "/tmp/.mount_aicstXyZ"),
        ("GTK_IM_MODULE_FILE", "/tmp/.mount_aicstXyZ/usr/lib/gtk-3.0/3.0.0/immodules.cache"),
        ("PYTHONHOME", "/tmp/.mount_aicstXyZ/usr"),
        ("PYTHONPATH", "/tmp/.mount_aicstXyZ/usr/lib/python3:/home/u/py"),
        ("PERLLIB", "/tmp/.mount_aicstXyZ/usr/share/perl5"),
        ("QT_PLUGIN_PATH", "/tmp/.mount_aicstXyZ/usr/plugins"),
        ("GTK_THEME", "Adwaita:dark"),
        ("PYTHONDONTWRITEBYTECODE", "1"),
        ("DISPLAY", ":0"),
        ("EDITOR", "/tmp/.mount_aicstXyZ-not-inside/vim"),
    ];

    #[cfg(unix)]
    #[test]
    fn child_env_drops_what_the_appimage_runtime_injected() {
        let out = pairs(child_env(kv(APPIMAGE_ENV), &HashSet::new()));
        assert_eq!(
            out,
            [
                ("HOME", "/home/u"),
                ("PATH", "/usr/local/bin:/usr/bin"),
                ("LD_LIBRARY_PATH", "/opt/mine/lib"),
                ("XDG_DATA_DIRS", "/usr/share:/usr/local/share"),
                ("PYTHONPATH", "/home/u/py"),
                ("DISPLAY", ":0"),
                ("EDITOR", "/tmp/.mount_aicstXyZ-not-inside/vim"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
        );
    }

    #[cfg(unix)]
    #[test]
    fn child_env_keeps_gtk_theme_without_the_appimage_gtk_hook() {
        // The GTK hook overwrites GTK_THEME and sets GTK_DATA_PREFIX to APPDIR;
        // without that marker GTK_THEME is the user's own and stays.
        let env = [("APPDIR", "/tmp/.mount_a"), ("APPIMAGE", "/x.AppImage"), ("GTK_THEME", "Yaru-dark")];
        assert_eq!(pairs(child_env(kv(&env), &HashSet::new())), [("GTK_THEME".to_string(), "Yaru-dark".to_string())]);
        // PYTHONDONTWRITEBYTECODE is only the AppRun's when it is "1".
        let env = [("APPDIR", "/tmp/.mount_a"), ("APPIMAGE", "/x.AppImage"), ("PYTHONDONTWRITEBYTECODE", "yes")];
        assert_eq!(names(child_env(kv(&env), &HashSet::new())), ["PYTHONDONTWRITEBYTECODE"]);
    }

    #[cfg(unix)]
    #[test]
    fn child_env_keeps_everything_outside_an_appimage() {
        // Without APPIMAGE nothing is an AppImage leftover; with an unusable
        // APPDIR only the runtime's own variables go.
        let no_appimage: Vec<_> = APPIMAGE_ENV.iter().copied().filter(|(k, _)| *k != "APPIMAGE").collect();
        assert_eq!(pairs(child_env(kv(&no_appimage), &HashSet::new())), pairs(kv(&no_appimage)));
        let root = [("APPDIR", "/"), ("APPIMAGE", "/x.AppImage"), ("LD_LIBRARY_PATH", "/usr/lib")];
        assert_eq!(names(child_env(kv(&root), &HashSet::new())), ["LD_LIBRARY_PATH"]);
        let relative = [("APPDIR", "rel"), ("APPIMAGE", "/x.AppImage"), ("LD_LIBRARY_PATH", "rel/lib")];
        assert_eq!(names(child_env(kv(&relative), &HashSet::new())), ["LD_LIBRARY_PATH"]);
        // The user's own LD_LIBRARY_PATH stays as it was.
        let mine = [("APPDIR", "/tmp/.mount_a"), ("APPIMAGE", "/x.AppImage"), ("LD_LIBRARY_PATH", "/opt/lib::/usr/lib")];
        assert_eq!(pairs(child_env(kv(&mine), &HashSet::new())), [("LD_LIBRARY_PATH".to_string(), "/opt/lib::/usr/lib".to_string())]);
    }

    #[cfg(unix)]
    #[test]
    fn child_env_keeps_non_utf8_entries_of_an_appimage_variable() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let vars = vec![
            (OsString::from("APPDIR"), OsString::from("/tmp/.mount_a")),
            (OsString::from("APPIMAGE"), OsString::from("/x.AppImage")),
            (OsString::from("LD_LIBRARY_PATH"), OsString::from_vec(b"/tmp/.mount_a/usr/lib:/opt/\xff/lib".to_vec())),
            (OsString::from("NAME_\u{e7}"), OsString::from_vec(b"keep \xfe as is".to_vec())),
        ];
        let out = child_env(vars, &HashSet::new());
        let bytes: Vec<(&[u8], &[u8])> = out.iter().map(|(k, v)| (k.as_bytes(), v.as_bytes())).collect();
        assert_eq!(
            bytes,
            [(&b"LD_LIBRARY_PATH"[..], &b"/opt/\xff/lib"[..]), ("NAME_\u{e7}".as_bytes(), &b"keep \xfe as is"[..])]
        );
    }

    #[cfg(unix)]
    #[test]
    fn child_env_falls_back_to_the_xdg_default_data_dirs() {
        let xdg = |v: &str| {
            let input = [("APPDIR", "/tmp/.mount_a"), ("APPIMAGE", "/x.AppImage"), ("XDG_DATA_DIRS", v)];
            pairs(child_env(kv(&input), &HashSet::new()))
        };
        let default = vec![("XDG_DATA_DIRS".to_string(), "/usr/local/share:/usr/share".to_string())];
        // The AppImage hook prepends its own dirs (and /usr/share) to what the user had.
        assert_eq!(xdg("/tmp/.mount_a/usr/share:/usr/share:"), default);
        assert_eq!(xdg("/tmp/.mount_a/usr/share"), default);
        assert_eq!(xdg("/tmp/.mount_a/usr/share:/usr/share:/opt/share"), [("XDG_DATA_DIRS".to_string(), "/usr/share:/opt/share".to_string())]);
        // Untouched by the AppImage: kept as the user set it.
        assert_eq!(xdg("/usr/share"), [("XDG_DATA_DIRS".to_string(), "/usr/share".to_string())]);
    }

    #[cfg(windows)]
    #[test]
    fn child_env_forbids_exe_lookup_in_the_current_directory() {
        let out = child_env(kv(&[("nodefaultcurrentdirectoryinexepath", "0"), ("PATH", "x")]), &HashSet::new());
        let v: Vec<(String, String)> =
            out.into_iter().map(|(k, v)| (k.to_string_lossy().into(), v.to_string_lossy().into())).collect();
        assert_eq!(v, vec![("PATH".to_string(), "x".to_string()), (NO_CWD_EXE.to_string(), "1".to_string())]);
    }

    #[test]
    fn spawned_child_does_not_see_claude_markers() {
        // Set in this process (unique name, removed below); the child must not
        // inherit it: an unknown CLAUDE_CODE_* that is not persistent.
        const VAR: &str = "CLAUDE_CODE_STATION_TEST_MARKER_7F3A9C";
        #[cfg(windows)]
        const SCRIPT: &str = "echo [%CLAUDE_CODE_STATION_TEST_MARKER_7F3A9C%] [%NoDefaultCurrentDirectoryInExePath%]";
        #[cfg(unix)]
        const SCRIPT: &str = "echo \"[${CLAUDE_CODE_STATION_TEST_MARKER_7F3A9C:-unset}]\"";
        std::env::set_var(VAR, "sizdi");
        let m = PtyManager::new();
        let (tx, rx) = mpsc::channel();
        let tx2 = tx.clone();
        let info = m
            .spawn_cmd(
                IDLE,
                &stub::run(SCRIPT).iter().map(String::as_str).collect::<Vec<_>>(),
                80,
                24,
                move |b| tx.send(Ev::Out(b.to_vec())).is_ok(),
                move |c| {
                    let _ = tx2.send(Ev::Exit(c));
                },
            )
            .unwrap();
        let text = collect_output(&m, info.id, &rx);
        std::env::remove_var(VAR);
        assert!(!text.contains("sizdi"), "marker leaked: {text:?}");
        #[cfg(windows)]
        {
            assert!(text.contains("[%CLAUDE_CODE_STATION_TEST_MARKER_7F3A9C%]"), "output: {text:?}");
            assert!(text.contains("[1]"), "NoDefaultCurrentDirectoryInExePath not set: {text:?}");
        }
        #[cfg(unix)]
        assert!(text.contains("[unset]"), "output: {text:?}");
    }

    /// Output until exit, answering ConPTY's cursor-position query.
    fn collect_output(m: &PtyManager, id: u32, rx: &mpsc::Receiver<Ev>) -> String {
        let mut text = String::new();
        loop {
            match rx.recv_timeout(T).expect("timed out") {
                Ev::Out(b) => {
                    text.push_str(&String::from_utf8_lossy(&b));
                    if text.contains("\x1b[6n") {
                        text = text.replace("\x1b[6n", "");
                        let _ = m.write(id, "\x1b[1;1R");
                    }
                }
                Ev::Exit(_) => return text,
            }
        }
    }

    const A: &str = "11111111-2222-4333-8444-555555555555";
    const B: &str = "aaaaaaaa-2222-4333-8444-555555555555";

    fn live(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn resume_guard_is_insert_or_refuse() {
        let t0 = Instant::now();
        let mut r = Resumed::default();
        let tok = r.try_hold(A, t0).unwrap();
        assert_eq!(r.try_hold(A, t0), Err(None), "spawn still in flight: no terminal yet");
        r.attach(A, tok, 7);
        assert_eq!(r.try_hold(A, t0), Err(Some(7)));
        assert_eq!(r.holder(A), Some(7));
        assert!(r.try_hold(B, t0).is_ok(), "another session is not blocked");
    }

    #[test]
    fn resume_guard_released_after_the_session_was_live_and_left() {
        let t0 = Instant::now();
        let mut r = Resumed::default();
        let tok = r.try_hold(A, t0).unwrap();
        r.attach(A, tok, 1);
        r.observe(&live(&[]), t0 + Duration::from_secs(2));
        assert_eq!(r.holder(A), Some(1), "not seen live yet: still starting");
        r.observe(&live(&[A]), t0 + Duration::from_secs(3));
        r.observe(&live(&[A]), t0 + Duration::from_secs(600));
        assert_eq!(r.holder(A), Some(1), "live: held however long it runs");
        // The user quit claude; PowerShell (-NoExit) keeps the terminal open.
        r.observe(&live(&[]), t0 + Duration::from_secs(601));
        assert_eq!(r.holder(A), None);
        assert!(r.try_hold(A, t0 + Duration::from_secs(602)).is_ok());
    }

    #[test]
    fn resume_guard_released_when_claude_never_shows_up() {
        let t0 = Instant::now();
        let mut r = Resumed::default();
        let tok = r.try_hold(A, t0).unwrap();
        r.attach(A, tok, 1);
        r.observe(&live(&[]), t0 + RESUME_START_GRACE - Duration::from_millis(1));
        assert_eq!(r.holder(A), Some(1));
        r.observe(&live(&[]), t0 + RESUME_START_GRACE);
        assert_eq!(r.holder(A), None, "claude failed to start");
    }

    #[test]
    fn resume_guard_exit_releases_only_its_own_hold() {
        let t0 = Instant::now();
        let mut r = Resumed::default();
        let old = r.try_hold(A, t0).unwrap();
        r.attach(A, old, 1);
        r.observe(&live(&[A]), t0);
        r.observe(&live(&[]), t0); // released while terminal 1 stays open
        let new = r.try_hold(A, t0).unwrap();
        r.attach(A, new, 2);
        r.release(A, old); // terminal 1 is closed later
        assert_eq!(r.holder(A), Some(2), "the newer terminal keeps its hold");
        r.release(A, new);
        assert_eq!(r.holder(A), None);
    }

    #[test]
    fn a_session_is_resumed_by_one_live_terminal_at_a_time() {
        const SID: &str = "11111111-2222-4333-8444-555555555555";
        let m = PtyManager::new();
        let dir = std::env::temp_dir();
        let args = stub::idle_args();
        let (tx, rx) = mpsc::channel();
        let start = |tx: mpsc::Sender<i32>| {
            m.spawn_resume_in(OsStr::new(IDLE), &args, &[], &dir, SID, 80, 24, |_| true, move |c| {
                let _ = tx.send(c);
            })
        };
        let first = start(tx.clone()).unwrap();
        assert_eq!(m.resume_terminal(SID), Some(first.id));
        assert_eq!(
            start(tx.clone()).unwrap_err(),
            format!("{}:{}", crate::errors::SESSION_RESUME_TERMINAL_OPEN, first.id)
        );
        // Another session is not blocked.
        let other = m
            .spawn_resume_in(OsStr::new(IDLE), &args, &[], &dir, "aaaaaaaa-2222-4333-8444-555555555555", 80, 24, |_| true, |_| {})
            .unwrap();
        m.kill(first.id).unwrap();
        rx.recv_timeout(T).expect("exit");
        let again = start(tx.clone()).unwrap();
        m.kill(again.id).unwrap();
        m.kill(other.id).unwrap();
        // A failed spawn does not leave the id behind.
        let bad = m.spawn_resume_in(OsStr::new("/yok/boyle-bir-program.exe"), &args, &[], &dir, "bbbbbbbb-2222-4333-8444-555555555555", 80, 24, |_| true, |_| {});
        assert!(bad.is_err());
        assert_eq!(m.resume_terminal("bbbbbbbb-2222-4333-8444-555555555555"), None);
    }

    #[test]
    fn resume_guard_follows_the_live_set_while_the_terminal_stays_open() {
        const SID: &str = "cccccccc-2222-4333-8444-555555555555";
        let m = PtyManager::new();
        let dir = std::env::temp_dir();
        let args = stub::idle_args();
        let start = || m.spawn_resume_in(OsStr::new(IDLE), &args, &[], &dir, SID, 80, 24, |_| true, |_| {});
        let first = start().unwrap();
        m.observe_live_at(&live(&[SID]), Instant::now());
        assert!(start().is_err(), "claude runs in the resume terminal");
        m.observe_live_at(&live(&[]), Instant::now());
        // claude quit; the -NoExit shell (terminal `first`) is still open.
        assert!(m.list().iter().any(|p| p.id == first.id));
        let second = start().expect("released once the session left the live set");
        m.kill(first.id).unwrap();
        m.kill(second.id).unwrap();
    }

    #[test]
    fn resize_failure_has_its_own_code() {
        assert_eq!(resize_failed("os"), "pty_resize_failed:os");
        assert_eq!(io_failed("os"), "pty_io:os", "write failures keep pty_io");
    }

    #[test]
    fn size_is_clamped() {
        let s = size(0, 5000);
        assert_eq!((s.cols, s.rows), (1, 1000));
    }

    #[test]
    fn caps_concurrent_ptys() {
        let m = PtyManager::new();
        let mut ids = Vec::new();
        for _ in 0..MAX_PTYS {
            assert_eq!(m.check_capacity(), Ok(()), "room left");
            ids.push(m.spawn_cmd(IDLE, IDLE_ARGS, 80, 24, |_| true, |_| {}).unwrap().id);
        }
        let full = crate::errors::with(crate::errors::PTY_LIMIT, MAX_PTYS);
        assert_eq!(m.check_capacity(), Err(full.clone()), "checked without spawning");
        assert_eq!(m.spawn_cmd(IDLE, IDLE_ARGS, 80, 24, |_| true, |_| {}).unwrap_err(), full);
        m.kill(ids.pop().unwrap()).unwrap();
        assert_eq!(m.check_capacity(), Ok(()), "a closed terminal frees a slot");
        for id in ids {
            m.kill(id).unwrap();
        }
    }

    #[test]
    fn paste_payload_strips_escapes() {
        assert_eq!(paste_payload("a\x1b[201~b").unwrap(), "\x1b[200~a[201~b\x1b[201~");
        assert_eq!(paste_payload("  bir\r\niki\rüç\n\tdört \n").unwrap(), "\x1b[200~  bir\niki\nüç\n\tdört\x1b[201~");
        assert_eq!(paste_payload("\n \n    kod();\n").unwrap(), "\x1b[200~    kod();\x1b[201~", "blank lines before go, indentation stays");
        assert_eq!(paste_payload(" bak").unwrap(), "\x1b[200~ bak\x1b[201~");
        assert_eq!(paste_payload("x\u{7f}\u{9b}31m\u{0}\u{7}y").unwrap(), "\x1b[200~x31my\x1b[201~", "DEL, C1 CSI, NUL, BEL dropped");
        assert_eq!(paste_payload("\x1b[201~\r").unwrap(), "\x1b[200~[201~\x1b[201~");
    }

    #[test]
    fn paste_payload_rejects_empty_and_large() {
        assert_eq!(paste_payload("").unwrap_err(), crate::errors::SEND_EMPTY);
        assert_eq!(paste_payload(" \r\n\t\x1b\u{7}").unwrap_err(), crate::errors::SEND_EMPTY);
        let max = "a".repeat(MAX_PASTE);
        assert_eq!(paste_payload(&max).unwrap(), format!("\x1b[200~{max}\x1b[201~"));
        assert_eq!(paste_payload(&format!("{max}b")).unwrap_err(), crate::errors::SEND_TOO_LARGE);
        // Counted after cleaning: dropped escapes do not count.
        assert!(paste_payload(&format!("{max}\x1b\x1b")).is_ok());
        assert_eq!(paste_payload(&"ğ".repeat(MAX_PASTE / 2 + 1)).unwrap_err(), crate::errors::SEND_TOO_LARGE, "bytes, not chars");
    }

    #[test]
    fn id_for_pid_finds_the_terminal_of_a_shell() {
        let m = PtyManager::new();
        let (tx, rx) = mpsc::channel();
        let info = m
            .spawn_cmd(IDLE, IDLE_ARGS, 80, 24, |_| true, move |c| {
                let _ = tx.send(c);
            })
            .unwrap();
        assert_eq!(m.id_for_pid(info.pid), Some(info.id));
        assert_eq!(m.id_for_pid(info.pid.wrapping_add(1)), None);
        assert_eq!(m.id_for_pid(0), None);
        m.kill(info.id).unwrap();
        rx.recv_timeout(T).unwrap();
        assert_eq!(m.id_for_pid(info.pid), None, "gone with its terminal");
    }
}
