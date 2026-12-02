use std::collections::HashSet;
use std::env;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use scroll_core::{
    ApprovalDecision, HarnessAvailability, HarnessConfig, HarnessKind, SessionEvent, SessionId,
    SessionStatus, SessionSummary,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::acp::{AcpClientManager, AcpCompletionStatus, AcpConfig};
use crate::detect::detect_harness;
use crate::util::{compact_title, http_get_json, http_post_json};
use crate::{HarnessAdapter, HarnessError, HarnessResult};

const MAX_HYDRATED_TRANSCRIPT_EVENTS: usize = 40;

const ANTIGRAVITY_ACP_CONFIG: AcpConfig = AcpConfig {
    harness: HarnessKind::Antigravity,
    launch_args: &["acp", "--stdio"],
    default_title: "Antigravity Session",
    completion_status: AcpCompletionStatus::Completed,
    kill_on_cancel: false,
};

/// Live Harness adapter for Antigravity (`agy` / `antigravity`), discovering local
/// Sessions and driving interactive Sessions over Antigravity's ACP stdio protocol.
#[derive(Debug)]
pub struct AntigravityAdapter {
    data_dir: Option<PathBuf>,
    acp: AcpClientManager,
    hydrated_sessions: Mutex<HashSet<SessionId>>,
}

impl Default for AntigravityAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl AntigravityAdapter {
    pub fn new() -> Self {
        Self {
            data_dir: None,
            acp: AcpClientManager::new(ANTIGRAVITY_ACP_CONFIG),
            hydrated_sessions: Mutex::new(HashSet::new()),
        }
    }

    pub fn with_data_dir(data_dir: PathBuf) -> Self {
        Self {
            data_dir: Some(data_dir),
            acp: AcpClientManager::new(ANTIGRAVITY_ACP_CONFIG),
            hydrated_sessions: Mutex::new(HashSet::new()),
        }
    }

    pub fn acp_launch_args() -> &'static [&'static str] {
        ANTIGRAVITY_ACP_CONFIG.launch_args
    }

    fn resolve_data_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.data_dir {
            return Some(dir.clone());
        }
        let home = env::var_os("HOME")?;
        if home.is_empty() {
            return None;
        }
        Some(PathBuf::from(home).join(".gemini").join("antigravity-cli"))
    }

    fn discover_from_http(&self, endpoint: &str) -> Option<Vec<SessionSummary>> {
        let payload = http_get_json(endpoint, "/conversations")
            .or_else(|_| {
                http_post_json(
                    endpoint,
                    "/ConversationService/ListConversations",
                    &json!({}),
                )
            })
            .ok()?;
        parse_http_conversations(&payload)
    }

    fn discover_from_summaries_db(&self) -> Option<Vec<SessionSummary>> {
        let db_path = self.resolve_data_dir()?.join("conversation_summaries.db");
        if !db_path.is_file() {
            return None;
        }
        query_summaries_db(&db_path)
    }

    fn discover_from_cli(&self, config: &HarnessConfig) -> Option<Vec<SessionSummary>> {
        let binary = resolve_antigravity_binary(config)?;
        let output = Command::new(binary)
            .args(["conversations", "list", "--limit", "0", "--sort", "age"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        Some(parse_conversations_list_output(&stdout))
    }

    fn hydrate_external_transcripts(&self, sessions: &[SessionSummary]) {
        let Some(data_dir) = self.resolve_data_dir() else {
            return;
        };
        let mut hydrated = match self.hydrated_sessions.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        for session in sessions {
            if !hydrated.insert(session.id.clone()) {
                continue;
            }
            let transcript_path = data_dir
                .join("brain")
                .join(session.id.as_str())
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            if !transcript_path.is_file() {
                continue;
            }
            let events = parse_transcript_jsonl(&session.id, &transcript_path);
            if !events.is_empty() {
                let start = events.len().saturating_sub(MAX_HYDRATED_TRANSCRIPT_EVENTS);
                self.acp.push_events(events[start..].iter().cloned());
            }
        }
    }
}

impl HarnessAdapter for AntigravityAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Antigravity
    }

    fn detect(&self, config: &HarnessConfig) -> HarnessAvailability {
        detect_harness(HarnessKind::Antigravity, config)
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
            self.discover_from_http(endpoint)
                .or_else(|| self.discover_from_summaries_db())
                .or_else(|| self.discover_from_cli(config))
                .unwrap_or_default()
        } else {
            self.discover_from_summaries_db()
                .or_else(|| self.discover_from_cli(config))
                .unwrap_or_default()
        };

        self.acp.record_discovered_cwds(&sessions);
        self.hydrate_external_transcripts(&sessions);
        self.acp.overlay_live_sessions(&mut sessions);
        Ok(sessions)
    }

    fn start_session(
        &self,
        config: &HarnessConfig,
        cwd: &str,
        prompt: &str,
    ) -> HarnessResult<SessionSummary> {
        let binary =
            resolve_antigravity_binary(config).ok_or_else(|| HarnessError::Unavailable {
                harness: HarnessKind::Antigravity,
                reason: "Antigravity binary ('agy' / 'antigravity') not found".into(),
            })?;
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
        self.acp.send_prompt(
            || {
                resolve_antigravity_binary(config).ok_or_else(|| HarnessError::Unavailable {
                    harness: HarnessKind::Antigravity,
                    reason: "Antigravity binary ('agy' / 'antigravity') not found".into(),
                })
            },
            session_id,
            prompt,
        )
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

fn resolve_antigravity_binary(config: &HarnessConfig) -> Option<String> {
    match detect_harness(HarnessKind::Antigravity, config) {
        HarnessAvailability::Available { binary_path, .. } if !binary_path.is_empty() => {
            Some(binary_path)
        }
        _ => None,
    }
}

fn parse_http_conversations(payload: &Value) -> Option<Vec<SessionSummary>> {
    let items = payload
        .as_array()
        .or_else(|| payload.get("conversations").and_then(Value::as_array))
        .or_else(|| payload.get("items").and_then(Value::as_array))?;

    let mut sessions = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item
            .get("conversation_id")
            .or_else(|| item.get("conversationId"))
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let parent_id = item
            .get("parent_conversation_id")
            .or_else(|| item.get("parentConversationId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if !parent_id.is_empty() {
            continue;
        }

        let raw_title = item.get("title").and_then(Value::as_str).unwrap_or("");
        let preview = item.get("preview").and_then(Value::as_str).unwrap_or("");
        let title = select_title(raw_title, preview, id);

        let cwd = item
            .get("cwd")
            .or_else(|| item.get("workspace"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                item.get("workspace_uris")
                    .or_else(|| item.get("workspaceUris"))
                    .and_then(|v| match v {
                        Value::String(s) => extract_first_workspace_cwd(s),
                        Value::Array(arr) => arr.iter().filter_map(Value::as_str).find_map(|uri| {
                            let trimmed = uri.trim();
                            if let Some(path) = trimmed.strip_prefix("file://") {
                                let decoded = percent_decode(path);
                                (!decoded.is_empty()).then_some(decoded)
                            } else if trimmed.starts_with('/') {
                                Some(trimmed.to_string())
                            } else {
                                None
                            }
                        }),
                        _ => None,
                    })
            });

        let status_str = item.get("status").and_then(Value::as_str).unwrap_or("");
        let not_fully_idle = item
            .get("not_fully_idle")
            .or_else(|| item.get("notFullyIdle"))
            .and_then(|v| v.as_bool().or_else(|| v.as_i64().map(|n| n != 0)))
            .unwrap_or(false);
        let status = map_antigravity_status(status_str, not_fully_idle);

        let updated_at_epoch_ms = item
            .get("updated_at_epoch_ms")
            .or_else(|| item.get("updatedAtEpochMs"))
            .and_then(Value::as_u64)
            .or_else(|| {
                item.get("last_modified_time")
                    .or_else(|| item.get("lastModifiedTime"))
                    .or_else(|| item.get("updatedAt"))
                    .and_then(Value::as_str)
                    .and_then(parse_timestamp_epoch_ms)
            });

        sessions.push(SessionSummary {
            id: SessionId::new(id),
            harness: HarnessKind::Antigravity,
            title,
            cwd,
            status,
            updated_at_epoch_ms,
        });
    }
    Some(sessions)
}

fn parse_transcript_jsonl(session_id: &SessionId, path: &Path) -> Vec<SessionEvent> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    let reader = BufReader::new(file);
    let mut events = Vec::new();
    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let role = val
            .get("role")
            .or_else(|| val.get("type"))
            .or_else(|| val.get("sender"))
            .or_else(|| val.get("message").and_then(|m| m.get("role")))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();

        let text = extract_transcript_text(&val);
        let Some(text) = text.filter(|t| !t.trim().is_empty()) else {
            continue;
        };

        match role.as_str() {
            "user" | "human" | "user_message" => {
                events.push(SessionEvent::UserMessage {
                    session_id: session_id.clone(),
                    harness: HarnessKind::Antigravity,
                    text,
                });
            }
            "assistant" | "model" | "agent" | "assistant_message" => {
                events.push(SessionEvent::AssistantMessageCompleted {
                    session_id: session_id.clone(),
                    harness: HarnessKind::Antigravity,
                    text,
                });
            }
            _ => {}
        }
    }
    events
}

fn extract_transcript_text(val: &Value) -> Option<String> {
    if let Some(text) = val.get("text").and_then(Value::as_str) {
        return Some(text.trim().to_string());
    }
    if let Some(content) = val
        .get("content")
        .or_else(|| val.get("message").and_then(|m| m.get("content")))
    {
        if let Some(s) = content.as_str() {
            return Some(s.trim().to_string());
        }
        if let Some(arr) = content.as_array() {
            let parts: Vec<&str> = arr
                .iter()
                .filter_map(|part| {
                    part.get("text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .collect();
            if !parts.is_empty() {
                return Some(parts.join("\n"));
            }
        }
    }
    None
}

#[derive(Debug, Deserialize)]
struct SummaryDbRow {
    conversation_id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    preview: String,
    #[serde(default)]
    last_modified_time: String,
    #[serde(default)]
    workspace_uris: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    not_fully_idle: i64,
    #[serde(default)]
    parent_conversation_id: String,
}

fn query_summaries_db(db_path: &Path) -> Option<Vec<SessionSummary>> {
    const QUERY: &str = "SELECT conversation_id, title, preview, last_modified_time, \
        workspace_uris, status, not_fully_idle, parent_conversation_id \
        FROM conversation_summaries ORDER BY last_modified_time DESC";

    let output = Command::new("sqlite3")
        .arg("-readonly")
        .arg("-json")
        .arg(db_path)
        .arg(QUERY)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Some(Vec::new());
    }

    let rows: Vec<SummaryDbRow> = serde_json::from_str(trimmed).ok()?;
    let mut sessions = Vec::with_capacity(rows.len());
    for row in rows {
        if row.conversation_id.trim().is_empty() || !row.parent_conversation_id.trim().is_empty() {
            continue;
        }
        let title = select_title(&row.title, &row.preview, &row.conversation_id);
        let cwd = extract_first_workspace_cwd(&row.workspace_uris);
        let status = map_antigravity_status(&row.status, row.not_fully_idle != 0);
        let updated_at_epoch_ms = parse_timestamp_epoch_ms(&row.last_modified_time);
        sessions.push(SessionSummary {
            id: SessionId::new(row.conversation_id),
            harness: HarnessKind::Antigravity,
            title,
            cwd,
            status,
            updated_at_epoch_ms,
        });
    }
    Some(sessions)
}

fn select_title(title: &str, preview: &str, fallback_id: &str) -> String {
    let t = title.trim();
    if !t.is_empty() && t != "(untitled)" {
        return compact_title(t, 80);
    }
    let p = preview.trim();
    if !p.is_empty() && p != "(untitled)" {
        return compact_title(p, 80);
    }
    fallback_id.to_string()
}

fn extract_first_workspace_cwd(workspace_uris: &str) -> Option<String> {
    let uris: Vec<String> = serde_json::from_str(workspace_uris).ok()?;
    for uri in uris {
        let trimmed = uri.trim();
        if let Some(path) = trimmed.strip_prefix("file://") {
            let decoded = percent_decode(path);
            if !decoded.is_empty() {
                return Some(decoded);
            }
        } else if trimmed.starts_with('/') {
            return Some(trimmed.to_string());
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn map_antigravity_status(status: &str, not_fully_idle: bool) -> SessionStatus {
    let upper = status.trim().to_ascii_uppercase();
    if upper.contains("APPROVAL") || upper.contains("WAITING_FOR_USER") {
        SessionStatus::WaitingForApproval
    } else if upper.contains("WAITING_FOR_INPUT") {
        SessionStatus::WaitingForInput
    } else if upper.contains("ERROR") || upper.contains("FAIL") {
        SessionStatus::Error {
            message: status.trim().to_string(),
        }
    } else if upper.contains("RUNNING") || upper.contains("ACTIVE") {
        SessionStatus::Running
    } else if upper.contains("COMPLETED") || upper.contains("DONE") {
        SessionStatus::Completed
    } else if upper.contains("IDLE") {
        SessionStatus::Idle
    } else if not_fully_idle {
        SessionStatus::Running
    } else {
        SessionStatus::Idle
    }
}

fn parse_conversations_list_output(output: &str) -> Vec<SessionSummary> {
    let mut sessions = Vec::new();
    let mut in_table = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if !in_table {
            if trimmed.starts_with("ID") && trimmed.contains("STATUS") && trimmed.contains("TITLE")
            {
                in_table = true;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("Showing ") {
            break;
        }
        if let Some(summary) = parse_conversations_list_row(trimmed) {
            sessions.push(summary);
        }
    }
    sessions
}

fn parse_conversations_list_row(line: &str) -> Option<SessionSummary> {
    // Format: <ID>  <SIZE_NUM> <SIZE_UNIT>  <YYYY-MM-DD> <HH:MM>  <STATUS>  <TITLE...>
    let mut parts = line.split_whitespace();
    let id = parts.next()?;
    let _size_num = parts.next()?;
    let _size_unit = parts.next()?;
    let date = parts.next()?;
    let time = parts.next()?;
    let status_str = parts.next()?;
    let rest: Vec<&str> = parts.collect();
    let raw_title = rest.join(" ");
    let title = select_title(&raw_title, "", id);
    let ts = format!("{date} {time}:00+00:00");

    Some(SessionSummary {
        id: SessionId::new(id),
        harness: HarnessKind::Antigravity,
        title,
        cwd: None,
        status: map_antigravity_status(status_str, false),
        updated_at_epoch_ms: parse_timestamp_epoch_ms(&ts),
    })
}

fn parse_timestamp_epoch_ms(ts: &str) -> Option<u64> {
    // Handles "YYYY-MM-DD HH:MM:SS(.frac)(+00:00)" or "YYYY-MM-DDTHH:MM:SSZ"
    let s = ts.trim();
    if s.len() < 16 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(5..7)?.parse().ok()?;
    let day: u32 = s.get(8..10)?.parse().ok()?;
    let hour: u64 = s.get(11..13)?.parse().ok()?;
    let minute: u64 = s.get(14..16)?.parse().ok()?;
    let second: u64 = s.get(17..19).and_then(|sec| sec.parse().ok()).unwrap_or(0);
    if year < 1970 || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let secs = (days as u64) * 86_400 + hour * 3_600 + minute * 60 + second;
    Some(secs * 1_000)
}

/// Howard Hinnant's civil-from-days inverse: days since 1970-01-01.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use scroll_core::{HarnessConfig, HarnessKind, SessionId, SessionStatus};

    use super::AntigravityAdapter;
    use crate::{HarnessAdapter, HarnessRegistry};

    #[test]
    fn antigravity_adapter_declares_interactive_approvals_and_safe_acp_launch_args() {
        let adapter = AntigravityAdapter::new();
        assert_eq!(adapter.kind(), HarnessKind::Antigravity);
        assert!(adapter.supports_interactive_approvals());

        let args = AntigravityAdapter::acp_launch_args();
        assert_eq!(args, &["acp", "--stdio"]);
        assert!(
            !args.iter().any(|arg| {
                arg.contains("dangerously") || arg.contains("skip-permissions") || *arg == "--auto"
            }),
            "launch args must never contain permission-bypass flags: {args:?}"
        );

        let registry = HarnessRegistry::with_default_adapters();
        assert!(registry.supports_interactive_approvals(HarnessKind::Antigravity));
    }

    #[test]
    fn discovers_local_sessions_from_conversation_summaries_db_with_cwd_and_status() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("conversation_summaries.db");

        let sql = r#"
CREATE TABLE conversation_summaries (
    conversation_id text PRIMARY KEY,
    title text NOT NULL DEFAULT "",
    preview text NOT NULL DEFAULT "",
    last_modified_time datetime NOT NULL,
    workspace_uris text NOT NULL,
    status text NOT NULL DEFAULT "",
    not_fully_idle numeric NOT NULL DEFAULT false,
    killed numeric NOT NULL DEFAULT false,
    parent_conversation_id text NOT NULL DEFAULT ""
);
INSERT INTO conversation_summaries VALUES
    ('conv-work-1', 'Implement ACP adapter', 'preview text', '2026-12-02 08:08:35.110075+00:00', '["file:///Users/dev/work/my%20app"]', 'CASCADE_RUN_STATUS_RUNNING', 1, 0, ''),
    ('conv-home-2', '', 'Weekend dotfiles tweak', '2026-12-01 10:00:00+00:00', '["file:///Users/dev/home/dotfiles"]', 'CASCADE_RUN_STATUS_IDLE', 0, 0, ''),
    ('conv-subagent-3', 'Child task', '', '2026-12-02 08:09:00+00:00', '["file:///Users/dev/work/my%20app"]', 'CASCADE_RUN_STATUS_RUNNING', 1, 0, 'conv-work-1');
"#;
        let status = Command::new("sqlite3")
            .arg(&db_path)
            .arg(sql)
            .status()
            .expect("sqlite3 should be installed to build test fixture");
        assert!(status.success(), "failed to seed sqlite fixture");

        let adapter = AntigravityAdapter::with_data_dir(dir.path().to_path_buf());
        let sessions = adapter
            .discover_sessions(&HarnessConfig::default())
            .expect("discover_sessions");

        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].id, SessionId::new("conv-work-1"));
        assert_eq!(sessions[0].harness, HarnessKind::Antigravity);
        assert_eq!(sessions[0].title, "Implement ACP adapter");
        assert_eq!(sessions[0].cwd.as_deref(), Some("/Users/dev/work/my app"));
        assert_eq!(sessions[0].status, SessionStatus::Running);
        assert!(sessions[0].updated_at_epoch_ms.is_some());

        assert_eq!(sessions[1].id, SessionId::new("conv-home-2"));
        assert_eq!(sessions[1].title, "Weekend dotfiles tweak");
        assert_eq!(sessions[1].cwd.as_deref(), Some("/Users/dev/home/dotfiles"));
        assert_eq!(sessions[1].status, SessionStatus::Idle);
    }

    #[cfg(unix)]
    #[test]
    fn discovers_sessions_via_cli_fallback_and_handles_missing_server_gracefully() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let mock_bin = dir.path().join("mock-agy");
        let script = r#"#!/bin/sh
if [ "$1" = "conversations" ] && [ "$2" = "list" ]; then
  cat <<'EOF'
Saved conversations: 2 (total 4.6 MB)

ID                                    SIZE      MODIFIED          STATUS   TITLE
7cc35148-6f96-4f83-8283-cd8b1b65d84c  544.0 KB  2026-12-02 02:27  running  Active CLI Session
2cf30d71-9cdb-41ae-a275-fef6a5989fe7  4.1 MB    2026-12-02 02:30  idle     (untitled)
EOF
  exit 0
fi
exit 1
"#;
        std::fs::write(&mock_bin, script).expect("write mock-agy");
        let mut perms = std::fs::metadata(&mock_bin).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_bin, perms).expect("chmod");

        let adapter = AntigravityAdapter::with_data_dir(dir.path().to_path_buf());
        let cfg = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };
        let sessions = adapter.discover_sessions(&cfg).expect("cli fallback");
        assert_eq!(sessions.len(), 2);
        assert_eq!(
            sessions[0].id,
            SessionId::new("7cc35148-6f96-4f83-8283-cd8b1b65d84c")
        );
        assert_eq!(sessions[0].status, SessionStatus::Running);
        assert_eq!(sessions[0].title, "Active CLI Session");
        assert_eq!(
            sessions[1].id,
            SessionId::new("2cf30d71-9cdb-41ae-a275-fef6a5989fe7")
        );
        assert_eq!(sessions[1].status, SessionStatus::Idle);
        assert_eq!(sessions[1].title, "2cf30d71-9cdb-41ae-a275-fef6a5989fe7");

        // When no DB and no working binary/language server exists, fall back gracefully to empty.
        let missing_cfg = HarnessConfig {
            enabled: true,
            binary_override: Some(
                dir.path()
                    .join("nonexistent-agy")
                    .to_string_lossy()
                    .into_owned(),
            ),
            endpoint_override: None,
        };
        let empty = adapter
            .discover_sessions(&missing_cfg)
            .expect("graceful empty fallback");
        assert!(empty.is_empty());
    }

    #[cfg(unix)]
    fn write_mock_acp_server(dir: &std::path::Path, script_body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join("mock-agy-acp");
        std::fs::write(&path, script_body).expect("write mock acp server");
        let mut perms = std::fs::metadata(&path).expect("meta").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
        path
    }

    #[cfg(unix)]
    fn collect_events_until(
        adapter: &AntigravityAdapter,
        timeout: std::time::Duration,
        mut predicate: impl FnMut(&[scroll_core::SessionEvent]) -> bool,
    ) -> Vec<scroll_core::SessionEvent> {
        let start = std::time::Instant::now();
        let mut all = Vec::new();
        while start.elapsed() < timeout {
            all.extend(adapter.poll_events());
            if predicate(&all) {
                return all;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        all
    }

    #[cfg(unix)]
    #[test]
    fn start_session_streams_acp_assistant_output_tool_activity_and_completion() {
        use scroll_core::SessionEvent;

        let dir = tempfile::tempdir().expect("tempdir");
        let args_log = dir.path().join("launch-args.txt");
        let mock_bin = write_mock_acp_server(
            dir.path(),
            &format!(
                r#"#!/usr/bin/env python3
import json, sys

with open({args_log:?}, "w") as f:
    f.write(" ".join(sys.argv[1:]))

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params", {{}})
    if method == "initialize":
        send({{
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {{
                "protocolVersion": 1,
                "agentCapabilities": {{"loadSession": True, "sessionCapabilities": {{"resume": {{}}, "load": {{}}, "list": {{}}}}}},
                "agentInfo": {{"name": "Antigravity ACP Server", "version": "1.5.22"}}
            }}
        }})
    elif method == "session/new":
        send({{"jsonrpc": "2.0", "id": req_id, "result": {{"sessionId": "acp-sess-1"}}}})
    elif method == "session/prompt":
        sid = params["sessionId"]
        prompt_text = params["prompt"][0]["text"]
        if prompt_text == "trigger error":
            send({{"jsonrpc": "2.0", "id": req_id, "error": {{"code": -32001, "message": "Rate limit exceeded"}}}})
        else:
            send({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": "Working on it..."}}}}}}}})
            send({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "tool_call", "toolCallId": "tc-1", "title": "Run cargo test", "kind": "execute", "rawInput": {{"command": "cargo test"}}}}}}}})
            send({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "tool_call_update", "toolCallId": "tc-1", "title": "Run cargo test", "status": "completed", "rawOutput": {{"stdout": "all 12 tests passed"}}}}}}}})
            send({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": sid, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": " Done!"}}}}}}}})
            send({{"jsonrpc": "2.0", "id": req_id, "result": {{"stopReason": "end_turn"}}}})
"#,
                args_log = args_log.to_string_lossy().as_ref()
            ),
        );

        let adapter = AntigravityAdapter::with_data_dir(dir.path().to_path_buf());
        let cfg = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };
        let cwd = dir.path().to_string_lossy().into_owned();
        let summary = adapter
            .start_session(&cfg, &cwd, "Build the widget")
            .expect("start_session");
        assert_eq!(summary.id, SessionId::new("acp-sess-1"));
        assert_eq!(summary.harness, HarnessKind::Antigravity);
        assert_eq!(summary.cwd.as_deref(), Some(cwd.as_str()));
        assert_eq!(summary.status, SessionStatus::Running);

        let events = collect_events_until(&adapter, std::time::Duration::from_secs(3), |evs| {
            evs.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::StatusChanged {
                        status: SessionStatus::Completed,
                        ..
                    }
                )
            })
        });

        let recorded_args = std::fs::read_to_string(&args_log).expect("read launch args");
        assert_eq!(recorded_args, "acp --stdio");
        assert!(!recorded_args.contains("--dangerously-skip-permissions"));

        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::UserMessage { text, .. } if text == "Build the widget"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::AssistantMessageDelta { text, .. } if text == "Working on it..."
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::ToolCallStarted { call_id, tool_name, .. }
                if call_id == "tc-1" && tool_name == "Run cargo test"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::ToolCallCompleted { call_id, output, is_error, .. }
                if call_id == "tc-1" && output.contains("all 12 tests passed") && !is_error
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::AssistantMessageCompleted { text, .. }
                if text == "Working on it... Done!"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::StatusChanged {
                status: SessionStatus::Completed,
                ..
            }
        )));
    }

    #[cfg(unix)]
    #[test]
    fn send_prompt_resumes_discovered_session_and_handles_follow_ups_and_errors() {
        use scroll_core::SessionEvent;

        let dir = tempfile::tempdir().expect("tempdir");
        let mock_bin = write_mock_acp_server(
            dir.path(),
            r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

loaded_sessions = set()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params", {})
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": req_id, "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": True}}})
    elif method == "session/load":
        sid = params["sessionId"]
        loaded_sessions.add(sid)
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": sid}})
    elif method == "session/prompt":
        sid = params["sessionId"]
        text = params["prompt"][0]["text"]
        if text == "fail please":
            send({"jsonrpc": "2.0", "id": req_id, "error": {"code": -32001, "message": "Model overloaded"}})
        else:
            prefix = "resumed:" if sid in loaded_sessions else "new:"
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": prefix + text}}}})
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
"#,
        );

        let adapter = AntigravityAdapter::with_data_dir(dir.path().to_path_buf());
        let cfg = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };
        let sid = SessionId::new("discovered-conv-99");

        // Resuming a session that isn't active yet spawns ACP and runs session/load.
        adapter
            .send_prompt(&cfg, &sid, "first follow-up")
            .expect("resume via send_prompt");
        let events = collect_events_until(&adapter, std::time::Duration::from_secs(3), |evs| {
            evs.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::StatusChanged {
                        status: SessionStatus::Completed,
                        ..
                    }
                )
            })
        });
        assert!(events.iter().any(|e| matches!(
            e,
            SessionEvent::AssistantMessageCompleted { text, .. } if text == "resumed:first follow-up"
        )));

        // Trigger a JSON-RPC error on a follow-up prompt over the same live ACP session.
        adapter
            .send_prompt(&cfg, &sid, "fail please")
            .expect("send error prompt");
        let err_events = collect_events_until(&adapter, std::time::Duration::from_secs(3), |evs| {
            evs.iter().any(|e| matches!(e, SessionEvent::Error { .. }))
        });
        assert!(err_events.iter().any(|e| matches!(
            e,
            SessionEvent::Error { session_id: Some(id), message, .. }
                if id == &sid && message.contains("Model overloaded")
        )));
    }

    #[cfg(unix)]
    #[test]
    fn cancel_turn_interrupts_active_turn_and_leaves_session_ready_for_next_prompt() {
        use scroll_core::SessionEvent;

        let dir = tempfile::tempdir().expect("tempdir");
        let mock_bin = write_mock_acp_server(
            dir.path(),
            r#"#!/usr/bin/env python3
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

pending_prompt_id = None
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params", {})
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": req_id, "result": {"protocolVersion": 1, "agentCapabilities": {}}})
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": "acp-cancel-1"}})
    elif method == "session/prompt":
        sid = params["sessionId"]
        text = params["prompt"][0]["text"]
        if text == "long task":
            pending_prompt_id = req_id
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Starting long task..."}}}})
        else:
            send({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Recovered: " + text}}}})
            send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
    elif method == "session/cancel":
        if pending_prompt_id is not None:
            send({"jsonrpc": "2.0", "id": pending_prompt_id, "result": {"stopReason": "cancelled"}})
            pending_prompt_id = None
"#,
        );

        let adapter = AntigravityAdapter::with_data_dir(dir.path().to_path_buf());
        let cfg = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };
        let cwd = dir.path().to_string_lossy().into_owned();
        let summary = adapter
            .start_session(&cfg, &cwd, "long task")
            .expect("start_session");

        // Wait for initial streamed chunk so we know the turn is actively running.
        let _ = collect_events_until(&adapter, std::time::Duration::from_secs(3), |evs| {
            evs.iter()
                .any(|e| matches!(e, SessionEvent::AssistantMessageDelta { .. }))
        });

        adapter.cancel_turn(&cfg, &summary.id).expect("cancel_turn");

        let cancel_events =
            collect_events_until(&adapter, std::time::Duration::from_secs(3), |evs| {
                evs.iter().any(|e| {
                    matches!(
                        e,
                        SessionEvent::StatusChanged {
                            status: SessionStatus::Idle,
                            ..
                        }
                    )
                })
            });
        assert!(cancel_events.iter().any(|e| matches!(
            e,
            SessionEvent::StatusChanged {
                status: SessionStatus::Idle,
                ..
            }
        )));

        // Session remains alive and accepts a subsequent prompt cleanly.
        adapter
            .send_prompt(&cfg, &summary.id, "next prompt")
            .expect("send_prompt after cancel");
        let followup_events =
            collect_events_until(&adapter, std::time::Duration::from_secs(3), |evs| {
                evs.iter().any(|e| {
                    matches!(
                        e,
                        SessionEvent::StatusChanged {
                            status: SessionStatus::Completed,
                            ..
                        }
                    )
                })
            });
        assert!(followup_events.iter().any(|e| matches!(
            e,
            SessionEvent::AssistantMessageCompleted { text, .. } if text == "Recovered: next prompt"
        )));
    }

    #[cfg(unix)]
    #[test]
    fn interactive_acp_permission_requests_map_to_approve_and_deny_and_reap_on_drop() {
        use scroll_core::{ApprovalDecision, SessionEvent};

        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("mock-acp.pid");
        let mock_bin = write_mock_acp_server(
            dir.path(),
            &format!(
                r#"#!/usr/bin/env python3
import json, os, sys

with open({pid_file:?}, "w") as f:
    f.write(str(os.getpid()))

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

pending_prompt_id = None
pending_sid = None
perm_seq = 99

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params", {{}})
    if method == "initialize":
        send({{"jsonrpc": "2.0", "id": req_id, "result": {{"protocolVersion": 1, "agentCapabilities": {{}}}}}})
    elif method == "session/new":
        send({{"jsonrpc": "2.0", "id": req_id, "result": {{"sessionId": "acp-perm-1"}}}})
    elif method == "session/prompt":
        pending_prompt_id = req_id
        pending_sid = params["sessionId"]
        perm_seq += 1
        send({{
            "jsonrpc": "2.0",
            "id": perm_seq,
            "method": "session/request_permission",
            "params": {{
                "sessionId": pending_sid,
                "toolCall": {{
                    "toolCallId": f"tc-{{perm_seq}}",
                    "title": "Run shell command",
                    "kind": "execute",
                    "rawInput": {{"command": "cargo test --workspace"}}
                }},
                "options": [
                    {{"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"}},
                    {{"optionId": "allow_always", "name": "Always allow", "kind": "allow_always"}},
                    {{"optionId": "reject_once", "name": "Reject", "kind": "reject_once"}}
                ]
            }}
        }})
    elif method is None and "result" in msg and pending_prompt_id is not None:
        outcome = msg["result"].get("outcome", {{}})
        chosen = outcome.get("optionId", outcome.get("outcome", "unknown"))
        send({{"jsonrpc": "2.0", "method": "session/update", "params": {{"sessionId": pending_sid, "update": {{"sessionUpdate": "agent_message_chunk", "content": {{"type": "text", "text": f"decision:{{chosen}}"}}}}}}}})
        send({{"jsonrpc": "2.0", "id": pending_prompt_id, "result": {{"stopReason": "end_turn"}}}})
        pending_prompt_id = None
"#,
                pid_file = pid_file.to_string_lossy().as_ref()
            ),
        );

        let cfg = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };
        let cwd = dir.path().to_string_lossy().into_owned();

        let child_pid: String = {
            let adapter = AntigravityAdapter::with_data_dir(dir.path().to_path_buf());
            let summary = adapter
                .start_session(&cfg, &cwd, "run tests")
                .expect("start_session");

            let events = collect_events_until(&adapter, std::time::Duration::from_secs(3), |evs| {
                evs.iter()
                    .any(|e| matches!(e, SessionEvent::ApprovalRequested(_)))
            });
            let req = events
                .iter()
                .find_map(|e| match e {
                    SessionEvent::ApprovalRequested(r) => Some(r.clone()),
                    _ => None,
                })
                .expect("ApprovalRequested event");
            assert_eq!(req.session_id, summary.id);
            assert_eq!(req.harness, HarnessKind::Antigravity);
            assert_eq!(req.tool_name, "Run shell command");
            assert_eq!(
                req.command_or_args.as_deref(),
                Some("cargo test --workspace")
            );

            adapter
                .respond_approval(&cfg, &summary.id, &req.id, ApprovalDecision::ApproveOnce)
                .expect("approve once");
            let approved_events =
                collect_events_until(&adapter, std::time::Duration::from_secs(3), |evs| {
                    evs.iter().any(|e| {
                        matches!(
                            e,
                            SessionEvent::StatusChanged {
                                status: SessionStatus::Completed,
                                ..
                            }
                        )
                    })
                });
            assert!(approved_events.iter().any(|e| matches!(
                e,
                SessionEvent::ApprovalResolved { request_id, decision: ApprovalDecision::ApproveOnce, .. }
                    if request_id == &req.id
            )));
            assert!(approved_events.iter().any(|e| matches!(
                e,
                SessionEvent::AssistantMessageCompleted { text, .. } if text == "decision:allow_once"
            )));

            // Second turn: deny the permission request.
            adapter
                .send_prompt(&cfg, &summary.id, "run risky command")
                .expect("send second prompt");
            let events2 =
                collect_events_until(&adapter, std::time::Duration::from_secs(3), |evs| {
                    evs.iter()
                        .any(|e| matches!(e, SessionEvent::ApprovalRequested(_)))
                });
            let req2 = events2
                .iter()
                .find_map(|e| match e {
                    SessionEvent::ApprovalRequested(r) => Some(r.clone()),
                    _ => None,
                })
                .expect("second ApprovalRequested");
            adapter
                .respond_approval(
                    &cfg,
                    &summary.id,
                    &req2.id,
                    ApprovalDecision::Deny {
                        reason: Some("unsafe".into()),
                    },
                )
                .expect("deny");
            let denied_events =
                collect_events_until(&adapter, std::time::Duration::from_secs(3), |evs| {
                    evs.iter().any(|e| {
                        matches!(
                            e,
                            SessionEvent::StatusChanged {
                                status: SessionStatus::Completed,
                                ..
                            }
                        )
                    })
                });
            assert!(denied_events.iter().any(|e| matches!(
                e,
                SessionEvent::AssistantMessageCompleted { text, .. } if text == "decision:reject_once"
            )));

            std::fs::read_to_string(&pid_file)
                .expect("read pid file")
                .trim()
                .to_string()
        };

        // After dropping AntigravityAdapter, the spawned child process must be cleanly reaped.
        let still_running = Command::new("kill")
            .args(["-0", &child_pid])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        assert!(
            !still_running,
            "child ACP process {child_pid} should be reaped when adapter drops"
        );
    }

    #[test]
    fn discovers_sessions_via_http_conversation_service_and_falls_back_gracefully() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let body = r#"{
            "conversations": [
                {
                    "conversationId": "http-conv-1",
                    "title": "Remote HTTP Session",
                    "workspaceUris": ["file:///Users/dev/work/http-app"],
                    "status": "CASCADE_RUN_STATUS_RUNNING",
                    "notFullyIdle": true,
                    "lastModifiedTime": "2026-12-02 09:00:00+00:00"
                },
                {
                    "conversationId": "http-sub-1",
                    "title": "Subagent",
                    "parentConversationId": "http-conv-1"
                }
            ]
        }"#;
        let body_owned = body.to_string();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok() {
                    if line.trim().is_empty() {
                        break;
                    }
                    line.clear();
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_owned}",
                    body_owned.len()
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });

        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = AntigravityAdapter::with_data_dir(dir.path().to_path_buf());
        let cfg = HarnessConfig {
            enabled: true,
            binary_override: None,
            endpoint_override: Some(format!("http://{addr}")),
        };
        let sessions = adapter.discover_sessions(&cfg).expect("http discovery");
        server.join().expect("join server");

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, SessionId::new("http-conv-1"));
        assert_eq!(sessions[0].title, "Remote HTTP Session");
        assert_eq!(sessions[0].cwd.as_deref(), Some("/Users/dev/work/http-app"));
        assert_eq!(sessions[0].status, SessionStatus::Running);

        // Unreachable endpoint falls back gracefully to DB/CLI (empty here).
        let closed = TcpListener::bind("127.0.0.1:0").expect("bind temp");
        let closed_addr = closed.local_addr().expect("local addr");
        drop(closed);
        let fallback_cfg = HarnessConfig {
            enabled: true,
            binary_override: Some(
                dir.path()
                    .join("missing-agy")
                    .to_string_lossy()
                    .into_owned(),
            ),
            endpoint_override: Some(format!("http://{closed_addr}")),
        };
        let fallback = adapter
            .discover_sessions(&fallback_cfg)
            .expect("graceful fallback");
        assert!(fallback.is_empty());
    }

    #[test]
    fn hydrates_external_antigravity_transcript_once_from_brain_logs() {
        use scroll_core::SessionEvent;

        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("conversation_summaries.db");
        let sql = r#"
CREATE TABLE conversation_summaries (
    conversation_id text PRIMARY KEY,
    title text NOT NULL DEFAULT "",
    preview text NOT NULL DEFAULT "",
    last_modified_time datetime NOT NULL,
    workspace_uris text NOT NULL,
    status text NOT NULL DEFAULT "",
    not_fully_idle numeric NOT NULL DEFAULT false,
    killed numeric NOT NULL DEFAULT false,
    parent_conversation_id text NOT NULL DEFAULT ""
);
INSERT INTO conversation_summaries VALUES
    ('conv-hydrated-1', 'Hydrated Session', '', '2026-12-02 08:08:35+00:00', '["file:///Users/dev/work/app"]', 'CASCADE_RUN_STATUS_IDLE', 0, 0, '');
"#;
        let status = Command::new("sqlite3")
            .arg(&db_path)
            .arg(sql)
            .status()
            .expect("sqlite3");
        assert!(status.success());

        let log_dir = dir
            .path()
            .join("brain")
            .join("conv-hydrated-1")
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&log_dir).expect("mkdir logs");
        let transcript = [
            r#"{"role":"user","content":"Check the build"}"#,
            r#"{"role":"assistant","content":[{"type":"text","text":"Build is green."}]}"#,
        ]
        .join("\n");
        std::fs::write(log_dir.join("transcript.jsonl"), transcript).expect("write transcript");

        let adapter = AntigravityAdapter::with_data_dir(dir.path().to_path_buf());
        let sessions = adapter
            .discover_sessions(&HarnessConfig::default())
            .expect("discover");
        assert_eq!(sessions.len(), 1);

        let events = adapter.poll_events();
        assert_eq!(
            events,
            vec![
                SessionEvent::UserMessage {
                    session_id: SessionId::new("conv-hydrated-1"),
                    harness: HarnessKind::Antigravity,
                    text: "Check the build".into(),
                },
                SessionEvent::AssistantMessageCompleted {
                    session_id: SessionId::new("conv-hydrated-1"),
                    harness: HarnessKind::Antigravity,
                    text: "Build is green.".into(),
                },
            ]
        );

        // Second discovery poll must not duplicate transcript events.
        let _ = adapter
            .discover_sessions(&HarnessConfig::default())
            .expect("second discover");
        assert!(adapter.poll_events().is_empty());
    }
}
