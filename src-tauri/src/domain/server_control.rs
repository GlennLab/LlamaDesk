//! Wire types for the Server Control feature.
//!
//! These are deliberately flat structs with `camelCase` serialization (R4):
//! the frozen contract the frontend mirrors is
//!
//! ```ts
//! interface ServerProcessStatus {
//!   state: 'stopped' | 'starting' | 'running' | 'stopping'
//!   pid: number | null        // group-leader pid; null when stopped
//!   scriptPath: string        // tilde-expanded, resolved
//! }
//! interface ServerOutput { lines: string[] }  // oldest-first, ≤500
//! ```
//!
//! State is a plain string enum, never a data-carrying enum, so the JSON shape
//! cannot drift when the backend state machine evolves.

use serde::{Deserialize, Serialize};

/// Lifecycle state of the managed llama.cpp server script.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerProcessState {
    /// No managed script; the app is not controlling any process group.
    Stopped,
    /// A start is in flight; the process group does not exist yet.
    Starting,
    /// The script's process group is alive and managed by the app.
    Running,
    /// A stop is in flight; the group is being signalled.
    Stopping,
}

/// Current status of the managed server script.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerProcessStatus {
    /// Lifecycle state of the managed script.
    pub state: ServerProcessState,
    /// Process-group-leader pid, or `null` when no group is managed.
    pub pid: Option<i32>,
    /// The configured script path, tilde-expanded and resolved.
    pub script_path: String,
}

/// Recent output of the managed server script, oldest line first.
///
/// Bounded by the ring buffer in `infra::process_manager` (≤500 lines).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerOutput {
    /// Buffered output lines, oldest first.
    pub lines: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_serializes_to_frozen_camel_case_shape() {
        let status = ServerProcessStatus {
            state: ServerProcessState::Running,
            pid: Some(4242),
            script_path: "/home/user/llama.cpp/run-llama-models.sh".to_string(),
        };

        let json = serde_json::to_value(&status).expect("serialize");

        assert_eq!(json["state"], serde_json::json!("running"));
        assert_eq!(json["pid"], serde_json::json!(4242));
        assert_eq!(
            json["scriptPath"],
            serde_json::json!("/home/user/llama.cpp/run-llama-models.sh")
        );
        assert_eq!(
            json.as_object().expect("object").len(),
            3,
            "exactly the three frozen keys, nothing else"
        );
    }

    #[test]
    fn status_pid_is_null_when_stopped() {
        let status = ServerProcessStatus {
            state: ServerProcessState::Stopped,
            pid: None,
            script_path: String::new(),
        };

        let json = serde_json::to_value(&status).expect("serialize");

        assert_eq!(json["state"], serde_json::json!("stopped"));
        assert_eq!(json["pid"], serde_json::json!(null));
    }

    #[test]
    fn state_variants_use_lowercase_strings() {
        assert_eq!(
            serde_json::to_string(&ServerProcessState::Starting).expect("serialize"),
            "\"starting\""
        );
        assert_eq!(
            serde_json::to_string(&ServerProcessState::Stopping).expect("serialize"),
            "\"stopping\""
        );
    }

    #[test]
    fn output_serializes_to_lines_array() {
        let output = ServerOutput {
            lines: vec!["first".to_string(), "second".to_string()],
        };

        let json = serde_json::to_value(&output).expect("serialize");

        assert_eq!(json, serde_json::json!({ "lines": ["first", "second"] }));
    }
}