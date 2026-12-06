//! Manages the llama.cpp server script as an independently tracked process
//! group (plan decisions D1–D7 + review amendments).
//!
//! Security model (D6/S1/S2):
//! - Only the configured script path is ever executed; the path comes from
//!   [`AppConfig`] and is re-validated (exists + is-file) on every start (S4).
//! - The script is spawned via `bash <path>` as a single argv, in its OWN
//!   process group (`process_group(0)`), so a `kill 0` from the script's
//!   SIGTERM trap can never reach LlamaDesk itself.
//! - Every `killpg` is guarded: the `Child` handle stays unreaped while the
//!   group is managed (a zombie's pid cannot be recycled), group identity is
//!   re-validated against `/proc` start times before signalling (S2b), and
//!   `EPERM` means "never signal", `ESRCH` means "Stopped" (S2c).
//!
//! Locking (R5): a short-lived `state` mutex (held only for in-memory
//! transitions, never across sleeps or spawns) plus a long `operation`
//! mutex held by start/stop/restart for the whole operation. `probe_status`
//! takes only the state mutex, so `server_status` never blocks behind a
//! 10-second stop.

use std::collections::VecDeque;
use std::io::{BufRead, Read};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::domain::server_control::{ServerOutput, ServerProcessState, ServerProcessStatus};
use crate::infra::config::expand_script_path;

/// Maximum number of output lines retained; oldest are dropped (D5/R6).
pub const MAX_BUFFERED_LINES: usize = 500;
/// Maximum bytes retained per output line; longer lines are truncated (S3).
pub const MAX_LINE_BYTES: usize = 16 * 1024;
/// Maximum total bytes retained across all buffered lines (S3).
pub const MAX_BUFFER_BYTES: usize = 1024 * 1024;
/// Default grace period between SIGTERM and SIGKILL during stop (D3).
pub const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Poll interval while waiting for the group to drain after SIGTERM (D3).
const TERM_POLL_TICK: Duration = Duration::from_millis(250);
/// Bound on the blocking child reap after the final SIGKILL (R7).
const REAP_TIMEOUT: Duration = Duration::from_secs(5);

/// Bounded ring buffer of script output lines (D5, caps per S3).
///
/// Drop-oldest on both the line count and the total byte size, so a verbose
/// server log can never grow memory without bound.
#[derive(Debug, Default)]
struct OutputBuffer {
    lines: VecDeque<String>,
    total_bytes: usize,
}

impl OutputBuffer {
    /// Appends `line`, evicting oldest lines until both caps hold.
    fn push(&mut self, line: String) {
        self.total_bytes = self.total_bytes.saturating_add(line.len());
        self.lines.push_back(line);
        while self.lines.len() > MAX_BUFFERED_LINES || self.total_bytes > MAX_BUFFER_BYTES {
            let Some(dropped) = self.lines.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(dropped.len());
        }
    }

    /// Returns a snapshot of the buffered lines, oldest first.
    fn lines(&self) -> Vec<String> {
        self.lines.iter().cloned().collect()
    }

    /// Empties the buffer (called on every start so restarts get a clean log).
    fn clear(&mut self) {
        self.lines.clear();
        self.total_bytes = 0;
    }
}

/// Truncates `line` to [`MAX_LINE_BYTES`], cutting at a char boundary (S3).
fn truncate_line(line: &str) -> String {
    if line.len() <= MAX_LINE_BYTES {
        return line.to_string();
    }
    let mut end = MAX_LINE_BYTES;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    line[..end].to_string()
}

/// Spawns a reader thread draining `stream` line-by-line into `buffer` (R11:
/// one thread each for stdout and stderr). The thread exits on EOF, which
/// happens when the process group dies and the pipes close.
///
/// Each `read_line` is bounded by [`MAX_LINE_BYTES`] + 1 so a stream without
/// newlines cannot grow unbounded in memory; the remainder becomes the next
/// "line".
fn spawn_reader(stream: impl Read + Send + 'static, buffer: Arc<Mutex<OutputBuffer>>) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            let mut limited = (&mut reader).take((MAX_LINE_BYTES as u64) + 1);
            match limited.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    while line.ends_with(['\n', '\r']) {
                        line.pop();
                    }
                    let line = truncate_line(&line);
                    lock_output(&buffer).push(line);
                }
            }
        }
    })
}

/// Recovers a lock even if a previous holder panicked mid-mutation; the data
/// itself stays consistent, so propagating the poison would only brick the
/// server-control feature.
fn lock_output(buffer: &Mutex<OutputBuffer>) -> MutexGuard<'_, OutputBuffer> {
    buffer.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Internal state machine. The [`Child`] handle lives inside the managed
/// variants and stays unreaped while the group is managed (S2a: a zombie's
/// pid cannot be recycled, pinning the group-leader pid).
enum ManagedState {
    Stopped,
    Starting,
    Running { pgid: i32, child: Child },
    Stopping { pgid: i32, child: Child },
}

impl ManagedState {
    /// Returns the group-leader pid when a group is managed.
    fn pgid(&self) -> Option<i32> {
        match self {
            Self::Running { pgid, .. } | Self::Stopping { pgid, .. } => Some(*pgid),
            Self::Stopped | Self::Starting => None,
        }
    }

    /// Mutable access to the child handle, when one is managed.
    fn child_mut(&mut self) -> Option<&mut Child> {
        match self {
            Self::Running { pgid: _, child } | Self::Stopping { pgid: _, child } => Some(child),
            Self::Stopped | Self::Starting => None,
        }
    }
}

/// Result of a `killpg(pgid, 0)` liveness probe (S2c).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupLiveness {
    /// At least one process exists in the group.
    Alive,
    /// No process exists in the group (`ESRCH`).
    Dead,
    /// The group exists but is owned by another user (`EPERM`): stale or
    /// foreign — must NEVER be signalled.
    Foreign,
}

/// Outcome of sending a signal to a process group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignalOutcome {
    /// The signal was delivered.
    Sent,
    /// `ESRCH`: no process in the group.
    NoProcess,
    /// `EPERM` (or an unexpected errno): treat as foreign/stale, never signal.
    Foreign,
}

/// Reads the process-group id and start time (clock ticks since boot) of
/// `pid` from `/proc/<pid>/stat`.
///
/// Field positions (1-based): `pgrp` = 5, `starttime` = 22. The second
/// field `(comm)` may contain spaces and parentheses, so parsing starts
/// after the LAST `)`.
fn proc_group_info(pid: i32) -> Option<(i32, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = &stat[stat.rfind(')')? + 1..];
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    // `fields[0]` is stat field 3 (state), so stat field N is index N - 3.
    let pgrp = fields.get(2)?.parse().ok()?;
    let starttime = fields.get(19)?.parse().ok()?;
    Some((pgrp, starttime))
}

/// Owns and supervises the managed server script's process group.
///
/// Cheap to share behind an [`Arc`]; all public methods are safe to call
/// from any thread. Start/stop/restart serialize on the `operation` mutex;
/// [`ProcessManager::probe_status`] and [`ProcessManager::output`] never
/// block behind them.
pub struct ProcessManager {
    /// Short-lived state slot (R5): probes take ONLY this lock.
    state: Mutex<ManagedState>,
    /// Long-held operation lock (R5): start/stop/restart hold it for the
    /// whole operation, serializing every state transition (R3).
    operation: Mutex<()>,
    output: Arc<Mutex<OutputBuffer>>,
    /// This app process's start time (clock ticks since boot), the anchor
    /// for pgid-reuse re-validation before any signal (S2b).
    app_start_time: u64,
    /// SIGTERM→SIGKILL grace period (R9: injectable so tests run fast).
    stop_timeout: Duration,
    /// When true, [`Drop`] kills the managed group (R9: tests must not leak
    /// processes). Production keeps this false: servers survive app quit (D7).
    kill_on_drop: AtomicBool,
}

impl Default for ProcessManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessManager {
    /// Creates a manager with the default stop timeout ([`DEFAULT_STOP_TIMEOUT`]).
    pub fn new() -> Self {
        Self::with_stop_timeout(DEFAULT_STOP_TIMEOUT)
    }

    /// Creates a manager with an injectable SIGTERM→SIGKILL grace period (R9).
    pub fn with_stop_timeout(stop_timeout: Duration) -> Self {
        // Anchor for the S2b re-validation: any group member must have
        // started at or after this app. Falls back to 0 (check vacuously
        // passes) if /proc/self/stat is unreadable — it always is on Linux.
        let app_start_time = proc_group_info(i32::try_from(std::process::id()).unwrap_or(0))
            .map_or(0, |(_, starttime)| starttime);
        Self {
            state: Mutex::new(ManagedState::Stopped),
            operation: Mutex::new(()),
            output: Arc::new(Mutex::new(OutputBuffer::default())),
            app_start_time,
            stop_timeout,
            kill_on_drop: AtomicBool::new(false),
        }
    }

    /// Opts in to killing the managed group on drop (R9).
    ///
    /// Tests use this so short-lived processes never outlive the test.
    /// Production keeps the default (false) so managed servers survive app
    /// quit (D7: LlamaDesk is a monitor, not an owner).
    pub fn set_kill_on_drop(&self, value: bool) {
        self.kill_on_drop.store(value, Ordering::Relaxed);
    }

    fn lock_state(&self) -> MutexGuard<'_, ManagedState> {
        // Poisoning only means another thread panicked mid-mutation; the
        // state machine data itself is still consistent, so recover.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_operation(&self) -> MutexGuard<'_, ()> {
        self.operation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Probes the current status taking ONLY the short state lock (R5):
    /// never blocks behind a running stop.
    ///
    /// Reaps an exited child (R7) and resets to `Stopped` when the group is
    /// dead or foreign. Returns `(state, group-leader pid)`.
    pub fn probe_status(&self) -> (ServerProcessState, Option<i32>) {
        let mut state = self.lock_state();
        if !matches!(
            *state,
            ManagedState::Running { .. } | ManagedState::Stopping { .. }
        ) {
            return match *state {
                ManagedState::Starting => (ServerProcessState::Starting, None),
                ManagedState::Stopped => (ServerProcessState::Stopped, None),
                // Exhausted above; kept total for the compiler.
                ManagedState::Running { .. } | ManagedState::Stopping { .. } => {
                    unreachable!("guarded by the matches! check above")
                }
            };
        }
        let pgid = state.pgid().expect("Running/Stopping always carry a pgid");

        // Reap an exited child so its pid does not linger as a zombie (R7).
        // The group can still be alive through other members (D2: the
        // script may exit after spawning servers).
        if let Some(child) = state.child_mut() {
            let _ = child.try_wait();
        }

        let wire_state = if matches!(*state, ManagedState::Stopping { .. }) {
            ServerProcessState::Stopping
        } else {
            ServerProcessState::Running
        };
        match self.group_liveness(pgid) {
            GroupLiveness::Alive => (wire_state, Some(pgid)),
            // Dead or foreign: reset WITHOUT signalling (S2c).
            GroupLiveness::Dead | GroupLiveness::Foreign => {
                *state = ManagedState::Stopped;
                (ServerProcessState::Stopped, None)
            }
        }
    }

    /// Returns a snapshot of the buffered script output, oldest first (D5).
    pub fn output(&self) -> ServerOutput {
        ServerOutput {
            lines: lock_output(&self.output).lines(),
        }
    }

    /// Starts the configured script in its own process group (D1/S1).
    ///
    /// `raw_script_path` comes from [`AppConfig`] only (S5: never env, never
    /// a UI argument) and is re-validated on every call (S4: the config can
    /// change on disk between saves).
    pub fn start(&self, raw_script_path: &str) -> Result<ServerProcessStatus, String> {
        let _operation = self.lock_operation();
        self.start_locked(raw_script_path)
    }

    /// Stops the managed script (D3): SIGTERM to the group, bounded wait,
    /// SIGKILL escalation, bounded reap (R7).
    ///
    /// Errors when nothing is managed. A stale or foreign group is reset to
    /// Stopped without signalling (S2b/S2c).
    pub fn stop(&self) -> Result<(), String> {
        let _operation = self.lock_operation();
        self.stop_locked()
    }

    /// Restarts the managed script: stop (when managed) + start, with the
    /// output buffer reset by the start.
    pub fn restart(&self, raw_script_path: &str) -> Result<ServerProcessStatus, String> {
        let _operation = self.lock_operation();
        // probe_status takes only the state lock, so this is safe under the
        // operation lock.
        let (state, _) = self.probe_status();
        if matches!(
            state,
            ServerProcessState::Running | ServerProcessState::Stopping
        ) {
            self.stop_locked()?;
        }
        self.start_locked(raw_script_path)
    }

    /// [`ProcessManager::start`] body; the caller must hold the operation lock.
    fn start_locked(&self, raw_script_path: &str) -> Result<ServerProcessStatus, String> {
        let resolved = self.resolve_script(raw_script_path)?;

        {
            let state = self.lock_state();
            if !matches!(*state, ManagedState::Stopped) {
                return Err("server is already managed; stop it before starting again".to_string());
            }
        }

        // Every run starts with a clean output log (restart requirement).
        lock_output(&self.output).clear();

        {
            let mut state = self.lock_state();
            *state = ManagedState::Starting;
        }

        // The real script runs relative binaries (e.g. `./build/bin/llama-server`),
        // so the cwd must be the script's own directory (R1).
        let script_dir = resolved
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);

        let mut command = Command::new("bash");
        command
            .arg(&resolved)
            .current_dir(&script_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SECURITY control (S1): make the child a process-group leader so
        // every server it spawns inherits the group, and a `kill 0` from the
        // script's SIGTERM trap cannot reach LlamaDesk itself. Never omit.
        command.process_group(0);

        let mut child = command.spawn().map_err(|error| {
            let mut state = self.lock_state();
            *state = ManagedState::Stopped;
            format!("failed to start server script: {error}")
        })?;

        // Two reader threads (R11): stdout and stderr, both exit on EOF when
        // the group dies and the pipes close.
        if let Some(stdout) = child.stdout.take() {
            spawn_reader(stdout, Arc::clone(&self.output));
        }
        if let Some(stderr) = child.stderr.take() {
            spawn_reader(stderr, Arc::clone(&self.output));
        }

        // process_group(0) made the child its own group leader: pid == pgid.
        let pgid = child.id() as i32;
        {
            let mut state = self.lock_state();
            *state = ManagedState::Running { pgid, child };
        }

        Ok(ServerProcessStatus {
            state: ServerProcessState::Running,
            pid: Some(pgid),
            script_path: resolved.display().to_string(),
        })
    }

    /// [`ProcessManager::stop`] body; the caller must hold the operation lock.
    fn stop_locked(&self) -> Result<(), String> {
        // Flip to Stopping under a short state lock; the Child handle stays
        // inside the state so the group-leader pid remains pinned (S2a).
        let pgid = {
            let mut state = self.lock_state();
            match std::mem::replace(&mut *state, ManagedState::Stopped) {
                ManagedState::Running { pgid, child }
                | ManagedState::Stopping { pgid, child } => {
                    *state = ManagedState::Stopping { pgid, child };
                    pgid
                }
                ManagedState::Stopped => {
                    return Err("no managed server process to stop".to_string());
                }
                // Unreachable in practice: `start` holds the operation lock
                // for its whole duration, so a stop can never observe
                // Starting. Stopped is the correct resting state anyway.
                ManagedState::Starting => {
                    return Err("server is starting; try again shortly".to_string());
                }
            }
        };

        // Re-validate group identity before ANY signal (S2b): the group must
        // contain at least one member that started after this app. A stale
        // or recycled pgid is reset without signalling.
        if !self.group_is_ours(pgid) {
            let mut state = self.lock_state();
            *state = ManagedState::Stopped;
            return Ok(());
        }

        // D3: SIGTERM first. EPERM → never signal (S2c); ESRCH → already gone.
        match self.signal_group(pgid, libc::SIGTERM) {
            SignalOutcome::Sent | SignalOutcome::NoProcess => {}
            SignalOutcome::Foreign => {
                let mut state = self.lock_state();
                *state = ManagedState::Stopped;
                return Ok(());
            }
        }

        // D3: bounded wait (default 10s, injectable per R9). Reap the exited
        // child each tick: an unreaped zombie would keep `killpg(pgid, 0)`
        // succeeding and stall the escalation for the whole timeout.
        let deadline = Instant::now() + self.stop_timeout;
        loop {
            let _ = self.reap_child();
            match self.group_liveness(pgid) {
                GroupLiveness::Alive => {
                    if Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(TERM_POLL_TICK);
                }
                GroupLiveness::Dead | GroupLiveness::Foreign => break,
            }
        }

        // SIGKILL escalation guarantees Stop never hangs (D3/R2). Re-validate
        // first: the pgid could have been recycled during the wait.
        if matches!(self.group_liveness(pgid), GroupLiveness::Alive) && self.group_is_ours(pgid) {
            let _ = self.signal_group(pgid, libc::SIGKILL);
        }

        // Bounded blocking reap after the final signal (R7).
        let reap_deadline = Instant::now() + REAP_TIMEOUT;
        loop {
            if self.reap_child() || Instant::now() >= reap_deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let mut state = self.lock_state();
        *state = ManagedState::Stopped;
        Ok(())
    }

    /// Expands, validates, and existence-checks the configured script path.
    ///
    /// Runs on EVERY start (S4): the config file can change on disk between
    /// saves, so a previously valid path may be gone by the next start.
    fn resolve_script(&self, raw_script_path: &str) -> Result<PathBuf, String> {
        let resolved = expand_script_path(raw_script_path).map_err(|error| error.to_string())?;
        let metadata = std::fs::metadata(&resolved).map_err(|_| {
            format!("server script not found: {}", resolved.display())
        })?;
        if !metadata.is_file() {
            return Err(format!(
                "server script is not a regular file: {}",
                resolved.display()
            ));
        }
        Ok(resolved)
    }

    /// Non-blocking reap of the managed child, if it exited (R7). Returns
    /// `true` when the child is reaped, already reaped, or not managed.
    fn reap_child(&self) -> bool {
        let mut state = self.lock_state();
        match state.child_mut() {
            Some(child) => child.try_wait().ok().flatten().is_some(),
            None => true,
        }
    }

    /// Probes group liveness with `killpg(pgid, 0)` (D2/S2c).
    fn group_liveness(&self, pgid: i32) -> GroupLiveness {
        // SAFETY: `pgid` is the group-leader pid of a child this manager
        // spawned (or was reset from our own state); a negative-first-argument
        // killpg targets the whole group. Signal 0 sends nothing — it only
        // probes existence and permissions, so there is no side effect.
        let result = unsafe { libc::killpg(pgid, 0) };
        if result == 0 {
            return GroupLiveness::Alive;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EPERM) => GroupLiveness::Foreign,
            Some(libc::ESRCH) => GroupLiveness::Dead,
            other => {
                log::warn!(
                    "server control: unexpected killpg({pgid}, 0) errno {other:?}; treating group as foreign"
                );
                GroupLiveness::Foreign
            }
        }
    }

    /// Sends `signal` to the process group, classifying the result (S2c).
    fn signal_group(&self, pgid: i32, signal: i32) -> SignalOutcome {
        // SAFETY: `pgid` is the group-leader pid of a child this manager
        // spawned, and `signal` is one of the libc SIGTERM/SIGKILL constants.
        // Call sites re-validate group identity (`group_is_ours`) under the
        // same operation-lock span before signalling.
        let result = unsafe { libc::killpg(pgid, signal) };
        if result == 0 {
            return SignalOutcome::Sent;
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(libc::EPERM) => SignalOutcome::Foreign,
            Some(libc::ESRCH) => SignalOutcome::NoProcess,
            other => {
                log::warn!("server control: killpg({pgid}, {signal}) failed with errno {other:?}");
                // Unknown errno: behave like Foreign — never signal again.
                SignalOutcome::Foreign
            }
        }
    }

    /// Returns `true` when `pgid` looks like a group this app started: alive
    /// AND containing at least one member that started at or after this app
    /// (S2b pgid-reuse re-validation).
    fn group_is_ours(&self, pgid: i32) -> bool {
        if !matches!(self.group_liveness(pgid), GroupLiveness::Alive) {
            return false;
        }
        self.group_has_member_since(pgid, self.app_start_time)
    }

    /// Scans `/proc` for a process in group `pgid` that started at or after
    /// `anchor` (clock ticks since boot).
    fn group_has_member_since(&self, pgid: i32, anchor: u64) -> bool {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return false;
        };
        entries.flatten().any(|entry| {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
                return false;
            };
            proc_group_info(pid)
                .is_some_and(|(member_pgrp, starttime)| member_pgrp == pgid && starttime >= anchor)
        })
    }
}

impl Drop for ProcessManager {
    fn drop(&mut self) {
        // D7: production never kills managed servers on app quit — the
        // script's group is independent of the app. Tests opt in via
        // `set_kill_on_drop` so short-lived processes cannot leak (R9).
        if !self.kill_on_drop.load(Ordering::Relaxed) {
            return;
        }
        let Some(pgid) = self.lock_state().pgid() else {
            return;
        };
        // SAFETY: best-effort teardown of a group this manager spawned. The
        // pgid was captured from our own state moments ago; in the pathological
        // recycle case this could signal an unrelated new group, which is the
        // accepted trade-off for test-only cleanup (kill_on_drop defaults to
        // false in production).
        let _ = unsafe { libc::killpg(pgid, libc::SIGKILL) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;
    use std::io::Write;
    use std::sync::atomic::AtomicU64;

    /// Creates a unique directory under the system temp dir.
    ///
    /// Pattern reused from `app/commands.rs` tests.
    fn unique_temp_dir() -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "llamadesk-pm-test-{}-{}",
            std::process::id(),
            n
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// Writes `content` to `path` and marks it executable (Unix).
    ///
    /// Pattern reused from `app/commands.rs` tests.
    fn make_script(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create script parent dir");
        }
        let mut file = fs::File::create(path).expect("create script file");
        writeln!(file, "{content}").expect("write script");
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = file.metadata().expect("script metadata").permissions();
        permissions.set_mode(0o755);
        file.set_permissions(permissions).expect("set script executable");
    }

    /// Test manager that never leaks processes: short stop timeout and
    /// kill-on-drop enabled (R9).
    fn test_manager() -> ProcessManager {
        let manager = ProcessManager::with_stop_timeout(Duration::from_millis(500));
        manager.set_kill_on_drop(true);
        manager
    }

    /// Polls `check` every 50 ms until it returns `true` or `timeout` elapses.
    fn wait_until(timeout: Duration, mut check: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if check() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Returns the state character of `pid` from `/proc/<pid>/stat`, or
    /// `None` when the process has no /proc entry.
    fn process_state(pid: i32) -> Option<char> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after_comm = &stat[stat.rfind(')')? + 1..];
        after_comm
            .split_whitespace()
            .next()
            .and_then(|state| state.chars().next())
    }

    /// Returns `true` when `pid` exists and is not a zombie (a zombie still
    /// has a /proc entry but is effectively dead).
    fn process_alive(pid: i32) -> bool {
        process_state(pid).is_some_and(|state| state != 'Z')
    }

    /// Reads the first line of `path`, trimmed, once it exists.
    fn read_first_line(path: &Path) -> Option<String> {
        fs::read_to_string(path).ok().map(|contents| {
            contents
                .lines()
                .next()
                .unwrap_or_default()
                .trim()
                .to_string()
        })
    }

    /// Waits until `path` holds a parseable pid (the file appears before the
    /// shell finishes writing to it) and returns the pid.
    fn wait_for_pid(path: &Path) -> Option<i32> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(line) = read_first_line(path)
                && let Ok(pid) = line.parse::<i32>()
            {
                return Some(pid);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    // ------------------------------------------------------------------
    // Output ring buffer (S3, R6)
    // ------------------------------------------------------------------

    #[test]
    fn ring_buffer_drops_oldest_beyond_line_cap() {
        let mut buffer = OutputBuffer::default();
        for i in 0..(MAX_BUFFERED_LINES + 100) {
            buffer.push(format!("line {i}"));
        }
        assert_eq!(buffer.lines.len(), MAX_BUFFERED_LINES);
        assert_eq!(buffer.lines.front(), Some(&"line 100".to_string()));
        assert_eq!(buffer.lines.back(), Some(&format!("line {}", MAX_BUFFERED_LINES + 99)));
    }

    #[test]
    fn ring_buffer_caps_total_bytes() {
        let mut buffer = OutputBuffer::default();
        let line = "x".repeat(MAX_LINE_BYTES);
        for _ in 0..200 {
            buffer.push(line.clone());
        }
        assert!(buffer.total_bytes <= MAX_BUFFER_BYTES);
        // 1 MB / 16 KB = 64 lines is the most that can fit.
        assert!(buffer.lines.len() <= MAX_BUFFER_BYTES / MAX_LINE_BYTES);
    }

    #[test]
    fn truncate_line_bounds_long_lines_at_char_boundary() {
        let long = "y".repeat(MAX_LINE_BYTES * 2);
        assert_eq!(truncate_line(&long).len(), MAX_LINE_BYTES);
        assert_eq!(truncate_line("short"), "short");

        // Multi-byte characters: truncation must land on a char boundary.
        let multibyte = "é".repeat(MAX_LINE_BYTES);
        let truncated = truncate_line(&multibyte);
        assert!(truncated.len() <= MAX_LINE_BYTES);
        assert!(truncated.is_char_boundary(truncated.len()));
    }

    #[test]
    fn reader_thread_buffers_lines_and_truncates_overflow() {
        let buffer = Arc::new(Mutex::new(OutputBuffer::default()));
        let long_line = "z".repeat(MAX_LINE_BYTES + 5000);
        let data = format!("{long_line}\nshort line\n");
        let handle = spawn_reader(std::io::Cursor::new(data), Arc::clone(&buffer));
        handle.join().expect("reader thread");

        let lines = lock_output(&buffer).lines();
        // Bounded reads split the overflow into a follow-up "line" (documented
        // on `spawn_reader`): the 16 KB truncated head, the overflow remainder,
        // then the short line.
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].len(), MAX_LINE_BYTES, "first line truncated to cap");
        assert!(
            lines[1].chars().all(|c| c == 'z') && lines[1].len() < MAX_LINE_BYTES,
            "overflow remainder becomes the next line"
        );
        assert_eq!(lines[2], "short line");
    }

    // ------------------------------------------------------------------
    // Lifecycle (D1-D3, R1, R3, S1)
    // ------------------------------------------------------------------

    #[test]
    fn start_runs_script_in_its_own_directory() {
        // R1: the real script runs `./build/bin/llama-server` (relative), so
        // the cwd must be the script's parent directory.
        let dir = unique_temp_dir();
        let script = dir.join("run.sh");
        make_script(&script, "#!/usr/bin/env bash\npwd -P\n");
        let manager = test_manager();

        let status = manager
            .start(script.to_str().expect("utf8 path"))
            .expect("start");
        assert_eq!(status.state, ServerProcessState::Running);
        assert!(status.pid.is_some());

        let canonical = fs::canonicalize(&dir).expect("canonical dir");
        let canonical_str = canonical.to_str().expect("utf8 canonical");
        let got_expected = wait_until(Duration::from_secs(5), || {
            manager.output().lines.first().map(String::as_str) == Some(canonical_str)
        });
        assert!(
            got_expected,
            "expected pwd output {canonical_str}, got {:?}",
            manager.output().lines
        );

        let _ = manager.stop();
    }

    #[test]
    fn child_runs_in_its_own_process_group() {
        // S1: process_group(0) is a SECURITY control — the child must be its
        // own group leader, never sharing the app's group.
        let dir = unique_temp_dir();
        let script = dir.join("run.sh");
        make_script(&script, "#!/usr/bin/env bash\nsleep 30\n");
        let manager = test_manager();

        let status = manager
            .start(script.to_str().expect("utf8 path"))
            .expect("start");
        let pgid = status.pid.expect("running status carries a pid");

        let (child_pgrp, _) = proc_group_info(pgid).expect("child visible in /proc");
        assert_eq!(child_pgrp, pgid, "child must lead its own process group");

        let app_pgid = proc_group_info(i32::try_from(std::process::id()).expect("pid fits i32"))
            .map(|(pgrp, _)| pgrp);
        assert_ne!(
            Some(child_pgrp),
            app_pgid,
            "child group must differ from the app's group"
        );

        let _ = manager.stop();
    }

    #[test]
    fn start_stop_restart_lifecycle() {
        let dir = unique_temp_dir();
        let script = dir.join("run.sh");
        let pid_file = dir.join("life_pid.txt");
        make_script(
            &script,
            "#!/usr/bin/env bash\necho hello\nsleep 60 &\necho $! > life_pid.txt\nwait\n",
        );
        let script_arg = script.to_str().expect("utf8 path");
        let manager = test_manager();

        // Start.
        let status = manager.start(script_arg).expect("start");
        assert_eq!(status.state, ServerProcessState::Running);
        assert!(status.pid.is_some());
        assert_eq!(status.script_path, script.to_str().expect("utf8"));

        // Double-start is rejected while managed.
        let error = manager.start(script_arg).unwrap_err();
        assert!(error.contains("already managed"), "unexpected error: {error}");

        // The background child records its pid; output is captured.
        let server_pid = wait_for_pid(&pid_file).expect("child pid recorded");
        assert!(wait_until(Duration::from_secs(5), || {
            manager.output().lines.iter().any(|line| line == "hello")
        }));

        // Stop kills the script AND its spawned child.
        manager.stop().expect("stop");
        assert!(
            wait_until(Duration::from_secs(5), || !process_alive(server_pid)),
            "spawned child must be gone after stop"
        );
        let (state, pid) = manager.probe_status();
        assert_eq!(state, ServerProcessState::Stopped);
        assert_eq!(pid, None);

        // Stop when stopped is an error.
        let error = manager.stop().unwrap_err();
        assert!(error.contains("no managed"), "unexpected error: {error}");

        // Restart = stop + start with output reset.
        fs::remove_file(&pid_file).ok();
        let status = manager.restart(script_arg).expect("restart");
        assert_eq!(status.state, ServerProcessState::Running);
        assert!(wait_until(Duration::from_secs(5), || pid_file.exists()));
        // The buffer was cleared on start and the new run re-emitted output.
        assert!(wait_until(Duration::from_secs(5), || {
            manager.output().lines.iter().any(|line| line == "hello")
        }));

        let _ = manager.stop();
    }

    #[test]
    fn stop_escalates_to_sigkill_after_injected_timeout() {
        // R9 + D3: a script that ignores SIGTERM (trap '' TERM is inherited
        // by the backgrounded `sleep` too) must still be stopped via the
        // SIGKILL escalation, bounded by the injectable timeout.
        let dir = unique_temp_dir();
        let script = dir.join("run.sh");
        let pid_file = dir.join("esc_pid.txt");
        make_script(
            &script,
            "#!/usr/bin/env bash\ntrap '' TERM\nsleep 60 &\necho $! > esc_pid.txt\nwait\n",
        );
        let manager = test_manager(); // 500 ms stop timeout

        manager
            .start(script.to_str().expect("utf8 path"))
            .expect("start");
        let server_pid = wait_for_pid(&pid_file).expect("child pid recorded");

        let started = Instant::now();
        manager.stop().expect("stop");
        let elapsed = started.elapsed();

        assert!(
            wait_until(Duration::from_secs(5), || !process_alive(server_pid)),
            "SIGTERM-ignoring child must be killed via SIGKILL escalation"
        );
        assert!(
            elapsed >= Duration::from_millis(400),
            "stop should have waited out the injected timeout, took {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(8),
            "stop must stay bounded, took {elapsed:?}"
        );
    }

    #[test]
    fn status_stays_running_when_script_self_exits() {
        // D2: the script may exit after spawning servers; the pgid persists
        // while group members exist, so status must remain Running.
        let dir = unique_temp_dir();
        let script = dir.join("run.sh");
        let pid_file = dir.join("d2_pid.txt");
        make_script(
            &script,
            "#!/usr/bin/env bash\nsleep 30 &\necho $! > d2_pid.txt\nexit 0\n",
        );
        let manager = test_manager();

        manager
            .start(script.to_str().expect("utf8 path"))
            .expect("start");
        assert!(wait_until(Duration::from_secs(5), || {
            matches!(manager.probe_status().0, ServerProcessState::Running)
        }));
        let server_pid = wait_for_pid(&pid_file).expect("child pid recorded");

        // Give the script time to exit; the group member keeps it Running.
        std::thread::sleep(Duration::from_millis(500));
        let (state, pid) = manager.probe_status();
        assert_eq!(state, ServerProcessState::Running);
        assert!(pid.is_some());
        assert!(process_alive(server_pid), "member must still run");

        // Stop signals the whole group, not just the (already exited) script.
        manager.stop().expect("stop");
        assert!(wait_until(Duration::from_secs(5), || !process_alive(server_pid)));
        let (state, _) = manager.probe_status();
        assert_eq!(state, ServerProcessState::Stopped);
    }

    #[test]
    fn exited_script_is_reaped_and_status_resets_to_stopped() {
        // R7: the status probe reaps the exited child (no zombie left), and
        // the state resets to Stopped once the group is dead.
        let dir = unique_temp_dir();
        let script = dir.join("run.sh");
        make_script(&script, "#!/usr/bin/env bash\nexit 0\n");
        let manager = test_manager();

        let status = manager
            .start(script.to_str().expect("utf8 path"))
            .expect("start");
        let pid = status.pid.expect("running status carries a pid");

        let stopped = wait_until(Duration::from_secs(5), || {
            manager.probe_status().0 == ServerProcessState::Stopped
        });
        assert!(stopped, "status must reset to Stopped after the script exits");

        // The child was reaped: its /proc entry is gone entirely.
        assert!(
            process_state(pid).is_none(),
            "reaped child must have no /proc entry (pid {pid})"
        );
    }

    #[test]
    fn start_rejects_missing_or_invalid_script() {
        // S4: exists + is-file re-checked on every start.
        let dir = unique_temp_dir();
        let manager = test_manager();

        let missing = dir.join("nope.sh");
        let error = manager.start(missing.to_str().expect("utf8")).unwrap_err();
        assert!(error.contains("not found"), "unexpected error: {error}");

        // A directory is not a regular file.
        let error = manager.start(dir.to_str().expect("utf8")).unwrap_err();
        assert!(error.contains("not a regular file"), "unexpected error: {error}");

        // Nothing was left managed after the failures.
        let (state, pid) = manager.probe_status();
        assert_eq!(state, ServerProcessState::Stopped);
        assert_eq!(pid, None);
    }
}