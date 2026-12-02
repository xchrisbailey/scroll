use std::collections::BTreeMap;
use std::env;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use scroll_core::{
    ApprovalDecision, ApprovalRequest, HarnessAvailability, HarnessConfig, HarnessKind,
    SessionEvent, SessionId, SessionStatus, SessionSummary,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::detect::detect_harness;
use crate::{HarnessAdapter, HarnessError, HarnessResult};

/// Live Harness adapter for Antigravity (`agy` / `antigravity`), discovering local
/// Sessions and driving interactive Sessions over Antigravity's ACP stdio protocol.
#[derive(Debug, Default)]
pub struct AntigravityAdapter {
    data_dir: Option<PathBuf>,
    state: Arc<Mutex<AdapterState>>,
}

#[derive(Debug, Default)]
struct AdapterState {
    events: Vec<SessionEvent>,
    sessions: BTreeMap<SessionId, ActiveAcpSession>,
    discovered_cwds: BTreeMap<SessionId, String>,
}

#[derive(Debug)]
struct ActiveAcpSession {
    child: Child,
    stdin: ChildStdin,
    next_req_id: u64,
    pending_approvals: BTreeMap<String, PendingPermission>,
}

#[derive(Debug, Clone)]
struct PendingPermission {
    rpc_id: Value,
    options: Vec<PermissionOption>,
}

#[derive(Debug, Clone)]
struct PermissionOption {
    option_id: String,
    kind: String,
}

impl Drop for ActiveAcpSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for AntigravityAdapter {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.sessions.clear();
        }
    }
}

impl AntigravityAdapter {
    pub fn new() -> Self {
        Self {
            data_dir: None,
            state: Arc::new(Mutex::new(AdapterState::default())),
        }
    }

    pub fn with_data_dir(data_dir: PathBuf) -> Self {
        Self {
            data_dir: Some(data_dir),
            state: Arc::new(Mutex::new(AdapterState::default())),
        }
    }

    pub fn acp_launch_args() -> &'static [&'static str] {
        &["acp", "--stdio"]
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

    fn record_discovered_cwds(&self, sessions: &[SessionSummary]) {
        if let Ok(mut guard) = self.state.lock() {
            for s in sessions {
                if let Some(cwd) = &s.cwd {
                    guard.discovered_cwds.insert(s.id.clone(), cwd.clone());
                }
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
        if let Some(sessions) = self.discover_from_summaries_db() {
            self.record_discovered_cwds(&sessions);
            return Ok(sessions);
        }
        if let Some(sessions) = self.discover_from_cli(config) {
            self.record_discovered_cwds(&sessions);
            return Ok(sessions);
        }
        Ok(Vec::new())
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

        let (mut child, mut stdin, mut reader) = spawn_acp_process(&binary, Some(cwd))?;

        if let Err(err) = acp_initialize(&mut stdin, &mut reader, 1) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }

        let session_id_str = match acp_session_new(&mut stdin, &mut reader, 2, cwd) {
            Ok(id) => id,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        };
        let session_id = SessionId::new(session_id_str);

        let prompt_req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id.as_str(),
                "prompt": [{ "type": "text", "text": prompt }],
            }
        });
        if let Err(err) = write_json_line(&mut stdin, &prompt_req) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }

        {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| HarnessError::Protocol("adapter state lock poisoned".into()))?;
            guard.events.push(SessionEvent::UserMessage {
                session_id: session_id.clone(),
                harness: HarnessKind::Antigravity,
                text: prompt.to_string(),
            });
            guard
                .discovered_cwds
                .insert(session_id.clone(), cwd.to_string());
            guard.sessions.insert(
                session_id.clone(),
                ActiveAcpSession {
                    child,
                    stdin,
                    next_req_id: 4,
                    pending_approvals: BTreeMap::new(),
                },
            );
        }

        spawn_acp_reader_thread(Arc::clone(&self.state), session_id.clone(), reader);

        Ok(SessionSummary {
            id: session_id,
            harness: HarnessKind::Antigravity,
            title: select_title(prompt, "", "Antigravity Session"),
            cwd: Some(cwd.to_string()),
            status: SessionStatus::Running,
            updated_at_epoch_ms: None,
        })
    }

    fn send_prompt(
        &self,
        config: &HarnessConfig,
        session_id: &SessionId,
        prompt: &str,
    ) -> HarnessResult<()> {
        let needs_spawn = {
            let guard = self
                .state
                .lock()
                .map_err(|_| HarnessError::Protocol("adapter state lock poisoned".into()))?;
            !guard.sessions.contains_key(session_id)
        };

        if needs_spawn {
            let binary =
                resolve_antigravity_binary(config).ok_or_else(|| HarnessError::Unavailable {
                    harness: HarnessKind::Antigravity,
                    reason: "Antigravity binary ('agy' / 'antigravity') not found".into(),
                })?;
            let cwd = {
                let guard = self
                    .state
                    .lock()
                    .map_err(|_| HarnessError::Protocol("adapter state lock poisoned".into()))?;
                guard.discovered_cwds.get(session_id).cloned()
            };
            let cwd_str = cwd
                .as_deref()
                .filter(|dir| Path::new(dir).is_dir())
                .unwrap_or(".");
            let (mut child, mut stdin, mut reader) = spawn_acp_process(&binary, Some(cwd_str))?;

            if let Err(err) = acp_initialize(&mut stdin, &mut reader, 1) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }

            if let Err(err) =
                acp_session_load(&mut stdin, &mut reader, 2, session_id.as_str(), cwd_str)
            {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }

            {
                let mut guard = self
                    .state
                    .lock()
                    .map_err(|_| HarnessError::Protocol("adapter state lock poisoned".into()))?;
                guard.sessions.insert(
                    session_id.clone(),
                    ActiveAcpSession {
                        child,
                        stdin,
                        next_req_id: 3,
                        pending_approvals: BTreeMap::new(),
                    },
                );
            }
            spawn_acp_reader_thread(Arc::clone(&self.state), session_id.clone(), reader);
        }

        let mut guard = self
            .state
            .lock()
            .map_err(|_| HarnessError::Protocol("adapter state lock poisoned".into()))?;
        let active = guard.sessions.get_mut(session_id).ok_or_else(|| {
            HarnessError::Protocol(format!(
                "ACP session '{}' is not active",
                session_id.as_str()
            ))
        })?;
        let req_id = active.next_req_id;
        active.next_req_id += 1;

        let req = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id.as_str(),
                "prompt": [{ "type": "text", "text": prompt }],
            }
        });
        write_json_line(&mut active.stdin, &req)?;

        guard.events.push(SessionEvent::UserMessage {
            session_id: session_id.clone(),
            harness: HarnessKind::Antigravity,
            text: prompt.to_string(),
        });
        guard.events.push(SessionEvent::StatusChanged {
            session_id: session_id.clone(),
            harness: HarnessKind::Antigravity,
            status: SessionStatus::Running,
        });
        Ok(())
    }

    fn cancel_turn(&self, _config: &HarnessConfig, session_id: &SessionId) -> HarnessResult<()> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| HarnessError::Protocol("adapter state lock poisoned".into()))?;
        let Some(active) = guard.sessions.get_mut(session_id) else {
            return Ok(());
        };
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {
                "sessionId": session_id.as_str(),
            }
        });
        write_json_line(&mut active.stdin, &notification)?;
        Ok(())
    }

    fn respond_approval(
        &self,
        _config: &HarnessConfig,
        session_id: &SessionId,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> HarnessResult<()> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| HarnessError::Protocol("adapter state lock poisoned".into()))?;
        let active = guard.sessions.get_mut(session_id).ok_or_else(|| {
            HarnessError::Protocol(format!(
                "ACP session '{}' is not active",
                session_id.as_str()
            ))
        })?;
        let pending = active.pending_approvals.remove(request_id).ok_or_else(|| {
            HarnessError::Protocol(format!(
                "No pending ACP permission request '{request_id}' for session '{}'",
                session_id.as_str()
            ))
        })?;

        let outcome = build_permission_outcome(&pending.options, &decision);
        let response = json!({
            "jsonrpc": "2.0",
            "id": pending.rpc_id,
            "result": {
                "outcome": outcome,
            }
        });
        write_json_line(&mut active.stdin, &response)?;

        guard.events.push(SessionEvent::ApprovalResolved {
            session_id: session_id.clone(),
            harness: HarnessKind::Antigravity,
            request_id: request_id.to_string(),
            decision,
        });
        guard.events.push(SessionEvent::StatusChanged {
            session_id: session_id.clone(),
            harness: HarnessKind::Antigravity,
            status: SessionStatus::Running,
        });
        Ok(())
    }

    fn poll_events(&self) -> Vec<SessionEvent> {
        match self.state.lock() {
            Ok(mut guard) => std::mem::take(&mut guard.events),
            Err(_) => Vec::new(),
        }
    }
}

fn spawn_acp_process(
    binary: &str,
    cwd: Option<&str>,
) -> HarnessResult<(Child, ChildStdin, BufReader<std::process::ChildStdout>)> {
    let mut cmd = Command::new(binary);
    cmd.args(AntigravityAdapter::acp_launch_args())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = cwd
        && Path::new(dir).is_dir()
    {
        cmd.current_dir(dir);
    }
    let mut child = cmd.spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| HarnessError::Protocol("failed to capture ACP stdin".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| HarnessError::Protocol("failed to capture ACP stdout".into()))?;
    Ok((child, stdin, BufReader::new(stdout)))
}

fn write_json_line(stdin: &mut ChildStdin, payload: &Value) -> HarnessResult<()> {
    let serialized = serde_json::to_string(payload)
        .map_err(|err| HarnessError::Protocol(format!("failed to serialize JSON-RPC: {err}")))?;
    stdin.write_all(serialized.as_bytes())?;
    stdin.write_all(b"\n")?;
    stdin.flush()?;
    Ok(())
}

fn read_response_for_id(
    reader: &mut BufReader<std::process::ChildStdout>,
    expected_id: u64,
) -> HarnessResult<Value> {
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            return Err(HarnessError::Protocol(format!(
                "ACP server exited before responding to request {expected_id}"
            )));
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if msg.get("id").and_then(Value::as_u64) == Some(expected_id) && msg.get("method").is_none()
        {
            if let Some(err) = msg.get("error") {
                let message = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("ACP JSON-RPC error");
                return Err(HarnessError::Protocol(message.to_string()));
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

fn acp_initialize(
    stdin: &mut ChildStdin,
    reader: &mut BufReader<std::process::ChildStdout>,
    req_id: u64,
) -> HarnessResult<()> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {
                "name": "scroll",
                "version": env!("CARGO_PKG_VERSION"),
            }
        }
    });
    write_json_line(stdin, &req)?;
    let _ = read_response_for_id(reader, req_id)?;
    Ok(())
}

fn acp_session_new(
    stdin: &mut ChildStdin,
    reader: &mut BufReader<std::process::ChildStdout>,
    req_id: u64,
    cwd: &str,
) -> HarnessResult<String> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "session/new",
        "params": {
            "cwd": cwd,
            "mcpServers": [],
        }
    });
    write_json_line(stdin, &req)?;
    let result = read_response_for_id(reader, req_id)?;
    result
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| HarnessError::Protocol("ACP session/new missing sessionId".into()))
}

fn acp_session_load(
    stdin: &mut ChildStdin,
    reader: &mut BufReader<std::process::ChildStdout>,
    req_id: u64,
    session_id: &str,
    cwd: &str,
) -> HarnessResult<()> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": req_id,
        "method": "session/load",
        "params": {
            "sessionId": session_id,
            "cwd": cwd,
            "mcpServers": [],
        }
    });
    write_json_line(stdin, &req)?;
    match read_response_for_id(reader, req_id) {
        Ok(_) => Ok(()),
        Err(_) => {
            let fallback_id = req_id + 1000;
            let resume_req = json!({
                "jsonrpc": "2.0",
                "id": fallback_id,
                "method": "session/resume",
                "params": {
                    "sessionId": session_id,
                    "cwd": cwd,
                    "mcpServers": [],
                }
            });
            write_json_line(stdin, &resume_req)?;
            let _ = read_response_for_id(reader, fallback_id)?;
            Ok(())
        }
    }
}

fn spawn_acp_reader_thread(
    state: Arc<Mutex<AdapterState>>,
    session_id: SessionId,
    mut reader: BufReader<std::process::ChildStdout>,
) {
    thread::spawn(move || {
        let mut assistant_buf = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };
                    handle_acp_incoming_message(&state, &session_id, &msg, &mut assistant_buf);
                }
                Err(_) => break,
            }
        }
    });
}

fn handle_acp_incoming_message(
    state: &Arc<Mutex<AdapterState>>,
    default_session_id: &SessionId,
    msg: &Value,
    assistant_buf: &mut String,
) {
    if let Some(method) = msg.get("method").and_then(Value::as_str) {
        let params = msg.get("params").unwrap_or(&Value::Null);
        let sid = params
            .get("sessionId")
            .and_then(Value::as_str)
            .map(SessionId::new)
            .unwrap_or_else(|| default_session_id.clone());
        match method {
            "session/update" => {
                if let Some(update) = params.get("update")
                    && let Some(event) = map_session_update(&sid, update, assistant_buf)
                    && let Ok(mut guard) = state.lock()
                {
                    guard.events.push(event);
                }
            }
            "session/request_permission" => {
                if let Some(rpc_id) = msg.get("id").cloned() {
                    let request_id = rpc_id_to_string(&rpc_id);
                    let tool_call = params.get("toolCall").unwrap_or(&Value::Null);
                    let tool_name = tool_call
                        .get("title")
                        .or_else(|| tool_call.get("name"))
                        .or_else(|| tool_call.get("kind"))
                        .and_then(Value::as_str)
                        .unwrap_or("Tool permission")
                        .to_string();
                    let command_or_args = format_tool_input_summary(tool_call.get("rawInput"));
                    let summary = command_or_args.clone().unwrap_or_else(|| tool_name.clone());
                    let options = parse_permission_options(params.get("options"));

                    if let Ok(mut guard) = state.lock() {
                        if let Some(active) = guard.sessions.get_mut(&sid) {
                            active
                                .pending_approvals
                                .insert(request_id.clone(), PendingPermission { rpc_id, options });
                        }
                        guard
                            .events
                            .push(SessionEvent::ApprovalRequested(ApprovalRequest {
                                id: request_id,
                                session_id: sid,
                                harness: HarnessKind::Antigravity,
                                tool_name,
                                summary,
                                command_or_args,
                            }));
                    }
                }
            }
            _ => {}
        }
        return;
    }

    // JSON-RPC response (e.g. completion of session/prompt).
    if msg.get("id").is_some() {
        let mut emitted = Vec::new();
        if let Some(err) = msg.get("error") {
            assistant_buf.clear();
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("ACP request failed")
                .to_string();
            emitted.push(SessionEvent::Error {
                session_id: Some(default_session_id.clone()),
                harness: HarnessKind::Antigravity,
                message: message.clone(),
            });
            emitted.push(SessionEvent::StatusChanged {
                session_id: default_session_id.clone(),
                harness: HarnessKind::Antigravity,
                status: SessionStatus::Error { message },
            });
        } else if let Some(result) = msg.get("result") {
            let stop_reason = result
                .get("stopReason")
                .and_then(Value::as_str)
                .unwrap_or("");
            if stop_reason.eq_ignore_ascii_case("cancelled") {
                assistant_buf.clear();
                emitted.push(SessionEvent::StatusChanged {
                    session_id: default_session_id.clone(),
                    harness: HarnessKind::Antigravity,
                    status: SessionStatus::Idle,
                });
            } else {
                if !assistant_buf.is_empty() {
                    emitted.push(SessionEvent::AssistantMessageCompleted {
                        session_id: default_session_id.clone(),
                        harness: HarnessKind::Antigravity,
                        text: std::mem::take(assistant_buf),
                    });
                }
                emitted.push(SessionEvent::StatusChanged {
                    session_id: default_session_id.clone(),
                    harness: HarnessKind::Antigravity,
                    status: SessionStatus::Completed,
                });
            }
        }

        if !emitted.is_empty()
            && let Ok(mut guard) = state.lock()
        {
            guard.events.extend(emitted);
        }
    }
}

fn map_session_update(
    session_id: &SessionId,
    update: &Value,
    assistant_buf: &mut String,
) -> Option<SessionEvent> {
    let kind = update.get("sessionUpdate").and_then(Value::as_str)?;
    match kind {
        "agent_message_chunk" | "assistant_message_chunk" => {
            let text = extract_content_text(update.get("content"))?;
            if text.is_empty() {
                return None;
            }
            assistant_buf.push_str(&text);
            Some(SessionEvent::AssistantMessageDelta {
                session_id: session_id.clone(),
                harness: HarnessKind::Antigravity,
                text,
            })
        }
        "user_message_chunk" => {
            let text = extract_content_text(update.get("content"))?;
            if text.is_empty() {
                return None;
            }
            Some(SessionEvent::UserMessage {
                session_id: session_id.clone(),
                harness: HarnessKind::Antigravity,
                text,
            })
        }
        "tool_call" => {
            let call_id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("tool-call")
                .to_string();
            let tool_name = update
                .get("title")
                .or_else(|| update.get("name"))
                .or_else(|| update.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("Tool")
                .to_string();
            let summary = format_tool_input_summary(update.get("rawInput"))
                .unwrap_or_else(|| tool_name.clone());
            Some(SessionEvent::ToolCallStarted {
                session_id: session_id.clone(),
                harness: HarnessKind::Antigravity,
                call_id,
                tool_name,
                summary,
            })
        }
        "tool_call_update" => {
            let status = update
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let is_error = status == "failed" || status == "error";
            if status != "completed" && !is_error {
                return None;
            }
            let call_id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("tool-call")
                .to_string();
            let tool_name = update
                .get("title")
                .or_else(|| update.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("Tool")
                .to_string();
            let output = extract_tool_output(update);
            Some(SessionEvent::ToolCallCompleted {
                session_id: session_id.clone(),
                harness: HarnessKind::Antigravity,
                call_id,
                tool_name,
                output,
                is_error,
            })
        }
        _ => None,
    }
}

fn rpc_id_to_string(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn parse_permission_options(options: Option<&Value>) -> Vec<PermissionOption> {
    let Some(arr) = options.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let option_id = item.get("optionId").and_then(Value::as_str)?.to_string();
            let kind = item
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some(PermissionOption { option_id, kind })
        })
        .collect()
}

fn build_permission_outcome(options: &[PermissionOption], decision: &ApprovalDecision) -> Value {
    let preferred_kinds: &[&str] = match decision {
        ApprovalDecision::ApproveOnce => &["allow_once", "allow_always"],
        ApprovalDecision::ApproveForSession => &["allow_always", "allow_once"],
        ApprovalDecision::Deny { .. } => &["reject_once", "reject_always"],
    };

    for kind in preferred_kinds {
        if let Some(opt) = options.iter().find(|o| o.kind == *kind) {
            return json!({
                "outcome": "selected",
                "optionId": opt.option_id,
            });
        }
    }

    match decision {
        ApprovalDecision::ApproveOnce => json!({
            "outcome": "selected",
            "optionId": "allow_once",
        }),
        ApprovalDecision::ApproveForSession => json!({
            "outcome": "selected",
            "optionId": "allow_always",
        }),
        ApprovalDecision::Deny { .. } => json!({
            "outcome": "cancelled",
        }),
    }
}

fn extract_content_text(content: Option<&Value>) -> Option<String> {
    let val = content?;
    if let Some(s) = val.as_str() {
        return Some(s.to_string());
    }
    if let Some(text) = val.get("text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    if let Some(arr) = val.as_array() {
        let mut out = String::new();
        for item in arr {
            if let Some(text) = item.get("text").and_then(Value::as_str) {
                out.push_str(text);
            } else if let Some(inner) = item
                .get("content")
                .and_then(|c| c.get("text"))
                .and_then(Value::as_str)
            {
                out.push_str(inner);
            }
        }
        if !out.is_empty() {
            return Some(out);
        }
    }
    None
}

fn format_tool_input_summary(raw_input: Option<&Value>) -> Option<String> {
    let val = raw_input?;
    if let Some(cmd) = val.get("command").and_then(Value::as_str) {
        return Some(cmd.to_string());
    }
    if let Some(path) = val.get("path").and_then(Value::as_str) {
        return Some(path.to_string());
    }
    if let Some(s) = val.as_str() {
        return Some(s.to_string());
    }
    if !val.is_null() {
        return serde_json::to_string(val).ok();
    }
    None
}

fn extract_tool_output(update: &Value) -> String {
    if let Some(raw) = update.get("rawOutput") {
        if let Some(s) = raw.as_str() {
            return s.to_string();
        }
        if let Some(stdout) = raw.get("stdout").and_then(Value::as_str) {
            return stdout.to_string();
        }
        if let Some(err) = raw.get("error").and_then(Value::as_str) {
            return err.to_string();
        }
        if !raw.is_null()
            && let Ok(serialized) = serde_json::to_string(raw)
        {
            return serialized;
        }
    }
    if let Some(text) = extract_content_text(update.get("content")) {
        return text;
    }
    String::new()
}

fn resolve_antigravity_binary(config: &HarnessConfig) -> Option<String> {
    match detect_harness(HarnessKind::Antigravity, config) {
        HarnessAvailability::Available { binary_path, .. } if !binary_path.is_empty() => {
            Some(binary_path)
        }
        _ => None,
    }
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
        return t.to_string();
    }
    let p = preview.trim();
    if !p.is_empty() && p != "(untitled)" {
        return p.to_string();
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
}
