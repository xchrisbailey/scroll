use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use scroll_core::{
    ApprovalDecision, ApprovalRequest, HarnessAvailability, HarnessConfig, HarnessKind,
    SessionEvent, SessionId, SessionStatus, SessionSummary,
};
use serde_json::{Value, json};

use crate::detect::detect_harness;
use crate::{HarnessAdapter, HarnessError, HarnessResult};

const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

/// Safe default launch arguments for OpenCode's ACP stdio server.
/// Never passes permission-bypass flags such as `--auto`.
pub fn opencode_acp_args() -> &'static [&'static str] {
    &["acp"]
}

#[derive(Debug, Clone)]
struct PermissionOption {
    option_id: String,
    kind: String,
}

#[derive(Debug, Clone)]
struct PendingPermission {
    rpc_id: Value,
    options: Vec<PermissionOption>,
}

type PendingApprovalMap = Arc<Mutex<HashMap<String, PendingPermission>>>;

struct ActiveAcpSession {
    child: Child,
    stdin: ChildStdin,
    next_rpc_id: u64,
    pending_approvals: PendingApprovalMap,
}

impl ActiveAcpSession {
    fn write_json(&mut self, value: &Value) -> HarnessResult<()> {
        let mut line = serde_json::to_string(value)
            .map_err(|err| HarnessError::Protocol(format!("serialize ACP message: {err}")))?;
        line.push('\n');
        self.stdin.write_all(line.as_bytes())?;
        self.stdin.flush()?;
        Ok(())
    }

    fn allocate_rpc_id(&mut self) -> u64 {
        let id = self.next_rpc_id;
        self.next_rpc_id += 1;
        id
    }

    fn shutdown(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ActiveAcpSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Concrete [`HarnessAdapter`] for OpenCode, using OpenCode's session interface / local
/// HTTP server API for discovery and `opencode acp` JSON-RPC over stdio for live control.
#[derive(Default)]
pub struct OpenCodeAdapter {
    known_cwds: Mutex<HashMap<SessionId, String>>,
    sessions: Mutex<HashMap<SessionId, ActiveAcpSession>>,
    events: Arc<Mutex<Vec<SessionEvent>>>,
}

impl std::fmt::Debug for OpenCodeAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenCodeAdapter").finish_non_exhaustive()
    }
}

impl OpenCodeAdapter {
    pub fn new() -> Self {
        Self::default()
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

    fn cache_discovered_cwds(&self, sessions: &[SessionSummary]) {
        if let Ok(mut cwds) = self.known_cwds.lock() {
            for session in sessions {
                if let Some(cwd) = &session.cwd {
                    cwds.insert(session.id.clone(), cwd.clone());
                }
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
        let sessions = if let Some(endpoint) = config
            .endpoint_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            discover_via_http(endpoint)?
        } else {
            let binary = self.resolve_binary(config)?;
            discover_via_cli(&binary)?
        };
        self.cache_discovered_cwds(&sessions);
        Ok(sessions)
    }

    fn start_session(
        &self,
        config: &HarnessConfig,
        cwd: &str,
        prompt: &str,
    ) -> HarnessResult<SessionSummary> {
        let binary = self.resolve_binary(config)?;
        let (mut child, mut stdin, mut reader) = spawn_acp_process(&binary, cwd)?;
        let mut next_rpc_id = 1u64;

        let handshake_res = (|| -> HarnessResult<String> {
            let init_id = next_rpc_id;
            next_rpc_id += 1;
            let _ = send_rpc_and_wait(
                &mut stdin,
                &mut reader,
                init_id,
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {
                        "name": "scroll",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )?;

            let new_id = next_rpc_id;
            next_rpc_id += 1;
            let result = send_rpc_and_wait(
                &mut stdin,
                &mut reader,
                new_id,
                "session/new",
                json!({
                    "cwd": cwd,
                    "mcpServers": [],
                }),
            )?;
            result
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| {
                    HarnessError::Protocol("OpenCode ACP session/new missing sessionId".into())
                })
        })();

        let session_id_str = match handshake_res {
            Ok(id) => id,
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        };

        let session_id = SessionId::new(session_id_str);
        if let Ok(mut cwds) = self.known_cwds.lock() {
            cwds.insert(session_id.clone(), cwd.to_string());
        }

        let pending_approvals: PendingApprovalMap = Arc::new(Mutex::new(HashMap::new()));
        spawn_acp_reader_thread(
            session_id.clone(),
            reader,
            Arc::clone(&self.events),
            Arc::clone(&pending_approvals),
        );

        let mut active = ActiveAcpSession {
            child,
            stdin,
            next_rpc_id,
            pending_approvals,
        };
        let prompt_id = active.allocate_rpc_id();
        active.write_json(&json!({
            "jsonrpc": "2.0",
            "id": prompt_id,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id.as_str(),
                "prompt": [{ "type": "text", "text": prompt }],
            }
        }))?;

        if let Ok(mut map) = self.sessions.lock() {
            map.insert(session_id.clone(), active);
        }

        Ok(SessionSummary {
            id: session_id,
            harness: HarnessKind::OpenCode,
            title: summarize_title(prompt),
            cwd: Some(cwd.to_string()),
            status: SessionStatus::Running,
            updated_at_epoch_ms: Some(now_epoch_ms()),
        })
    }

    fn send_prompt(
        &self,
        config: &HarnessConfig,
        session_id: &SessionId,
        prompt: &str,
    ) -> HarnessResult<()> {
        // 1. Reuse an active ACP process if one is still alive for this Session.
        {
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|_| HarnessError::Protocol("OpenCode sessions mutex poisoned".into()))?;
            if let Some(active) = sessions.get_mut(session_id) {
                let alive = matches!(active.child.try_wait(), Ok(None));
                if alive {
                    let prompt_id = active.allocate_rpc_id();
                    active.write_json(&json!({
                        "jsonrpc": "2.0",
                        "id": prompt_id,
                        "method": "session/prompt",
                        "params": {
                            "sessionId": session_id.as_str(),
                            "prompt": [{ "type": "text", "text": prompt }],
                        }
                    }))?;
                    push_event(
                        &self.events,
                        SessionEvent::StatusChanged {
                            session_id: session_id.clone(),
                            harness: HarnessKind::OpenCode,
                            status: SessionStatus::Running,
                        },
                    );
                    return Ok(());
                }
                sessions.remove(session_id);
            }
        }

        // 2. Otherwise spawn a fresh ACP process and load/resume the existing Session.
        let binary = self.resolve_binary(config)?;
        let cwd = self
            .known_cwds
            .lock()
            .ok()
            .and_then(|cwds| cwds.get(session_id).cloned())
            .or_else(|| {
                std::env::current_dir()
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            })
            .unwrap_or_default();

        let (mut child, mut stdin, mut reader) = spawn_acp_process(&binary, &cwd)?;
        let mut next_rpc_id = 1u64;

        let resume_res = (|| -> HarnessResult<()> {
            let init_id = next_rpc_id;
            next_rpc_id += 1;
            let _ = send_rpc_and_wait(
                &mut stdin,
                &mut reader,
                init_id,
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {},
                    "clientInfo": {
                        "name": "scroll",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )?;

            let load_id = next_rpc_id;
            next_rpc_id += 1;
            let load_result = send_rpc_and_wait(
                &mut stdin,
                &mut reader,
                load_id,
                "session/load",
                json!({
                    "sessionId": session_id.as_str(),
                    "cwd": cwd,
                    "mcpServers": [],
                }),
            );
            if load_result.is_err() {
                let resume_id = next_rpc_id;
                next_rpc_id += 1;
                let _ = send_rpc_and_wait(
                    &mut stdin,
                    &mut reader,
                    resume_id,
                    "session/resume",
                    json!({
                        "sessionId": session_id.as_str(),
                        "cwd": cwd,
                    }),
                )?;
            }
            Ok(())
        })();

        if let Err(err) = resume_res {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }

        let pending_approvals: PendingApprovalMap = Arc::new(Mutex::new(HashMap::new()));
        spawn_acp_reader_thread(
            session_id.clone(),
            reader,
            Arc::clone(&self.events),
            Arc::clone(&pending_approvals),
        );

        let mut active = ActiveAcpSession {
            child,
            stdin,
            next_rpc_id,
            pending_approvals,
        };
        let prompt_id = active.allocate_rpc_id();
        active.write_json(&json!({
            "jsonrpc": "2.0",
            "id": prompt_id,
            "method": "session/prompt",
            "params": {
                "sessionId": session_id.as_str(),
                "prompt": [{ "type": "text", "text": prompt }],
            }
        }))?;

        if let Ok(mut map) = self.sessions.lock() {
            map.insert(session_id.clone(), active);
        }
        push_event(
            &self.events,
            SessionEvent::StatusChanged {
                session_id: session_id.clone(),
                harness: HarnessKind::OpenCode,
                status: SessionStatus::Running,
            },
        );
        Ok(())
    }

    fn cancel_turn(&self, _config: &HarnessConfig, session_id: &SessionId) -> HarnessResult<()> {
        let active = self
            .sessions
            .lock()
            .map_err(|_| HarnessError::Protocol("OpenCode sessions mutex poisoned".into()))?
            .remove(session_id);

        if let Some(mut active) = active {
            let _ = active.write_json(&json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": {
                    "sessionId": session_id.as_str(),
                }
            }));
            // Give the ACP process a short grace window to handle session/cancel cleanly
            // before terminating and reaping it so no orphaned stdio/server processes remain.
            let deadline = std::time::Instant::now() + Duration::from_millis(150);
            while std::time::Instant::now() < deadline {
                if !matches!(active.child.try_wait(), Ok(None)) {
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
            active.shutdown();
        }

        push_event(
            &self.events,
            SessionEvent::StatusChanged {
                session_id: session_id.clone(),
                harness: HarnessKind::OpenCode,
                status: SessionStatus::Idle,
            },
        );
        Ok(())
    }

    fn respond_approval(
        &self,
        _config: &HarnessConfig,
        session_id: &SessionId,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> HarnessResult<()> {
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| HarnessError::Protocol("OpenCode sessions mutex poisoned".into()))?;
        let active = sessions.get_mut(session_id).ok_or_else(|| {
            HarnessError::Protocol(format!(
                "no active OpenCode ACP session found for '{}'",
                session_id.as_str()
            ))
        })?;
        let pending = active
            .pending_approvals
            .lock()
            .ok()
            .and_then(|mut map| map.remove(request_id))
            .ok_or_else(|| {
                HarnessError::Protocol(format!(
                    "no pending OpenCode approval request '{request_id}' for session '{}'",
                    session_id.as_str()
                ))
            })?;

        let outcome = select_permission_outcome(&pending.options, &decision);
        active.write_json(&json!({
            "jsonrpc": "2.0",
            "id": pending.rpc_id,
            "result": {
                "outcome": outcome,
            }
        }))?;

        push_event(
            &self.events,
            SessionEvent::ApprovalResolved {
                session_id: session_id.clone(),
                harness: HarnessKind::OpenCode,
                request_id: request_id.to_string(),
                decision,
            },
        );
        push_event(
            &self.events,
            SessionEvent::StatusChanged {
                session_id: session_id.clone(),
                harness: HarnessKind::OpenCode,
                status: SessionStatus::Running,
            },
        );
        Ok(())
    }

    fn poll_events(&self) -> Vec<SessionEvent> {
        self.events
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }
}

fn spawn_acp_process(
    binary: &str,
    cwd: &str,
) -> HarnessResult<(Child, ChildStdin, BufReader<ChildStdout>)> {
    let mut cmd = Command::new(binary);
    cmd.args(opencode_acp_args())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if !cwd.is_empty() && Path::new(cwd).is_dir() {
        cmd.current_dir(cwd);
    }
    let mut child = cmd.spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| HarnessError::Protocol("failed to capture OpenCode ACP stdin".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| HarnessError::Protocol("failed to capture OpenCode ACP stdout".into()))?;
    Ok((child, stdin, BufReader::new(stdout)))
}

fn send_rpc_and_wait(
    stdin: &mut ChildStdin,
    reader: &mut BufReader<ChildStdout>,
    rpc_id: u64,
    method: &str,
    params: Value,
) -> HarnessResult<Value> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": rpc_id,
        "method": method,
        "params": params,
    });
    let mut line = serde_json::to_string(&req)
        .map_err(|err| HarnessError::Protocol(format!("serialize {method}: {err}")))?;
    line.push('\n');
    stdin.write_all(line.as_bytes())?;
    stdin.flush()?;

    let mut buf = String::new();
    loop {
        buf.clear();
        let bytes = reader.read_line(&mut buf)?;
        if bytes == 0 {
            return Err(HarnessError::Protocol(format!(
                "OpenCode ACP process closed stdout while waiting for {method} response"
            )));
        }
        let trimmed = buf.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if msg.get("id").and_then(Value::as_u64) == Some(rpc_id) {
            if let Some(err) = msg.get("error") {
                let message = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("OpenCode ACP error");
                return Err(HarnessError::Protocol(format!(
                    "{method} failed: {message}"
                )));
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
    }
}

fn spawn_acp_reader_thread(
    session_id: SessionId,
    mut reader: BufReader<ChildStdout>,
    events: Arc<Mutex<Vec<SessionEvent>>>,
    pending_approvals: PendingApprovalMap,
) {
    thread::spawn(move || {
        let mut tool_names: HashMap<String, String> = HashMap::new();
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
                    handle_acp_incoming_message(
                        &session_id,
                        &msg,
                        &mut tool_names,
                        &events,
                        &pending_approvals,
                    );
                }
                Err(_) => break,
            }
        }
    });
}

fn push_event(events: &Arc<Mutex<Vec<SessionEvent>>>, event: SessionEvent) {
    if let Ok(mut q) = events.lock() {
        q.push(event);
    }
}

fn handle_acp_incoming_message(
    default_session_id: &SessionId,
    msg: &Value,
    tool_names: &mut HashMap<String, String>,
    events: &Arc<Mutex<Vec<SessionEvent>>>,
    pending_approvals: &PendingApprovalMap,
) {
    // 1. Server-to-client notification or request (has "method")
    if let Some(method) = msg.get("method").and_then(Value::as_str) {
        if method == "session/update"
            && let Some(params) = msg.get("params")
        {
            let sid = params
                .get("sessionId")
                .and_then(Value::as_str)
                .map(SessionId::new)
                .unwrap_or_else(|| default_session_id.clone());
            if let Some(update) = params.get("update") {
                handle_session_update(&sid, update, tool_names, events);
            }
        } else if method == "session/request_permission"
            && let Some(params) = msg.get("params")
        {
            handle_permission_request(
                default_session_id,
                msg.get("id").cloned().unwrap_or(Value::Null),
                params,
                events,
                pending_approvals,
            );
        }
        return;
    }

    // 2. Response to a client request (e.g. session/prompt completion or error)
    if msg.get("id").is_some() {
        if let Some(err) = msg.get("error") {
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("OpenCode ACP request failed")
                .to_string();
            push_event(
                events,
                SessionEvent::Error {
                    session_id: Some(default_session_id.clone()),
                    harness: HarnessKind::OpenCode,
                    message: message.clone(),
                },
            );
            push_event(
                events,
                SessionEvent::StatusChanged {
                    session_id: default_session_id.clone(),
                    harness: HarnessKind::OpenCode,
                    status: SessionStatus::Error { message },
                },
            );
        } else if let Some(result) = msg.get("result")
            && result.get("stopReason").is_some()
        {
            push_event(
                events,
                SessionEvent::StatusChanged {
                    session_id: default_session_id.clone(),
                    harness: HarnessKind::OpenCode,
                    status: SessionStatus::Idle,
                },
            );
        }
    }
}

fn handle_session_update(
    session_id: &SessionId,
    update: &Value,
    tool_names: &mut HashMap<String, String>,
    events: &Arc<Mutex<Vec<SessionEvent>>>,
) {
    let kind = update
        .get("sessionUpdate")
        .and_then(Value::as_str)
        .unwrap_or("");
    match kind {
        "agent_message_chunk" => {
            if let Some(text) = extract_content_text(update.get("content"))
                && !text.is_empty()
            {
                push_event(
                    events,
                    SessionEvent::AssistantMessageDelta {
                        session_id: session_id.clone(),
                        harness: HarnessKind::OpenCode,
                        text,
                    },
                );
            }
        }
        "tool_call" => {
            let call_id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("tool-call")
                .to_string();
            let tool_name = update
                .get("title")
                .or_else(|| update.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            tool_names.insert(call_id.clone(), tool_name.clone());
            let summary =
                summarize_tool_input(update.get("rawInput")).unwrap_or_else(|| tool_name.clone());
            push_event(
                events,
                SessionEvent::ToolCallStarted {
                    session_id: session_id.clone(),
                    harness: HarnessKind::OpenCode,
                    call_id,
                    tool_name,
                    summary,
                },
            );
        }
        "tool_call_update" => {
            let status = update.get("status").and_then(Value::as_str).unwrap_or("");
            if matches!(status, "completed" | "failed") {
                let call_id = update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .unwrap_or("tool-call")
                    .to_string();
                let tool_name = update
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| tool_names.get(&call_id).cloned())
                    .unwrap_or_else(|| "tool".into());
                let output = extract_tool_output(update);
                push_event(
                    events,
                    SessionEvent::ToolCallCompleted {
                        session_id: session_id.clone(),
                        harness: HarnessKind::OpenCode,
                        call_id,
                        tool_name,
                        output,
                        is_error: status == "failed",
                    },
                );
            }
        }
        _ => {}
    }
}

fn handle_permission_request(
    default_session_id: &SessionId,
    rpc_id: Value,
    params: &Value,
    events: &Arc<Mutex<Vec<SessionEvent>>>,
    pending_approvals: &PendingApprovalMap,
) {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .map(SessionId::new)
        .unwrap_or_else(|| default_session_id.clone());
    let tool_call = params.get("toolCall");
    let tool_name = tool_call
        .and_then(|tc| tc.get("title").or_else(|| tc.get("kind")))
        .and_then(Value::as_str)
        .unwrap_or("tool")
        .to_string();
    let command_or_args = tool_call.and_then(|tc| summarize_tool_input(tc.get("rawInput")));
    let summary = command_or_args
        .clone()
        .unwrap_or_else(|| format!("Approve {tool_name}"));

    let request_id = match &rpc_id {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => tool_call
            .and_then(|tc| tc.get("toolCallId"))
            .and_then(Value::as_str)
            .unwrap_or("perm-request")
            .to_string(),
    };

    let options: Vec<PermissionOption> = params
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|opt| {
                    let option_id = opt.get("optionId").and_then(Value::as_str)?.to_string();
                    let kind = opt
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    Some(PermissionOption { option_id, kind })
                })
                .collect()
        })
        .unwrap_or_default();

    if let Ok(mut map) = pending_approvals.lock() {
        map.insert(request_id.clone(), PendingPermission { rpc_id, options });
    }

    push_event(
        events,
        SessionEvent::ApprovalRequested(ApprovalRequest {
            id: request_id,
            session_id,
            harness: HarnessKind::OpenCode,
            tool_name,
            summary,
            command_or_args,
        }),
    );
}

fn select_permission_outcome(options: &[PermissionOption], decision: &ApprovalDecision) -> Value {
    let find_kind = |kind: &str| {
        options
            .iter()
            .find(|opt| opt.kind == kind)
            .map(|opt| opt.option_id.clone())
    };
    match decision {
        ApprovalDecision::ApproveOnce => {
            let option_id = find_kind("allow_once")
                .or_else(|| find_kind("allow_always"))
                .unwrap_or_else(|| "once".into());
            json!({ "outcome": "selected", "optionId": option_id })
        }
        ApprovalDecision::ApproveForSession => {
            let option_id = find_kind("allow_always")
                .or_else(|| find_kind("allow_once"))
                .unwrap_or_else(|| "always".into());
            json!({ "outcome": "selected", "optionId": option_id })
        }
        ApprovalDecision::Deny { .. } => {
            if let Some(option_id) = find_kind("reject_once").or_else(|| find_kind("reject_always"))
            {
                json!({ "outcome": "selected", "optionId": option_id })
            } else {
                json!({ "outcome": "cancelled" })
            }
        }
    }
}

fn extract_content_text(content: Option<&Value>) -> Option<String> {
    let val = content?;
    if let Some(text) = val.get("text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    if let Some(inner) = val.get("content") {
        return extract_content_text(Some(inner));
    }
    if let Some(arr) = val.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(t) = extract_content_text(Some(item)) {
                parts.push(t);
            }
        }
        if !parts.is_empty() {
            return Some(parts.join("\n"));
        }
    }
    None
}

fn summarize_tool_input(raw_input: Option<&Value>) -> Option<String> {
    let val = raw_input?;
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    if let Some(obj) = val.as_object() {
        for key in ["command", "cmd", "path", "filePath", "file", "query", "url"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
        if !obj.is_empty() {
            return serde_json::to_string(obj).ok();
        }
    }
    None
}

fn extract_tool_output(update: &Value) -> String {
    if let Some(text) = extract_content_text(update.get("content")) {
        return text;
    }
    if let Some(raw_output) = update.get("rawOutput") {
        if let Some(s) = raw_output.as_str() {
            return s.to_string();
        }
        if let Some(obj) = raw_output.as_object() {
            for key in ["output", "stdout", "error", "message"] {
                if let Some(s) = obj.get(key).and_then(Value::as_str) {
                    return s.to_string();
                }
            }
        }
        if !raw_output.is_null() {
            return raw_output.to_string();
        }
    }
    String::new()
}

fn summarize_title(prompt: &str) -> String {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return "OpenCode Session".into();
    }
    let first_line = trimmed.lines().next().unwrap_or(trimmed).trim();
    const MAX_CHARS: usize = 60;
    if first_line.chars().count() <= MAX_CHARS {
        first_line.to_string()
    } else {
        let truncated: String = first_line.chars().take(MAX_CHARS - 1).collect();
        format!("{truncated}…")
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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

fn parse_http_endpoint(endpoint: &str) -> HarnessResult<(String, u16, String)> {
    let trimmed = endpoint.trim().trim_end_matches('/');
    let rest = trimmed.strip_prefix("http://").ok_or_else(|| {
        HarnessError::Protocol(format!(
            "unsupported OpenCode endpoint '{endpoint}': expected http://..."
        ))
    })?;
    let (authority, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].trim_end_matches('/').to_string()),
        None => (rest, String::new()),
    };
    let (host, port) = if let Some(colon) = authority.rfind(':') {
        let host = &authority[..colon];
        let port: u16 = authority[colon + 1..].parse().map_err(|_| {
            HarnessError::Protocol(format!("invalid port in OpenCode endpoint '{endpoint}'"))
        })?;
        (host.to_string(), port)
    } else {
        (authority.to_string(), 80)
    };
    if host.is_empty() {
        return Err(HarnessError::Protocol(format!(
            "missing host in OpenCode endpoint '{endpoint}'"
        )));
    }
    Ok((host, port, base_path))
}

fn http_get_json(endpoint: &str, path: &str) -> HarnessResult<Value> {
    let (host, port, base_path) = parse_http_endpoint(endpoint)?;
    let full_path = format!("{base_path}{path}");

    let mut stream = TcpStream::connect((host.as_str(), port))?;
    stream.set_read_timeout(Some(HTTP_TIMEOUT))?;
    stream.set_write_timeout(Some(HTTP_TIMEOUT))?;

    let request = format!(
        "GET {full_path} HTTP/1.1\r\nHost: {host}:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line)?;
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| {
            HarnessError::Protocol(format!(
                "invalid HTTP status line from OpenCode: '{}'",
                status_line.trim()
            ))
        })?;

    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut header_line = String::new();
        let read = reader.read_line(&mut header_line)?;
        if read == 0 || header_line.trim().is_empty() {
            break;
        }
        if let Some((name, val)) = header_line.split_once(':') {
            let name_lower = name.trim().to_ascii_lowercase();
            let val_trimmed = val.trim();
            if name_lower == "content-length" {
                content_length = val_trimmed.parse().ok();
            } else if name_lower == "transfer-encoding"
                && val_trimmed.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    let body = if chunked {
        read_chunked_body(&mut reader)?
    } else if let Some(len) = content_length {
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf)?;
        buf
    } else {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf)?;
        buf
    };

    if !(200..300).contains(&status_code) {
        let body_text = String::from_utf8_lossy(&body);
        return Err(HarnessError::Protocol(format!(
            "OpenCode HTTP GET {full_path} returned {status_code}: {}",
            body_text.trim()
        )));
    }

    serde_json::from_slice(&body)
        .map_err(|err| HarnessError::Protocol(format!("invalid JSON from {full_path}: {err}")))
}

fn read_chunked_body<R: BufRead>(reader: &mut R) -> HarnessResult<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        if reader.read_line(&mut size_line)? == 0 {
            break;
        }
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_size = usize::from_str_radix(hex_part, 16)
            .map_err(|err| HarnessError::Protocol(format!("invalid HTTP chunk size: {err}")))?;
        if chunk_size == 0 {
            break;
        }
        let mut chunk = vec![0u8; chunk_size];
        reader.read_exact(&mut chunk)?;
        out.extend_from_slice(&chunk);
        // Consume trailing CRLF after chunk payload.
        let mut crlf = String::new();
        let _ = reader.read_line(&mut crlf);
    }
    Ok(out)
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

        let (endpoint, server) = spawn_mock_http_server(vec![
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
        server.join().expect("server thread");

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

        assert!(events.contains(&SessionEvent::AssistantMessageDelta {
            session_id: SessionId::new("ses_acp_1"),
            harness: HarnessKind::OpenCode,
            text: "Checking ".into(),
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
