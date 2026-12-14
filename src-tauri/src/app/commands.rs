//! Tauri commands exposed to the frontend.
//!
//! Every command returns a serializable value or a `String` error, as required
//! by Tauri's `invoke` bridge. Command names, argument names and return shapes
//! form a deliberately frozen contract the frontend mirrors: the function name
//! is the invoke name verbatim, and `rename_all = "camelCase"` maps snake_case
//! parameters to the camelCase keys the frontend sends.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use tauri::State;

use crate::app::monitor::{probe_once, retention_cutoff_ms};
use crate::app::state::AppState;
use crate::domain::history::{GpuSample, ServerSample};
use crate::domain::server_control::{ServerOutput, ServerProcessState, ServerProcessStatus};
use crate::domain::snapshot::{ConnectionState, MonitorSnapshot};
use crate::infra::config::{AppConfig, expand_script_path, validate_server_url};
use crate::ports::storage::HistoryStore;

/// Upper bound for a single `test_connection` probe.
const TEST_TIMEOUT: Duration = Duration::from_secs(4);

/// Result of a one-shot connection test.
///
/// `null` is used for absent values (never coerced to `0`), matching the
/// contract's "missing values are null" rule.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionTest {
    /// Whether the probe reached the server.
    pub ok: bool,
    /// Human-readable result description.
    pub message: String,
    /// Server role, when reported.
    pub role: Option<String>,
    /// Server build identifier, when reported.
    pub build_info: Option<String>,
    /// Number of models reported, when the probe succeeded.
    pub model_count: Option<u64>,
}

/// Result of running the llama.cpp update script.
///
/// `old_version`/`new_version` are `null` when the version could not be read
/// (missing binary, empty `--version` output, etc.), never coerced to a
/// placeholder string.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateResult {
    /// Whether the update script exited successfully.
    pub success: bool,
    /// Version reported by `build/bin/llama-cli` (or `main`) before the update.
    pub old_version: Option<String>,
    /// Version reported by the same binary after the update.
    pub new_version: Option<String>,
    /// Combined stdout/stderr of the update script, trimmed.
    pub output: String,
}

/// Returns the current snapshot.
#[tauri::command]
pub fn get_snapshot(state: State<'_, AppState>) -> MonitorSnapshot {
    state.snapshot_clone()
}

/// Returns the current settings.
#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> AppConfig {
    state.current_config()
}

/// Validates, persists, and applies the supplied settings.
#[tauri::command]
pub fn update_settings(state: State<'_, AppState>, config: AppConfig) -> Result<AppConfig, String> {
    state
        .apply_config(config)
        .map_err(|error| error.to_string())
}

/// Probes `url` (or the configured server) and reports the outcome.
///
/// The target is validated as an absolute `http`/`https` URL before a provider
/// is built, and the probe is bounded by [`TEST_TIMEOUT`] so the command can
/// never hang.
#[tauri::command]
pub async fn test_connection(
    state: State<'_, AppState>,
    url: Option<String>,
) -> Result<ConnectionTest, String> {
    let target = url.unwrap_or_else(|| state.current_config().server_url);
    validate_server_url(&target).map_err(|error| error.to_string())?;
    let provider = state
        .build_provider(&target)
        .map_err(|error| error.to_string())?;

    let probe = tokio::time::timeout(TEST_TIMEOUT, probe_once(provider.as_ref()))
        .await
        .map_err(|_| "connection test timed out".to_string())?;
    let (connection, props, model_count) = probe;

    let ok = connection == ConnectionState::Connected;
    let message = if ok {
        format!("Connected to {target}")
    } else if connection == ConnectionState::Disconnected {
        format!("Could not reach {target}")
    } else {
        format!("{target} responded with an error")
    };

    Ok(ConnectionTest {
        ok,
        message,
        role: props.as_ref().map(|props| props.role.clone()),
        build_info: props.as_ref().and_then(|props| props.build_info.clone()),
        // A successful probe with an unreadable `/models` is `None`, not zero.
        model_count: if ok {
            model_count.map(|count| count as u64)
        } else {
            None
        },
    })
}

/// Returns server samples with a timestamp in `[fromMs, toMs]`.
#[tauri::command(rename_all = "camelCase")]
pub async fn get_server_history(
    state: State<'_, AppState>,
    from_ms: i64,
    to_ms: i64,
) -> Result<Vec<ServerSample>, String> {
    let store = store_of(state.inner())?;
    store
        .query_server_range(from_ms, to_ms)
        .await
        .map_err(|error| error.to_string())
}

/// Returns GPU samples with a timestamp in `[fromMs, toMs]`.
#[tauri::command(rename_all = "camelCase")]
pub async fn get_gpu_history(
    state: State<'_, AppState>,
    from_ms: i64,
    to_ms: i64,
) -> Result<Vec<GpuSample>, String> {
    let store = store_of(state.inner())?;
    store
        .query_gpu_range(from_ms, to_ms)
        .await
        .map_err(|error| error.to_string())
}

/// Deletes samples older than the configured retention window and returns the
/// number of rows removed.
#[tauri::command]
pub async fn prune_history(state: State<'_, AppState>) -> Result<u64, String> {
    let store = store_of(state.inner())?;
    let cutoff = retention_cutoff_ms(
        state.current_config().retention_hours,
        chrono::Utc::now().timestamp_millis(),
    );
    store.prune(cutoff).await.map_err(|error| error.to_string())
}

/// Returns the repository root by walking up three levels from `exe`.
///
/// In dev mode the binary lives at `<repo>/target/debug/llamadesk`; walking up
/// three levels lands on the repo root where `scripts/` lives. This is
/// launch-directory independent, unlike [`std::env::current_dir`]. Returns
/// `None` when `exe` has fewer than three ancestors.
fn repo_root_from(exe: &Path) -> Option<PathBuf> {
    exe.parent()?.parent()?.parent().map(Path::to_path_buf)
}

/// Appends `path` to `candidates` unless it is absent or already present.
///
/// Order-preserving: the first occurrence keeps its position, so a path shared
/// by two tiers is tried at the higher-priority tier.
fn push_unique(candidates: &mut Vec<PathBuf>, path: Option<PathBuf>) {
    if let Some(path) = path
        && !candidates.contains(&path)
    {
        candidates.push(path);
    }
}

/// Builds the ordered update-script candidates for the given inputs.
///
/// Order, first existing file wins: explicit override, `<exe_dir>/scripts`,
/// `<exe_dir>/../scripts` (installed prefixes), the dev repo root (three
/// parents up), then the working directory. Duplicates are dropped while
/// preserving order. All inputs are explicit so tests never touch the process
/// environment.
fn script_candidates(
    exe: Option<&Path>,
    cwd: Option<&Path>,
    override_path: Option<&Path>,
) -> Vec<PathBuf> {
    const REL: &str = "scripts/update-llama.sh";
    let mut candidates = Vec::new();
    push_unique(&mut candidates, override_path.map(Path::to_path_buf));
    if let Some(dir) = exe.and_then(Path::parent) {
        // `<prefix>/llamadesk` keeps `scripts/` beside itself ...
        push_unique(&mut candidates, Some(dir.join(REL)));
        // ... while `<prefix>/bin/llamadesk` keeps it one level up.
        push_unique(&mut candidates, dir.parent().map(|parent| parent.join(REL)));
    }
    push_unique(
        &mut candidates,
        exe.and_then(repo_root_from).map(|root| root.join(REL)),
    );
    push_unique(&mut candidates, cwd.map(|dir| dir.join(REL)));
    candidates
}

/// Formats the "not found" error, listing every candidate path, one per line.
fn script_not_found_error(candidates: &[PathBuf]) -> String {
    if candidates.is_empty() {
        return "update script not found; tried:\n  (no candidates available)".to_string();
    }
    let tried = candidates
        .iter()
        .map(|path| format!("  {}", path.display()))
        .collect::<Vec<_>>()
        .join("\n");
    format!("update script not found; tried:\n{tried}")
}

/// Returns the first candidate that is an existing regular file.
///
/// `is_file()` (not `exists()`) so a directory named `update-llama.sh` is
/// never selected and later fails inside `bash`.
fn find_script(candidates: &[PathBuf]) -> Result<PathBuf, String> {
    candidates
        .iter()
        .find(|path| path.is_file())
        .cloned()
        .ok_or_else(|| script_not_found_error(candidates))
}

/// Resolves the update script from explicit inputs, without touching the env.
///
/// A supplied override is authoritative: when it is not a file, resolution
/// fails closed instead of running a different script, and the error lists the
/// override first followed by the remaining candidates.
fn resolve_update_script_from(
    exe: Option<&Path>,
    cwd: Option<&Path>,
    override_path: Option<&Path>,
) -> Result<PathBuf, String> {
    let candidates = script_candidates(exe, cwd, override_path);
    if let Some(path) = override_path {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(script_not_found_error(&candidates));
    }
    find_script(&candidates)
}

/// Resolves the update script from the process environment.
///
/// `LLAMA_UPDATE_SCRIPT` has top precedence and is trusted by design: whoever
/// can set it can already choose code to run. An empty value is treated as
/// unset; a non-empty value that does not point at a file fails closed (see
/// [`resolve_update_script_from`]) so a typo is reported rather than silently
/// running another script. Without an override every candidate is tried and
/// the error enumerates them.
fn resolve_update_script() -> Result<PathBuf, String> {
    let override_path = std::env::var("LLAMA_UPDATE_SCRIPT")
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let exe = std::env::current_exe().ok();
    let cwd = std::env::current_dir().ok();
    resolve_update_script_from(exe.as_deref(), cwd.as_deref(), override_path.as_deref())
}

/// Runs the llama.cpp update script and reports the old vs new version.
///
/// Resolves `LLAMA_DIR` (default `$HOME/llama.cpp`) and the script path via
/// [`resolve_update_script`]: `LLAMA_UPDATE_SCRIPT` first (fail-closed), then
/// `<exe_dir>/scripts`, `<exe_dir>/../scripts`, the dev repo root, and the
/// working directory. Delegates to [`update_llama_inner`] on a blocking thread
/// so the command stays non-blocking.
#[allow(unused_variables)] // `state` is reserved for future use; the command is self-contained.
#[tauri::command]
pub async fn update_llama(state: State<'_, AppState>) -> Result<UpdateResult, String> {
    let llama_dir = std::env::var("LLAMA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::home_dir().unwrap_or_default().join("llama.cpp"));
    let script = resolve_update_script()?;
    tauri::async_runtime::spawn_blocking(move || update_llama_inner(&llama_dir, &script))
        .await
        .map_err(|error| error.to_string())?
}

/// Synchronously runs the update script and reads versions before and after.
///
/// Testable directly without Tauri. Never panics: missing binaries or scripts
/// surface as `Result` errors rather than crashes.
fn update_llama_inner(llama_dir: &Path, script: &Path) -> Result<UpdateResult, String> {
    if !script.exists() {
        return Err(format!("update script not found: {}", script.display()));
    }

    let binary = llama_dir.join("build/bin/llama-cli");
    let fallback = llama_dir.join("build/bin/main");
    let server_binary = llama_dir.join("build/bin/llama-server");

    let old_version = read_version(&binary, &fallback, &server_binary).ok();

    let output = std::process::Command::new("bash")
        .arg(script)
        .output()
        .map_err(|error| format!("failed to run update script: {error}"))?;
    let success = output.status.success();
    let output = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
    .trim()
    .to_string();

    let new_version = read_version(&binary, &fallback, &server_binary).ok();

    Ok(UpdateResult {
        success,
        old_version,
        new_version,
        output,
    })
}

/// Returns the first non-empty trimmed line of `binary --version`.
///
/// Tries `primary`, then `fallback`, then `server`, skipping binaries that
/// do not exist. Returns an error when none of them produces a version line.
fn read_version(primary: &Path, fallback: &Path, server: &Path) -> Result<String, String> {
    let mut spawn_error: Option<String> = None;
    for binary in [primary, fallback, server] {
        if !binary.exists() {
            continue;
        }
        let output = match std::process::Command::new(binary).arg("--version").output() {
            Ok(output) => output,
            Err(error) => {
                spawn_error = Some(format!("failed to run {}: {error}", binary.display()));
                continue;
            }
        };
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let line = line.trim();
            if !line.is_empty() {
                return Ok(line.to_string());
            }
        }
    }
    Err(match spawn_error {
        Some(error) => {
            format!(
                "no version output from {}, {}, or {}: {error}",
                primary.display(),
                fallback.display(),
                server.display()
            )
        }
        None => format!(
            "no version output from {}, {}, or {}",
            primary.display(),
            fallback.display(),
            server.display()
        ),
    })
}

/// Returns the history store, or a serializable error when history is disabled.
fn store_of(state: &AppState) -> Result<Arc<dyn HistoryStore>, String> {
    state
        .store()
        .ok_or_else(|| "history store is unavailable".to_string())
}

/// Builds the display script path for status payloads (R4: tilde-expanded,
/// resolved). Falls back to the raw stored value when expansion fails, so a
/// status report never errors over a cosmetic path problem.
fn display_script_path(raw: &str) -> String {
    expand_script_path(raw)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| raw.to_string())
}

/// Returns the current status of the managed server script.
///
/// Takes only the manager's short state lock, so it never blocks behind a
/// running stop (R5).
#[tauri::command]
pub fn server_status(state: State<'_, AppState>) -> Result<ServerProcessStatus, String> {
    let (managed_state, pid) = state.process_manager().probe_status();
    Ok(ServerProcessStatus {
        state: managed_state,
        pid,
        script_path: display_script_path(&state.current_config().script_path),
    })
}

/// Starts the configured server script in its own process group.
///
/// The script path comes ONLY from the app config (S5: never env, never a
/// command argument) and is re-validated — expand, exists, is-file — on every
/// start (S4).
#[tauri::command]
pub async fn server_start(state: State<'_, AppState>) -> Result<ServerProcessStatus, String> {
    let manager = state.process_manager();
    let script_path = state.current_config().script_path;
    tauri::async_runtime::spawn_blocking(move || manager.start(&script_path))
        .await
        .map_err(|error| error.to_string())?
}

/// Stops the managed server script: SIGTERM to the whole process group,
/// escalating to SIGKILL after the bounded grace period (D3).
#[tauri::command]
pub async fn server_stop(state: State<'_, AppState>) -> Result<ServerProcessStatus, String> {
    let manager = state.process_manager();
    let script_path = state.current_config().script_path;
    tauri::async_runtime::spawn_blocking(move || {
        manager.stop()?;
        Ok(ServerProcessStatus {
            state: ServerProcessState::Stopped,
            pid: None,
            script_path: display_script_path(&script_path),
        })
    })
    .await
    .map_err(|error| error.to_string())?
}

/// Restarts the managed server script: stop (when managed) + start, with the
/// output buffer reset by the start.
#[tauri::command]
pub async fn server_restart(state: State<'_, AppState>) -> Result<ServerProcessStatus, String> {
    let manager = state.process_manager();
    let script_path = state.current_config().script_path;
    tauri::async_runtime::spawn_blocking(move || manager.restart(&script_path))
        .await
        .map_err(|error| error.to_string())?
}

/// Returns the recent output of the managed server script, oldest first.
#[tauri::command]
pub fn server_output(state: State<'_, AppState>) -> Result<ServerOutput, String> {
    Ok(state.process_manager().output())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Creates a unique directory under the system temp dir.
    fn unique_temp_dir() -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "llamadesk-update-test-{}-{}",
            std::process::id(),
            n
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    /// Writes `content` to `path` and marks it executable (Unix).
    fn make_script(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create script parent dir");
        }
        let mut file = fs::File::create(path).expect("create script file");
        writeln!(file, "{content}").expect("write script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = file.metadata().expect("script metadata").permissions();
            permissions.set_mode(0o755);
            file.set_permissions(permissions)
                .expect("set script executable");
        }
    }

    #[test]
    fn read_version_returns_first_non_empty_line() {
        let dir = unique_temp_dir();
        let bin = dir.join("build/bin/llama-cli");
        make_script(
            &bin,
            "#!/usr/bin/env bash\necho ''\necho 'llama.cpp b1234'\necho 'extra'\n",
        );
        let fallback = dir.join("build/bin/main");
        let server = dir.join("build/bin/llama-server");

        let version = read_version(&bin, &fallback, &server).expect("version from primary");

        assert_eq!(version, "llama.cpp b1234");
    }

    #[test]
    fn read_version_falls_back_to_secondary_binary() {
        let dir = unique_temp_dir();
        let primary = dir.join("build/bin/llama-cli");
        let fallback = dir.join("build/bin/main");
        let server = dir.join("build/bin/llama-server");
        make_script(
            &fallback,
            "#!/usr/bin/env bash\necho 'llama.cpp fallback-9'\n",
        );

        let version = read_version(&primary, &fallback, &server).expect("version from fallback");

        assert_eq!(version, "llama.cpp fallback-9");
    }

    #[test]
    fn read_version_errors_when_no_binary_exists() {
        let dir = unique_temp_dir();
        let primary = dir.join("build/bin/llama-cli");
        let fallback = dir.join("build/bin/main");
        let server = dir.join("build/bin/llama-server");

        let error = read_version(&primary, &fallback, &server).unwrap_err();

        assert!(error.contains("no version output"));
    }

    #[test]
    fn update_llama_inner_missing_script_errors() {
        let dir = unique_temp_dir();
        let script = dir.join("scripts/update-llama.sh");

        let error = update_llama_inner(&dir, &script).unwrap_err();

        assert!(error.contains("update script not found"));
    }

    #[test]
    fn update_llama_inner_reports_old_and_new_version() {
        let dir = unique_temp_dir();

        // Fake binary reporting the old version.
        let bin = dir.join("build/bin/llama-cli");
        make_script(&bin, "#!/usr/bin/env bash\necho 'llama.cpp 1.0.0'\n");

        // Fake upgrade script that replaces the binary with a new version.
        let script = dir.join("scripts/update-llama.sh");
        make_script(
            &script,
            r#"#!/usr/bin/env bash
SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
LLAMA_DIR="$(cd -- "$SCRIPT_DIR/.." && pwd)"
BIN="$LLAMA_DIR/build/bin/llama-cli"
cat > "$BIN" <<'INNER'
#!/usr/bin/env bash
echo "llama.cpp 2.0.0"
INNER
chmod +x "$BIN"
echo "llama.cpp 2.0.0"
"#,
        );

        let result = update_llama_inner(&dir, &script).expect("update should run");

        assert!(result.success, "update should succeed: {}", result.output);
        assert_eq!(result.old_version.as_deref(), Some("llama.cpp 1.0.0"));
        assert_eq!(result.new_version.as_deref(), Some("llama.cpp 2.0.0"));
        assert!(result.output.contains("2.0.0"));
    }

    #[test]
    fn script_candidates_puts_override_first() {
        let exe = PathBuf::from("/opt/llamadesk/bin/llamadesk");
        let override_path = PathBuf::from("/srv/u.sh");

        let candidates = script_candidates(Some(&exe), None, Some(&override_path));

        assert_eq!(candidates.first(), Some(&override_path));
    }

    #[test]
    fn script_candidates_handle_missing_inputs() {
        let candidates = script_candidates(None, None, None);

        assert!(candidates.is_empty());
    }

    #[test]
    fn script_candidates_dedupe() {
        let dir = unique_temp_dir();
        // Dev layout: the three-parents-up root equals the working directory.
        let exe = dir.join("target/debug/llamadesk");
        let repo_script = dir.join("scripts/update-llama.sh");

        let candidates = script_candidates(Some(&exe), Some(&dir), None);

        assert_eq!(
            candidates
                .iter()
                .filter(|path| **path == repo_script)
                .count(),
            1,
            "repo script must appear once: {candidates:?}"
        );
        assert_eq!(
            candidates,
            vec![
                dir.join("target/debug/scripts/update-llama.sh"),
                dir.join("target/scripts/update-llama.sh"),
                repo_script,
            ]
        );
    }

    #[test]
    fn find_script_prefers_installed_prefix_scripts() {
        let dir = unique_temp_dir();
        let exe = dir.join("prefix/bin/llamadesk");
        let script = dir.join("prefix/scripts/update-llama.sh");
        make_script(&script, "#!/usr/bin/env bash\n");

        let candidates = script_candidates(Some(&exe), None, None);
        let found = find_script(&candidates).expect("installed script found");

        assert_eq!(found, script);
        assert!(candidates.contains(&dir.join("prefix/bin/scripts/update-llama.sh")));
    }

    #[test]
    fn find_script_prefers_exe_adjacent_scripts() {
        let dir = unique_temp_dir();
        let exe = dir.join("app/llamadesk");
        let script = dir.join("app/scripts/update-llama.sh");
        make_script(&script, "#!/usr/bin/env bash\n");

        let found = find_script(&script_candidates(Some(&exe), None, None))
            .expect("exe-adjacent script found");

        assert_eq!(found, script);
    }

    #[test]
    fn find_script_falls_back_to_dev_repo_walk_up() {
        let dir = unique_temp_dir();
        let exe = dir.join("target/debug/llamadesk");
        let script = dir.join("scripts/update-llama.sh");
        make_script(&script, "#!/usr/bin/env bash\n");

        let found =
            find_script(&script_candidates(Some(&exe), None, None)).expect("repo script found");

        assert_eq!(found, script);
    }

    #[test]
    fn find_script_uses_working_directory_as_last_resort() {
        let dir = unique_temp_dir();
        let work = dir.join("work");
        let script = work.join("scripts/update-llama.sh");
        make_script(&script, "#!/usr/bin/env bash\n");

        let found =
            find_script(&script_candidates(None, Some(&work), None)).expect("cwd script found");

        assert_eq!(found, script);
    }

    #[test]
    fn find_script_error_lists_every_candidate() {
        let dir = unique_temp_dir();
        let exe = dir.join("prefix/bin/llamadesk");
        let override_path = dir.join("srv/u.sh");
        let work = dir.join("work");
        let candidates = script_candidates(Some(&exe), Some(&work), Some(&override_path));

        let error = find_script(&candidates).unwrap_err();

        assert!(error.starts_with("update script not found"));
        for candidate in &candidates {
            assert!(
                error.contains(&candidate.display().to_string()),
                "error must list {}: {error}",
                candidate.display()
            );
        }
    }

    #[test]
    fn find_script_rejects_directory_named_like_script() {
        let dir = unique_temp_dir();
        let exe = dir.join("app/llamadesk");
        let decoy = dir.join("app/scripts/update-llama.sh");
        fs::create_dir_all(&decoy).expect("create decoy directory");
        let candidates = script_candidates(Some(&exe), None, None);

        let error = find_script(&candidates).unwrap_err();

        assert!(error.starts_with("update script not found"));
        assert!(
            error.contains(&decoy.display().to_string()),
            "error must list the rejected directory: {error}"
        );
    }

    #[test]
    fn missing_override_fails_closed() {
        let dir = unique_temp_dir();
        let exe = dir.join("prefix/bin/llamadesk");
        let installed = dir.join("prefix/scripts/update-llama.sh");
        make_script(&installed, "#!/usr/bin/env bash\n");
        let override_path = dir.join("missing/override.sh");

        let error = resolve_update_script_from(Some(&exe), None, Some(&override_path))
            .expect_err("missing override must fail closed");

        assert!(error.starts_with("update script not found"));
        assert!(
            error.contains(&override_path.display().to_string()),
            "override must be listed first: {error}"
        );
        let first_listed = error.lines().nth(1).expect("one candidate line");
        assert!(
            first_listed.contains(&override_path.display().to_string()),
            "override must head the list: {error}"
        );
        assert!(
            error.contains(&installed.display().to_string()),
            "remaining candidates must still be listed: {error}"
        );
    }

    #[test]
    fn find_script_prefers_user_prefix_over_home_walk_up() {
        // Regression for the reported bug: an installed `~/.local/bin/llamadesk`
        // walks three parents up to `$HOME`, so `$HOME/scripts/update-llama.sh`
        // used to win. Here `home` models `$HOME` and `home/.local` models the
        // user prefix; the prefix script must win even when the walk-up script
        // exists.
        let home = unique_temp_dir();
        let exe = home.join(".local/bin/llamadesk");
        let prefix_script = home.join(".local/scripts/update-llama.sh");
        let home_script = home.join("scripts/update-llama.sh");
        make_script(&prefix_script, "#!/usr/bin/env bash\n");
        make_script(&home_script, "#!/usr/bin/env bash\n");

        let found = find_script(&script_candidates(Some(&exe), None, None))
            .expect("user prefix script found");

        assert_eq!(found, prefix_script);
        assert_ne!(found, home_script);
    }

    #[test]
    fn find_script_error_reports_no_candidates_when_empty() {
        let error = find_script(&[]).unwrap_err();

        assert!(error.starts_with("update script not found"));
        assert!(
            error.ends_with("(no candidates available)"),
            "unexpected tail: {error}"
        );
    }
}
