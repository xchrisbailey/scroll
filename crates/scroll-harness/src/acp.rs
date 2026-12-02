use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use scroll_core::{
    ApprovalDecision, ApprovalRequest, HarnessKind, SessionEvent, SessionId, SessionStatus,
    SessionSummary,
};
use serde_json::{Value, json};

use crate::util::{compact_title, now_epoch_ms};
use crate::{HarnessError, HarnessResult};

/// Configuration customizing shared ACP stdio behavior for a specific Harness.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AcpConfig {
    pub harness: HarnessKind,
    pub launch_args: &'static [&'static str],
    pub default_title: &'static str,
    pub completion_status: AcpCompletionStatus,
    pub kill_on_cancel: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum AcpCompletionStatus {
    Completed,
    Idle,
}

impl AcpCompletionStatus {
    fn to_session_status(self) -> SessionStatus {
        match self {
            Self::Completed => SessionStatus::Completed,
            Self::Idle => SessionStatus::Idle,
        }
    }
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

#[derive(Debug)]
struct ActiveAcpSession {
    child: Child,
    stdin: ChildStdin,
    next_req_id: u64,
    pending_approvals: BTreeMap<String, PendingPermission>,
}

impl ActiveAcpSession {
    fn allocate_req_id(&mut self) -> u64 {
        let id = self.next_req_id;
        self.next_req_id += 1;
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

#[derive(Debug, Default)]
struct AcpState {
    events: Vec<SessionEvent>,
    sessions: BTreeMap<SessionId, ActiveAcpSession>,
    discovered_cwds: BTreeMap<SessionId, String>,
    live_sessions: BTreeMap<SessionId, SessionSummary>,
}

impl AcpState {
    fn push_event(&mut self, event: SessionEvent) {
        match &event {
            SessionEvent::StatusChanged {
                session_id, status, ..
            } => {
                if let Some(summary) = self.live_sessions.get_mut(session_id) {
                    summary.status = status.clone();
                    summary.updated_at_epoch_ms = now_epoch_ms();
                }
            }
            SessionEvent::ApprovalRequested(req) => {
                if let Some(summary) = self.live_sessions.get_mut(&req.session_id) {
                    summary.status = SessionStatus::WaitingForApproval;
                    summary.updated_at_epoch_ms = now_epoch_ms();
                }
            }
            SessionEvent::Error {
                session_id: Some(session_id),
                message,
                ..
            } => {
                if let Some(summary) = self.live_sessions.get_mut(session_id) {
                    summary.status = SessionStatus::Error {
                        message: message.clone(),
                    };
                    summary.updated_at_epoch_ms = now_epoch_ms();
                }
            }
            _ => {}
        }
        self.events.push(event);
    }
}

/// Shared ACP JSON-RPC stdio session manager used by Antigravity and OpenCode adapters.
#[derive(Debug)]
pub(crate) struct AcpClientManager {
    config: AcpConfig,
    state: Arc<Mutex<AcpState>>,
}

impl Drop for AcpClientManager {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.sessions.clear();
        }
    }
}

impl AcpClientManager {
    pub(crate) fn new(config: AcpConfig) -> Self {
        Self {
            config,
            state: Arc::new(Mutex::new(AcpState::default())),
        }
    }

    pub(crate) fn record_discovered_cwds(&self, sessions: &[SessionSummary]) {
        if let Ok(mut guard) = self.state.lock() {
            for s in sessions {
                if let Some(cwd) = &s.cwd {
                    guard.discovered_cwds.insert(s.id.clone(), cwd.clone());
                }
            }
        }
    }

    /// Overlays live in-flight ACP session summaries onto discovery results so background
    /// discovery never downgrades active `Running` / `WaitingForApproval` sessions to `Idle`.
    pub(crate) fn overlay_live_sessions(&self, sessions: &mut Vec<SessionSummary>) {
        let Ok(guard) = self.state.lock() else {
            return;
        };
        if guard.live_sessions.is_empty() {
            return;
        }
        let mut seen = BTreeMap::new();
        for (idx, s) in sessions.iter().enumerate() {
            seen.insert(s.id.clone(), idx);
        }
        for (id, live) in &guard.live_sessions {
            if let Some(&idx) = seen.get(id) {
                let target = &mut sessions[idx];
                if matches!(
                    live.status,
                    SessionStatus::Running
                        | SessionStatus::WaitingForApproval
                        | SessionStatus::WaitingForInput
                        | SessionStatus::Error { .. }
                ) {
                    target.status = live.status.clone();
                }
                if target.cwd.is_none() {
                    target.cwd = live.cwd.clone();
                }
            } else if matches!(
                live.status,
                SessionStatus::Running
                    | SessionStatus::WaitingForApproval
                    | SessionStatus::WaitingForInput
            ) {
                sessions.push(live.clone());
            }
        }
    }

    pub(crate) fn push_events(&self, events: impl IntoIterator<Item = SessionEvent>) {
        if let Ok(mut guard) = self.state.lock() {
            for ev in events {
                guard.push_event(ev);
            }
        }
    }

    pub(crate) fn poll_events(&self) -> Vec<SessionEvent> {
        match self.state.lock() {
            Ok(mut guard) => std::mem::take(&mut guard.events),
            Err(_) => Vec::new(),
        }
    }

    pub(crate) fn start_session(
        &self,
        binary: &str,
        cwd: &str,
        prompt: &str,
    ) -> HarnessResult<SessionSummary> {
        let (mut child, mut stdin, mut reader) =
            spawn_acp_process(binary, self.config.launch_args, Some(cwd))?;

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

        let title = {
            let t = compact_title(prompt, 80);
            if t.is_empty() {
                self.config.default_title.to_string()
            } else {
                t
            }
        };

        let summary = SessionSummary {
            id: session_id.clone(),
            harness: self.config.harness,
            title,
            cwd: (!cwd.trim().is_empty()).then(|| cwd.to_string()),
            status: SessionStatus::Running,
            updated_at_epoch_ms: now_epoch_ms(),
        };

        {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| HarnessError::Protocol("ACP adapter state lock poisoned".into()))?;
            guard
                .live_sessions
                .insert(session_id.clone(), summary.clone());
            guard.push_event(SessionEvent::UserMessage {
                session_id: session_id.clone(),
                harness: self.config.harness,
                text: prompt.to_string(),
            });
            if !cwd.trim().is_empty() {
                guard
                    .discovered_cwds
                    .insert(session_id.clone(), cwd.to_string());
            }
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

        spawn_acp_reader_thread(self.config, Arc::clone(&self.state), session_id, reader);

        Ok(summary)
    }

    pub(crate) fn send_prompt(
        &self,
        binary_resolver: impl FnOnce() -> HarnessResult<String>,
        session_id: &SessionId,
        prompt: &str,
    ) -> HarnessResult<()> {
        let needs_spawn = {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| HarnessError::Protocol("ACP adapter state lock poisoned".into()))?;
            if let Some(active) = guard.sessions.get_mut(session_id) {
                let alive = matches!(active.child.try_wait(), Ok(None));
                if !alive {
                    guard.sessions.remove(session_id);
                    true
                } else {
                    false
                }
            } else {
                true
            }
        };

        if needs_spawn {
            let binary = binary_resolver()?;
            let cwd = {
                let guard = self.state.lock().map_err(|_| {
                    HarnessError::Protocol("ACP adapter state lock poisoned".into())
                })?;
                guard.discovered_cwds.get(session_id).cloned()
            };
            let fallback_cwd = std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| ".".into());
            let cwd_str = cwd
                .as_deref()
                .filter(|dir| !dir.is_empty() && Path::new(dir).is_dir())
                .unwrap_or(&fallback_cwd);
            let (mut child, mut stdin, mut reader) =
                spawn_acp_process(&binary, self.config.launch_args, Some(cwd_str))?;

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
                let mut guard = self.state.lock().map_err(|_| {
                    HarnessError::Protocol("ACP adapter state lock poisoned".into())
                })?;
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
            spawn_acp_reader_thread(
                self.config,
                Arc::clone(&self.state),
                session_id.clone(),
                reader,
            );
        }

        let mut guard = self
            .state
            .lock()
            .map_err(|_| HarnessError::Protocol("ACP adapter state lock poisoned".into()))?;
        let active = guard.sessions.get_mut(session_id).ok_or_else(|| {
            HarnessError::Protocol(format!(
                "ACP session '{}' is not active",
                session_id.as_str()
            ))
        })?;
        let req_id = active.allocate_req_id();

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

        let cwd = guard.discovered_cwds.get(session_id).cloned();
        guard
            .live_sessions
            .entry(session_id.clone())
            .and_modify(|s| {
                s.status = SessionStatus::Running;
                s.updated_at_epoch_ms = now_epoch_ms();
            })
            .or_insert_with(|| SessionSummary {
                id: session_id.clone(),
                harness: self.config.harness,
                title: compact_title(prompt, 80),
                cwd,
                status: SessionStatus::Running,
                updated_at_epoch_ms: now_epoch_ms(),
            });

        guard.push_event(SessionEvent::UserMessage {
            session_id: session_id.clone(),
            harness: self.config.harness,
            text: prompt.to_string(),
        });
        guard.push_event(SessionEvent::StatusChanged {
            session_id: session_id.clone(),
            harness: self.config.harness,
            status: SessionStatus::Running,
        });
        Ok(())
    }

    pub(crate) fn cancel_turn(&self, session_id: &SessionId) -> HarnessResult<()> {
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {
                "sessionId": session_id.as_str(),
            }
        });

        if self.config.kill_on_cancel {
            let active = self
                .state
                .lock()
                .map_err(|_| HarnessError::Protocol("ACP adapter state lock poisoned".into()))?
                .sessions
                .remove(session_id);

            if let Some(mut active) = active {
                let _ = write_json_line(&mut active.stdin, &notification);
                let deadline = std::time::Instant::now() + Duration::from_millis(150);
                while std::time::Instant::now() < deadline {
                    if !matches!(active.child.try_wait(), Ok(None)) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                active.shutdown();
            }

            if let Ok(mut guard) = self.state.lock() {
                guard.push_event(SessionEvent::StatusChanged {
                    session_id: session_id.clone(),
                    harness: self.config.harness,
                    status: SessionStatus::Idle,
                });
            }
            return Ok(());
        }

        let mut guard = self
            .state
            .lock()
            .map_err(|_| HarnessError::Protocol("ACP adapter state lock poisoned".into()))?;
        let Some(active) = guard.sessions.get_mut(session_id) else {
            return Ok(());
        };
        write_json_line(&mut active.stdin, &notification)?;
        Ok(())
    }

    pub(crate) fn respond_approval(
        &self,
        session_id: &SessionId,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> HarnessResult<()> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| HarnessError::Protocol("ACP adapter state lock poisoned".into()))?;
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

        guard.push_event(SessionEvent::ApprovalResolved {
            session_id: session_id.clone(),
            harness: self.config.harness,
            request_id: request_id.to_string(),
            decision,
        });
        guard.push_event(SessionEvent::StatusChanged {
            session_id: session_id.clone(),
            harness: self.config.harness,
            status: SessionStatus::Running,
        });
        Ok(())
    }
}

fn spawn_acp_process(
    binary: &str,
    launch_args: &[&str],
    cwd: Option<&str>,
) -> HarnessResult<(Child, ChildStdin, BufReader<ChildStdout>)> {
    let mut cmd = Command::new(binary);
    cmd.args(launch_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = cwd
        && !dir.is_empty()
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
    reader: &mut BufReader<ChildStdout>,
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
    reader: &mut BufReader<ChildStdout>,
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
    reader: &mut BufReader<ChildStdout>,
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
    reader: &mut BufReader<ChildStdout>,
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
    config: AcpConfig,
    state: Arc<Mutex<AcpState>>,
    session_id: SessionId,
    mut reader: BufReader<ChildStdout>,
) {
    thread::spawn(move || {
        let mut assistant_buf = String::new();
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
                        config,
                        &state,
                        &session_id,
                        &msg,
                        &mut assistant_buf,
                        &mut tool_names,
                    );
                }
                Err(_) => break,
            }
        }
    });
}

fn handle_acp_incoming_message(
    config: AcpConfig,
    state: &Arc<Mutex<AcpState>>,
    default_session_id: &SessionId,
    msg: &Value,
    assistant_buf: &mut String,
    tool_names: &mut HashMap<String, String>,
) {
    let harness = config.harness;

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
                    && let Some(event) =
                        map_session_update(harness, &sid, update, assistant_buf, tool_names)
                    && let Ok(mut guard) = state.lock()
                {
                    guard.push_event(event);
                }
            }
            "session/request_permission" => {
                if let Some(rpc_id) = msg.get("id").cloned() {
                    let tool_call = params.get("toolCall").unwrap_or(&Value::Null);
                    let request_id = rpc_id_to_string(&rpc_id, tool_call);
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
                        guard.push_event(SessionEvent::ApprovalRequested(ApprovalRequest {
                            id: request_id,
                            session_id: sid,
                            harness,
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
                harness,
                message: message.clone(),
            });
            emitted.push(SessionEvent::StatusChanged {
                session_id: default_session_id.clone(),
                harness,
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
                    harness,
                    status: SessionStatus::Idle,
                });
            } else if !stop_reason.is_empty()
                || matches!(config.completion_status, AcpCompletionStatus::Completed)
            {
                if !assistant_buf.is_empty() {
                    emitted.push(SessionEvent::AssistantMessageCompleted {
                        session_id: default_session_id.clone(),
                        harness,
                        text: std::mem::take(assistant_buf),
                    });
                }
                emitted.push(SessionEvent::StatusChanged {
                    session_id: default_session_id.clone(),
                    harness,
                    status: config.completion_status.to_session_status(),
                });
            }
        }

        if !emitted.is_empty()
            && let Ok(mut guard) = state.lock()
        {
            for ev in emitted {
                guard.push_event(ev);
            }
        }
    }
}

fn map_session_update(
    harness: HarnessKind,
    session_id: &SessionId,
    update: &Value,
    assistant_buf: &mut String,
    tool_names: &mut HashMap<String, String>,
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
                harness,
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
                harness,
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
            tool_names.insert(call_id.clone(), tool_name.clone());
            let summary = format_tool_input_summary(update.get("rawInput"))
                .unwrap_or_else(|| tool_name.clone());
            Some(SessionEvent::ToolCallStarted {
                session_id: session_id.clone(),
                harness,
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
                .map(str::to_string)
                .or_else(|| tool_names.get(&call_id).cloned())
                .unwrap_or_else(|| "Tool".into());
            let output = extract_tool_output(update);
            Some(SessionEvent::ToolCallCompleted {
                session_id: session_id.clone(),
                harness,
                call_id,
                tool_name,
                output,
                is_error,
            })
        }
        _ => None,
    }
}

fn rpc_id_to_string(id: &Value, tool_call: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Null => tool_call
            .get("toolCallId")
            .and_then(Value::as_str)
            .unwrap_or("perm-request")
            .to_string(),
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
    if let Some(inner) = val.get("content") {
        return extract_content_text(Some(inner));
    }
    if let Some(arr) = val.as_array() {
        let mut out = String::new();
        for item in arr {
            if let Some(t) = extract_content_text(Some(item)) {
                out.push_str(&t);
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
    if let Some(raw) = update.get("rawOutput") {
        if let Some(s) = raw.as_str() {
            return s.to_string();
        }
        if let Some(obj) = raw.as_object() {
            for key in ["output", "stdout", "error", "message"] {
                if let Some(s) = obj.get(key).and_then(Value::as_str) {
                    return s.to_string();
                }
            }
        }
        if !raw.is_null()
            && let Ok(serialized) = serde_json::to_string(raw)
        {
            return serialized;
        }
    }
    String::new()
}
