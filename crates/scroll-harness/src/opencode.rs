use std::collections::{HashMap, HashSet};
use std::process::Command;
use std::sync::Mutex;

use scroll_core::{
    ApprovalDecision, HarnessAvailability, HarnessConfig, HarnessKind, SessionEvent, SessionId,
    SessionStatus, SessionSummary,
};
use serde_json::Value;

use crate::acp::{AcpClientManager, AcpCompletionStatus, AcpConfig};
use crate::detect::detect_harness;
use crate::util::http_get_json;
use crate::{HarnessAdapter, HarnessError, HarnessResult};

const MAX_HYDRATED_TRANSCRIPT_EVENTS: usize = 40;

const OPENCODE_ACP_CONFIG: AcpConfig = AcpConfig {
    harness: HarnessKind::OpenCode,
    launch_args: &["acp"],
    default_title: "OpenCode Session",
    completion_status: AcpCompletionStatus::Idle,
    kill_on_cancel: true,
};

/// Safe default launch arguments for OpenCode's ACP stdio server.
/// Never passes permission-bypass flags such as `--auto`.
pub fn opencode_acp_args() -> &'static [&'static str] {
    OPENCODE_ACP_CONFIG.launch_args
}

/// Concrete [`HarnessAdapter`] for OpenCode, using OpenCode's session interface / local
/// HTTP server API for discovery and `opencode acp` JSON-RPC over stdio for live control.
pub struct OpenCodeAdapter {
    acp: AcpClientManager,
    hydrated_sessions: Mutex<HashSet<SessionId>>,
}

impl Default for OpenCodeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for OpenCodeAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenCodeAdapter").finish_non_exhaustive()
    }
}

impl OpenCodeAdapter {
    pub fn new() -> Self {
        Self {
            acp: AcpClientManager::new(OPENCODE_ACP_CONFIG),
            hydrated_sessions: Mutex::new(HashSet::new()),
        }
    }

    fn resolve_binary(&self, config: &HarnessConfig) -> HarnessResult<String> {
        match self.detect(config) {
            HarnessAvailability::Available { binary_path, .. } if !binary_path.is_empty() => {
                Ok(binary_path)
            }
            HarnessAvailability::Available { .. } => Err(HarnessError::Unavailable {
                harness: HarnessKind::OpenCode,
                reason: "OpenCode binary not found in PATH".into(),
            }),
            HarnessAvailability::Unavailable { reason } => Err(HarnessError::Unavailable {
                harness: HarnessKind::OpenCode,
                reason,
            }),
        }
    }

    fn hydrate_http_transcripts(&self, endpoint: &str, sessions: &[SessionSummary]) {
        let mut hydrated = match self.hydrated_sessions.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        for session in sessions {
            if !hydrated.insert(session.id.clone()) {
                continue;
            }
            let path = format!("/session/{}/message", session.id.as_str());
            let Ok(payload) = http_get_json(endpoint, &path) else {
                continue;
            };
            let events = parse_http_messages(&session.id, &payload);
            if !events.is_empty() {
                let start = events.len().saturating_sub(MAX_HYDRATED_TRANSCRIPT_EVENTS);
                self.acp.push_events(events[start..].iter().cloned());
            }
        }
    }
}

impl HarnessAdapter for OpenCodeAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::OpenCode
    }

    fn detect(&self, config: &HarnessConfig) -> HarnessAvailability {
        detect_harness(HarnessKind::OpenCode, config)
    }

    fn supports_interactive_approvals(&self) -> bool {
        true
    }

    fn discover_sessions(&self, config: &HarnessConfig) -> HarnessResult<Vec<SessionSummary>> {
        let mut sessions = if let Some(endpoint) = config
            .endpoint_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let list = discover_via_http(endpoint)?;
            self.hydrate_http_transcripts(endpoint, &list);
            list
        } else {
            let binary = self.resolve_binary(config)?;
            discover_via_cli(&binary)?
        };
        self.acp.record_discovered_cwds(&sessions);
        self.acp.overlay_live_sessions(&mut sessions);
        Ok(sessions)
    }

    fn start_session(
        &self,
        config: &HarnessConfig,
        cwd: &str,
        prompt: &str,
    ) -> HarnessResult<SessionSummary> {
        let binary = self.resolve_binary(config)?;
        let summary = self.acp.start_session(&binary, cwd, prompt)?;
        if let Ok(mut hydrated) = self.hydrated_sessions.lock() {
            hydrated.insert(summary.id.clone());
        }
        Ok(summary)
    }

    fn send_prompt(
        &self,
        config: &HarnessConfig,
        session_id: &SessionId,
        prompt: &str,
    ) -> HarnessResult<()> {
        self.acp
            .send_prompt(|| self.resolve_binary(config), session_id, prompt)
    }

    fn cancel_turn(&self, _config: &HarnessConfig, session_id: &SessionId) -> HarnessResult<()> {
        self.acp.cancel_turn(session_id)
    }

    fn respond_approval(
        &self,
        _config: &HarnessConfig,
        session_id: &SessionId,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> HarnessResult<()> {
        self.acp.respond_approval(session_id, request_id, decision)
    }

    fn poll_events(&self) -> Vec<SessionEvent> {
        self.acp.poll_events()
    }
}

fn parse_http_messages(session_id: &SessionId, payload: &Value) -> Vec<SessionEvent> {
    let Some(items) = payload
        .as_array()
        .or_else(|| payload.get("messages").and_then(Value::as_array))
    else {
        return Vec::new();
    };

    let mut events = Vec::new();
    for item in items {
        let role = item
            .get("info")
            .and_then(|info| info.get("role"))
            .or_else(|| item.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();

        let text = extract_opencode_message_text(item);
        let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
            continue;
        };

        match role.as_str() {
            "user" => events.push(SessionEvent::UserMessage {
                session_id: session_id.clone(),
                harness: HarnessKind::OpenCode,
                text,
            }),
            "assistant" => events.push(SessionEvent::AssistantMessageCompleted {
                session_id: session_id.clone(),
                harness: HarnessKind::OpenCode,
                text,
            }),
            _ => {}
        }
    }
    events
}

fn extract_opencode_message_text(item: &Value) -> Option<String> {
    if let Some(parts) = item.get("parts").and_then(Value::as_array) {
        let mut texts = Vec::new();
        for part in parts {
            let part_type = part.get("type").and_then(Value::as_str).unwrap_or("text");
            if part_type == "text"
                && let Some(t) = part.get("text").and_then(Value::as_str)
                && !t.trim().is_empty()
            {
                texts.push(t.trim());
            }
        }
        if !texts.is_empty() {
            return Some(texts.join("\n"));
        }
    }
    if let Some(text) = item
        .get("text")
        .or_else(|| item.get("content"))
        .and_then(Value::as_str)
        && !text.trim().is_empty()
    {
        return Some(text.trim().to_string());
    }
    None
}

fn discover_via_http(endpoint: &str) -> HarnessResult<Vec<SessionSummary>> {
    let sessions_json = http_get_json(endpoint, "/session")?;
    let statuses: HashMap<String, SessionStatus> = http_get_json(endpoint, "/session/status")
        .ok()
        .map(|val| parse_status_map(&val))
        .unwrap_or_default();

    parse_session_list(&sessions_json, &statuses)
}

fn discover_via_cli(binary: &str) -> HarnessResult<Vec<SessionSummary>> {
    let output = Command::new(binary)
        .args(["session", "list", "--format", "json"])
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let reason = if stderr.is_empty() {
            format!("opencode session list exited with {}", output.status)
        } else {
            stderr
        };
        return Err(HarnessError::Protocol(reason));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let json: Value = serde_json::from_str(trimmed)
        .map_err(|err| HarnessError::Protocol(format!("invalid session list JSON: {err}")))?;
    parse_session_list(&json, &HashMap::new())
}

fn parse_status_map(value: &Value) -> HashMap<String, SessionStatus> {
    let mut map = HashMap::new();
    let Some(obj) = value.as_object() else {
        return map;
    };
    for (session_id, entry) in obj {
        if let Some(status) = parse_status_value(entry) {
            map.insert(session_id.clone(), status);
        }
    }
    map
}

fn parse_status_value(value: &Value) -> Option<SessionStatus> {
    if let Some(s) = value.as_str() {
        return Some(status_from_str(s, None));
    }
    if let Some(obj) = value.as_object() {
        let kind = obj
            .get("type")
            .or_else(|| obj.get("status"))
            .and_then(Value::as_str)?;
        let message = obj
            .get("message")
            .or_else(|| obj.get("error"))
            .and_then(Value::as_str)
            .map(str::to_string);
        return Some(status_from_str(kind, message));
    }
    None
}

fn status_from_str(raw: &str, message: Option<String>) -> SessionStatus {
    match raw.to_ascii_lowercase().as_str() {
        "busy" | "running" | "active" | "in_progress" | "retry" => SessionStatus::Running,
        "waiting_for_approval" | "approval" | "permission" | "awaiting_approval" => {
            SessionStatus::WaitingForApproval
        }
        "waiting_for_input" | "input" | "awaiting_input" => SessionStatus::WaitingForInput,
        "completed" | "done" => SessionStatus::Completed,
        "error" | "failed" => SessionStatus::Error {
            message: message.unwrap_or_else(|| "OpenCode session error".into()),
        },
        _ => SessionStatus::Idle,
    }
}

fn parse_session_list(
    value: &Value,
    live_statuses: &HashMap<String, SessionStatus>,
) -> HarnessResult<Vec<SessionSummary>> {
    let items = if let Some(arr) = value.as_array() {
        arr
    } else if let Some(arr) = value.get("sessions").and_then(Value::as_array) {
        arr
    } else {
        return Err(HarnessError::Protocol(
            "expected JSON array or { sessions: [...] } from OpenCode".into(),
        ));
    };

    let mut sessions = Vec::with_capacity(items.len());
    for item in items {
        let Some(id_str) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id_str)
            .to_string();
        let cwd = item
            .get("directory")
            .or_else(|| item.get("cwd"))
            .or_else(|| item.get("path").and_then(|p| p.get("cwd")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let updated_at_epoch_ms = item
            .get("updated")
            .and_then(Value::as_u64)
            .or_else(|| {
                item.get("time")
                    .and_then(|t| t.get("updated"))
                    .and_then(Value::as_u64)
            })
            .or_else(|| item.get("created").and_then(Value::as_u64))
            .or_else(|| {
                item.get("time")
                    .and_then(|t| t.get("created"))
                    .and_then(Value::as_u64)
            });
        let status = live_statuses
            .get(id_str)
            .cloned()
            .or_else(|| item.get("status").and_then(parse_status_value))
            .unwrap_or(SessionStatus::Idle);

        sessions.push(SessionSummary {
            id: SessionId::new(id_str),
            harness: HarnessKind::OpenCode,
            title,
            cwd,
            status,
            updated_at_epoch_ms,
        });
    }

    Ok(sessions)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;

    use scroll_core::{HarnessConfig, HarnessKind, SessionId, SessionStatus};

    use super::OpenCodeAdapter;
    use crate::HarnessAdapter;

    fn spawn_mock_http_server(
        routes: Vec<(String, u16, String)>,
    ) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let expected_requests = routes.len();
        let handle = thread::spawn(move || {
            for _ in 0..expected_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).is_err() {
                    continue;
                }
                let path = request_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/")
                    .to_string();
                // Drain remaining request headers.
                let mut header = String::new();
                while reader.read_line(&mut header).is_ok() {
                    if header.trim().is_empty() {
                        break;
                    }
                    header.clear();
                }

                let (status, body) = routes
                    .iter()
                    .find(|(route_path, _, _)| route_path == &path)
                    .map(|(_, code, body)| (*code, body.as_str()))
                    .unwrap_or((404, r#"{"error":"not found"}"#));
                let status_text = match status {
                    200 => "OK",
                    500 => "Internal Server Error",
                    _ => "Not Found",
                };
                let response = format!(
                    "HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn discovers_sessions_from_local_http_server_with_live_statuses() {
        let sessions_fixture = r#"[
            {
                "id": "ses_work_1",
                "title": "Refactor billing API",
                "directory": "/Users/dev/work/billing",
                "time": { "created": 1796196516454, "updated": 1796196543508 }
            },
            {
                "id": "ses_home_1",
                "title": "Personal notes helper",
                "directory": "/Users/dev/personal/notes",
                "updated": 1796196500000
            }
        ]"#;
        let status_fixture = r#"{
            "ses_work_1": { "type": "busy" },
            "ses_home_1": { "type": "idle" }
        }"#;
        let work_messages_fixture = r#"[
            {
                "info": { "role": "user" },
                "parts": [{ "type": "text", "text": "Refactor the billing endpoints" }]
            },
            {
                "info": { "role": "assistant" },
                "parts": [{ "type": "text", "text": "Updated the billing handlers." }]
            }
        ]"#;
        let home_messages_fixture = r#"[]"#;

        let (endpoint, server) = spawn_mock_http_server(vec![
            ("/session".into(), 200, sessions_fixture.into()),
            ("/session/status".into(), 200, status_fixture.into()),
            (
                "/session/ses_work_1/message".into(),
                200,
                work_messages_fixture.into(),
            ),
            (
                "/session/ses_home_1/message".into(),
                200,
                home_messages_fixture.into(),
            ),
            // Second poll only fetches /session and /session/status (already hydrated).
            ("/session".into(), 200, sessions_fixture.into()),
            ("/session/status".into(), 200, status_fixture.into()),
        ]);

        let adapter = OpenCodeAdapter::new();
        let config = HarnessConfig {
            enabled: true,
            binary_override: None,
            endpoint_override: Some(endpoint),
        };

        let sessions = adapter
            .discover_sessions(&config)
            .expect("discover sessions via HTTP");

        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].id, SessionId::new("ses_work_1"));
        assert_eq!(sessions[0].harness, HarnessKind::OpenCode);
        assert_eq!(sessions[0].title, "Refactor billing API");
        assert_eq!(sessions[0].cwd.as_deref(), Some("/Users/dev/work/billing"));
        assert_eq!(sessions[0].status, SessionStatus::Running);
        assert_eq!(sessions[0].updated_at_epoch_ms, Some(1796196543508));

        assert_eq!(sessions[1].id, SessionId::new("ses_home_1"));
        assert_eq!(
            sessions[1].cwd.as_deref(),
            Some("/Users/dev/personal/notes")
        );
        assert_eq!(sessions[1].status, SessionStatus::Idle);
        assert_eq!(sessions[1].updated_at_epoch_ms, Some(1796196500000));

        // First discovery hydrates transcript entries from GET /session/<id>/message.
        let hydrated = adapter.poll_events();
        assert_eq!(
            hydrated,
            vec![
                scroll_core::SessionEvent::UserMessage {
                    session_id: SessionId::new("ses_work_1"),
                    harness: HarnessKind::OpenCode,
                    text: "Refactor the billing endpoints".into(),
                },
                scroll_core::SessionEvent::AssistantMessageCompleted {
                    session_id: SessionId::new("ses_work_1"),
                    harness: HarnessKind::OpenCode,
                    text: "Updated the billing handlers.".into(),
                },
            ]
        );

        // Second discovery poll must not duplicate hydrated transcript entries.
        let _ = adapter
            .discover_sessions(&config)
            .expect("second discover via HTTP");
        server.join().expect("server thread");
        assert!(adapter.poll_events().is_empty());
    }

    #[test]
    fn http_discovery_returns_protocol_error_on_non_2xx_status() {
        let (endpoint, server) =
            spawn_mock_http_server(vec![("/session".into(), 500, r#"{"error":"boom"}"#.into())]);

        let adapter = OpenCodeAdapter::new();
        let config = HarnessConfig {
            enabled: true,
            binary_override: None,
            endpoint_override: Some(endpoint),
        };

        let err = adapter
            .discover_sessions(&config)
            .expect_err("expected HTTP error");
        server.join().expect("server thread");
        assert!(err.to_string().contains("500"));
    }

    #[cfg(unix)]
    #[test]
    fn discovers_sessions_from_opencode_cli_session_list_fixture() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let argv_log = dir.path().join("argv.log");
        let bin_path = dir.path().join("opencode");
        let script = format!(
            r#"#!/bin/sh
printf '%s\n' "$@" > "{}"
cat <<'EOF'
[
  {{
    "id": "ses_cli_1",
    "title": "Fix OpenCode adapter",
    "updated": 1796196543508,
    "created": 1796196516454,
    "projectId": "proj_1",
    "directory": "/Users/dev/work/scroll"
  }}
]
EOF
"#,
            argv_log.display()
        );
        std::fs::write(&bin_path, script).expect("write fake opencode");
        let mut perms = std::fs::metadata(&bin_path).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin_path, perms).expect("chmod");

        let adapter = OpenCodeAdapter::new();
        let config = HarnessConfig {
            enabled: true,
            binary_override: Some(bin_path.to_string_lossy().into_owned()),
            endpoint_override: None,
        };

        let sessions = adapter
            .discover_sessions(&config)
            .expect("discover sessions via CLI");
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, SessionId::new("ses_cli_1"));
        assert_eq!(sessions[0].harness, HarnessKind::OpenCode);
        assert_eq!(sessions[0].title, "Fix OpenCode adapter");
        assert_eq!(sessions[0].cwd.as_deref(), Some("/Users/dev/work/scroll"));
        assert_eq!(sessions[0].status, SessionStatus::Idle);
        assert_eq!(sessions[0].updated_at_epoch_ms, Some(1796196543508));

        let recorded_argv = std::fs::read_to_string(&argv_log).expect("read argv");
        let args: Vec<&str> = recorded_argv.lines().collect();
        assert_eq!(args, vec!["session", "list", "--format", "json"]);
    }

    #[cfg(unix)]
    fn write_mock_acp_binary(dir: &std::path::Path, python_body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.path_or_self().join("opencode");
        let script = format!("#!/usr/bin/env python3\n{python_body}");
        std::fs::write(&path, script).expect("write mock acp binary");
        let mut perms = std::fs::metadata(&path).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
        path
    }

    #[cfg(unix)]
    trait PathExt {
        fn path_or_self(&self) -> &std::path::Path;
    }

    #[cfg(unix)]
    impl PathExt for std::path::Path {
        fn path_or_self(&self) -> &std::path::Path {
            self
        }
    }

    #[cfg(unix)]
    fn poll_until(
        adapter: &OpenCodeAdapter,
        predicate: impl Fn(&[scroll_core::SessionEvent]) -> bool,
    ) -> Vec<scroll_core::SessionEvent> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut collected = Vec::new();
        while std::time::Instant::now() < deadline {
            collected.extend(adapter.poll_events());
            if predicate(&collected) {
                return collected;
            }
            thread::sleep(std::time::Duration::from_millis(15));
        }
        collected
    }

    #[cfg(unix)]
    #[test]
    fn start_session_launches_safe_acp_args_and_streams_messages_and_tool_calls() {
        use scroll_core::SessionEvent;

        let dir = tempfile::tempdir().expect("tempdir");
        let argv_log = dir.path().join("argv.json");
        let cwd = dir.path().to_string_lossy().into_owned();
        let mock_bin = write_mock_acp_binary(
            dir.path(),
            &format!(
                r#"
import json, sys

with open({argv_path:?}, "w") as f:
    json.dump(sys.argv[1:], f)

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    rpc_id = msg.get("id")
    if method == "initialize":
        send({{
            "jsonrpc": "2.0",
            "id": rpc_id,
            "result": {{
                "protocolVersion": 1,
                "agentCapabilities": {{"loadSession": True}},
                "agentInfo": {{"name": "OpenCode", "version": "2.4.3"}}
            }}
        }})
    elif method == "session/new":
        send({{"jsonrpc": "2.0", "id": rpc_id, "result": {{"sessionId": "ses_acp_1"}}}})
    elif method == "session/prompt":
        sid = msg["params"]["sessionId"]
        send({{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{
                "sessionId": sid,
                "update": {{
                    "sessionUpdate": "agent_message_chunk",
                    "content": {{"type": "text", "text": "Checking "}}
                }}
            }}
        }})
        send({{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{
                "sessionId": sid,
                "update": {{
                    "sessionUpdate": "agent_message_chunk",
                    "content": {{"type": "text", "text": "tests."}}
                }}
            }}
        }})
        send({{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{
                "sessionId": sid,
                "update": {{
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call_1",
                    "title": "bash",
                    "kind": "execute",
                    "status": "in_progress",
                    "rawInput": {{"command": "cargo test"}}
                }}
            }}
        }})
        send({{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{
                "sessionId": sid,
                "update": {{
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call_1",
                    "status": "completed",
                    "content": [{{"type": "content", "content": {{"type": "text", "text": "3 passed"}}}}]
                }}
            }}
        }})
        send({{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{
                "sessionId": sid,
                "update": {{
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call_2",
                    "title": "edit",
                    "kind": "edit",
                    "status": "in_progress"
                }}
            }}
        }})
        send({{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{
                "sessionId": sid,
                "update": {{
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call_2",
                    "status": "failed",
                    "rawOutput": {{"error": "permission denied"}}
                }}
            }}
        }})
        send({{"jsonrpc": "2.0", "id": rpc_id, "result": {{"stopReason": "end_turn"}}}})
"#,
                argv_path = argv_log.to_string_lossy()
            ),
        );

        let adapter = OpenCodeAdapter::new();
        let config = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };

        let summary = adapter
            .start_session(&config, &cwd, "Run tests")
            .expect("start_session");
        assert_eq!(summary.id, SessionId::new("ses_acp_1"));
        assert_eq!(summary.harness, HarnessKind::OpenCode);
        assert_eq!(summary.cwd.as_deref(), Some(cwd.as_str()));
        assert_eq!(summary.status, SessionStatus::Running);

        let events = poll_until(&adapter, |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::StatusChanged {
                        session_id,
                        status: SessionStatus::Idle,
                        ..
                    } if session_id.as_str() == "ses_acp_1"
                )
            })
        });

        let recorded_argv: Vec<String> =
            serde_json::from_str(&std::fs::read_to_string(&argv_log).expect("read argv"))
                .expect("parse argv");
        assert_eq!(recorded_argv, vec!["acp"]);
        assert!(!recorded_argv.iter().any(|arg| arg.contains("auto")
            || arg.contains("dangerously")
            || arg.contains("yolo")));

        assert!(events.contains(&SessionEvent::UserMessage {
            session_id: SessionId::new("ses_acp_1"),
            harness: HarnessKind::OpenCode,
            text: "Run tests".into(),
        }));
        assert!(events.contains(&SessionEvent::AssistantMessageDelta {
            session_id: SessionId::new("ses_acp_1"),
            harness: HarnessKind::OpenCode,
            text: "Checking ".into(),
        }));
        assert!(events.contains(&SessionEvent::UserMessage {
            session_id: SessionId::new("ses_acp_1"),
            harness: HarnessKind::OpenCode,
            text: "Run tests".into(),
        }));
        assert!(events.contains(&SessionEvent::AssistantMessageDelta {
            session_id: SessionId::new("ses_acp_1"),
            harness: HarnessKind::OpenCode,
            text: "tests.".into(),
        }));
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::ToolCallStarted {
                session_id,
                harness: HarnessKind::OpenCode,
                call_id,
                tool_name,
                summary,
            } if session_id.as_str() == "ses_acp_1"
                && call_id == "call_1"
                && tool_name == "bash"
                && summary.contains("cargo test")
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::ToolCallCompleted {
                session_id,
                harness: HarnessKind::OpenCode,
                call_id,
                tool_name,
                output,
                is_error: false,
            } if session_id.as_str() == "ses_acp_1"
                && call_id == "call_1"
                && tool_name == "bash"
                && output == "3 passed"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::ToolCallCompleted {
                session_id,
                harness: HarnessKind::OpenCode,
                call_id,
                tool_name,
                output,
                is_error: true,
            } if session_id.as_str() == "ses_acp_1"
                && call_id == "call_2"
                && tool_name == "edit"
                && output.contains("permission denied")
        )));
    }

    #[cfg(unix)]
    #[test]
    fn send_prompt_reuses_active_session_and_resumes_discovered_session_via_session_load() {
        use scroll_core::SessionEvent;

        let dir = tempfile::tempdir().expect("tempdir");
        let methods_log = dir.path().join("methods.log");
        let cwd = dir.path().to_string_lossy().into_owned();
        let mock_bin = write_mock_acp_binary(
            dir.path(),
            &format!(
                r#"
import json, sys

if len(sys.argv) > 1 and sys.argv[1] == "session":
    print(json.dumps([{{
        "id": "ses_existing_1",
        "title": "Existing work",
        "directory": {cwd:?},
        "updated": 1796196543508
    }}]))
    sys.exit(0)

def log_method(name, extra=""):
    with open({log_path:?}, "a") as f:
        f.write(f"{{name}}{{extra}}\n")

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    rpc_id = msg.get("id")
    if method == "initialize":
        log_method("initialize")
        send({{"jsonrpc": "2.0", "id": rpc_id, "result": {{"protocolVersion": 1}}}})
    elif method == "session/new":
        log_method("session/new")
        send({{"jsonrpc": "2.0", "id": rpc_id, "result": {{"sessionId": "ses_live_1"}}}})
    elif method == "session/load":
        sid = msg["params"]["sessionId"]
        loaded_cwd = msg["params"]["cwd"]
        log_method("session/load", f":{{sid}}:{{loaded_cwd}}")
        send({{"jsonrpc": "2.0", "id": rpc_id, "result": {{}}}})
    elif method == "session/prompt":
        sid = msg["params"]["sessionId"]
        prompt_text = msg["params"]["prompt"][0]["text"]
        log_method("session/prompt", f":{{sid}}:{{prompt_text}}")
        send({{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{
                "sessionId": sid,
                "update": {{
                    "sessionUpdate": "agent_message_chunk",
                    "content": {{"type": "text", "text": f"Echo: {{prompt_text}}"}}
                }}
            }}
        }})
        send({{"jsonrpc": "2.0", "id": rpc_id, "result": {{"stopReason": "end_turn"}}}})
"#,
                cwd = cwd,
                log_path = methods_log.to_string_lossy()
            ),
        );

        let adapter = OpenCodeAdapter::new();
        let config = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };

        // Part A: Start live session and send follow-up prompt on same ACP process.
        let started = adapter
            .start_session(&config, &cwd, "First turn")
            .expect("start_session");
        assert_eq!(started.id, SessionId::new("ses_live_1"));
        let _ = poll_until(&adapter, |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::StatusChanged {
                        session_id,
                        status: SessionStatus::Idle,
                        ..
                    } if session_id.as_str() == "ses_live_1"
                )
            })
        });

        adapter
            .send_prompt(&config, &started.id, "Second turn")
            .expect("send follow-up");
        let follow_up_events = poll_until(&adapter, |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::StatusChanged {
                        session_id,
                        status: SessionStatus::Idle,
                        ..
                    } if session_id.as_str() == "ses_live_1"
                )
            })
        });
        assert!(follow_up_events.contains(&SessionEvent::UserMessage {
            session_id: SessionId::new("ses_live_1"),
            harness: HarnessKind::OpenCode,
            text: "Second turn".into(),
        }));
        assert!(
            follow_up_events.contains(&SessionEvent::AssistantMessageDelta {
                session_id: SessionId::new("ses_live_1"),
                harness: HarnessKind::OpenCode,
                text: "Echo: Second turn".into(),
            })
        );

        // Part B: Discover existing session and resume it via session/load.
        let discovered = adapter
            .discover_sessions(&config)
            .expect("discover_sessions");
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].id, SessionId::new("ses_existing_1"));

        adapter
            .send_prompt(&config, &SessionId::new("ses_existing_1"), "Continue work")
            .expect("resume discovered session");
        let resumed_events = poll_until(&adapter, |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::StatusChanged {
                        session_id,
                        status: SessionStatus::Idle,
                        ..
                    } if session_id.as_str() == "ses_existing_1"
                )
            })
        });
        assert!(resumed_events.contains(&SessionEvent::UserMessage {
            session_id: SessionId::new("ses_existing_1"),
            harness: HarnessKind::OpenCode,
            text: "Continue work".into(),
        }));
        assert!(
            resumed_events.contains(&SessionEvent::AssistantMessageDelta {
                session_id: SessionId::new("ses_existing_1"),
                harness: HarnessKind::OpenCode,
                text: "Echo: Continue work".into(),
            })
        );

        let log = std::fs::read_to_string(&methods_log).expect("read methods log");
        let lines: Vec<&str> = log.lines().collect();
        assert!(lines.contains(&format!("session/load:ses_existing_1:{cwd}").as_str()));
        assert!(lines.contains(&"session/prompt:ses_live_1:Second turn"));
        assert!(lines.contains(&"session/prompt:ses_existing_1:Continue work"));
    }

    #[cfg(unix)]
    #[test]
    fn interactive_approvals_map_permission_requests_and_send_approve_and_deny_responses() {
        use scroll_core::{ApprovalDecision, SessionEvent};

        let dir = tempfile::tempdir().expect("tempdir");
        let decisions_log = dir.path().join("decisions.log");
        let cwd = dir.path().to_string_lossy().into_owned();
        let mock_bin = write_mock_acp_binary(
            dir.path(),
            &format!(
                r#"
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def read_msg():
    for line in sys.stdin:
        line = line.strip()
        if line:
            return json.loads(line)
    return None

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    rpc_id = msg.get("id")
    if method == "initialize":
        send({{"jsonrpc": "2.0", "id": rpc_id, "result": {{"protocolVersion": 1}}}})
    elif method == "session/new":
        send({{"jsonrpc": "2.0", "id": rpc_id, "result": {{"sessionId": "ses_perm_1"}}}})
    elif method == "session/prompt":
        sid = msg["params"]["sessionId"]
        options = [
            {{"optionId": "once", "name": "Allow once", "kind": "allow_once"}},
            {{"optionId": "always", "name": "Always allow", "kind": "allow_always"}},
            {{"optionId": "reject", "name": "Reject", "kind": "reject_once"}}
        ]
        send({{
            "jsonrpc": "2.0",
            "id": 901,
            "method": "session/request_permission",
            "params": {{
                "sessionId": sid,
                "toolCall": {{
                    "toolCallId": "tc_1",
                    "title": "bash",
                    "kind": "execute",
                    "rawInput": {{"command": "rm -rf /tmp/demo"}}
                }},
                "options": options
            }}
        }})
        resp1 = read_msg()
        opt1 = resp1["result"]["outcome"]["optionId"]
        with open({decisions_path:?}, "a") as f:
            f.write(f"{{resp1['id']}}:{{opt1}}\n")

        send({{
            "jsonrpc": "2.0",
            "id": 902,
            "method": "session/request_permission",
            "params": {{
                "sessionId": sid,
                "toolCall": {{
                    "toolCallId": "tc_2",
                    "title": "write",
                    "kind": "edit",
                    "rawInput": {{"path": "README.md"}}
                }},
                "options": options
            }}
        }})
        resp2 = read_msg()
        opt2 = resp2["result"]["outcome"]["optionId"]
        with open({decisions_path:?}, "a") as f:
            f.write(f"{{resp2['id']}}:{{opt2}}\n")

        send({{"jsonrpc": "2.0", "id": rpc_id, "result": {{"stopReason": "end_turn"}}}})
"#,
                decisions_path = decisions_log.to_string_lossy()
            ),
        );

        let adapter = OpenCodeAdapter::new();
        assert!(adapter.supports_interactive_approvals());
        let config = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };

        let summary = adapter
            .start_session(&config, &cwd, "Clean up demo")
            .expect("start_session");

        let events1 = poll_until(&adapter, |evts| {
            evts.iter()
                .any(|e| matches!(e, SessionEvent::ApprovalRequested(_)))
        });
        let req1 = events1
            .iter()
            .find_map(|e| match e {
                SessionEvent::ApprovalRequested(req) => Some(req.clone()),
                _ => None,
            })
            .expect("first approval request");
        assert_eq!(req1.tool_name, "bash");
        assert_eq!(req1.command_or_args.as_deref(), Some("rm -rf /tmp/demo"));

        adapter
            .respond_approval(
                &config,
                &summary.id,
                &req1.id,
                ApprovalDecision::ApproveOnce,
            )
            .expect("approve once");

        let events2 = poll_until(&adapter, |evts| {
            evts.iter()
                .any(|e| matches!(e, SessionEvent::ApprovalRequested(_)))
        });
        assert!(events2.iter().any(|e| matches!(
            e,
            SessionEvent::ApprovalResolved {
                request_id,
                decision: ApprovalDecision::ApproveOnce,
                ..
            } if request_id == &req1.id
        )));
        let req2 = events2
            .iter()
            .find_map(|e| match e {
                SessionEvent::ApprovalRequested(req) => Some(req.clone()),
                _ => None,
            })
            .expect("second approval request");
        assert_eq!(req2.tool_name, "write");

        adapter
            .respond_approval(
                &config,
                &summary.id,
                &req2.id,
                ApprovalDecision::Deny {
                    reason: Some("Not needed".into()),
                },
            )
            .expect("deny");

        let final_events = poll_until(&adapter, |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::StatusChanged {
                        status: SessionStatus::Idle,
                        ..
                    }
                )
            })
        });
        assert!(final_events.iter().any(|e| matches!(
            e,
            SessionEvent::ApprovalResolved {
                request_id,
                decision: ApprovalDecision::Deny { .. },
                ..
            } if request_id == &req2.id
        )));

        let recorded = std::fs::read_to_string(&decisions_log).expect("read decisions");
        let lines: Vec<&str> = recorded.lines().collect();
        assert_eq!(lines, vec!["901:once", "902:reject"]);
    }

    #[cfg(unix)]
    fn is_pid_alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[cfg(unix)]
    #[test]
    fn cancel_turn_sends_acp_session_cancel_and_leaves_no_orphaned_process() {
        use scroll_core::SessionEvent;

        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("acp.pid");
        let cancel_log = dir.path().join("cancel.log");
        let cwd = dir.path().to_string_lossy().into_owned();
        let mock_bin = write_mock_acp_binary(
            dir.path(),
            &format!(
                r#"
import json, os, sys, time

with open({pid_path:?}, "w") as f:
    f.write(str(os.getpid()))

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

active_prompt_id = None
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    rpc_id = msg.get("id")
    if method == "initialize":
        send({{"jsonrpc": "2.0", "id": rpc_id, "result": {{"protocolVersion": 1}}}})
    elif method == "session/new":
        send({{"jsonrpc": "2.0", "id": rpc_id, "result": {{"sessionId": "ses_cancel_1"}}}})
    elif method == "session/prompt":
        active_prompt_id = rpc_id
        sid = msg["params"]["sessionId"]
        send({{
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {{
                "sessionId": sid,
                "update": {{
                    "sessionUpdate": "agent_message_chunk",
                    "content": {{"type": "text", "text": "Working..."}}
                }}
            }}
        }})
    elif method == "session/cancel":
        sid = msg["params"]["sessionId"]
        with open({cancel_path:?}, "w") as f:
            f.write(f"cancelled:{{sid}}")
        if active_prompt_id is not None:
            send({{"jsonrpc": "2.0", "id": active_prompt_id, "result": {{"stopReason": "cancelled"}}}})
        time.sleep(30)
"#,
                pid_path = pid_file.to_string_lossy(),
                cancel_path = cancel_log.to_string_lossy()
            ),
        );

        let adapter = OpenCodeAdapter::new();
        let config = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };

        let summary = adapter
            .start_session(&config, &cwd, "Long task")
            .expect("start_session");
        let _ = poll_until(&adapter, |evts| {
            evts.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::AssistantMessageDelta { text, .. } if text == "Working..."
                )
            })
        });

        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("read pid")
            .trim()
            .parse()
            .expect("parse pid");
        assert!(is_pid_alive(pid), "ACP child should be alive before cancel");

        adapter
            .cancel_turn(&config, &summary.id)
            .expect("cancel_turn");

        let events = adapter.poll_events();
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::StatusChanged {
                session_id,
                status: SessionStatus::Idle,
                ..
            } if session_id.as_str() == "ses_cancel_1"
        )));

        let cancel_recorded = std::fs::read_to_string(&cancel_log).expect("read cancel log");
        assert_eq!(cancel_recorded, "cancelled:ses_cancel_1");
        assert!(
            !is_pid_alive(pid),
            "ACP child process {pid} should be terminated and reaped after cancel"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dropping_adapter_cleans_up_active_acp_processes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("drop.pid");
        let cwd = dir.path().to_string_lossy().into_owned();
        let mock_bin = write_mock_acp_binary(
            dir.path(),
            &format!(
                r#"
import json, os, sys, time

with open({pid_path:?}, "w") as f:
    f.write(str(os.getpid()))

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    rpc_id = msg.get("id")
    if method == "initialize":
        send({{"jsonrpc": "2.0", "id": rpc_id, "result": {{"protocolVersion": 1}}}})
    elif method == "session/new":
        send({{"jsonrpc": "2.0", "id": rpc_id, "result": {{"sessionId": "ses_drop_1"}}}})
    elif method == "session/prompt":
        time.sleep(30)
"#,
                pid_path = pid_file.to_string_lossy()
            ),
        );

        let config = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };

        let pid: u32;
        {
            let adapter = OpenCodeAdapter::new();
            let _ = adapter
                .start_session(&config, &cwd, "Stay alive")
                .expect("start_session");
            pid = std::fs::read_to_string(&pid_file)
                .expect("read pid")
                .trim()
                .parse()
                .expect("parse pid");
            assert!(is_pid_alive(pid), "ACP child should be alive before drop");
        }

        assert!(
            !is_pid_alive(pid),
            "ACP child process {pid} should be terminated and reaped on adapter drop"
        );
    }
}
