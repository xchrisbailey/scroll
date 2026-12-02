use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use scroll_core::{
    ApprovalDecision, ApprovalRequest, HarnessAvailability, HarnessConfig, HarnessKind,
    SessionEvent, SessionId, SessionStatus, SessionSummary,
};
use serde_json::{Value, json};

use crate::detect::{detect_harness, env_search_paths, resolve_binary};
use crate::util::{compact_title, now_epoch_ms};
use crate::{HarnessAdapter, HarnessError, HarnessResult};

const MAX_HYDRATED_TRANSCRIPT_EVENTS: usize = 40;
const MAX_DISCOVERED_SESSIONS: usize = 100;

static SESSION_COUNTER: AtomicU64 = AtomicU64::new(1);

struct ActiveProcess {
    child: Arc<Mutex<Child>>,
    stdin: Arc<Mutex<ChildStdin>>,
    cancelled: Arc<AtomicBool>,
    pending_approval_inputs: Arc<Mutex<HashMap<String, Value>>>,
}

impl ActiveProcess {
    fn kill_and_reap(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct SharedState {
    events: Vec<SessionEvent>,
    hydrated_sessions: HashSet<SessionId>,
    session_cwds: HashMap<SessionId, String>,
    active_processes: HashMap<SessionId, ActiveProcess>,
    live_sessions: HashMap<SessionId, SessionSummary>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            events: Vec::new(),
            hydrated_sessions: HashSet::new(),
            session_cwds: HashMap::new(),
            active_processes: HashMap::new(),
            live_sessions: HashMap::new(),
        }
    }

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

/// Live adapter for Claude Code using local project session logs and bidirectional
/// NDJSON `stream-json` stdio.
pub struct ClaudeCodeAdapter {
    projects_dir: Option<PathBuf>,
    state: Arc<Mutex<SharedState>>,
}

impl ClaudeCodeAdapter {
    pub fn new() -> Self {
        Self {
            projects_dir: default_claude_projects_dir(),
            state: Arc::new(Mutex::new(SharedState::new())),
        }
    }

    /// Creates an adapter pointing at a specific Claude Code projects directory
    /// (useful for deterministic discovery tests).
    pub fn with_projects_dir(projects_dir: PathBuf) -> Self {
        Self {
            projects_dir: Some(projects_dir),
            state: Arc::new(Mutex::new(SharedState::new())),
        }
    }
}

impl Default for ClaudeCodeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ClaudeCodeAdapter {
    fn drop(&mut self) {
        let processes: Vec<ActiveProcess> = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .active_processes
                .drain()
                .map(|(_, proc)| proc)
                .collect()
        };
        for proc in processes {
            proc.kill_and_reap();
        }
    }
}

impl ClaudeCodeAdapter {
    fn resolve_binary(&self, config: &HarnessConfig) -> HarnessResult<String> {
        let search_paths = env_search_paths();
        if let Some(override_bin) = config
            .binary_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(path) = resolve_binary(override_bin, &search_paths) {
                return Ok(path.to_string_lossy().into_owned());
            }
            return Err(HarnessError::Unavailable {
                harness: HarnessKind::ClaudeCode,
                reason: format!("Override binary '{override_bin}' not found"),
            });
        }

        for candidate in HarnessKind::ClaudeCode.default_binaries() {
            if let Some(path) = resolve_binary(candidate, &search_paths) {
                return Ok(path.to_string_lossy().into_owned());
            }
        }

        Err(HarnessError::Unavailable {
            harness: HarnessKind::ClaudeCode,
            reason: "'claude' not found in PATH".into(),
        })
    }

    fn spawn_stream_json_process(
        &self,
        binary: &str,
        cwd: Option<&str>,
        session_id: &SessionId,
        resume: bool,
        initial_prompt: &str,
    ) -> HarnessResult<()> {
        let mut cmd = Command::new(binary);
        cmd.args([
            "-p",
            "--verbose",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--include-partial-messages",
            "--permission-prompts",
            "host",
        ]);
        if resume {
            cmd.args(["--resume", session_id.as_str()]);
        } else {
            cmd.args(["--session-id", session_id.as_str()]);
        }
        if let Some(dir) = cwd
            && !dir.trim().is_empty()
            && Path::new(dir).is_dir()
        {
            cmd.current_dir(dir);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| HarnessError::Protocol("failed to capture Claude Code stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HarnessError::Protocol("failed to capture Claude Code stdout".into()))?;
        let stderr = child.stderr.take();

        write_ndjson_line(
            &mut stdin,
            &json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": initial_prompt,
                }
            }),
        )?;

        let child_arc = Arc::new(Mutex::new(child));
        let stdin_arc = Arc::new(Mutex::new(stdin));
        let cancelled = Arc::new(AtomicBool::new(false));
        let pending_approval_inputs = Arc::new(Mutex::new(HashMap::new()));

        let previous = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(dir) = cwd
                && !dir.trim().is_empty()
            {
                state
                    .session_cwds
                    .insert(session_id.clone(), dir.to_string());
            }
            state.hydrated_sessions.insert(session_id.clone());
            state.active_processes.insert(
                session_id.clone(),
                ActiveProcess {
                    child: Arc::clone(&child_arc),
                    stdin: Arc::clone(&stdin_arc),
                    cancelled: Arc::clone(&cancelled),
                    pending_approval_inputs: Arc::clone(&pending_approval_inputs),
                },
            )
        };
        if let Some(prev) = previous {
            prev.kill_and_reap();
        }

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_handle = stderr.map(|mut err_pipe| {
            let buf = Arc::clone(&stderr_buf);
            thread::spawn(move || {
                let mut text = String::new();
                let _ = err_pipe.read_to_string(&mut text);
                if let Ok(mut guard) = buf.lock() {
                    *guard = text;
                }
            })
        });

        let state_arc = Arc::clone(&self.state);
        let sid_clone = session_id.clone();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            let mut tool_names: HashMap<String, String> = HashMap::new();
            let mut saw_terminal_status = false;

            for line_res in reader.lines() {
                let Ok(line) = line_res else {
                    break;
                };
                if cancelled.load(Ordering::SeqCst) {
                    break;
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };

                let translated = translate_stream_json_event(
                    &sid_clone,
                    &val,
                    &mut tool_names,
                    &pending_approval_inputs,
                );
                if translated.iter().any(|ev| {
                    matches!(
                        ev,
                        SessionEvent::StatusChanged {
                            status: SessionStatus::Completed | SessionStatus::Error { .. },
                            ..
                        }
                    )
                }) {
                    saw_terminal_status = true;
                }
                if !translated.is_empty() {
                    let mut st = state_arc.lock().unwrap_or_else(|e| e.into_inner());
                    for ev in translated {
                        st.push_event(ev);
                    }
                }
            }

            if let Some(handle) = stderr_handle {
                let _ = handle.join();
            }

            let exit_status = child_arc
                .lock()
                .ok()
                .and_then(|mut child| child.wait().ok());

            let was_cancelled = cancelled.load(Ordering::SeqCst);
            let mut st = state_arc.lock().unwrap_or_else(|e| e.into_inner());
            let still_same_process = st
                .active_processes
                .get(&sid_clone)
                .is_some_and(|p| Arc::ptr_eq(&p.child, &child_arc));
            if still_same_process {
                st.active_processes.remove(&sid_clone);
            }

            if !was_cancelled && !saw_terminal_status {
                match exit_status {
                    Some(status) if !status.success() => {
                        let stderr_text = stderr_buf
                            .lock()
                            .ok()
                            .map(|s| s.trim().to_string())
                            .unwrap_or_default();
                        let message = if stderr_text.is_empty() {
                            format!("Claude Code exited with status {status}")
                        } else {
                            stderr_text
                        };
                        st.push_event(SessionEvent::Error {
                            session_id: Some(sid_clone.clone()),
                            harness: HarnessKind::ClaudeCode,
                            message: message.clone(),
                        });
                        st.push_event(SessionEvent::StatusChanged {
                            session_id: sid_clone,
                            harness: HarnessKind::ClaudeCode,
                            status: SessionStatus::Error { message },
                        });
                    }
                    _ => {
                        st.push_event(SessionEvent::StatusChanged {
                            session_id: sid_clone,
                            harness: HarnessKind::ClaudeCode,
                            status: SessionStatus::Idle,
                        });
                    }
                }
            }
        });

        Ok(())
    }
}

impl HarnessAdapter for ClaudeCodeAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::ClaudeCode
    }

    fn detect(&self, config: &HarnessConfig) -> HarnessAvailability {
        detect_harness(HarnessKind::ClaudeCode, config)
    }

    fn supports_interactive_approvals(&self) -> bool {
        true
    }

    fn discover_sessions(&self, _config: &HarnessConfig) -> HarnessResult<Vec<SessionSummary>> {
        let mut summaries = Vec::new();
        let mut seen: HashMap<SessionId, usize> = HashMap::new();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(projects_dir) = &self.projects_dir
            && projects_dir.is_dir()
            && let Ok(project_entries) = fs::read_dir(projects_dir)
        {
            let mut candidate_files: Vec<(u64, PathBuf)> = Vec::new();
            for project_entry in project_entries.flatten() {
                let project_path = project_entry.path();
                if !project_path.is_dir() {
                    continue;
                }
                let Ok(files) = fs::read_dir(&project_path) else {
                    continue;
                };
                for file_entry in files.flatten() {
                    let path = file_entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                        continue;
                    }
                    if !path.is_file() {
                        continue;
                    }
                    let mtime_ms = file_modified_epoch_ms(&path).unwrap_or(0);
                    candidate_files.push((mtime_ms, path));
                }
            }

            // Most recently modified first, capped for responsiveness.
            candidate_files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            candidate_files.truncate(MAX_DISCOVERED_SESSIONS);

            for (mtime_ms, path) in candidate_files {
                let Some(parsed) = parse_session_log_file(&path, mtime_ms) else {
                    continue;
                };

                if let Some(cwd) = &parsed.summary.cwd {
                    state
                        .session_cwds
                        .insert(parsed.summary.id.clone(), cwd.clone());
                }

                if state.hydrated_sessions.insert(parsed.summary.id.clone()) {
                    let start = parsed
                        .transcript_events
                        .len()
                        .saturating_sub(MAX_HYDRATED_TRANSCRIPT_EVENTS);
                    state
                        .events
                        .extend(parsed.transcript_events[start..].iter().cloned());
                }

                seen.insert(parsed.summary.id.clone(), summaries.len());
                summaries.push(parsed.summary);
            }
        }

        // Overlay live in-flight session statuses so background discovery does not
        // clobber Running / WaitingForApproval sessions with stale Idle disk entries.
        for (id, live) in &state.live_sessions {
            if let Some(&idx) = seen.get(id) {
                if matches!(
                    live.status,
                    SessionStatus::Running
                        | SessionStatus::WaitingForApproval
                        | SessionStatus::WaitingForInput
                        | SessionStatus::Error { .. }
                ) {
                    summaries[idx].status = live.status.clone();
                }
            } else if matches!(
                live.status,
                SessionStatus::Running
                    | SessionStatus::WaitingForApproval
                    | SessionStatus::WaitingForInput
            ) {
                summaries.push(live.clone());
            }
        }

        Ok(summaries)
    }

    fn poll_events(&self) -> Vec<SessionEvent> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut state.events)
    }

    fn start_session(
        &self,
        config: &HarnessConfig,
        cwd: &str,
        prompt: &str,
    ) -> HarnessResult<SessionSummary> {
        let binary = self.resolve_binary(config)?;
        let session_id = SessionId::new(generate_session_uuid());
        self.spawn_stream_json_process(&binary, Some(cwd), &session_id, false, prompt)?;

        let summary = SessionSummary {
            id: session_id.clone(),
            harness: HarnessKind::ClaudeCode,
            title: compact_title(prompt, 80),
            cwd: (!cwd.trim().is_empty()).then(|| cwd.to_string()),
            status: SessionStatus::Running,
            updated_at_epoch_ms: now_epoch_ms(),
        };

        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .live_sessions
                .insert(session_id.clone(), summary.clone());
            state.push_event(SessionEvent::UserMessage {
                session_id,
                harness: HarnessKind::ClaudeCode,
                text: prompt.to_string(),
            });
        }

        Ok(summary)
    }

    fn send_prompt(
        &self,
        config: &HarnessConfig,
        session_id: &SessionId,
        prompt: &str,
    ) -> HarnessResult<()> {
        let existing_stdin = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .active_processes
                .get(session_id)
                .map(|p| Arc::clone(&p.stdin))
        };

        if let Some(stdin_arc) = existing_stdin {
            let write_res = stdin_arc.lock().ok().and_then(|mut stdin| {
                write_ndjson_line(
                    &mut stdin,
                    &json!({
                        "type": "user",
                        "message": {
                            "role": "user",
                            "content": prompt,
                        }
                    }),
                )
                .ok()
            });
            if write_res.is_some() {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.push_event(SessionEvent::UserMessage {
                    session_id: session_id.clone(),
                    harness: HarnessKind::ClaudeCode,
                    text: prompt.to_string(),
                });
                state.push_event(SessionEvent::StatusChanged {
                    session_id: session_id.clone(),
                    harness: HarnessKind::ClaudeCode,
                    status: SessionStatus::Running,
                });
                return Ok(());
            }
        }

        let binary = self.resolve_binary(config)?;
        let known_cwd = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.session_cwds.get(session_id).cloned()
        };
        self.spawn_stream_json_process(&binary, known_cwd.as_deref(), session_id, true, prompt)?;
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .live_sessions
                .entry(session_id.clone())
                .and_modify(|s| {
                    s.status = SessionStatus::Running;
                    s.updated_at_epoch_ms = now_epoch_ms();
                })
                .or_insert_with(|| SessionSummary {
                    id: session_id.clone(),
                    harness: HarnessKind::ClaudeCode,
                    title: compact_title(prompt, 80),
                    cwd: known_cwd,
                    status: SessionStatus::Running,
                    updated_at_epoch_ms: now_epoch_ms(),
                });
            state.push_event(SessionEvent::UserMessage {
                session_id: session_id.clone(),
                harness: HarnessKind::ClaudeCode,
                text: prompt.to_string(),
            });
            state.push_event(SessionEvent::StatusChanged {
                session_id: session_id.clone(),
                harness: HarnessKind::ClaudeCode,
                status: SessionStatus::Running,
            });
        }
        Ok(())
    }

    fn cancel_turn(&self, _config: &HarnessConfig, session_id: &SessionId) -> HarnessResult<()> {
        let proc = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.active_processes.remove(session_id)
        };

        if let Some(proc) = proc {
            // Mark cancelled before sending interrupt / killing so the reader thread
            // does not emit a spurious crash error.
            proc.cancelled.store(true, Ordering::SeqCst);
            if let Ok(mut stdin) = proc.stdin.lock() {
                let _ = write_ndjson_line(
                    &mut stdin,
                    &json!({
                        "type": "control_request",
                        "request_id": format!("cancel-{}", generate_session_uuid()),
                        "request": {
                            "subtype": "interrupt"
                        }
                    }),
                );
            }
            proc.kill_and_reap();
        }

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.push_event(SessionEvent::StatusChanged {
            session_id: session_id.clone(),
            harness: HarnessKind::ClaudeCode,
            status: SessionStatus::Idle,
        });
        Ok(())
    }

    fn respond_approval(
        &self,
        _config: &HarnessConfig,
        session_id: &SessionId,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> HarnessResult<()> {
        let (stdin_arc, original_input) = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let proc = state.active_processes.get(session_id).ok_or_else(|| {
                HarnessError::Protocol(format!(
                    "no active Claude Code process for session '{}'",
                    session_id.as_str()
                ))
            })?;
            let input = proc
                .pending_approval_inputs
                .lock()
                .ok()
                .and_then(|mut map| map.remove(request_id))
                .unwrap_or_else(|| json!({}));
            (Arc::clone(&proc.stdin), input)
        };

        let response_body = match &decision {
            ApprovalDecision::ApproveOnce | ApprovalDecision::ApproveForSession => json!({
                "behavior": "allow",
                "updatedInput": original_input,
            }),
            ApprovalDecision::Deny { reason } => json!({
                "behavior": "deny",
                "message": reason.as_deref().unwrap_or("Denied by user in Scroll"),
            }),
        };

        let payload = json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": request_id,
                "response": response_body,
            }
        });

        let mut stdin = stdin_arc.lock().unwrap_or_else(|e| e.into_inner());
        write_ndjson_line(&mut stdin, &payload)?;
        drop(stdin);

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.push_event(SessionEvent::ApprovalResolved {
            session_id: session_id.clone(),
            harness: HarnessKind::ClaudeCode,
            request_id: request_id.to_string(),
            decision,
        });
        state.push_event(SessionEvent::StatusChanged {
            session_id: session_id.clone(),
            harness: HarnessKind::ClaudeCode,
            status: SessionStatus::Running,
        });
        Ok(())
    }
}

struct ParsedSessionFile {
    summary: SessionSummary,
    transcript_events: Vec<SessionEvent>,
}

fn parse_session_log_file(path: &Path, mtime_ms: u64) -> Option<ParsedSessionFile> {
    let file = File::open(path).ok()?;
    let reader = BufReader::new(file);

    let fallback_id = path.file_stem()?.to_string_lossy().into_owned();
    let mut session_id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut explicit_title: Option<String> = None;
    let mut first_user_prompt: Option<String> = None;
    let mut tool_names: HashMap<String, String> = HashMap::new();
    let mut transcript_events: Vec<SessionEvent> = Vec::new();

    for line_res in reader.lines() {
        let Ok(line) = line_res else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        if val.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }

        if session_id.is_none()
            && let Some(id) = val.get("sessionId").and_then(Value::as_str)
            && !id.trim().is_empty()
        {
            session_id = Some(id.to_string());
        }

        if let Some(dir) = val.get("cwd").and_then(Value::as_str)
            && !dir.trim().is_empty()
        {
            cwd = Some(dir.to_string());
        }

        let current_sid = SessionId::new(session_id.as_deref().unwrap_or(&fallback_id));

        match val.get("type").and_then(Value::as_str) {
            Some("ai-title") => {
                if let Some(t) = val.get("aiTitle").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    explicit_title = Some(t.trim().to_string());
                }
            }
            Some("custom-title") => {
                if let Some(t) = val.get("customTitle").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    explicit_title = Some(t.trim().to_string());
                }
            }
            Some("summary") => {
                if explicit_title.is_none()
                    && let Some(t) = val.get("summary").and_then(Value::as_str)
                    && !t.trim().is_empty()
                {
                    explicit_title = Some(t.trim().to_string());
                }
            }
            Some("user") => {
                let events = extract_user_message_events(&current_sid, &val, &tool_names);
                for ev in events {
                    if first_user_prompt.is_none()
                        && let SessionEvent::UserMessage { text, .. } = &ev
                    {
                        first_user_prompt = Some(compact_title(text, 80));
                    }
                    transcript_events.push(ev);
                }
            }
            Some("assistant") => {
                let events = extract_assistant_message_events(&current_sid, &val, &mut tool_names);
                transcript_events.extend(events);
            }
            _ => {}
        }
    }

    let resolved_id = session_id.unwrap_or(fallback_id);
    if resolved_id.is_empty() {
        return None;
    }

    let title = explicit_title
        .or(first_user_prompt)
        .unwrap_or_else(|| resolved_id.clone());

    let updated_at_epoch_ms = (mtime_ms > 0).then_some(mtime_ms);

    Some(ParsedSessionFile {
        summary: SessionSummary {
            id: SessionId::new(resolved_id),
            harness: HarnessKind::ClaudeCode,
            title,
            cwd,
            status: SessionStatus::Idle,
            updated_at_epoch_ms,
        },
        transcript_events,
    })
}

fn extract_user_message_events(
    session_id: &SessionId,
    val: &Value,
    tool_names: &HashMap<String, String>,
) -> Vec<SessionEvent> {
    let mut out = Vec::new();
    let Some(content) = val.get("message").and_then(|m| m.get("content")) else {
        return out;
    };

    match content {
        Value::String(text) => {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                out.push(SessionEvent::UserMessage {
                    session_id: session_id.clone(),
                    harness: HarnessKind::ClaudeCode,
                    text: trimmed.to_string(),
                });
            }
        }
        Value::Array(blocks) => {
            let mut text_parts = Vec::new();
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = block.get("text").and_then(Value::as_str)
                            && !t.trim().is_empty()
                        {
                            text_parts.push(t.trim());
                        }
                    }
                    Some("tool_result") => {
                        let call_id = block
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_string();
                        let tool_name = tool_names
                            .get(&call_id)
                            .cloned()
                            .unwrap_or_else(|| "tool".into());
                        let output = extract_tool_result_output(block.get("content"));
                        let is_error = block
                            .get("is_error")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        out.push(SessionEvent::ToolCallCompleted {
                            session_id: session_id.clone(),
                            harness: HarnessKind::ClaudeCode,
                            call_id,
                            tool_name,
                            output,
                            is_error,
                        });
                    }
                    _ => {}
                }
            }
            if !text_parts.is_empty() {
                out.push(SessionEvent::UserMessage {
                    session_id: session_id.clone(),
                    harness: HarnessKind::ClaudeCode,
                    text: text_parts.join("\n"),
                });
            }
        }
        _ => {}
    }

    out
}

fn extract_assistant_message_events(
    session_id: &SessionId,
    val: &Value,
    tool_names: &mut HashMap<String, String>,
) -> Vec<SessionEvent> {
    let mut out = Vec::new();
    let Some(content) = val.get("message").and_then(|m| m.get("content")) else {
        return out;
    };

    match content {
        Value::String(text) => {
            if !text.is_empty() {
                out.push(SessionEvent::AssistantMessageCompleted {
                    session_id: session_id.clone(),
                    harness: HarnessKind::ClaudeCode,
                    text: text.clone(),
                });
            }
        }
        Value::Array(blocks) => {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = block.get("text").and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            out.push(SessionEvent::AssistantMessageCompleted {
                                session_id: session_id.clone(),
                                harness: HarnessKind::ClaudeCode,
                                text: t.to_string(),
                            });
                        }
                    }
                    Some("tool_use") => {
                        let call_id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_string();
                        let tool_name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_string();
                        let summary = summarize_tool_input(block.get("input"));
                        tool_names.insert(call_id.clone(), tool_name.clone());
                        out.push(SessionEvent::ToolCallStarted {
                            session_id: session_id.clone(),
                            harness: HarnessKind::ClaudeCode,
                            call_id,
                            tool_name,
                            summary,
                        });
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    out
}

fn extract_tool_result_output(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) if !other.is_null() => other.to_string(),
        _ => String::new(),
    }
}

fn summarize_tool_input(input: Option<&Value>) -> String {
    let Some(val) = input else {
        return String::new();
    };
    if let Some(obj) = val.as_object() {
        for key in [
            "command",
            "description",
            "file_path",
            "path",
            "pattern",
            "query",
            "url",
        ] {
            if let Some(s) = obj.get(key).and_then(Value::as_str)
                && !s.trim().is_empty()
            {
                return compact_title(s, 80);
            }
        }
        if obj.is_empty() {
            return String::new();
        }
    }
    compact_title(&val.to_string(), 80)
}

fn file_modified_epoch_ms(path: &Path) -> Option<u64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let dur = modified.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(dur.as_millis()).ok()
}

fn default_claude_projects_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home).join(".claude").join("projects"))
}

fn write_ndjson_line(stdin: &mut ChildStdin, payload: &Value) -> HarnessResult<()> {
    let encoded = serde_json::to_string(payload)
        .map_err(|e| HarnessError::Protocol(format!("failed to encode NDJSON message: {e}")))?;
    writeln!(stdin, "{encoded}")?;
    stdin.flush()?;
    Ok(())
}

fn generate_session_uuid() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed) as u128;
    let pid = std::process::id() as u128;

    let mut hi = (nanos as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (pid as u64).rotate_left(17);
    let mut lo = ((nanos >> 64) as u64)
        .wrapping_add(seq as u64)
        .wrapping_mul(0xBF58_476D_1CE4_E5B9)
        ^ (seq as u64).rotate_left(31);
    // SplitMix64 finalization for good bit dispersion.
    hi = (hi ^ (hi >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    lo = (lo ^ (lo >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);

    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&hi.to_be_bytes());
    bytes[8..].copy_from_slice(&lo.to_be_bytes());
    // Set UUID v4 version & RFC 4122 variant bits.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

fn translate_stream_json_event(
    session_id: &SessionId,
    val: &Value,
    tool_names: &mut HashMap<String, String>,
    pending_approval_inputs: &Arc<Mutex<HashMap<String, Value>>>,
) -> Vec<SessionEvent> {
    let mut out = Vec::new();
    match val.get("type").and_then(Value::as_str) {
        Some("system") => {
            if val.get("subtype").and_then(Value::as_str) == Some("init") {
                out.push(SessionEvent::StatusChanged {
                    session_id: session_id.clone(),
                    harness: HarnessKind::ClaudeCode,
                    status: SessionStatus::Running,
                });
            }
        }
        Some("stream_event") => {
            if let Some(ev) = val.get("event")
                && ev.get("type").and_then(Value::as_str) == Some("content_block_delta")
                && let Some(delta) = ev.get("delta")
                && delta.get("type").and_then(Value::as_str) == Some("text_delta")
                && let Some(text) = delta.get("text").and_then(Value::as_str)
                && !text.is_empty()
            {
                out.push(SessionEvent::AssistantMessageDelta {
                    session_id: session_id.clone(),
                    harness: HarnessKind::ClaudeCode,
                    text: text.to_string(),
                });
            }
        }
        Some("assistant") => {
            out.extend(extract_assistant_message_events(
                session_id, val, tool_names,
            ));
        }
        Some("user") => {
            // Only extract tool_result blocks from live echo; user prompts are already recorded.
            for ev in extract_user_message_events(session_id, val, tool_names) {
                if matches!(ev, SessionEvent::ToolCallCompleted { .. }) {
                    out.push(ev);
                }
            }
        }
        Some("control_request") => {
            if let Some(req) = val.get("request")
                && req.get("subtype").and_then(Value::as_str) == Some("can_use_tool")
            {
                let request_id = val
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or("approval")
                    .to_string();
                let tool_name = req
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let input = req.get("input").cloned().unwrap_or_else(|| json!({}));
                let summary = req
                    .get("description")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| compact_title(s, 80))
                    .unwrap_or_else(|| {
                        let s = summarize_tool_input(Some(&input));
                        if s.is_empty() {
                            format!("Allow {tool_name}")
                        } else {
                            s
                        }
                    });
                let command_or_args = {
                    let s = summarize_tool_input(Some(&input));
                    (!s.is_empty()).then_some(s)
                };

                if let Ok(mut pending) = pending_approval_inputs.lock() {
                    pending.insert(request_id.clone(), input);
                }

                out.push(SessionEvent::ApprovalRequested(ApprovalRequest {
                    id: request_id,
                    session_id: session_id.clone(),
                    harness: HarnessKind::ClaudeCode,
                    tool_name,
                    summary,
                    command_or_args,
                }));
                out.push(SessionEvent::StatusChanged {
                    session_id: session_id.clone(),
                    harness: HarnessKind::ClaudeCode,
                    status: SessionStatus::WaitingForApproval,
                });
            }
        }
        Some("result") => {
            let is_error = val
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || val
                    .get("subtype")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.starts_with("error"));
            if is_error {
                let message = extract_error_message(val);
                out.push(SessionEvent::Error {
                    session_id: Some(session_id.clone()),
                    harness: HarnessKind::ClaudeCode,
                    message: message.clone(),
                });
                out.push(SessionEvent::StatusChanged {
                    session_id: session_id.clone(),
                    harness: HarnessKind::ClaudeCode,
                    status: SessionStatus::Error { message },
                });
            } else {
                out.push(SessionEvent::StatusChanged {
                    session_id: session_id.clone(),
                    harness: HarnessKind::ClaudeCode,
                    status: SessionStatus::Completed,
                });
            }
        }
        Some("error") => {
            let message = extract_error_message(val);
            out.push(SessionEvent::Error {
                session_id: Some(session_id.clone()),
                harness: HarnessKind::ClaudeCode,
                message: message.clone(),
            });
            out.push(SessionEvent::StatusChanged {
                session_id: session_id.clone(),
                harness: HarnessKind::ClaudeCode,
                status: SessionStatus::Error { message },
            });
        }
        _ => {}
    }
    out
}

fn extract_error_message(val: &Value) -> String {
    if let Some(msg) = val
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        && !msg.trim().is_empty()
    {
        return msg.to_string();
    }
    if let Some(msg) = val.get("result").and_then(Value::as_str)
        && !msg.trim().is_empty()
    {
        return msg.to_string();
    }
    if let Some(arr) = val.get("errors").and_then(Value::as_array) {
        let joined: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
        if !joined.is_empty() {
            return joined.join("; ");
        }
    }
    "Claude Code returned an error".into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use scroll_core::{SessionId, SessionStatus};

    #[test]
    fn discovers_local_claude_sessions_with_cwd_title_and_transcript_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let project_dir = dir.path().join("-Users-dev-work-scroll");
        std::fs::create_dir_all(&project_dir).expect("mkdir");

        // Recorded Claude Code project JSONL fixture including metadata, ai-title,
        // user prompt, assistant tool_use, tool_result, assistant text, and a malformed line.
        let session_jsonl = [
            r#"{"type":"session-owner","sessionId":"11111111-1111-4111-8111-111111111111"}"#,
            r#"{"type":"user","sessionId":"11111111-1111-4111-8111-111111111111","cwd":"/Users/dev/work/scroll","timestamp":"2026-12-01T10:00:00.000Z","message":{"role":"user","content":"Fix the broken test in parser"}}"#,
            r#"{"type":"ai-title","sessionId":"11111111-1111-4111-8111-111111111111","aiTitle":"Fix parser test"}"#,
            r#"{"type":"assistant","sessionId":"11111111-1111-4111-8111-111111111111","cwd":"/Users/dev/work/scroll","timestamp":"2026-12-01T10:00:02.000Z","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_01","name":"Bash","input":{"command":"cargo test"}}]}}"#,
            r#"{"type":"user","sessionId":"11111111-1111-4111-8111-111111111111","cwd":"/Users/dev/work/scroll","timestamp":"2026-12-01T10:00:03.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_01","content":"test result: ok. 4 passed","is_error":false}]}}"#,
            r#"{"type":"assistant","sessionId":"11111111-1111-4111-8111-111111111111","cwd":"/Users/dev/work/scroll","timestamp":"2026-12-01T10:00:05.000Z","message":{"role":"assistant","content":[{"type":"text","text":"All 4 parser tests now pass."}]}}"#,
            r#"{not-valid-json"#,
        ]
        .join("\n");

        std::fs::write(
            project_dir.join("11111111-1111-4111-8111-111111111111.jsonl"),
            session_jsonl,
        )
        .expect("write jsonl");

        let adapter = ClaudeCodeAdapter::with_projects_dir(dir.path().to_path_buf());
        let sessions = adapter
            .discover_sessions(&HarnessConfig::default())
            .expect("discover");

        assert_eq!(sessions.len(), 1);
        let summary = &sessions[0];
        assert_eq!(
            summary.id,
            SessionId::new("11111111-1111-4111-8111-111111111111")
        );
        assert_eq!(summary.harness, HarnessKind::ClaudeCode);
        assert_eq!(summary.title, "Fix parser test");
        assert_eq!(summary.cwd.as_deref(), Some("/Users/dev/work/scroll"));
        assert_eq!(summary.status, SessionStatus::Idle);
        assert!(summary.updated_at_epoch_ms.is_some());

        let events = adapter.poll_events();
        assert_eq!(
            events,
            vec![
                SessionEvent::UserMessage {
                    session_id: SessionId::new("11111111-1111-4111-8111-111111111111"),
                    harness: HarnessKind::ClaudeCode,
                    text: "Fix the broken test in parser".into(),
                },
                SessionEvent::ToolCallStarted {
                    session_id: SessionId::new("11111111-1111-4111-8111-111111111111"),
                    harness: HarnessKind::ClaudeCode,
                    call_id: "toolu_01".into(),
                    tool_name: "Bash".into(),
                    summary: "cargo test".into(),
                },
                SessionEvent::ToolCallCompleted {
                    session_id: SessionId::new("11111111-1111-4111-8111-111111111111"),
                    harness: HarnessKind::ClaudeCode,
                    call_id: "toolu_01".into(),
                    tool_name: "Bash".into(),
                    output: "test result: ok. 4 passed".into(),
                    is_error: false,
                },
                SessionEvent::AssistantMessageCompleted {
                    session_id: SessionId::new("11111111-1111-4111-8111-111111111111"),
                    harness: HarnessKind::ClaudeCode,
                    text: "All 4 parser tests now pass.".into(),
                },
            ]
        );

        // Re-discovering the unchanged file must not duplicate transcript events.
        let sessions_again = adapter
            .discover_sessions(&HarnessConfig::default())
            .expect("discover again");
        assert_eq!(sessions_again.len(), 1);
        assert!(adapter.poll_events().is_empty());
    }

    #[cfg(unix)]
    fn write_mock_claude_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        std::fs::write(&path, body).expect("write mock claude");
        let mut perms = std::fs::metadata(&path).expect("metadata").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
        path
    }

    #[cfg(unix)]
    fn wait_for_events<F>(adapter: &ClaudeCodeAdapter, mut done: F) -> Vec<SessionEvent>
    where
        F: FnMut(&[SessionEvent]) -> bool,
    {
        let mut collected = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            collected.extend(adapter.poll_events());
            if done(&collected) {
                return collected;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        collected
    }

    #[cfg(unix)]
    #[test]
    fn start_session_uses_safe_args_and_streams_structured_ndjson_events() {
        let dir = tempfile::tempdir().expect("tempdir");
        let args_log = dir.path().join("args.json");
        let stdin_log = dir.path().join("stdin.jsonl");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, sys, os

with open({args_log:?}, "w") as f:
    json.dump({{"argv": sys.argv[1:], "cwd": os.getcwd()}}, f)

line = sys.stdin.readline()
with open({stdin_log:?}, "w") as f:
    f.write(line)

sid = "mock-sid"
for i, arg in enumerate(sys.argv[1:]):
    if arg == "--session-id" and i + 1 < len(sys.argv[1:]):
        sid = sys.argv[1:][i + 1]

events = [
    {{"type": "system", "subtype": "init", "session_id": sid, "cwd": os.getcwd()}},
    {{"type": "stream_event", "event": {{"type": "content_block_delta", "delta": {{"type": "text_delta", "text": "Checking "}}}}}},
    {{"type": "stream_event", "event": {{"type": "content_block_delta", "delta": {{"type": "text_delta", "text": "tests..."}}}}}},
    {{"type": "assistant", "session_id": sid, "message": {{"role": "assistant", "content": [{{"type": "tool_use", "id": "call-1", "name": "Bash", "input": {{"command": "cargo test"}}}}]}}}},
    {{"type": "user", "session_id": sid, "message": {{"role": "user", "content": [{{"type": "tool_result", "tool_use_id": "call-1", "content": "ok", "is_error": False}}]}}}},
    {{"type": "assistant", "session_id": sid, "message": {{"role": "assistant", "content": [{{"type": "text", "text": "Done!"}}]}}}},
    {{"type": "result", "subtype": "success", "is_error": False, "result": "Done!", "session_id": sid}},
]
for ev in events:
    print(json.dumps(ev), flush=True)
"#,
            args_log = args_log.to_string_lossy(),
            stdin_log = stdin_log.to_string_lossy(),
        );
        let mock_bin = write_mock_claude_script(dir.path(), "mock-claude", &script);

        let cfg = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };
        let work_dir = dir.path().join("repo");
        std::fs::create_dir_all(&work_dir).expect("mkdir repo");

        let adapter = ClaudeCodeAdapter::with_projects_dir(dir.path().join("projects"));
        let summary = adapter
            .start_session(&cfg, &work_dir.to_string_lossy(), "Run the tests")
            .expect("start_session");

        assert_eq!(summary.harness, HarnessKind::ClaudeCode);
        assert_eq!(summary.status, SessionStatus::Running);
        assert_eq!(summary.title, "Run the tests");

        let events = wait_for_events(&adapter, |evs| {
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

        let sid = summary.id;
        assert!(events.contains(&SessionEvent::UserMessage {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            text: "Run the tests".into(),
        }));
        assert!(events.contains(&SessionEvent::AssistantMessageDelta {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            text: "Checking ".into(),
        }));
        assert!(events.contains(&SessionEvent::AssistantMessageDelta {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            text: "tests...".into(),
        }));
        assert!(events.contains(&SessionEvent::ToolCallStarted {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            call_id: "call-1".into(),
            tool_name: "Bash".into(),
            summary: "cargo test".into(),
        }));
        assert!(events.contains(&SessionEvent::ToolCallCompleted {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            call_id: "call-1".into(),
            tool_name: "Bash".into(),
            output: "ok".into(),
            is_error: false,
        }));
        assert!(events.contains(&SessionEvent::AssistantMessageCompleted {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            text: "Done!".into(),
        }));
        assert!(events.contains(&SessionEvent::StatusChanged {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            status: SessionStatus::Completed,
        }));

        // Verify safe launch arguments and initial NDJSON user message.
        let recorded: Value =
            serde_json::from_str(&std::fs::read_to_string(&args_log).expect("read args"))
                .expect("parse args");
        let argv: Vec<String> = recorded["argv"]
            .as_array()
            .expect("argv array")
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        assert!(argv.contains(&"-p".to_string()));
        assert!(argv.contains(&"--verbose".to_string()));
        assert!(
            argv.windows(2)
                .any(|w| w == ["--input-format", "stream-json"])
        );
        assert!(
            argv.windows(2)
                .any(|w| w == ["--output-format", "stream-json"])
        );
        assert!(argv.contains(&"--include-partial-messages".to_string()));
        assert!(
            argv.windows(2)
                .any(|w| w == ["--permission-prompts", "host"])
        );
        assert!(argv.windows(2).any(|w| w == ["--session-id", sid.as_str()]));
        for forbidden in [
            "--dangerously-skip-permissions",
            "--allow-dangerously-skip-permissions",
            "bypassPermissions",
        ] {
            assert!(
                !argv.iter().any(|a| a.contains(forbidden)),
                "must never pass {forbidden}: {argv:?}"
            );
        }

        let stdin_msg: Value =
            serde_json::from_str(&std::fs::read_to_string(&stdin_log).expect("read stdin"))
                .expect("parse stdin");
        assert_eq!(stdin_msg["type"], "user");
        assert_eq!(stdin_msg["message"]["role"], "user");
        assert_eq!(stdin_msg["message"]["content"], "Run the tests");
    }

    #[cfg(unix)]
    #[test]
    fn send_prompt_resumes_existing_session_with_resume_flag_and_streams_followups() {
        let dir = tempfile::tempdir().expect("tempdir");
        let work_dir = dir.path().join("project-repo");
        std::fs::create_dir_all(&work_dir).expect("mkdir repo");

        let projects_dir = dir.path().join("projects");
        let proj_subdir = projects_dir.join("-tmp-project-repo");
        std::fs::create_dir_all(&proj_subdir).expect("mkdir proj");

        let existing_id = "22222222-2222-4222-8222-222222222222";
        let log_line = json!({
            "type": "user",
            "sessionId": existing_id,
            "cwd": work_dir.to_string_lossy(),
            "message": { "role": "user", "content": "Initial task" }
        });
        std::fs::write(
            proj_subdir.join(format!("{existing_id}.jsonl")),
            format!("{log_line}\n"),
        )
        .expect("write log");

        let args_log = dir.path().join("resume_args.json");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, sys, os

with open({args_log:?}, "w") as f:
    json.dump({{"argv": sys.argv[1:], "cwd": os.getcwd()}}, f)

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    if msg.get("type") == "user":
        prompt = msg["message"]["content"]
        print(json.dumps({{
            "type": "assistant",
            "message": {{"role": "assistant", "content": [{{"type": "text", "text": f"Echo: {{prompt}}"}}]}}
        }}), flush=True)
        print(json.dumps({{
            "type": "result",
            "subtype": "success",
            "is_error": False,
            "result": f"Echo: {{prompt}}"
        }}), flush=True)
        if prompt == "second turn":
            break
"#,
            args_log = args_log.to_string_lossy(),
        );
        let mock_bin = write_mock_claude_script(dir.path(), "mock-claude-resume", &script);
        let cfg = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };

        let adapter = ClaudeCodeAdapter::with_projects_dir(projects_dir);
        let discovered = adapter.discover_sessions(&cfg).expect("discover");
        assert_eq!(discovered.len(), 1);
        let _ = adapter.poll_events(); // drain initial hydration

        let sid = SessionId::new(existing_id);
        adapter
            .send_prompt(&cfg, &sid, "first follow-up")
            .expect("send first follow-up");

        let first_events = wait_for_events(&adapter, |evs| {
            evs.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::AssistantMessageCompleted { text, .. }
                        if text == "Echo: first follow-up"
                )
            })
        });
        assert!(first_events.contains(&SessionEvent::UserMessage {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            text: "first follow-up".into(),
        }));
        assert!(
            first_events.contains(&SessionEvent::AssistantMessageCompleted {
                session_id: sid.clone(),
                harness: HarnessKind::ClaudeCode,
                text: "Echo: first follow-up".into(),
            })
        );

        // Verify --resume was used without --session-id or dangerous flags.
        let recorded: Value =
            serde_json::from_str(&std::fs::read_to_string(&args_log).expect("read args"))
                .expect("parse args");
        let argv: Vec<String> = recorded["argv"]
            .as_array()
            .expect("argv")
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        assert!(argv.windows(2).any(|w| w == ["--resume", existing_id]));
        assert!(!argv.contains(&"--session-id".to_string()));
        assert!(!argv.contains(&"--dangerously-skip-permissions".to_string()));
        assert_eq!(
            std::fs::canonicalize(recorded["cwd"].as_str().expect("cwd")).expect("canon recorded"),
            std::fs::canonicalize(&work_dir).expect("canon work_dir")
        );

        // Second turn reuses the live stdio process!
        adapter
            .send_prompt(&cfg, &sid, "second turn")
            .expect("send second turn");

        let second_events = wait_for_events(&adapter, |evs| {
            evs.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::AssistantMessageCompleted { text, .. }
                        if text == "Echo: second turn"
                )
            })
        });
        assert!(second_events.contains(&SessionEvent::UserMessage {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            text: "second turn".into(),
        }));
        assert!(
            second_events.contains(&SessionEvent::AssistantMessageCompleted {
                session_id: sid,
                harness: HarnessKind::ClaudeCode,
                text: "Echo: second turn".into(),
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn surfaces_permission_prompts_and_sends_allow_and_deny_control_responses() {
        use scroll_core::ApprovalDecision;

        let dir = tempfile::tempdir().expect("tempdir");
        let responses_log = dir.path().join("control_responses.jsonl");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, sys

# Read initial user message
sys.stdin.readline()

# 1. Request approval to allow
print(json.dumps({{
    "type": "control_request",
    "request_id": "req-allow",
    "request": {{
        "subtype": "can_use_tool",
        "tool_name": "Bash",
        "description": "Clean build directory",
        "input": {{"command": "rm -rf build"}}
    }}
}}), flush=True)

resp1 = json.loads(sys.stdin.readline())
with open({responses_log:?}, "a") as f:
    f.write(json.dumps(resp1) + "\n")

# 2. Request approval to deny
print(json.dumps({{
    "type": "control_request",
    "request_id": "req-deny",
    "request": {{
        "subtype": "can_use_tool",
        "tool_name": "Bash",
        "input": {{"command": "curl evil.example"}}
    }}
}}), flush=True)

resp2 = json.loads(sys.stdin.readline())
with open({responses_log:?}, "a") as f:
    f.write(json.dumps(resp2) + "\n")

print(json.dumps({{
    "type": "result",
    "subtype": "success",
    "is_error": False,
    "result": "Finished after approvals"
}}), flush=True)
"#,
            responses_log = responses_log.to_string_lossy(),
        );
        let mock_bin = write_mock_claude_script(dir.path(), "mock-claude-approval", &script);
        let cfg = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };

        let adapter = ClaudeCodeAdapter::with_projects_dir(dir.path().join("projects"));
        assert!(adapter.supports_interactive_approvals());

        let summary = adapter
            .start_session(&cfg, &dir.path().to_string_lossy(), "Clean build")
            .expect("start");
        let sid = summary.id;

        let evs1 = wait_for_events(&adapter, |evs| {
            evs.iter()
                .any(|e| matches!(e, SessionEvent::ApprovalRequested(r) if r.id == "req-allow"))
        });
        assert!(
            evs1.contains(&SessionEvent::ApprovalRequested(ApprovalRequest {
                id: "req-allow".into(),
                session_id: sid.clone(),
                harness: HarnessKind::ClaudeCode,
                tool_name: "Bash".into(),
                summary: "Clean build directory".into(),
                command_or_args: Some("rm -rf build".into()),
            }))
        );
        assert!(evs1.contains(&SessionEvent::StatusChanged {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            status: SessionStatus::WaitingForApproval,
        }));

        adapter
            .respond_approval(&cfg, &sid, "req-allow", ApprovalDecision::ApproveOnce)
            .expect("approve once");

        let evs2 = wait_for_events(&adapter, |evs| {
            evs.iter()
                .any(|e| matches!(e, SessionEvent::ApprovalRequested(r) if r.id == "req-deny"))
        });
        assert!(evs2.contains(&SessionEvent::ApprovalResolved {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            request_id: "req-allow".into(),
            decision: ApprovalDecision::ApproveOnce,
        }));

        adapter
            .respond_approval(
                &cfg,
                &sid,
                "req-deny",
                ApprovalDecision::Deny {
                    reason: Some("Not safe".into()),
                },
            )
            .expect("deny");

        let evs3 = wait_for_events(&adapter, |evs| {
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
        assert!(evs3.contains(&SessionEvent::ApprovalResolved {
            session_id: sid,
            harness: HarnessKind::ClaudeCode,
            request_id: "req-deny".into(),
            decision: ApprovalDecision::Deny {
                reason: Some("Not safe".into()),
            },
        }));

        let lines: Vec<Value> = std::fs::read_to_string(&responses_log)
            .expect("read responses")
            .lines()
            .map(|l| serde_json::from_str(l).expect("parse response"))
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["type"], "control_response");
        assert_eq!(lines[0]["response"]["request_id"], "req-allow");
        assert_eq!(lines[0]["response"]["response"]["behavior"], "allow");
        assert_eq!(
            lines[0]["response"]["response"]["updatedInput"]["command"],
            "rm -rf build"
        );
        assert_eq!(lines[1]["type"], "control_response");
        assert_eq!(lines[1]["response"]["request_id"], "req-deny");
        assert_eq!(lines[1]["response"]["response"]["behavior"], "deny");
        assert_eq!(lines[1]["response"]["response"]["message"], "Not safe");
    }

    #[cfg(unix)]
    fn pid_is_alive(pid: u32) -> bool {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[cfg(unix)]
    #[test]
    fn cancel_turn_and_drop_cleanly_kill_and_reap_child_processes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let pid_file = dir.path().join("child.pid");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, os, sys, time

with open({pid_file:?}, "w") as f:
    f.write(str(os.getpid()))

sys.stdin.readline()
print(json.dumps({{"type": "system", "subtype": "init"}}), flush=True)
time.sleep(30)
"#,
            pid_file = pid_file.to_string_lossy(),
        );
        let mock_bin = write_mock_claude_script(dir.path(), "mock-claude-long", &script);
        let cfg = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };

        // 1. cancel_turn cleanly kills & reaps the process without spurious error.
        let adapter = ClaudeCodeAdapter::with_projects_dir(dir.path().join("projects"));
        let summary = adapter
            .start_session(&cfg, &dir.path().to_string_lossy(), "Long task")
            .expect("start");
        let _ = wait_for_events(&adapter, |evs| {
            evs.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::StatusChanged {
                        status: SessionStatus::Running,
                        ..
                    }
                )
            })
        });
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("read pid")
            .trim()
            .parse()
            .expect("parse pid");
        assert!(pid_is_alive(pid));

        adapter.cancel_turn(&cfg, &summary.id).expect("cancel_turn");

        let events = wait_for_events(&adapter, |evs| {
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
        assert!(
            events.contains(&SessionEvent::StatusChanged {
                session_id: summary.id,
                harness: HarnessKind::ClaudeCode,
                status: SessionStatus::Idle,
            }),
            "expected Idle status after cancel, got: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, SessionEvent::Error { .. })),
            "cancel should not emit crash error: {events:?}"
        );
        assert!(!pid_is_alive(pid), "cancelled child process must be reaped");

        // 2. Dropping the adapter also kills & reaps any active child process.
        let _ = std::fs::remove_file(&pid_file);
        let drop_pid = {
            let adapter2 = ClaudeCodeAdapter::with_projects_dir(dir.path().join("projects"));
            let _summary2 = adapter2
                .start_session(&cfg, &dir.path().to_string_lossy(), "Drop task")
                .expect("start 2");
            let _ = wait_for_events(&adapter2, |evs| {
                evs.iter().any(|e| {
                    matches!(
                        e,
                        SessionEvent::StatusChanged {
                            status: SessionStatus::Running,
                            ..
                        }
                    )
                })
            });
            let p: u32 = std::fs::read_to_string(&pid_file)
                .expect("read pid 2")
                .trim()
                .parse()
                .expect("parse pid 2");
            assert!(pid_is_alive(p));
            p
        };
        assert!(
            !pid_is_alive(drop_pid),
            "dropped adapter must kill and reap active child"
        );
    }

    #[cfg(unix)]
    #[test]
    fn error_result_translates_to_error_event_and_error_status() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = r#"#!/usr/bin/env python3
import json, sys
sys.stdin.readline()
print(json.dumps({
    "type": "result",
    "subtype": "error_during_execution",
    "is_error": True,
    "errors": ["API rate limit exceeded"]
}), flush=True)
"#;
        let mock_bin = write_mock_claude_script(dir.path(), "mock-claude-err", script);
        let cfg = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };

        let adapter = ClaudeCodeAdapter::with_projects_dir(dir.path().join("projects"));
        let summary = adapter
            .start_session(&cfg, &dir.path().to_string_lossy(), "Trigger error")
            .expect("start");
        let sid = summary.id;

        let events = wait_for_events(&adapter, |evs| {
            evs.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::StatusChanged {
                        status: SessionStatus::Error { .. },
                        ..
                    }
                )
            })
        });
        assert!(events.contains(&SessionEvent::Error {
            session_id: Some(sid.clone()),
            harness: HarnessKind::ClaudeCode,
            message: "API rate limit exceeded".into(),
        }));
        assert!(events.contains(&SessionEvent::StatusChanged {
            session_id: sid,
            harness: HarnessKind::ClaudeCode,
            status: SessionStatus::Error {
                message: "API rate limit exceeded".into(),
            },
        }));
    }
}
