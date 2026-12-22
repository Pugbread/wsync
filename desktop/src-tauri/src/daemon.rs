//! Sidecar daemon lifecycle (Design 3.2–3.3).
//!
//! One `wsync daemon start` child per served project, spawned **long-lived**:
//! the child *is* the daemon, not a launcher. The host keeps the handle so the
//! daemon dies with the app, drives `/manager-heartbeat` while the project is
//! served, and is the only place the per-project owner token ever exists. The
//! token is generated here, handed to the child through `WSYNC_OWNER_TOKEN`,
//! and never crosses the IPC boundary or reaches `state.json` (Design 11).
//!
//! Ownership rules the rest of the host relies on:
//!
//! * A child that answers `alreadyRunning: true` exits immediately and the
//!   daemon it found is **not ours**. The session is recorded so the UI can
//!   talk to it, but no handle is held and it is never killed — another
//!   desktop, a terminal, or launchd may own that process.
//! * The registry lock is never held across an await that can block on a child.
//!   `stop` removes its entry first and then runs the stop sequence, so the
//!   supervisor task that reaps the child can always take the lock.
//! * An *unexpected* end — the child exiting on its own, or three heartbeats in
//!   a row going unanswered — is the one thing this module reports on its own
//!   initiative, and it is reported loudly: a note in the project's daemon
//!   journal (the daemon cannot write one after a stack overflow), a
//!   `daemon:down`, and one OS notification per incident. A deliberate teardown
//!   sets `expected_exit` first and says nothing through this path.

use std::{
    collections::{HashMap, VecDeque},
    ffi::OsString,
    fmt::Write as _,
    future::Future,
    io::Write as _,
    path::{Path, PathBuf},
    pin::Pin,
    process::{ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tauri::{AppHandle, Emitter as _, Manager as _};
use tauri_plugin_notification::NotificationExt as _;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader},
    process::{Child, Command},
    sync::{oneshot, watch, Mutex},
    task::JoinHandle,
    time,
};

use crate::{
    error::{HostError, HostResult},
    loopback,
};

// -------------------------------------------------------------- constants --

/// Environment variable naming the daemon binary during development. Checked
/// before the bundled sidecar so a dev build can point at a freshly built
/// engine — or at `scripts/wsync-mock` — without repackaging.
pub(crate) const DAEMON_PATH_ENV: &str = "WSYNC_DAEMON_PATH";

/// The variable the spawn contract reserves for the owner capability token.
/// Named by `--owner-token-env` so the value itself never appears in argv.
pub(crate) const OWNER_TOKEN_ENV: &str = "WSYNC_OWNER_TOKEN";

/// How long the child gets to print its one JSON ready line.
const READY_TIMEOUT: Duration = Duration::from_secs(20);

/// Design 3.3: the daemon's manager watchdog runs on a 5-minute timeout with a
/// 30-second suspect grace, so a 60 s beat survives several missed ticks.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);

/// Consecutive heartbeat failures tolerated before the session is called down.
const HEARTBEAT_FAILURES_BEFORE_DOWN: u32 = 3;

/// Every loopback call the host makes is small and local; slower than this is a
/// hung daemon, not a slow one.
const HTTP_TIMEOUT: Duration = Duration::from_secs(4);

/// `/hello` is the reachability probe, so it gets a tighter budget than the
/// calls that ask the daemon to do work.
const HELLO_TIMEOUT: Duration = Duration::from_secs(2);

/// How long a daemon gets to exit on its own after an accepted `/stop`.
const STOP_GRACE: Duration = Duration::from_secs(3);

/// Total budget for the app-exit sweep, however many projects are served.
const SHUTDOWN_BUDGET: Duration = Duration::from_secs(6);

/// Lines of the child's stderr kept for diagnostics. Bounded so a looping
/// daemon cannot grow the host's memory.
const STDERR_TAIL_LINES: usize = 24;

/// Characters kept per stderr line, for the same reason: the line count alone
/// does not bound a daemon that prints one enormous line.
const STDERR_LINE_CHARS: usize = 500;

/// How long an unexpected exit waits for the stderr reader to reach EOF before
/// the tail is read. A Rust stack overflow's message is the very last thing the
/// process writes, so reading the tail the moment `wait()` returns can miss
/// exactly the line that explains the death. Bounded, because a grandchild that
/// inherited the pipe can hold it open indefinitely.
const STDERR_DRAIN_GRACE: Duration = Duration::from_millis(500);

/// Characters of reason an OS notification carries. Banners truncate long
/// bodies unpredictably, so the host cuts first, at a known place.
const ALERT_REASON_CHARS: usize = 160;

/// `DaemonLog::note`'s timestamp layout in the engine (`src/daemon.rs`). The
/// notes this host appends must be indistinguishable from the daemon's own.
const JOURNAL_STAMP_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

/// The journal prefixes the engine parses (`MANAGER_*_NOTE` in `src/daemon.rs`).
/// A contract, not wording: `wsync daemon logs` keys on them.
const JOURNAL_EXIT_NOTE: &str = "Manager: daemon exited unexpectedly";
const JOURNAL_HEARTBEAT_NOTE: &str = "Manager: heartbeat lost";
const JOURNAL_STDERR_NOTE: &str = "Manager: stderr | ";

/// The daemon routes the webview's data layer may reach through the host
/// (Design 5.2). Not a proxy: an exact-path allowlist, GET only, and the target
/// is always the loopback daemon of a project this host is tracking.
///
/// `/choice/source` is the row-level read behind the staging list's inline diff
/// (Design 7.3): one divergence row's two sides, ≤256 KiB each, fetched only
/// for the row a user opened. It is a read of a frozen set — it cannot stage,
/// resolve or change anything — which is why it belongs on this side of the
/// line and not on the write allowlist.
///
/// `/backlog` is the disk content that lost to Studio: sync never asks a
/// question, so what is left is a list of recoverable losers, read here and
/// acted on through the write allowlist below.
const READABLE_ROUTES: &[&str] = &["/hello", "/backlog"];

/// The routes the data layer may *write*, and the cap on each one's body.
///
/// Same exact-path model as the read allowlist — adding a capability means
/// adding a row here, never widening a pattern — plus a per-route byte cap, so
/// a looping view cannot hand the engine an unbounded document. The caps are
/// the contract's own bounds with envelope headroom, not round numbers picked
/// for comfort:
///
/// * `/backlog/restore` — `{id}`: one short string. Puts one entry back on
///   disk and pushes it to Studio.
/// * `/backlog/drop` — `{id}` or `{all: true}`: forgets without restoring.
const WRITABLE_ROUTES: &[(&str, usize)] = &[("/backlog/restore", 4 * 1024), ("/backlog/drop", 4 * 1024)];

// --------------------------------------------------------- serialized types --

/// One served project's daemon as the frontend sees it (Design 8.3).
///
/// Deliberately does **not** carry the owner token: `state.json` is a plain
/// file and the webview is the least trusted part of the app.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DaemonSession {
    pub(crate) project_id: String,
    pub(crate) port: u16,
    pub(crate) base: String,
    pub(crate) pid: u32,
    pub(crate) boot_id: String,
    pub(crate) ok: bool,
    /// True when a matching daemon already existed. The app talks to it but
    /// does not own it: no handle, no kill, and stopping it is a request.
    pub(crate) already_running: bool,
    /// False exactly when `already_running` is true — i.e. we hold no handle.
    pub(crate) managed: bool,
    pub(crate) project: String,
    pub(crate) canonical_project: String,
    pub(crate) started_at: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DaemonStatus {
    pub(crate) project_id: String,
    /// Always true from wave 2 on: the command does real work. It stays in the
    /// payload because the frontend still branches on it for older hosts.
    pub(crate) supported: bool,
    /// `serving` · `unreachable` · `foreign` · `stopped`.
    pub(crate) state: &'static str,
    pub(crate) detail: String,
    pub(crate) running: bool,
    pub(crate) port: Option<u16>,
    pub(crate) boot_id: Option<String>,
    /// `None` is the honest answer from `/hello`, which does not report the
    /// Studio link — plugin presence arrives on the WS `plugin-status` topic.
    /// A daemon that does report it is passed straight through.
    pub(crate) plugin_connected: Option<bool>,
    pub(crate) session: Option<DaemonSession>,
    /// The raw `/hello` document when the probe answered, so the Projects view
    /// can show gameId/placeIds without a second round trip.
    pub(crate) hello: Option<Value>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DaemonResponse {
    pub(crate) status: u16,
    pub(crate) ok: bool,
    /// Parsed JSON when the daemon sent JSON, otherwise `None` and `text` holds
    /// the body. A 404 is a response, not an error: the caller decides.
    pub(crate) body: Option<Value>,
    pub(crate) text: Option<String>,
}

// ------------------------------------------------------------- ready line --

/// The one line the spawn contract promises on stdout.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadyLine {
    ok: bool,
    port: Option<u16>,
    pid: Option<u32>,
    boot_id: Option<String>,
    project: Option<String>,
    canonical_project: Option<String>,
    #[serde(default)]
    already_running: bool,
    error: Option<Value>,
}

/// A parsed, validated success line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ready {
    pub(crate) port: u16,
    pub(crate) pid: u32,
    pub(crate) boot_id: String,
    pub(crate) project: String,
    pub(crate) canonical_project: String,
    pub(crate) already_running: bool,
}

/// Parse the daemon's ready line.
///
/// Failures are typed rather than prose-matched: `{"ok":false,…}` is the
/// daemon's own refusal and keeps its message; anything else is a protocol
/// violation and says so.
pub(crate) fn parse_ready_line(line: &str) -> HostResult<Ready> {
    let line = line.trim();
    if line.is_empty() {
        return Err(HostError::protocol("the daemon printed an empty ready line"));
    }

    let parsed: ReadyLine = serde_json::from_str(line).map_err(|error| {
        HostError::protocol(format!(
            "the daemon's first stdout line was not the expected JSON ({error}): {}",
            truncate(line, 200)
        ))
    })?;

    if !parsed.ok {
        return Err(HostError::daemon(
            parsed
                .error
                .as_ref()
                .map(render_error)
                .unwrap_or_else(|| "the daemon refused to start and gave no reason".to_string()),
        ));
    }

    let port = parsed
        .port
        .filter(|port| *port != 0)
        .ok_or_else(|| HostError::protocol("the daemon's ready line carried no port"))?;
    let pid = parsed
        .pid
        .ok_or_else(|| HostError::protocol("the daemon's ready line carried no pid"))?;
    let boot_id = parsed
        .boot_id
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| HostError::protocol("the daemon's ready line carried no bootId"))?;

    Ok(Ready {
        port,
        pid,
        boot_id,
        project: parsed.project.unwrap_or_default(),
        canonical_project: parsed.canonical_project.unwrap_or_default(),
        already_running: parsed.already_running,
    })
}

/// `error` may be a string or a `{code, message}` object; render both readably.
fn render_error(error: &Value) -> String {
    match error {
        Value::String(message) => message.clone(),
        Value::Object(map) => {
            let message = map
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| map.get("error").and_then(Value::as_str));
            let code = map.get("code").and_then(Value::as_str);
            match (code, message) {
                (Some(code), Some(message)) => format!("{message} ({code})"),
                (None, Some(message)) => message.to_string(),
                (Some(code), None) => code.to_string(),
                (None, None) => error.to_string(),
            }
        }
        other => other.to_string(),
    }
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let head: String = text.chars().take(limit).collect();
    format!("{head}…")
}

// -------------------------------------------------------------- owner token --

/// 32 CSPRNG bytes, lowercase hex (Design 11). One per project serve — never
/// reused across projects or across restarts of the same project.
pub(crate) fn generate_owner_token() -> HostResult<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|error| HostError::io(format!("could not read secure randomness: {error}")))?;
    let mut token = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(token, "{byte:02x}");
    }
    Ok(token)
}

// ----------------------------------------------------------- binary lookup --

/// Where the `wsync` engine binary lives for this build.
///
/// `WSYNC_DAEMON_PATH` wins so a dev build can point at a fresh `cargo build`
/// or at the mock; otherwise the bundled sidecar sits next to the app
/// executable, where Tauri's `externalBin` copies it with the target-triple
/// suffix stripped. There is deliberately **no** guess at `../target/debug`: a
/// silently-wrong binary is worse than an error that says what to set.
pub(crate) fn resolve_binary() -> HostResult<PathBuf> {
    resolve_binary_from(std::env::var_os(DAEMON_PATH_ENV), bundled_sidecar())
}

fn resolve_binary_from(
    override_path: Option<OsString>,
    bundled: Option<PathBuf>,
) -> HostResult<PathBuf> {
    if let Some(raw) = override_path {
        let path = PathBuf::from(&raw);
        if !path.is_file() {
            return Err(HostError::invalid_argument(format!(
                "{DAEMON_PATH_ENV} points at {}, which is not a file",
                path.display()
            )));
        }
        return Ok(path);
    }

    if let Some(bundled) = bundled {
        // `build.rs` stages an empty placeholder in debug builds so the shell
        // compiles before the engine exists. Spawning that would fail in a
        // confusing way, so treat zero bytes as "no sidecar".
        let usable = std::fs::metadata(&bundled)
            .map(|meta| meta.is_file() && meta.len() > 0)
            .unwrap_or(false);
        if usable {
            return Ok(bundled);
        }
    }

    Err(HostError::unavailable(format!(
        "no WSync engine binary is available.\n\
         Release builds carry it as a bundled sidecar. For a dev build, point \
         {DAEMON_PATH_ENV} at one:\n  \
         cargo build -p wsync && export {DAEMON_PATH_ENV}=\"$PWD/target/debug/wsync\"\n\
         or, to run against the mock daemon:\n  \
         export {DAEMON_PATH_ENV}=\"$PWD/desktop/scripts/wsync-mock\""
    )))
}

fn bundled_sidecar() -> Option<PathBuf> {
    let executable = std::env::current_exe().ok()?;
    let directory = executable.parent()?;
    let name = if cfg!(target_os = "windows") {
        "wsync.exe"
    } else {
        "wsync"
    };
    Some(directory.join(name))
}

// -------------------------------------------------------- stop orchestration --

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
type Killer = Box<dyn FnOnce() -> BoxFuture<()> + Send>;
type Waiter = Box<dyn FnOnce() -> BoxFuture<bool> + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopOutcome {
    /// `/stop` was accepted and the process went away inside the grace window.
    Graceful,
    /// `/stop` was accepted but the process outlived the grace window.
    KilledAfterTimeout,
    /// `/stop` failed; the handle was killed as the last resort.
    KilledAfterError,
    /// `/stop` was accepted for a daemon we do not own — nothing to fall back to.
    Requested,
    /// `/stop` failed and we hold no handle. The daemon is still out there.
    Failed,
}

impl StopOutcome {
    /// The stable name the frontend branches on. Written out rather than
    /// derived from `Debug`, so renaming a variant cannot silently change the
    /// wire value the UI reads.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Graceful => "graceful",
            Self::KilledAfterTimeout => "killed-after-timeout",
            Self::KilledAfterError => "killed-after-error",
            Self::Requested => "requested",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct StopReport {
    pub(crate) outcome: StopOutcome,
    pub(crate) stop_error: Option<String>,
}

/// The stop sequence, factored out so its ordering is testable without a
/// process: request `/stop`, wait briefly, and only then fall back to the kill.
///
/// `kill` is `None` for a daemon we do not own, which turns the fallback off
/// entirely — killing a process another manager owns is not ours to do.
pub(crate) async fn stop_with_fallback<S, W, K>(
    stop: S,
    wait_exit: W,
    kill: Option<K>,
) -> StopReport
where
    S: FnOnce() -> BoxFuture<Result<(), String>>,
    W: FnOnce() -> BoxFuture<bool>,
    K: FnOnce() -> BoxFuture<()>,
{
    let stop_error = stop().await.err();

    let outcome = match (stop_error.is_none(), kill) {
        (true, Some(kill)) => {
            if wait_exit().await {
                StopOutcome::Graceful
            } else {
                kill().await;
                StopOutcome::KilledAfterTimeout
            }
        }
        (true, None) => StopOutcome::Requested,
        // A daemon that would not take `/stop` will not take a grace period
        // either; the kill is the whole remaining plan.
        (false, Some(kill)) => {
            kill().await;
            StopOutcome::KilledAfterError
        }
        (false, None) => StopOutcome::Failed,
    };

    StopReport {
        outcome,
        stop_error,
    }
}

// ------------------------------------------------------------------ registry --

/// The live child of one served project. Split from the registry entry so the
/// supervisor task owns the `Child` outright and nothing else has to lock it:
/// the kill channel and the exit watch are the whole interface.
struct ChildControl {
    kill: Option<oneshot::Sender<()>>,
    exited: watch::Receiver<bool>,
}

struct Entry {
    session: DaemonSession,
    owner_token: String,
    child: Option<ChildControl>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    /// Set before a deliberate teardown so the supervisor stays quiet and the
    /// requester owns the single `daemon:down` the frontend sees.
    expected_exit: Arc<AtomicBool>,
    tasks: Vec<JoinHandle<()>>,
}

impl Entry {
    fn abort_tasks(&mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }
}

pub(crate) struct DaemonRegistry {
    entries: Mutex<HashMap<String, Entry>>,
    /// Serializes starts so two clicks on the same toggle cannot race two
    /// children into existence. Starts are rare and fast, so a global gate is
    /// simpler than per-project bookkeeping and cannot deadlock.
    start_gate: Mutex<()>,
    events: Arc<dyn DaemonEvents>,
    /// Set only by tests, which point the registry at a scripted child instead
    /// of the real engine. `None` resolves the binary at start time.
    binary: Option<PathBuf>,
}

impl DaemonRegistry {
    pub(crate) fn new(events: Arc<dyn DaemonEvents>) -> Self {
        Self::with_binary(events, None)
    }

    fn with_binary(events: Arc<dyn DaemonEvents>, binary: Option<PathBuf>) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            start_gate: Mutex::new(()),
            events,
            binary,
        }
    }

    // --------------------------------------------------------------- start --

    pub(crate) async fn start(
        &self,
        project_id: &str,
        project_path: &str,
        data_dir: &Path,
        port: Option<u16>,
    ) -> HostResult<DaemonSession> {
        let _gate = self.start_gate.lock().await;

        // Already serving and still answering? Hand back the session we have
        // rather than spawning a second child for the same project.
        if let Some(existing) = self.session_of(project_id).await {
            if hello(existing.port).await.is_ok() {
                return Ok(existing);
            }
            // Recorded but gone. Drop it before starting a replacement.
            self.forget(project_id).await;
        }

        let binary = match &self.binary {
            Some(path) => path.clone(),
            None => resolve_binary()?,
        };
        let token = generate_owner_token()?;

        let mut command = Command::new(&binary);
        command.arg("daemon").arg("start");
        command.arg("--project").arg(project_path);
        if let Some(port) = port {
            command.arg("--port").arg(port.to_string());
        }
        command.arg("--managed-by").arg("desktop");
        command.arg("--owner-token-env").arg(OWNER_TOKEN_ENV);
        command.arg("--data-dir").arg(data_dir);
        command.arg("--raw");
        command.env(OWNER_TOKEN_ENV, &token);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Belt and braces beside the explicit kill paths: a dropped handle
            // must never leave an orphan daemon holding a port.
            .kill_on_drop(true);

        let mut child = command
            .spawn()
            .map_err(|error| HostError::io(format!("could not run {}: {error}", binary.display())))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HostError::io("the daemon child had no stdout"))?;
        let stderr = child.stderr.take();

        let mut lines = BufReader::new(stdout).lines();
        let ready = match time::timeout(READY_TIMEOUT, lines.next_line()).await {
            Err(_elapsed) => {
                let _ = child.start_kill();
                let detail = read_stderr(stderr).await;
                return Err(HostError::timeout(format!(
                    "the daemon did not report itself within {}s{}",
                    READY_TIMEOUT.as_secs(),
                    suffix(&detail)
                )));
            }
            Ok(Err(error)) => {
                let _ = child.start_kill();
                return Err(HostError::io(format!(
                    "could not read the daemon's ready line: {error}"
                )));
            }
            Ok(Ok(None)) => {
                // Clean EOF with no line: the child died. Its exit status and
                // stderr are the only diagnostic there is, so surface both.
                let detail = read_stderr(stderr).await;
                let code = child
                    .wait()
                    .await
                    .ok()
                    .and_then(|status| status.code())
                    .map(|code| format!(" (exit code {code})"))
                    .unwrap_or_default();
                return Err(HostError::daemon(format!(
                    "the daemon exited without reporting itself{code}{}",
                    suffix(&detail)
                )));
            }
            Ok(Ok(Some(line))) => match parse_ready_line(&line) {
                Ok(ready) => ready,
                Err(mut error) => {
                    let _ = child.start_kill();
                    let detail = read_stderr(stderr).await;
                    error.message = format!("{}{}", error.message, suffix(&detail));
                    return Err(error);
                }
            },
        };

        let session = DaemonSession {
            project_id: project_id.to_string(),
            port: ready.port,
            base: format!("http://127.0.0.1:{}", ready.port),
            pid: ready.pid,
            boot_id: ready.boot_id.clone(),
            ok: true,
            already_running: ready.already_running,
            managed: !ready.already_running,
            project: if ready.project.is_empty() {
                project_path.to_string()
            } else {
                ready.project.clone()
            },
            canonical_project: ready.canonical_project.clone(),
            started_at: epoch_millis(),
        };

        let stderr_tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let expected_exit = Arc::new(AtomicBool::new(false));
        let mut tasks = Vec::new();

        // Keep both pipes drained: a child blocked writing to a full pipe is a
        // hang with no error message.
        tasks.push(tokio::spawn(async move {
            while let Ok(Some(_line)) = lines.next_line().await {}
        }));
        // Fires when the stderr reader reaches EOF — or is dropped unsent, when
        // there is no stderr at all — so the supervisor knows the tail is whole.
        let (stderr_done_tx, stderr_done) = oneshot::channel::<()>();
        if let Some(stderr) = stderr {
            let tail = Arc::clone(&stderr_tail);
            tasks.push(tokio::spawn(async move {
                // Split on raw bytes rather than `lines()`: one invalid UTF-8
                // byte would end a `lines()` loop, and with it the draining.
                let mut segments = BufReader::new(stderr).split(b'\n');
                while let Ok(Some(bytes)) = segments.next_segment().await {
                    let line = clean_stderr_line(&String::from_utf8_lossy(&bytes));
                    if line.is_empty() {
                        continue;
                    }
                    let mut tail = tail.lock().await;
                    if tail.len() == STDERR_TAIL_LINES {
                        tail.pop_front();
                    }
                    tail.push_back(line);
                }
                let _ = stderr_done_tx.send(());
            }));
        }

        let reporter = Reporter {
            events: Arc::clone(&self.events),
            project_id: project_id.to_string(),
            boot_id: ready.boot_id.clone(),
            // A daemon somebody else manages keeps its own journal; this host
            // is not its manager and must not write `Manager:` notes into it.
            journal: (!ready.already_running).then(|| JournalTarget {
                data_dir: data_dir.to_path_buf(),
                // The engine keys the journal on the canonical project; the
                // path we were given is the only fallback there is.
                canonical_project: if ready.canonical_project.is_empty() {
                    project_path.to_string()
                } else {
                    ready.canonical_project.clone()
                },
            }),
            stderr_tail: Arc::clone(&stderr_tail),
            expected_exit: Arc::clone(&expected_exit),
            down_reported: Arc::new(AtomicBool::new(false)),
        };

        let child_control = if ready.already_running {
            // Per the contract this child has already exited and the daemon it
            // found belongs to somebody else. Reap it and hold nothing.
            tasks.push(tokio::spawn(async move {
                let _ = child.wait().await;
            }));
            None
        } else {
            let (kill_tx, kill_rx) = oneshot::channel::<()>();
            let (exited_tx, exited_rx) = watch::channel(false);
            tasks.push(spawn_supervisor(
                child,
                kill_rx,
                exited_tx,
                stderr_done,
                reporter.clone(),
            ));
            Some(ChildControl {
                kill: Some(kill_tx),
                exited: exited_rx,
            })
        };

        tasks.push(spawn_heartbeat(
            session.clone(),
            token.clone(),
            child_control.as_ref().map(|control| control.exited.clone()),
            reporter,
        ));

        self.entries.lock().await.insert(
            project_id.to_string(),
            Entry {
                session: session.clone(),
                owner_token: token,
                child: child_control,
                stderr_tail,
                expected_exit,
                tasks,
            },
        );

        self.events.up(&session);
        Ok(session)
    }

    // ---------------------------------------------------------------- stop --

    pub(crate) async fn stop(&self, project_id: &str) -> HostResult<StopReport> {
        // Take the entry out *first*: the stop sequence awaits the child's
        // exit, and the supervisor that observes that exit needs this lock.
        let Some(mut entry) = self.entries.lock().await.remove(project_id) else {
            return Err(HostError::unavailable(format!(
                "no daemon is being tracked for {project_id}"
            )));
        };
        entry.expected_exit.store(true, Ordering::SeqCst);

        let port = entry.session.port;
        let token = entry.owner_token.clone();
        let boot_id = entry.session.boot_id.clone();

        let stop = move || -> BoxFuture<Result<(), String>> {
            Box::pin(async move {
                post_json(
                    port,
                    "/stop",
                    &serde_json::json!({ "bootId": boot_id, "token": token }),
                )
                .await
                .map(|_| ())
            })
        };

        let (wait_exit, kill): (Waiter, Option<Killer>) = match entry.child.take() {
            Some(ChildControl { kill, exited }) => {
                let mut waiting = exited.clone();
                let waiter: Waiter = Box::new(move || {
                    Box::pin(async move {
                        if *waiting.borrow_and_update() {
                            return true;
                        }
                        time::timeout(STOP_GRACE, waiting.changed()).await.is_ok()
                    })
                });
                let mut killing = exited;
                let killer: Killer = Box::new(move || {
                    Box::pin(async move {
                        if let Some(kill) = kill {
                            let _ = kill.send(());
                        }
                        // Give the supervisor a moment to reap before the task
                        // is aborted, so no zombie outlives the app.
                        let _ = time::timeout(STOP_GRACE, killing.changed()).await;
                    })
                });
                (waiter, Some(killer))
            }
            None => (Box::new(|| Box::pin(async { true })), None),
        };

        let report = stop_with_fallback(stop, wait_exit, kill).await;
        entry.abort_tasks();

        let detail = match (report.outcome, &report.stop_error) {
            (StopOutcome::Graceful, _) => "The daemon shut down.".to_string(),
            (StopOutcome::Requested, _) => {
                "Stop was requested; that daemon is managed elsewhere.".to_string()
            }
            (StopOutcome::KilledAfterTimeout, _) => format!(
                "The daemon did not exit within {}s and was terminated.",
                STOP_GRACE.as_secs()
            ),
            (StopOutcome::KilledAfterError, Some(error)) => {
                format!("Stop failed ({error}); the daemon was terminated.")
            }
            (StopOutcome::KilledAfterError, None) => {
                "Stop failed; the daemon was terminated.".to_string()
            }
            (StopOutcome::Failed, Some(error)) => format!("Stop failed: {error}"),
            (StopOutcome::Failed, None) => "Stop failed.".to_string(),
        };
        emit_down(
            &self.events,
            project_id,
            "stopped",
            &detail,
            Some(&entry.session.boot_id),
        );

        if report.outcome == StopOutcome::Failed {
            return Err(HostError::daemon(detail));
        }
        Ok(report)
    }

    /// Best-effort teardown on app exit (Design 3.3: handles are kept so the
    /// daemons die with the app). `/manager-close` first — the manager going
    /// away is exactly what that route means — then the kill.
    pub(crate) async fn shutdown_all(&self) {
        let entries: Vec<(String, Entry)> = {
            let mut guard = self.entries.lock().await;
            guard.drain().collect()
        };
        if entries.is_empty() {
            return;
        }

        let sweep = async move {
            for (_project_id, mut entry) in entries {
                entry.expected_exit.store(true, Ordering::SeqCst);
                let _ = post_json(
                    entry.session.port,
                    "/manager-close",
                    &serde_json::json!({ "token": entry.owner_token }),
                )
                .await;
                if let Some(control) = entry.child.take() {
                    if let Some(kill) = control.kill {
                        let _ = kill.send(());
                    }
                    let mut exited = control.exited;
                    if !*exited.borrow_and_update() {
                        let _ = time::timeout(STOP_GRACE, exited.changed()).await;
                    }
                }
                entry.abort_tasks();
            }
        };
        let _ = time::timeout(SHUTDOWN_BUDGET, sweep).await;
    }

    // -------------------------------------------------------------- status --

    pub(crate) async fn status(&self, project_id: &str) -> DaemonStatus {
        let Some(session) = self.session_of(project_id).await else {
            return DaemonStatus {
                project_id: project_id.to_string(),
                supported: true,
                state: "stopped",
                detail: "No daemon is running for this project.".to_string(),
                running: false,
                port: None,
                boot_id: None,
                plugin_connected: None,
                session: None,
                hello: None,
            };
        };

        match hello(session.port).await {
            Ok(hello) => {
                let reported = hello.get("bootId").and_then(Value::as_str);
                let plugin_connected = hello.get("pluginConnected").and_then(Value::as_bool);
                if reported.is_none_or(|id| id == session.boot_id) {
                    DaemonStatus {
                        project_id: project_id.to_string(),
                        supported: true,
                        state: "serving",
                        detail: format!("Serving on 127.0.0.1:{}.", session.port),
                        running: true,
                        port: Some(session.port),
                        boot_id: Some(session.boot_id.clone()),
                        plugin_connected,
                        session: Some(session),
                        hello: Some(hello),
                    }
                } else {
                    // Something else took the port. Say so rather than drawing
                    // a green dot for a daemon that is not ours.
                    DaemonStatus {
                        project_id: project_id.to_string(),
                        supported: true,
                        state: "foreign",
                        detail: format!(
                            "Another daemon answers on 127.0.0.1:{} (boot id {}).",
                            session.port,
                            reported.unwrap_or("unknown")
                        ),
                        running: false,
                        port: Some(session.port),
                        boot_id: Some(session.boot_id.clone()),
                        plugin_connected: None,
                        session: Some(session),
                        hello: Some(hello),
                    }
                }
            }
            Err(error) => {
                let tail = self.stderr_tail(project_id).await;
                DaemonStatus {
                    project_id: project_id.to_string(),
                    supported: true,
                    state: "unreachable",
                    detail: format!(
                        "The daemon on 127.0.0.1:{} is not answering: {error}{}",
                        session.port,
                        suffix(&tail)
                    ),
                    running: false,
                    port: Some(session.port),
                    boot_id: Some(session.boot_id.clone()),
                    plugin_connected: None,
                    session: Some(session),
                    hello: None,
                }
            }
        }
    }

    // ------------------------------------------------------------ requests --

    /// Authenticated read against a served project's daemon.
    ///
    /// The host makes this call, not the webview, for two reasons: the owner
    /// token stays in the host, and a native loopback client carries no
    /// `Origin`, so it lands on the daemon's un-gated path rather than the
    /// browser-origin one (Design 5.2).
    pub(crate) async fn request(&self, project_id: &str, route: &str) -> HostResult<DaemonResponse> {
        let route = validate_route(route)?;
        let session = self.session_of(project_id).await.ok_or_else(|| {
            HostError::unavailable(format!("no daemon is being tracked for {project_id}"))
        })?;

        let response = loopback::get(session.port, &route, HTTP_TIMEOUT)
            .await
            .map_err(|error| HostError::daemon(format!("{route} failed: {error}")))?;

        Ok(into_daemon_response(response))
    }

    /// Authenticated write against a served project's daemon.
    ///
    /// Everything `request` says about the transport holds here too — the token
    /// stays in the host, and no `Origin` header means the daemon's un-gated
    /// loopback path (Design 5.2). What is different is the blast radius, so
    /// this side is narrower still: an exact-path allowlist with **no query
    /// string**, a JSON object body (never a bare array or scalar), and a
    /// per-route byte cap checked before a socket is opened.
    ///
    /// Like the read side, a non-2xx answer is returned rather than thrown: the
    /// divergence flow has to *see* a 409 to know the choice was resolved
    /// elsewhere, and a 404 to know a conflict id is already gone.
    pub(crate) async fn post(
        &self,
        project_id: &str,
        route: &str,
        body: Value,
    ) -> HostResult<DaemonResponse> {
        let (route, cap) = validate_post_route(route)?;
        if !body.is_object() {
            return Err(HostError::invalid_argument(format!(
                "{route} takes a JSON object body"
            )));
        }

        let encoded = serde_json::to_vec(&body)
            .map_err(|error| HostError::invalid_argument(format!("unserializable body: {error}")))?;
        if encoded.len() > cap {
            return Err(HostError::invalid_argument(format!(
                "{route} bodies are capped at {cap} bytes; this one was {}",
                encoded.len()
            )));
        }

        let session = self.session_of(project_id).await.ok_or_else(|| {
            HostError::unavailable(format!("no daemon is being tracked for {project_id}"))
        })?;

        let response = loopback::post_json(session.port, route, &body, HTTP_TIMEOUT)
            .await
            .map_err(|error| HostError::daemon(format!("{route} failed: {error}")))?;

        Ok(into_daemon_response(response))
    }

    // ------------------------------------------------------------- helpers --

    /// A broker can serve a place before the webview receives events. Supply
    /// only the IDs at boot, then let the usual status check verify each one.
    pub(crate) async fn tracked_project_ids(&self) -> Vec<String> {
        let mut ids: Vec<_> = self.entries.lock().await.keys().cloned().collect();
        ids.sort_unstable();
        ids
    }

    pub(crate) async fn session_of(&self, project_id: &str) -> Option<DaemonSession> {
        self.entries
            .lock()
            .await
            .get(project_id)
            .map(|entry| entry.session.clone())
    }

    async fn stderr_tail(&self, project_id: &str) -> String {
        let tail = {
            let guard = self.entries.lock().await;
            guard
                .get(project_id)
                .map(|entry| Arc::clone(&entry.stderr_tail))
        };
        match tail {
            Some(tail) => tail
                .lock()
                .await
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n"),
            None => String::new(),
        }
    }

    /// Drop a session we can no longer reach, quietly: the caller is about to
    /// replace it and will emit the transition itself.
    async fn forget(&self, project_id: &str) {
        if let Some(mut entry) = self.entries.lock().await.remove(project_id) {
            entry.expected_exit.store(true, Ordering::SeqCst);
            if let Some(control) = entry.child.take() {
                if let Some(kill) = control.kill {
                    let _ = kill.send(());
                }
            }
            entry.abort_tasks();
        }
    }

}

/// Probe a daemon's identity. Short timeout on purpose: this is the reachability
/// check, and a daemon that cannot answer it in two seconds is not serving.
async fn hello(port: u16) -> Result<Value, String> {
    let response = loopback::get(port, "/hello", HELLO_TIMEOUT).await?;
    if !response.is_success() {
        return Err(format!("/hello answered {}", response.status));
    }
    response
        .json()
        .ok_or_else(|| "/hello did not answer with JSON".to_string())
}

/// Where an unexpected end of a daemon this host manages is written down.
#[derive(Clone)]
struct JournalTarget {
    /// The directory the child was given as `--data-dir`.
    data_dir: PathBuf,
    canonical_project: String,
}

/// What the supervisor and the heartbeat share to report an *unexpected* end:
/// who to tell, where the journal is, the stderr evidence, and the two flags
/// that keep a deliberate stop quiet and one incident down to one alert.
#[derive(Clone)]
struct Reporter {
    events: Arc<dyn DaemonEvents>,
    project_id: String,
    boot_id: String,
    /// `None` for an adopted daemon: its journal belongs to its own manager.
    journal: Option<JournalTarget>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    /// The entry's flag: set before any deliberate teardown.
    expected_exit: Arc<AtomicBool>,
    /// Set by whichever task reports the incident first. A heartbeat that is
    /// lost and then a process that exits are one incident, not two alerts;
    /// the heartbeat clears it again if the daemon starts answering.
    down_reported: Arc<AtomicBool>,
}

impl Reporter {
    async fn stderr_snapshot(&self) -> Vec<String> {
        self.stderr_tail.lock().await.iter().cloned().collect()
    }

    /// Journal first, so the evidence is on disk before anyone is told to go
    /// and look; then `daemon:down`; then, for the first report of an
    /// incident only, the OS alert. Quiet if a deliberate stop got here first.
    fn report(&self, reason: &str, detail: &str, summary: &str, notes: &[String]) {
        if self.expected_exit.load(Ordering::SeqCst) {
            return;
        }
        if let Some(journal) = &self.journal {
            // Best effort: a journal that cannot be written must not cost the
            // user the event or the alert, which are the parts they will see.
            if let Err(error) =
                append_daemon_log(&journal.data_dir, &journal.canonical_project, notes)
            {
                eprintln!("wsync-desktop: could not append to the daemon journal: {error}");
            }
        }
        let event = DownEvent {
            project_id: self.project_id.clone(),
            reason: reason.to_string(),
            detail: detail.to_string(),
            boot_id: Some(self.boot_id.clone()),
        };
        self.events.down(&event);
        if !self.down_reported.swap(true, Ordering::SeqCst) {
            self.events.alert(&event, summary);
        }
    }
}

/// Reaps the child and reports an *unexpected* exit exactly once. A deliberate
/// teardown sets `expected_exit` and emits its own, richer `daemon:down`.
fn spawn_supervisor(
    mut child: Child,
    kill_rx: oneshot::Receiver<()>,
    exited_tx: watch::Sender<bool>,
    stderr_done: oneshot::Receiver<()>,
    reporter: Reporter,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let status = tokio::select! {
            status = child.wait() => status,
            _ = kill_rx => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                let _ = exited_tx.send(true);
                if !reporter.expected_exit.load(Ordering::SeqCst) {
                    emit_down(
                        &reporter.events,
                        &reporter.project_id,
                        "exited",
                        "The daemon was stopped by WSync.",
                        Some(&reporter.boot_id),
                    );
                }
                return;
            }
        };

        // A waiting `stop` hears first: the drain below is only for a death
        // nobody asked for, and must never slow a deliberate one down.
        let _ = exited_tx.send(true);
        if reporter.expected_exit.load(Ordering::SeqCst) {
            return;
        }

        let _ = time::timeout(STDERR_DRAIN_GRACE, stderr_done).await;
        let stderr = reporter.stderr_snapshot().await;
        let status = match status {
            Ok(status) => describe_exit(&status),
            Err(error) => format!("status unknown: {error}"),
        };
        reporter.report(
            "exited",
            &with_stderr(
                format!("The daemon exited unexpectedly: {status}."),
                &stderr,
            ),
            &with_clue(status.clone(), &stderr),
            &exit_notes(&status, &stderr),
        );
    })
}

/// Design 3.3: one beat per served project while it is served.
///
/// Stops once the supervisor has seen the child exit — that death is already
/// reported, and beating a closed port would only report it a second time.
fn spawn_heartbeat(
    session: DaemonSession,
    token: String,
    mut exited: Option<watch::Receiver<bool>>,
    reporter: Reporter,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let body = serde_json::json!({ "token": token });
        let mut failures = 0u32;
        loop {
            time::sleep(HEARTBEAT_INTERVAL).await;
            if exited
                .as_mut()
                .is_some_and(|exited| *exited.borrow_and_update())
            {
                return;
            }
            // An adopted daemon checks its own manager's token, so a beat
            // from us could only ever be refused. For it, liveness is `/hello`.
            let beat = if session.managed {
                post_json(session.port, "/manager-heartbeat", &body)
                    .await
                    .map(|_| ())
            } else {
                hello(session.port).await.map(|_| ())
            };
            match beat {
                Ok(()) => {
                    failures = 0;
                    // Answering again after being reported down: the daemon
                    // is back, and the UI waiting on `daemon:up` should hear so.
                    if reporter.down_reported.swap(false, Ordering::SeqCst)
                        && !reporter.expected_exit.load(Ordering::SeqCst)
                    {
                        reporter.events.up(&session);
                    }
                }
                Err(error) => {
                    failures += 1;
                    if failures >= HEARTBEAT_FAILURES_BEFORE_DOWN
                        && !reporter.down_reported.load(Ordering::SeqCst)
                    {
                        let stderr = reporter.stderr_snapshot().await;
                        let what = if session.managed {
                            "heartbeats"
                        } else {
                            "/hello"
                        };
                        reporter.report(
                            "heartbeat-lost",
                            &with_stderr(
                                format!("The daemon stopped answering {what}: {error}"),
                                &stderr,
                            ),
                            &with_clue(format!("stopped answering {what} ({error})"), &stderr),
                            &heartbeat_notes(&error, &stderr),
                        );
                    }
                }
            }
        }
    })
}

/// Exact-path allowlist. Query strings are allowed (the divergence detail list
/// is cursor-paged); path traversal, absolute URLs, and unknown routes are not.
fn validate_route(route: &str) -> HostResult<String> {
    let route = shaped_like_a_route(route)?;
    let path = route.split('?').next().unwrap_or_default();
    if !READABLE_ROUTES.contains(&path) {
        return Err(HostError::invalid_argument(format!(
            "{path:?} is not a route the app may read (allowed: {})",
            READABLE_ROUTES.join(", ")
        )));
    }
    Ok(route.to_string())
}

/// The write allowlist: exact path, no query string at all, and the route's
/// body cap returned alongside it so the caller cannot forget to apply one.
fn validate_post_route(route: &str) -> HostResult<(&'static str, usize)> {
    let route = shaped_like_a_route(route)?;
    if route.contains('?') {
        return Err(HostError::invalid_argument(format!(
            "{route:?} carries a query string; the app's write routes take a body, not parameters"
        )));
    }
    WRITABLE_ROUTES
        .iter()
        .find(|(path, _)| *path == route)
        .map(|(path, cap)| (*path, *cap))
        .ok_or_else(|| {
            HostError::invalid_argument(format!(
                "{route:?} is not a route the app may write (allowed: {})",
                WRITABLE_ROUTES
                    .iter()
                    .map(|(path, _)| *path)
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
        })
}

/// The checks both allowlists share: a rooted, single-slash, traversal-free
/// path. Absolute URLs fail on the leading-slash rule, so `http://elsewhere/…`
/// can never be reached through either command.
///
/// Traversal is checked on the path only. A `..` inside a query value cannot
/// escape anything — the path is still matched exactly against the allowlist —
/// and rejecting it would fail on a legitimate `choiceId` that happened to
/// contain two dots.
fn shaped_like_a_route(route: &str) -> HostResult<&str> {
    let route = route.trim();
    let path = route.split('?').next().unwrap_or_default();
    if !route.starts_with('/') || route.starts_with("//") || path.contains("..") {
        return Err(HostError::invalid_argument(format!(
            "{route:?} is not a daemon route"
        )));
    }
    Ok(route)
}

/// One mapping from the loopback client's answer to the shape the webview sees.
fn into_daemon_response(response: loopback::Response) -> DaemonResponse {
    let body = response.json();
    DaemonResponse {
        status: response.status,
        ok: response.is_success(),
        text: if body.is_none() {
            Some(truncate(&response.text(), 2000))
        } else {
            None
        },
        body,
    }
}

/// POST a JSON body and require a 2xx. Anything else — including the daemon's
/// own 401 for a wrong owner token — is the error, with its status attached.
async fn post_json(port: u16, route: &str, body: &Value) -> Result<u16, String> {
    let response = loopback::post_json(port, route, body, HTTP_TIMEOUT).await?;
    if response.is_success() {
        Ok(response.status)
    } else {
        Err(format!("{route} answered {}", response.status))
    }
}

async fn read_stderr(stderr: Option<tokio::process::ChildStderr>) -> String {
    let Some(mut stderr) = stderr else {
        return String::new();
    };
    let mut buffer = Vec::new();
    if time::timeout(Duration::from_millis(750), stderr.read_to_end(&mut buffer))
        .await
        .is_err()
    {
        return String::new();
    }
    truncate(String::from_utf8_lossy(&buffer).trim(), 2000)
}

fn suffix(detail: &str) -> String {
    if detail.trim().is_empty() {
        String::new()
    } else {
        format!("\n{}", detail.trim())
    }
}

fn epoch_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

// ------------------------------------------------------------ stderr + exit --

/// One stderr line as it is kept: ANSI colour sequences and other control
/// characters removed, trailing whitespace trimmed, and at most
/// `STDERR_LINE_CHARS` characters. What is left is safe to put in a journal
/// line, a notification body, or the webview.
fn clean_stderr_line(line: &str) -> String {
    let mut clean = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // CSI: `ESC [`, parameters, then one final byte in `@`..=`~`.
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        if c == '\t' {
            clean.push(' ');
        } else if !c.is_control() {
            clean.push(c);
        }
    }
    truncate(clean.trim_end(), STDERR_LINE_CHARS)
}

/// The last stderr line worth quoting on its own: the last non-empty one that
/// is not a `note:` hint (`note: run with RUST_BACKTRACE=1 …` follows a panic's
/// message). For a stack overflow that is `fatal runtime error: stack overflow`.
fn telling_line(stderr: &[String]) -> Option<&str> {
    stderr
        .iter()
        .rev()
        .map(|line| line.trim())
        .find(|line| !line.is_empty() && !line.starts_with("note:"))
}

/// A one-line head followed by the stderr tail — the shape `daemon:down`'s
/// `detail` has always had, and the one the project-error card splits.
fn with_stderr(head: String, stderr: &[String]) -> String {
    if stderr.is_empty() {
        head
    } else {
        format!("{head}\n{}", stderr.join("\n"))
    }
}

/// A reason plus the stderr line that explains it, for the one-line places.
fn with_clue(reason: String, stderr: &[String]) -> String {
    match telling_line(stderr) {
        Some(clue) => format!("{reason} — {clue}"),
        None => reason,
    }
}

/// How an exit reads: `exit code 101`, or on Unix `signal 6 (SIGABRT)`. A Rust
/// stack overflow aborts, so for the crash that matters most the signal *is*
/// the story, and "terminated" would throw it away.
fn describe_exit(status: &ExitStatus) -> String {
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt as _;
        status.signal()
    };
    #[cfg(not(unix))]
    let signal = None;
    render_exit(status.code(), signal)
}

fn render_exit(code: Option<i32>, signal: Option<i32>) -> String {
    match (code, signal) {
        (Some(code), _) => format!("exit code {code}"),
        (None, Some(signal)) => match signal_name(signal) {
            Some(name) => format!("signal {signal} ({name})"),
            None => format!("signal {signal}"),
        },
        (None, None) => "status unknown".to_string(),
    }
}

/// The signals a dying daemon plausibly reports. Numbered per platform where
/// they differ (SIGBUS); anything else is printed as a bare number.
fn signal_name(signal: i32) -> Option<&'static str> {
    Some(match signal {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        #[cfg(any(target_os = "linux", target_os = "android"))]
        7 => "SIGBUS",
        8 => "SIGFPE",
        9 => "SIGKILL",
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        10 => "SIGBUS",
        11 => "SIGSEGV",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        _ => return None,
    })
}

// ------------------------------------------------------------------ journal --
//
// The daemon keeps a per-project lifecycle journal (`wsync daemon logs`), but a
// daemon killed by a signal writes nothing on its way out. So on an unexpected
// end this host, as its manager, appends what it holds: the exit status and the
// stderr tail. Path, key, stamp and prefixes all copy the engine (`project_key`,
// `runtime_paths`, `DaemonLog::note` in `src/daemon.rs`), which parses them.

/// Lowercase hex SHA-256 of the canonical project — the engine's `project_key`.
fn project_key(canonical_project: &str) -> String {
    let digest = Sha256::digest(canonical_project.as_bytes());
    let mut key = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(key, "{byte:02x}");
    }
    key
}

/// `<data dir>/daemons/<key>.log` — the engine's `runtime_paths(..).log`.
fn daemon_log_path(data_dir: &Path, canonical_project: &str) -> PathBuf {
    data_dir
        .join("daemons")
        .join(format!("{}.log", project_key(canonical_project)))
}

/// One `Manager: stderr | <line>` note per non-empty stderr line. Empty lines
/// are skipped rather than written as a bare prefix: the engine trims trailing
/// whitespace before matching, so an empty note would stop matching and end
/// the evidence early.
fn stderr_notes(stderr: &[String]) -> impl Iterator<Item = String> + '_ {
    stderr
        .iter()
        .map(|line| line.trim_end())
        .filter(|line| !line.is_empty())
        .map(|line| format!("{JOURNAL_STDERR_NOTE}{line}"))
}

/// `Manager: daemon exited unexpectedly (<status>)[; last stderr lines follow]`
/// and the stderr notes after it.
fn exit_notes(status: &str, stderr: &[String]) -> Vec<String> {
    let mut notes: Vec<String> = stderr_notes(stderr).collect();
    let follow = if notes.is_empty() {
        ""
    } else {
        "; last stderr lines follow"
    };
    notes.insert(0, format!("{JOURNAL_EXIT_NOTE} ({status}){follow}"));
    notes
}

/// `Manager: heartbeat lost (<detail>)` and the stderr notes after it.
fn heartbeat_notes(detail: &str, stderr: &[String]) -> Vec<String> {
    std::iter::once(format!("{JOURNAL_HEARTBEAT_NOTE} ({detail})"))
        .chain(stderr_notes(stderr))
        .collect()
}

/// `[stamp] message\n` per message, exactly as `DaemonLog::note` writes them.
/// A message is one journal line by construction: embedded line breaks become
/// spaces, so nothing a daemon printed can forge a line of its own.
fn journal_lines(stamp: &str, messages: &[String]) -> String {
    let mut text = String::new();
    for message in messages {
        let message = message.replace(['\r', '\n'], " ");
        let _ = writeln!(text, "[{stamp}] {}", message.trim_end());
    }
    text
}

/// Append notes to a project's daemon journal. Append-only — an existing file
/// is never truncated — and private: on Unix a file this creates is 0600 and a
/// `daemons` directory it has to create is 0700, as the engine makes them. One
/// `write_all`, so the notes land together rather than interleaved with a
/// still-running daemon's own lines.
fn append_daemon_log(
    data_dir: &Path,
    canonical_project: &str,
    messages: &[String],
) -> std::io::Result<()> {
    if messages.is_empty() {
        return Ok(());
    }
    let path = daemon_log_path(data_dir, canonical_project);
    if let Some(directory) = path.parent() {
        if !directory.is_dir() {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt as _;
                builder.mode(0o700);
            }
            builder.create(directory)?;
        }
    }

    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let stamp = chrono::Local::now()
        .format(JOURNAL_STAMP_FORMAT)
        .to_string();
    options
        .open(&path)?
        .write_all(journal_lines(&stamp, messages).as_bytes())
}

// ------------------------------------------------------------------- alerts --

/// Title and body of the OS notification for an unexpected end, or `None` for
/// any reason that is not one. Both halves are bounded here, at a known place,
/// rather than left to however the OS truncates a long banner.
fn alert_text(reason: &str, project: &str, summary: &str) -> Option<(String, String)> {
    let title = match reason {
        "exited" => "WSync daemon stopped unexpectedly",
        "heartbeat-lost" => "WSync daemon stopped responding",
        _ => return None,
    };
    let summary = truncate(summary.trim().trim_end_matches('.'), ALERT_REASON_CHARS);
    let body = format!(
        "{}: {summary}.\nEdits on disk are not syncing to Studio.",
        truncate(project.trim(), 60)
    );
    Some((title.to_string(), body))
}

/// The name a person knows the project by, from the registry in `state.json`:
/// its `name`, else its folder's name. `None` when the id is not registered.
fn label_from_registry(projects: &Value, project_id: &str) -> Option<String> {
    let record = projects
        .as_array()?
        .iter()
        .find(|project| project.get("id").and_then(Value::as_str) == Some(project_id))?;
    let name = record
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty());
    match name {
        Some(name) => Some(name.to_string()),
        None => record
            .get("path")
            .and_then(Value::as_str)
            .and_then(|path| Path::new(path).file_name())
            .map(|name| name.to_string_lossy().into_owned()),
    }
}

/// The registry read for an alert. Reading `state.json` without the state lock
/// is safe — every write is an atomic replace — and an alert that has to fall
/// back to the project id is still an alert.
fn project_label(app: &AppHandle, project_id: &str) -> String {
    app.try_state::<crate::AppState>()
        .and_then(|state| {
            crate::storage::read_value(&state.paths.state_file, Some("projects")).ok()
        })
        .and_then(|projects| label_from_registry(&projects, project_id))
        .unwrap_or_else(|| project_id.to_string())
}

// -------------------------------------------------------------------- events --

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DownEvent {
    pub(crate) project_id: String,
    /// `stopped` · `exited` · `heartbeat-lost`. The frontend branches on this.
    pub(crate) reason: String,
    pub(crate) detail: String,
    pub(crate) boot_id: Option<String>,
}

/// Where lifecycle transitions go.
///
/// The registry is written against this rather than against `AppHandle` for one
/// concrete reason: the spawn, adopt and stop paths are the parts most worth
/// testing against a real child process, and a trait means those tests need no
/// Tauri runtime at all.
pub(crate) trait DaemonEvents: Send + Sync + 'static {
    fn up(&self, session: &DaemonSession);
    fn down(&self, event: &DownEvent);
    /// The first report of an *unexpected* end — the daemon exited on its own
    /// or stopped answering — always right after the matching `down`. Never
    /// for a deliberate stop, and once per incident however many ways it is
    /// observed. `summary` is one line: the status or error, and the stderr
    /// line that explains it when there is one.
    ///
    /// Nothing by default: only the app handle has somewhere to show an alert,
    /// and a test sink that forgot this method must not start raising real ones.
    fn alert(&self, _event: &DownEvent, _summary: &str) {}
}

impl DaemonEvents for AppHandle {
    fn up(&self, session: &DaemonSession) {
        let _ = self.emit("daemon:up", session);
    }

    fn down(&self, event: &DownEvent) {
        let _ = self.emit("daemon:down", event);
    }

    /// Sent by the host, not the webview, so `capabilities/main.json` grants
    /// the webview none of the notification plugin's commands.
    fn alert(&self, event: &DownEvent, summary: &str) {
        let project = project_label(self, &event.project_id);
        if let Some((title, body)) = alert_text(&event.reason, &project, summary) {
            let _ = self.notification().builder().title(title).body(body).show();
        }
    }
}

fn emit_down(
    events: &Arc<dyn DaemonEvents>,
    project_id: &str,
    reason: &str,
    detail: &str,
    boot_id: Option<&str>,
) {
    events.down(&DownEvent {
        project_id: project_id.to_string(),
        reason: reason.to_string(),
        detail: detail.to_string(),
        boot_id: boot_id.map(str::to_string),
    });
}

// --------------------------------------------------------------------- tests --

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    // --- ready line ---------------------------------------------------------

    #[test]
    fn ready_line_parses_the_spawn_contract() {
        let ready = parse_ready_line(
            r#"{"ok":true,"port":7978,"pid":4242,"bootId":"b-1","project":"/p","canonicalProject":"/p"}"#,
        )
        .unwrap();
        assert_eq!(
            ready,
            Ready {
                port: 7978,
                pid: 4242,
                boot_id: "b-1".into(),
                project: "/p".into(),
                canonical_project: "/p".into(),
                already_running: false,
            }
        );
    }

    #[test]
    fn ready_line_carries_already_running() {
        let ready = parse_ready_line(
            r#"{"ok":true,"port":7979,"pid":9,"bootId":"b","project":"/p","canonicalProject":"/p","alreadyRunning":true}"#,
        )
        .unwrap();
        assert!(ready.already_running, "alreadyRunning must survive parsing");
    }

    #[test]
    fn ready_line_tolerates_surrounding_whitespace() {
        assert!(parse_ready_line("  {\"ok\":true,\"port\":7978,\"pid\":1,\"bootId\":\"b\"}\r\n").is_ok());
    }

    #[test]
    fn ready_line_surfaces_the_daemons_own_refusal() {
        let error =
            parse_ready_line(r#"{"ok":false,"error":"port 7978 serves another project"}"#).unwrap_err();
        assert_eq!(error.code, crate::error::code::DAEMON);
        assert!(error.message.contains("another project"), "{}", error.message);

        let structured =
            parse_ready_line(r#"{"ok":false,"error":{"code":"port_conflict","message":"busy"}}"#)
                .unwrap_err();
        assert_eq!(structured.message, "busy (port_conflict)");

        let bare = parse_ready_line(r#"{"ok":false}"#).unwrap_err();
        assert_eq!(bare.code, crate::error::code::DAEMON);
    }

    #[test]
    fn ready_line_rejects_non_contract_output() {
        for line in [
            "",
            "   ",
            "Compiling wsync v0.1.0",
            r#"{"ok":true,"pid":1,"bootId":"b"}"#,          // no port
            r#"{"ok":true,"port":0,"pid":1,"bootId":"b"}"#, // port 0
            r#"{"ok":true,"port":7978,"bootId":"b"}"#,      // no pid
            r#"{"ok":true,"port":7978,"pid":1}"#,           // no bootId
            r#"{"ok":true,"port":7978,"pid":1,"bootId":"  "}"#,
        ] {
            let error = parse_ready_line(line).unwrap_err();
            assert_eq!(
                error.code,
                crate::error::code::PROTOCOL,
                "{line:?} should be a protocol error, got {error}"
            );
        }
    }

    // --- owner token --------------------------------------------------------

    #[test]
    fn owner_tokens_are_32_random_bytes_of_lowercase_hex() {
        let token = generate_owner_token().unwrap();
        assert_eq!(token.len(), 64, "32 bytes, hex-encoded");
        assert!(
            token
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "lowercase hex only: {token}"
        );

        // Distinctness is the whole point: one token per project serve.
        let mut seen = std::collections::HashSet::new();
        for _ in 0..64 {
            assert!(seen.insert(generate_owner_token().unwrap()), "token repeated");
        }
    }

    // --- binary lookup ------------------------------------------------------

    #[test]
    fn binary_lookup_prefers_the_override_and_never_guesses() {
        let directory = tempfile::tempdir().unwrap();
        let real = directory.path().join("wsync");
        std::fs::write(&real, b"#!/bin/sh\n").unwrap();
        let bundled = directory.path().join("bundled");
        std::fs::write(&bundled, b"#!/bin/sh\n").unwrap();

        // Override wins over the bundled sidecar.
        assert_eq!(
            resolve_binary_from(Some(real.clone().into()), Some(bundled.clone())).unwrap(),
            real
        );

        // A bad override is reported, not silently ignored in favour of the
        // sidecar — otherwise a typo would run the wrong engine.
        let error =
            resolve_binary_from(Some(directory.path().join("nope").into()), Some(bundled.clone()))
                .unwrap_err();
        assert_eq!(error.code, crate::error::code::INVALID_ARGUMENT);

        // The zero-byte placeholder build.rs stages is not a usable sidecar.
        let placeholder = directory.path().join("placeholder");
        std::fs::write(&placeholder, b"").unwrap();
        let error = resolve_binary_from(None, Some(placeholder)).unwrap_err();
        assert_eq!(error.code, crate::error::code::UNAVAILABLE);
        assert!(
            error.message.contains(DAEMON_PATH_ENV),
            "the error must say what to set: {}",
            error.message
        );

        assert_eq!(resolve_binary_from(None, Some(bundled.clone())).unwrap(), bundled);
    }

    // --- route allowlist ----------------------------------------------------

    #[test]
    fn route_allowlist_is_exact() {
        assert!(validate_route("/hello").is_ok());
        assert!(validate_route("/backlog").is_ok());
        // Traversal is a path concern; a query value that contains dots is not
        for bad in [
            "/stop",
            "/push",
            "backlog",
            "//evil.example/backlog",
            "/backlog/../stop",
            "/backlogx",
            "http://127.0.0.1:7978/backlog",
        ] {
            assert!(validate_route(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn the_backlog_routes_split_reads_from_writes() {
        // Listing what lost is a read; restoring or dropping one is not, and
        // neither can be reached the other way round.
        assert!(validate_route("/backlog").is_ok());
        assert!(validate_post_route("/backlog/restore").is_ok());
        assert!(validate_post_route("/backlog/drop").is_ok());

        assert!(validate_post_route("/backlog").is_err());
        assert!(validate_route("/backlog/restore").is_err());
        assert!(validate_route("/backlog/drop").is_err());
        for bad in ["/backlogs", "/backlog/restores", "/backlog/../stop"] {
            assert!(validate_route(bad).is_err(), "{bad} should be refused");
            assert!(validate_post_route(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn write_allowlist_is_exact_and_narrower_than_the_read_one() {
        for good in ["/backlog/restore", "/backlog/drop"] {
            assert!(validate_post_route(good).is_ok(), "{good} should be allowed");
        }
        for bad in [
            // Readable, but nothing the app may write.
            "/hello",
            "/backlog",
            // Never reachable from the webview at all.
            "/stop",
            "/push",
            "/pull/stream",
            "/compare",
            "/projects/init",
            // Shape violations.
            "choice",
            "//evil.example/choice",
            "/choice/../stop",
            "/choicex",
            "http://127.0.0.1:7978/choice",
            // A write route takes a body, so a query string is not a thing it
            // can mean — and allowing one would widen the exact-path match.
            "/choice?choice=disk",
            "/resolve?keep=studio",
        ] {
            assert!(validate_post_route(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn every_write_route_carries_a_cap_that_fits_its_contract() {
        // Both backlog writes carry one short id, so both stay small — a cap
        // nobody can hit is not a cap.
        let cap = |route: &str| validate_post_route(route).unwrap().1;
        assert_eq!(cap("/backlog/restore"), 4 * 1024);
        assert_eq!(cap("/backlog/drop"), 4 * 1024);
    }

    #[tokio::test]
    async fn a_write_refuses_a_body_that_is_not_an_object_or_is_over_the_cap() {
        let (_events, registry) = registry_for(PathBuf::from("/nonexistent"));

        // Both checks run before the session lookup, so a bad body is reported
        // as a bad body rather than as "no daemon is tracked".
        let error = registry
            .post("p_none", "/backlog/restore", Value::Array(vec![]))
            .await
            .unwrap_err();
        assert_eq!(error.code, crate::error::code::INVALID_ARGUMENT);
        assert!(error.message.contains("JSON object"), "{}", error.message);

        let ids: Vec<Value> = (0..40_000).map(|id| Value::from(id)).collect();
        let error = registry
            .post(
                "p_none",
                "/backlog/restore",
                serde_json::json!({ "id": "b", "padding": ids }),
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, crate::error::code::INVALID_ARGUMENT);
        assert!(error.message.contains("capped at"), "{}", error.message);

        // A body inside the cap gets as far as the (absent) session.
        let error = registry
            .post("p_none", "/backlog/drop", serde_json::json!({ "all": true }))
            .await
            .unwrap_err();
        assert_eq!(error.code, crate::error::code::UNAVAILABLE);
    }

    // --- stop ordering ------------------------------------------------------

    /// A fake child: records the order in which the stop sequence calls it.
    #[derive(Clone, Default)]
    struct FakeChild(Arc<StdMutex<Vec<&'static str>>>);

    impl FakeChild {
        fn note(&self, entry: &'static str) {
            self.0.lock().unwrap().push(entry);
        }
        fn calls(&self) -> Vec<&'static str> {
            self.0.lock().unwrap().clone()
        }
    }

    /// The three halves of a stop, each recording that it ran.
    type Sequence = (
        Box<dyn FnOnce() -> BoxFuture<Result<(), String>> + Send>,
        Waiter,
        Killer,
    );

    fn sequence(child: FakeChild, stop_ok: bool, exits_in_grace: bool) -> Sequence {
        let (on_stop, on_wait, on_kill) = (child.clone(), child.clone(), child);
        (
            Box::new(move || -> BoxFuture<Result<(), String>> {
                Box::pin(async move {
                    on_stop.note("stop");
                    if stop_ok {
                        Ok(())
                    } else {
                        Err("connection refused".to_string())
                    }
                })
            }),
            Box::new(move || -> BoxFuture<bool> {
                Box::pin(async move {
                    on_wait.note("wait");
                    exits_in_grace
                })
            }),
            Box::new(move || -> BoxFuture<()> {
                Box::pin(async move {
                    on_kill.note("kill");
                })
            }),
        )
    }

    #[test]
    fn stop_outcomes_have_stable_wire_names() {
        // `daemon_stop` returns these to the frontend, which branches on
        // "requested" to explain that the daemon is managed elsewhere.
        assert_eq!(StopOutcome::Graceful.as_str(), "graceful");
        assert_eq!(StopOutcome::Requested.as_str(), "requested");
        assert_eq!(StopOutcome::KilledAfterTimeout.as_str(), "killed-after-timeout");
        assert_eq!(StopOutcome::KilledAfterError.as_str(), "killed-after-error");
        assert_eq!(StopOutcome::Failed.as_str(), "failed");
    }

    #[tokio::test]
    async fn stop_never_kills_a_daemon_that_shut_itself_down() {
        let child = FakeChild::default();
        let (stop, wait, kill) = sequence(child.clone(), true, true);
        let report = stop_with_fallback(stop, wait, Some(kill)).await;
        assert_eq!(report.outcome, StopOutcome::Graceful);
        assert_eq!(child.calls(), vec!["stop", "wait"]);
    }

    #[tokio::test]
    async fn kill_is_the_last_resort_after_the_grace_window() {
        let child = FakeChild::default();
        let (stop, wait, kill) = sequence(child.clone(), true, false);
        let report = stop_with_fallback(stop, wait, Some(kill)).await;
        assert_eq!(report.outcome, StopOutcome::KilledAfterTimeout);
        // Ordering is the contract: /stop, then wait, and only then the kill.
        assert_eq!(child.calls(), vec!["stop", "wait", "kill"]);
    }

    #[tokio::test]
    async fn a_failed_stop_falls_straight_through_to_the_kill() {
        let child = FakeChild::default();
        let (stop, wait, kill) = sequence(child.clone(), false, true);
        let report = stop_with_fallback(stop, wait, Some(kill)).await;
        assert_eq!(report.outcome, StopOutcome::KilledAfterError);
        assert_eq!(report.stop_error.as_deref(), Some("connection refused"));
        assert_eq!(
            child.calls(),
            vec!["stop", "kill"],
            "no grace period for a daemon that would not take /stop"
        );
    }

    #[tokio::test]
    async fn a_daemon_we_do_not_own_is_asked_never_killed() {
        let child = FakeChild::default();
        let (stop, wait, _kill) = sequence(child.clone(), true, false);
        let report = stop_with_fallback(stop, wait, None::<Killer>).await;
        assert_eq!(report.outcome, StopOutcome::Requested);
        assert_eq!(
            child.calls(),
            vec!["stop"],
            "an alreadyRunning daemon is never killed"
        );

        let child = FakeChild::default();
        let (stop, wait, _kill) = sequence(child.clone(), false, false);
        let report = stop_with_fallback(stop, wait, None::<Killer>).await;
        assert_eq!(report.outcome, StopOutcome::Failed);
        assert_eq!(child.calls(), vec!["stop"]);
    }

    // --- the whole path, against a real child ------------------------------

    /// Collects the lifecycle transitions a run produced, so a test can assert
    /// the frontend would have been told exactly once.
    #[derive(Default)]
    struct Recorder {
        ups: StdMutex<Vec<DaemonSession>>,
        downs: StdMutex<Vec<DownEvent>>,
        /// `(reason, summary)` per alert — what would have become an OS
        /// notification. Recorded instead, so no test ever raises a real one.
        alerts: StdMutex<Vec<(String, String)>>,
    }

    impl DaemonEvents for Recorder {
        fn up(&self, session: &DaemonSession) {
            self.ups.lock().unwrap().push(session.clone());
        }
        fn down(&self, event: &DownEvent) {
            self.downs.lock().unwrap().push(event.clone());
        }
        fn alert(&self, event: &DownEvent, summary: &str) {
            self.alerts
                .lock()
                .unwrap()
                .push((event.reason.clone(), summary.to_string()));
        }
    }

    impl Recorder {
        fn up_count(&self) -> usize {
            self.ups.lock().unwrap().len()
        }
        fn down_reasons(&self) -> Vec<String> {
            self.downs
                .lock()
                .unwrap()
                .iter()
                .map(|event| event.reason.clone())
                .collect()
        }
        fn alerts(&self) -> Vec<(String, String)> {
            self.alerts.lock().unwrap().clone()
        }
    }

    fn registry_for(binary: PathBuf) -> (Arc<Recorder>, DaemonRegistry) {
        let recorder = Arc::new(Recorder::default());
        let registry = DaemonRegistry::with_binary(Arc::clone(&recorder) as Arc<dyn DaemonEvents>, Some(binary));
        (recorder, registry)
    }

    /// `desktop/scripts/wsync-mock`, when Node is available to run it.
    fn mock_shim() -> Option<PathBuf> {
        if std::process::Command::new("node")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| !status.success())
            .unwrap_or(true)
        {
            eprintln!("skipping: node is not on PATH");
            return None;
        }
        let shim = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("scripts")
            .join("wsync-mock");
        shim.is_file().then_some(shim)
    }

    /// A one-line fake engine, for the paths that need no daemon at all.
    #[cfg(unix)]
    fn scripted_daemon(directory: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let path = directory.join("fake-wsync");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[tokio::test]
    async fn starts_probes_reads_and_stops_a_real_daemon() {
        let Some(shim) = mock_shim() else { return };
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().to_string_lossy().into_owned();
        let (events, registry) = registry_for(shim);

        let session = registry
            .start("p_test", &project, directory.path(), None)
            .await
            .expect("the mock daemon should start");
        assert!(session.ok && session.managed && !session.already_running);
        assert_eq!(registry.tracked_project_ids().await, ["p_test"]);
        assert!(session.port >= 7978, "port {} is outside the range", session.port);
        assert_eq!(session.base, format!("http://127.0.0.1:{}", session.port));
        assert_eq!(events.up_count(), 1);

        // `/hello` agrees with the ready line, so the status is honest.
        let status = registry.status("p_test").await;
        assert!(status.supported && status.running);
        assert_eq!(status.state, "serving");
        assert_eq!(status.boot_id.as_deref(), Some(session.boot_id.as_str()));
        assert_eq!(
            status.hello.as_ref().and_then(|hello| hello.get("managedBy")),
            Some(&Value::String("desktop".into())),
            "the spawn contract's --managed-by must reach the daemon"
        );

        // The data layer's read works; the allowlist still holds.
        let backlog = registry.request("p_test", "/backlog").await.unwrap();
        assert_eq!(backlog.status, 200);
        assert!(backlog.ok);
        assert!(registry.request("p_test", "/stop").await.is_err());

        // ...and so does its write, including the part that matters most: a
        // refusal comes back as data, so the frontend can tell "unknown id"
        // from "the daemon is unreachable".
        let unknown = registry
            .post(
                "p_test",
                "/backlog/restore",
                serde_json::json!({ "id": "no-such-entry" }),
            )
            .await
            .unwrap();
        assert_eq!(unknown.status, 404);
        assert!(!unknown.ok);
        assert!(registry
            .post("p_test", "/stop", serde_json::json!({}))
            .await
            .is_err());

        // Stop is graceful: the daemon took `/stop` and went away by itself.
        let report = registry.stop("p_test").await.unwrap();
        assert_eq!(report.outcome, StopOutcome::Graceful);
        assert!(registry.session_of("p_test").await.is_none());
        assert!(registry.tracked_project_ids().await.is_empty());
        assert_eq!(
            events.down_reasons(),
            vec!["stopped"],
            "exactly one transition, from the stop itself"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_refusing_daemon_keeps_its_own_words_and_its_stderr() {
        let directory = tempfile::tempdir().unwrap();
        let binary = scripted_daemon(
            directory.path(),
            r#"echo '{"ok":false,"error":{"code":"port_conflict","message":"7978 serves another project"}}'
echo 'wsync: refusing to bind' >&2
exit 1"#,
        );
        let (events, registry) = registry_for(binary);

        let error = registry
            .start("p_bad", "/tmp/project", directory.path(), None)
            .await
            .unwrap_err();
        assert_eq!(error.code, crate::error::code::DAEMON);
        assert!(
            error.message.contains("7978 serves another project"),
            "the daemon's own message must survive: {}",
            error.message
        );
        assert_eq!(events.up_count(), 0, "a refusal is not a session");
        assert!(registry.session_of("p_bad").await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_adopted_daemon_is_never_killed() {
        let directory = tempfile::tempdir().unwrap();
        let binary = scripted_daemon(
            directory.path(),
            r#"echo '{"ok":true,"alreadyRunning":true,"port":7999,"pid":4242,"bootId":"other-boot","project":"/p","canonicalProject":"/p"}'
exit 0"#,
        );
        let (_events, registry) = registry_for(binary);

        let session = registry
            .start("p_adopted", "/p", directory.path(), None)
            .await
            .unwrap();
        assert!(session.already_running);
        assert!(!session.managed, "an adopted daemon is not ours to kill");
        assert_eq!(session.pid, 4242, "the pid is the daemon's, not the launcher's");

        // Nothing is listening on 7999, so `/stop` fails — and because we hold
        // no handle there is nothing to fall back to. It must not become a kill.
        let error = registry.stop("p_adopted").await.unwrap_err();
        assert_eq!(error.code, crate::error::code::DAEMON);
        assert!(registry.session_of("p_adopted").await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_daemon_that_never_reports_itself_is_not_a_session() {
        let directory = tempfile::tempdir().unwrap();
        let binary = scripted_daemon(directory.path(), "echo 'Compiling wsync v0.1.0' >&2\nexit 3");
        let (events, registry) = registry_for(binary);

        let error = registry
            .start("p_quiet", "/p", directory.path(), None)
            .await
            .unwrap_err();
        assert_eq!(error.code, crate::error::code::DAEMON);
        assert!(error.message.contains("exit code 3"), "{}", error.message);
        assert!(
            error.message.contains("Compiling wsync"),
            "stderr is the only diagnostic there is: {}",
            error.message
        );
        assert_eq!(events.up_count(), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_owner_token_reaches_the_child_only_through_the_environment() {
        let directory = tempfile::tempdir().unwrap();
        let recorded = directory.path().join("argv.txt");
        let binary = scripted_daemon(
            directory.path(),
            &format!(
                r#"printf '%s\n' "$@" > {recorded}
printf 'env:%s\n' "$WSYNC_OWNER_TOKEN" >> {recorded}
echo '{{"ok":true,"port":7978,"pid":1,"bootId":"b","project":"/p","canonicalProject":"/p"}}'
exec sleep 30"#,
                recorded = recorded.display()
            ),
        );
        let (_events, registry) = registry_for(binary);

        registry
            .start("p_argv", "/p", directory.path(), Some(7981))
            .await
            .unwrap();
        // Let the script finish writing before reading it back.
        time::sleep(Duration::from_millis(250)).await;
        let transcript = std::fs::read_to_string(&recorded).unwrap();
        let argv: Vec<&str> = transcript.lines().collect();

        assert_eq!(
            &argv[..argv.len() - 1],
            [
                "daemon",
                "start",
                "--project",
                "/p",
                "--port",
                "7981",
                "--managed-by",
                "desktop",
                "--owner-token-env",
                OWNER_TOKEN_ENV,
                "--data-dir",
                &directory.path().to_string_lossy(),
                "--raw",
            ],
            "argv must match the spawn contract exactly"
        );

        let token = argv.last().unwrap().strip_prefix("env:").unwrap();
        assert_eq!(token.len(), 64, "the child gets the token in the environment");
        assert!(
            !transcript.contains(&format!("--owner-token {token}")),
            "the token value must never appear in argv"
        );

        registry.shutdown_all().await;
    }

    #[tokio::test]
    async fn shutdown_all_clears_the_registry() {
        let Some(shim) = mock_shim() else { return };
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().to_string_lossy().into_owned();
        let (_events, registry) = registry_for(shim);

        registry
            .start("p_exit", &project, directory.path(), None)
            .await
            .unwrap();
        registry.shutdown_all().await;
        assert!(
            registry.session_of("p_exit").await.is_none(),
            "app exit must leave no tracked daemon behind"
        );
    }

    // --- unexpected ends: journal, exit status, alert ----------------------

    #[test]
    fn the_journal_key_and_path_match_the_engine() {
        // The engine's `project_key` is lowercase hex SHA-256 of the canonical
        // project; a different key would write evidence nobody reads.
        assert_eq!(
            project_key("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            daemon_log_path(
                Path::new("/data/WSync"),
                "/Users/dev/Game/default.project.json"
            ),
            Path::new("/data/WSync")
                .join("daemons")
                .join("222a8a689092f2195d4d578e94140f173c8b854650889011b27e4f4ef02f601e.log")
        );
    }

    #[test]
    fn journal_notes_use_the_engines_exact_prefixes_and_layout() {
        let stderr = vec![
            "thread 'main' has overflowed its stack".to_string(),
            "fatal runtime error: stack overflow".to_string(),
        ];
        assert_eq!(
            journal_lines("2026-09-22 20:28:05", &exit_notes("signal 6 (SIGABRT)", &stderr)),
            "[2026-09-22 20:28:05] Manager: daemon exited unexpectedly (signal 6 (SIGABRT)); last stderr lines follow\n\
             [2026-09-22 20:28:05] Manager: stderr | thread 'main' has overflowed its stack\n\
             [2026-09-22 20:28:05] Manager: stderr | fatal runtime error: stack overflow\n"
        );

        // No stderr: no promise of lines that do not follow.
        assert_eq!(
            exit_notes("exit code 101", &[]),
            vec!["Manager: daemon exited unexpectedly (exit code 101)".to_string()]
        );

        assert_eq!(
            heartbeat_notes("/manager-heartbeat answered 403", &stderr[1..]),
            vec![
                "Manager: heartbeat lost (/manager-heartbeat answered 403)".to_string(),
                "Manager: stderr | fatal runtime error: stack overflow".to_string(),
            ]
        );

        // A blank stderr line is skipped, not written as a bare prefix the
        // engine would stop matching; an embedded line break cannot forge a
        // journal line of its own.
        let tricky = vec![
            String::new(),
            "   ".to_string(),
            "one\r\n[2026-01-01 00:00:00] Daemon stopped".to_string(),
        ];
        let text = journal_lines("S", &exit_notes("exit code 1", &tricky));
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.ends_with("[S] Manager: stderr | one  [2026-01-01 00:00:00] Daemon stopped\n"));
    }

    #[test]
    fn append_daemon_log_appends_privately_and_never_truncates() {
        let directory = tempfile::tempdir().unwrap();
        let canonical = "/Users/dev/Game/default.project.json";
        let path = daemon_log_path(directory.path(), canonical);

        // The `daemons` directory does not exist yet: the append creates it.
        append_daemon_log(directory.path(), canonical, &exit_notes("exit code 1", &[])).unwrap();
        append_daemon_log(
            directory.path(),
            canonical,
            &heartbeat_notes("timed out", &["last words".to_string()]),
        )
        .unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        for (line, message) in lines.iter().zip([
            "Manager: daemon exited unexpectedly (exit code 1)",
            "Manager: heartbeat lost (timed out)",
            "Manager: stderr | last words",
        ]) {
            // `[YYYY-MM-DD HH:MM:SS] ` — the stamp `DaemonLog::note` writes.
            let (stamp, rest) = line.split_at(22);
            let digits: String = stamp.chars().filter(char::is_ascii_digit).collect();
            assert_eq!(digits.len(), 14, "{line}");
            assert!(stamp.starts_with('[') && stamp.ends_with("] "), "{line}");
            assert_eq!(&stamp[5..6], "-");
            assert_eq!(&stamp[11..12], " ");
            assert_eq!(&stamp[14..15], ":");
            assert_eq!(rest, message);
        }

        // An existing journal — the daemon's own lines — survives untouched.
        let own = "[2026-09-22 20:01:00] Listening on localhost:7978 (PID 42)\n";
        std::fs::write(&path, own).unwrap();
        append_daemon_log(directory.path(), canonical, &exit_notes("exit code 2", &[])).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(own), "{text}");
        assert!(text.ends_with("] Manager: daemon exited unexpectedly (exit code 2)\n"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(path.parent().unwrap()), 0o700);
            // The file was replaced by the test's `fs::write`, so check a
            // fresh one the append itself created.
            let fresh = daemon_log_path(directory.path(), "/another");
            append_daemon_log(
                directory.path(),
                "/another",
                &exit_notes("exit code 3", &[]),
            )
            .unwrap();
            assert_eq!(mode(&fresh), 0o600);
        }
    }

    #[test]
    fn exit_statuses_name_their_signal() {
        assert_eq!(render_exit(Some(101), None), "exit code 101");
        assert_eq!(render_exit(Some(0), None), "exit code 0");
        assert_eq!(render_exit(None, Some(6)), "signal 6 (SIGABRT)");
        assert_eq!(render_exit(None, Some(11)), "signal 11 (SIGSEGV)");
        assert_eq!(render_exit(None, Some(9)), "signal 9 (SIGKILL)");
        assert_eq!(render_exit(None, Some(63)), "signal 63");
        assert_eq!(render_exit(None, None), "status unknown");

        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt as _;
            // Raw wait statuses: a signal in the low bits, a code in the next byte.
            assert_eq!(
                describe_exit(&ExitStatus::from_raw(6)),
                "signal 6 (SIGABRT)"
            );
            assert_eq!(
                describe_exit(&ExitStatus::from_raw(9)),
                "signal 9 (SIGKILL)"
            );
            assert_eq!(
                describe_exit(&ExitStatus::from_raw(101 << 8)),
                "exit code 101"
            );
        }
    }

    #[test]
    fn stderr_lines_are_cleaned_bounded_and_quoted_by_their_last_word() {
        assert_eq!(
            clean_stderr_line("\u{1b}[31mERROR\u{1b}[0m\tboom \r"),
            "ERROR boom"
        );
        assert_eq!(clean_stderr_line("   "), "");
        let long = clean_stderr_line(&"x".repeat(STDERR_LINE_CHARS * 2));
        assert_eq!(
            long.chars().count(),
            STDERR_LINE_CHARS + 1,
            "cut, with an ellipsis"
        );

        let panic = vec![
            "thread 'main' panicked at src/main.rs:2:5:".to_string(),
            "explicit panic".to_string(),
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace"
                .to_string(),
        ];
        assert_eq!(telling_line(&panic), Some("explicit panic"));
        assert_eq!(telling_line(&[]), None);
        assert_eq!(
            with_clue(
                "signal 6 (SIGABRT)".into(),
                &["fatal runtime error: stack overflow".into()]
            ),
            "signal 6 (SIGABRT) — fatal runtime error: stack overflow"
        );
    }

    #[test]
    fn alerts_are_only_for_unexpected_ends_and_stay_bounded() {
        let (title, body) =
            alert_text("exited", "My Game", "signal 6 (SIGABRT) — stack overflow").unwrap();
        assert_eq!(title, "WSync daemon stopped unexpectedly");
        assert_eq!(
            body,
            "My Game: signal 6 (SIGABRT) — stack overflow.\nEdits on disk are not syncing to Studio."
        );

        let (title, _) = alert_text("heartbeat-lost", "My Game", "timed out").unwrap();
        assert_eq!(title, "WSync daemon stopped responding");
        assert!(alert_text("stopped", "My Game", "The daemon shut down.").is_none());

        let (_, body) = alert_text("exited", &"n".repeat(500), &"r".repeat(5000)).unwrap();
        assert!(body.chars().count() < 300, "{} chars", body.chars().count());
    }

    #[test]
    fn alerts_name_the_project_the_way_the_registry_does() {
        let projects = serde_json::json!([
            { "id": "p_named", "name": "Obby", "path": "/Users/dev/obby" },
            { "id": "p_unnamed", "name": "  ", "path": "/Users/dev/tycoon" },
        ]);
        assert_eq!(
            label_from_registry(&projects, "p_named").as_deref(),
            Some("Obby")
        );
        assert_eq!(
            label_from_registry(&projects, "p_unnamed").as_deref(),
            Some("tycoon")
        );
        assert_eq!(label_from_registry(&projects, "p_gone"), None);
        assert_eq!(label_from_registry(&Value::Null, "p_named"), None);
    }

    /// Wait for the supervisor to report, without a fixed sleep.
    async fn until_down(events: &Recorder) {
        for _ in 0..100 {
            if !events.down_reasons().is_empty() {
                return;
            }
            time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no daemon:down within 5 s");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unexpected_death_is_journalled_evented_and_alerted_once() {
        let directory = tempfile::tempdir().unwrap();
        // Port 1: nothing listens there, so no stray request reaches a real
        // daemon. The last stderr lines are written immediately before the
        // kill — the ones a read taken the moment `wait()` returns can miss.
        // SIGKILL rather than SIGABRT so the OS files no crash report per run.
        let binary = scripted_daemon(
            directory.path(),
            r#"echo '{"ok":true,"port":1,"pid":1,"bootId":"b-dead","project":"/p","canonicalProject":"/canon/p"}'
printf 'booting\n\n' >&2
echo "thread 'main' has overflowed its stack" >&2
echo 'fatal runtime error: stack overflow' >&2
kill -9 $$"#,
        );
        let (events, registry) = registry_for(binary);

        registry
            .start("p_dead", "/p", directory.path(), None)
            .await
            .unwrap();
        until_down(&events).await;

        assert_eq!(events.down_reasons(), vec!["exited"]);
        let detail = events.downs.lock().unwrap()[0].detail.clone();
        assert_eq!(
            detail,
            "The daemon exited unexpectedly: signal 9 (SIGKILL).\n\
             booting\n\
             thread 'main' has overflowed its stack\n\
             fatal runtime error: stack overflow"
        );
        assert_eq!(
            events.alerts(),
            vec![(
                "exited".to_string(),
                "signal 9 (SIGKILL) — fatal runtime error: stack overflow".to_string()
            )],
            "one alert, carrying the status and the line that explains it"
        );

        // Keyed on the ready line's canonical project, under `--data-dir`.
        let journal = std::fs::read_to_string(directory.path().join("daemons").join(format!(
            "{}.log",
            "426d17e3b09ffc1b4ac1f0cc8bac33f34c30b8b6f7d4d2cf44f300e13ad2e99d"
        )))
        .expect("the death must leave a journal note");
        let messages: Vec<&str> = journal
            .lines()
            .map(|line| line.split_once("] ").unwrap().1)
            .collect();
        assert_eq!(
            messages,
            vec![
                "Manager: daemon exited unexpectedly (signal 9 (SIGKILL)); last stderr lines follow",
                "Manager: stderr | booting",
                "Manager: stderr | thread 'main' has overflowed its stack",
                "Manager: stderr | fatal runtime error: stack overflow",
            ]
        );

        registry.shutdown_all().await;
        assert_eq!(
            events.alerts().len(),
            1,
            "tearing down a dead entry is not news"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_deliberate_stop_writes_no_journal_and_raises_no_alert() {
        let directory = tempfile::tempdir().unwrap();
        let binary = scripted_daemon(
            directory.path(),
            r#"echo '{"ok":true,"port":1,"pid":1,"bootId":"b-live","project":"/p","canonicalProject":"/canon/p"}'
echo 'serving' >&2
exec sleep 30"#,
        );
        let (events, registry) = registry_for(binary);

        registry
            .start("p_live", "/p", directory.path(), None)
            .await
            .unwrap();
        // `/stop` cannot land on port 1, so this is the kill fallback — still
        // the user's own decision, and still not an incident.
        registry.stop("p_live").await.unwrap();
        time::sleep(STDERR_DRAIN_GRACE + Duration::from_millis(200)).await;

        assert_eq!(events.down_reasons(), vec!["stopped"]);
        assert!(events.alerts().is_empty(), "a stop is never an alert");
        assert!(
            !directory.path().join("daemons").exists(),
            "a deliberate stop writes nothing to the journal"
        );
    }
}
