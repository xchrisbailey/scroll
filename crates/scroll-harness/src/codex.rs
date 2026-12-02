use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, UNIX_EPOCH};

use scroll_core::{
    ApprovalDecision, ApprovalRequest, HarnessAvailability, HarnessConfig, HarnessKind,
    SessionEvent, SessionId, SessionStatus, SessionSummary,
};
use serde_json::{Value, json};

use crate::detect::detect_harness;
use crate::util::{compact_title, now_epoch_ms};
use crate::{HarnessAdapter, HarnessError, HarnessResult};

const APP_SERVER_ARGS: &[&str] = &["app-server", "--listen", "stdio://"];
const RPC_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HYDRATED_TRANSCRIPT_EVENTS: usize = 40;

/// Returns the safe launch arguments for `codex app-server`.
/// Scroll never passes `--dangerously-bypass-approvals-and-sandbox`.
pub fn build_app_server_args() -> &'static [&'static str] {
    APP_SERVER_ARGS
}

struct SharedState {
    events: Mutex<Vec<SessionEvent>>,
    pending_rpc: Mutex<HashMap<u64, mpsc::Sender<Result<Value, String>>>>,
    pending_approvals: Mutex<HashMap<(SessionId, String), ParsedApprovalRequest>>,
    active_turns: Mutex<HashMap<SessionId, String>>,
    live_sessions: Mutex<BTreeMap<SessionId, SessionSummary>>,
    hydrated_sessions: Mutex<BTreeSet<SessionId>>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
            pending_rpc: Mutex::new(HashMap::new()),
            pending_approvals: Mutex::new(HashMap::new()),
            active_turns: Mutex::new(HashMap::new()),
            live_sessions: Mutex::new(BTreeMap::new()),
            hydrated_sessions: Mutex::new(BTreeSet::new()),
        }
    }

    fn push_event(&self, event: SessionEvent) {
        if let SessionEvent::StatusChanged {
            session_id, status, ..
        } = &event
            && let Ok(mut live) = self.live_sessions.lock()
            && let Some(summary) = live.get_mut(session_id)
        {
            summary.status = status.clone();
            summary.updated_at_epoch_ms = now_epoch_ms();
        }
        if let Ok(mut events) = self.events.lock() {
            events.push(event);
        }
    }

    fn fail_all_pending_rpc(&self, reason: &str) {
        if let Ok(mut pending) = self.pending_rpc.lock() {
            for (_, tx) in pending.drain() {
                let _ = tx.send(Err(reason.to_string()));
            }
        }
    }
}

struct AppServerClient {
    binary_path: String,
    child: Mutex<Child>,
    stdin: Mutex<Option<ChildStdin>>,
    reader_thread: Mutex<Option<JoinHandle<()>>>,
    next_id: AtomicU64,
    loaded_threads: Mutex<BTreeSet<SessionId>>,
    shared: Arc<SharedState>,
}

impl AppServerClient {
    fn spawn(binary_path: String, shared: Arc<SharedState>) -> HarnessResult<Self> {
        let mut child = Command::new(&binary_path)
            .args(build_app_server_args())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| HarnessError::Unavailable {
                harness: HarnessKind::Codex,
                reason: format!("failed to spawn '{binary_path}': {err}"),
            })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            HarnessError::Protocol("codex app-server did not expose stdin".into())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            HarnessError::Protocol("codex app-server did not expose stdout".into())
        })?;

        let reader_shared = Arc::clone(&shared);
        let reader_thread = std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else {
                    break;
                };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                handle_incoming_message(&reader_shared, &msg);
            }
            reader_shared.fail_all_pending_rpc("codex app-server stdout closed");
        });

        let client = Self {
            binary_path,
            child: Mutex::new(child),
            stdin: Mutex::new(Some(stdin)),
            reader_thread: Mutex::new(Some(reader_thread)),
            next_id: AtomicU64::new(1),
            loaded_threads: Mutex::new(BTreeSet::new()),
            shared,
        };

        client.initialize()?;
        Ok(client)
    }

    fn is_alive(&self) -> bool {
        let Ok(mut child) = self.child.lock() else {
            return false;
        };
        matches!(child.try_wait(), Ok(None))
    }

    fn initialize(&self) -> HarnessResult<()> {
        let _ = self.request(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "scroll",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        )?;
        self.notify("initialized", json!({}))?;
        Ok(())
    }

    fn write_json(&self, payload: &Value) -> HarnessResult<()> {
        let mut guard = self
            .stdin
            .lock()
            .map_err(|_| HarnessError::Protocol("codex stdin lock poisoned".into()))?;
        let stdin = guard
            .as_mut()
            .ok_or_else(|| HarnessError::Protocol("codex app-server stdin is closed".into()))?;
        let encoded = serde_json::to_string(payload)
            .map_err(|err| HarnessError::Protocol(format!("serialize JSON-RPC: {err}")))?;
        writeln!(stdin, "{encoded}")?;
        stdin.flush()?;
        Ok(())
    }

    fn notify(&self, method: &str, params: Value) -> HarnessResult<()> {
        self.write_json(&json!({
            "method": method,
            "params": params,
        }))
    }

    fn send_response(&self, rpc_id: Value, result: Value) -> HarnessResult<()> {
        self.write_json(&json!({
            "id": rpc_id,
            "result": result,
        }))
    }

    fn request(&self, method: &str, params: Value) -> HarnessResult<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        {
            let mut pending =
                self.shared.pending_rpc.lock().map_err(|_| {
                    HarnessError::Protocol("codex pending_rpc lock poisoned".into())
                })?;
            pending.insert(id, tx);
        }

        if let Err(err) = self.write_json(&json!({
            "id": id,
            "method": method,
            "params": params,
        })) {
            if let Ok(mut pending) = self.shared.pending_rpc.lock() {
                pending.remove(&id);
            }
            return Err(err);
        }

        match rx.recv_timeout(RPC_TIMEOUT) {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(msg)) => Err(HarnessError::Protocol(format!(
                "codex '{method}' failed: {msg}"
            ))),
            Err(_) => {
                if let Ok(mut pending) = self.shared.pending_rpc.lock() {
                    pending.remove(&id);
                }
                Err(HarnessError::Protocol(format!(
                    "codex '{method}' timed out"
                )))
            }
        }
    }

    fn shutdown(&self) {
        if let Ok(mut stdin) = self.stdin.lock() {
            stdin.take();
        }
        if let Ok(mut child) = self.child.lock() {
            match child.try_wait() {
                Ok(Some(_)) => {}
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        if let Ok(mut handle) = self.reader_thread.lock()
            && let Some(join) = handle.take()
        {
            let _ = join.join();
        }
    }
}

impl Drop for AppServerClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn handle_incoming_message(shared: &SharedState, msg: &Value) {
    let has_id = msg.get("id").is_some_and(|v| !v.is_null());
    let has_method = msg.get("method").and_then(Value::as_str).is_some();

    if has_id && !has_method {
        if let Some(id) = msg.get("id").and_then(Value::as_u64)
            && let Ok(mut pending) = shared.pending_rpc.lock()
            && let Some(tx) = pending.remove(&id)
        {
            if let Some(err) = msg.get("error") {
                let message = err
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| err.to_string());
                let _ = tx.send(Err(message));
            } else {
                let result = msg.get("result").cloned().unwrap_or(Value::Null);
                let _ = tx.send(Ok(result));
            }
        }
        return;
    }

    if has_id && has_method {
        if let Some(parsed) = parse_app_server_approval_request(msg) {
            let key = (parsed.request.session_id.clone(), parsed.request.id.clone());
            let event = SessionEvent::ApprovalRequested(parsed.request.clone());
            if let Ok(mut approvals) = shared.pending_approvals.lock() {
                approvals.insert(key, parsed);
            }
            shared.push_event(event);
        }
        return;
    }

    if has_method {
        track_turn_lifecycle(shared, msg);
        for event in parse_app_server_notification(msg) {
            shared.push_event(event);
        }
    }
}

fn track_turn_lifecycle(shared: &SharedState, msg: &Value) {
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return;
    };
    let Some(params) = msg.get("params") else {
        return;
    };
    let Some(tid) = params.get("threadId").and_then(Value::as_str) else {
        return;
    };
    let session_id = SessionId::new(tid);

    match method {
        "turn/started" => {
            if let Some(turn_id) = params
                .get("turn")
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
                && let Ok(mut turns) = shared.active_turns.lock()
            {
                turns.insert(session_id, turn_id.to_string());
            }
        }
        "turn/completed" => {
            if let Ok(mut turns) = shared.active_turns.lock() {
                turns.remove(&session_id);
            }
        }
        _ => {}
    }
}

/// Live Codex Harness adapter backed by Codex's local session store and
/// structured `codex app-server --listen stdio://` JSON-RPC protocol.
pub struct CodexAdapter {
    sessions_dir: Option<PathBuf>,
    shared: Arc<SharedState>,
    client: Mutex<Option<AppServerClient>>,
}

impl CodexAdapter {
    pub fn new() -> Self {
        Self {
            sessions_dir: None,
            shared: Arc::new(SharedState::new()),
            client: Mutex::new(None),
        }
    }

    pub fn with_sessions_dir(sessions_dir: PathBuf) -> Self {
        Self {
            sessions_dir: Some(sessions_dir),
            shared: Arc::new(SharedState::new()),
            client: Mutex::new(None),
        }
    }

    fn resolve_sessions_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.sessions_dir {
            return Some(dir.clone());
        }
        if let Ok(codex_home) = env::var("CODEX_HOME")
            && !codex_home.trim().is_empty()
        {
            return Some(PathBuf::from(codex_home).join("sessions"));
        }
        let home = env::var("HOME").ok()?;
        if home.trim().is_empty() {
            return None;
        }
        Some(PathBuf::from(home).join(".codex").join("sessions"))
    }

    fn resolve_binary(&self, config: &HarnessConfig) -> HarnessResult<String> {
        match detect_harness(HarnessKind::Codex, config) {
            HarnessAvailability::Available { binary_path, .. } if !binary_path.is_empty() => {
                Ok(binary_path)
            }
            HarnessAvailability::Available { .. } => Err(HarnessError::Unavailable {
                harness: HarnessKind::Codex,
                reason: "Codex binary path is empty".into(),
            }),
            HarnessAvailability::Unavailable { reason } => Err(HarnessError::Unavailable {
                harness: HarnessKind::Codex,
                reason,
            }),
        }
    }

    fn with_client<T>(
        &self,
        config: &HarnessConfig,
        f: impl FnOnce(&AppServerClient) -> HarnessResult<T>,
    ) -> HarnessResult<T> {
        let binary_path = self.resolve_binary(config)?;
        let mut guard = self
            .client
            .lock()
            .map_err(|_| HarnessError::Protocol("codex client lock poisoned".into()))?;
        let needs_spawn = guard
            .as_ref()
            .is_none_or(|c| !c.is_alive() || c.binary_path != binary_path);
        if needs_spawn {
            *guard = Some(AppServerClient::spawn(
                binary_path,
                Arc::clone(&self.shared),
            )?);
        }
        let client = guard
            .as_ref()
            .expect("client initialized immediately above");
        f(client)
    }
}

impl Default for CodexAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl HarnessAdapter for CodexAdapter {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Codex
    }

    fn detect(&self, config: &HarnessConfig) -> HarnessAvailability {
        detect_harness(HarnessKind::Codex, config)
    }

    fn supports_interactive_approvals(&self) -> bool {
        true
    }

    fn discover_sessions(&self, _config: &HarnessConfig) -> HarnessResult<Vec<SessionSummary>> {
        let mut by_id: BTreeMap<SessionId, SessionSummary> = BTreeMap::new();

        if let Some(root) = self.resolve_sessions_dir()
            && root.exists()
        {
            let mut files = Vec::new();
            collect_jsonl_files(&root, &mut files);
            for path in files {
                if let Some(parsed) = parse_rollout_file(&path) {
                    let should_hydrate = self
                        .shared
                        .hydrated_sessions
                        .lock()
                        .map(|mut set| set.insert(parsed.summary.id.clone()))
                        .unwrap_or(false);
                    if should_hydrate && !parsed.transcript_events.is_empty() {
                        let start = parsed
                            .transcript_events
                            .len()
                            .saturating_sub(MAX_HYDRATED_TRANSCRIPT_EVENTS);
                        if let Ok(mut events) = self.shared.events.lock() {
                            events.extend(parsed.transcript_events[start..].iter().cloned());
                        }
                    }
                    by_id.insert(parsed.summary.id.clone(), parsed.summary);
                }
            }
        }

        if let Ok(live) = self.shared.live_sessions.lock() {
            for (id, summary) in live.iter() {
                by_id.insert(id.clone(), summary.clone());
            }
        }

        let mut summaries: Vec<SessionSummary> = by_id.into_values().collect();
        summaries.sort_by(|a, b| {
            b.updated_at_epoch_ms
                .cmp(&a.updated_at_epoch_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(summaries)
    }

    fn start_session(
        &self,
        config: &HarnessConfig,
        cwd: &str,
        prompt: &str,
    ) -> HarnessResult<SessionSummary> {
        self.with_client(config, |client| {
            let thread_resp = client.request("thread/start", json!({ "cwd": cwd }))?;
            let thread_id = thread_resp
                .get("thread")
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    HarnessError::Protocol("codex thread/start missing thread.id".into())
                })?;
            let session_id = SessionId::new(thread_id);

            if let Ok(mut loaded) = client.loaded_threads.lock() {
                loaded.insert(session_id.clone());
            }

            let turn_resp = client.request(
                "turn/start",
                json!({
                    "threadId": thread_id,
                    "input": [{ "type": "text", "text": prompt }],
                }),
            )?;
            if let Some(turn_id) = turn_resp
                .get("turn")
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
                && let Ok(mut turns) = self.shared.active_turns.lock()
            {
                turns.insert(session_id.clone(), turn_id.to_string());
            }

            let summary = SessionSummary {
                id: session_id.clone(),
                harness: HarnessKind::Codex,
                title: compact_title(prompt, 80),
                cwd: Some(cwd.to_string()),
                status: SessionStatus::Running,
                updated_at_epoch_ms: now_epoch_ms(),
            };
            if let Ok(mut hydrated) = self.shared.hydrated_sessions.lock() {
                hydrated.insert(session_id.clone());
            }
            if let Ok(mut live) = self.shared.live_sessions.lock() {
                live.insert(session_id.clone(), summary.clone());
            }
            self.shared.push_event(SessionEvent::UserMessage {
                session_id,
                harness: HarnessKind::Codex,
                text: prompt.to_string(),
            });
            Ok(summary)
        })
    }

    fn send_prompt(
        &self,
        config: &HarnessConfig,
        session_id: &SessionId,
        prompt: &str,
    ) -> HarnessResult<()> {
        self.with_client(config, |client| {
            let needs_resume = client
                .loaded_threads
                .lock()
                .map(|loaded| !loaded.contains(session_id))
                .unwrap_or(true);
            if needs_resume {
                let _ =
                    client.request("thread/resume", json!({ "threadId": session_id.as_str() }))?;
                if let Ok(mut loaded) = client.loaded_threads.lock() {
                    loaded.insert(session_id.clone());
                }
            }

            let turn_resp = client.request(
                "turn/start",
                json!({
                    "threadId": session_id.as_str(),
                    "input": [{ "type": "text", "text": prompt }],
                }),
            )?;
            if let Some(turn_id) = turn_resp
                .get("turn")
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
                && let Ok(mut turns) = self.shared.active_turns.lock()
            {
                turns.insert(session_id.clone(), turn_id.to_string());
            }

            self.shared.push_event(SessionEvent::UserMessage {
                session_id: session_id.clone(),
                harness: HarnessKind::Codex,
                text: prompt.to_string(),
            });
            Ok(())
        })
    }

    fn cancel_turn(&self, _config: &HarnessConfig, session_id: &SessionId) -> HarnessResult<()> {
        let active_turn = self
            .shared
            .active_turns
            .lock()
            .ok()
            .and_then(|mut turns| turns.remove(session_id));

        if let Ok(mut approvals) = self.shared.pending_approvals.lock() {
            approvals.retain(|(sid, _), _| sid != session_id);
        }

        let mut guard = self
            .client
            .lock()
            .map_err(|_| HarnessError::Protocol("codex client lock poisoned".into()))?;

        if let (Some(client), Some(turn_id)) = (guard.as_ref(), active_turn) {
            let interrupt_result = client.request(
                "turn/interrupt",
                json!({
                    "threadId": session_id.as_str(),
                    "turnId": turn_id,
                }),
            );
            if interrupt_result.is_err() {
                // If interrupt fails or times out, terminate and reap the child process
                // so no runaway background process is leaked.
                drop(guard.take());
                self.shared.push_event(SessionEvent::StatusChanged {
                    session_id: session_id.clone(),
                    harness: HarnessKind::Codex,
                    status: SessionStatus::Idle,
                });
            }
            return Ok(());
        }

        self.shared.push_event(SessionEvent::StatusChanged {
            session_id: session_id.clone(),
            harness: HarnessKind::Codex,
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
        let pending = {
            let mut approvals = self
                .shared
                .pending_approvals
                .lock()
                .map_err(|_| HarnessError::Protocol("codex approvals lock poisoned".into()))?;
            approvals
                .remove(&(session_id.clone(), request_id.to_string()))
                .ok_or_else(|| {
                    HarnessError::Protocol(format!(
                        "no pending Codex approval '{request_id}' for session '{}'",
                        session_id.as_str()
                    ))
                })?
        };

        let result = pending.build_response_result(&decision);
        let guard = self
            .client
            .lock()
            .map_err(|_| HarnessError::Protocol("codex client lock poisoned".into()))?;
        let client = guard.as_ref().ok_or_else(|| HarnessError::Unavailable {
            harness: HarnessKind::Codex,
            reason: "Codex app-server is not running".into(),
        })?;
        client.send_response(pending.rpc_id, result)?;

        self.shared.push_event(SessionEvent::ApprovalResolved {
            session_id: session_id.clone(),
            harness: HarnessKind::Codex,
            request_id: request_id.to_string(),
            decision,
        });
        Ok(())
    }

    fn poll_events(&self) -> Vec<SessionEvent> {
        self.shared
            .events
            .lock()
            .map(|mut events| std::mem::take(&mut *events))
            .unwrap_or_default()
    }
}

struct ParsedRollout {
    summary: SessionSummary,
    transcript_events: Vec<SessionEvent>,
}

fn push_dedup_transcript_event(out: &mut Vec<SessionEvent>, event: SessionEvent) {
    if out.last() != Some(&event) {
        out.push(event);
    }
}

fn collect_jsonl_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_jsonl_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            out.push(path);
        }
    }
}

fn parse_rollout_file(path: &Path) -> Option<ParsedRollout> {
    let file = File::open(path).ok()?;
    let updated_at_epoch_ms = file
        .metadata()
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64);

    let reader = BufReader::new(file);
    let mut session_id: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut title: Option<String> = None;
    let mut status = SessionStatus::Idle;
    let mut raw_messages: Vec<(bool, String)> = Vec::new();

    for line in reader.lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let entry_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        let payload = value.get("payload");

        match entry_type {
            "session_meta" => {
                if let Some(p) = payload {
                    if session_id.is_none() {
                        session_id = p
                            .get("id")
                            .or_else(|| p.get("session_id"))
                            .and_then(Value::as_str)
                            .map(str::to_string);
                    }
                    if cwd.is_none() {
                        cwd = p.get("cwd").and_then(Value::as_str).map(str::to_string);
                    }
                }
            }
            "turn_context" => {
                if cwd.is_none()
                    && let Some(p) = payload
                {
                    cwd = p.get("cwd").and_then(Value::as_str).map(str::to_string);
                }
            }
            "response_item" => {
                if let Some(p) = payload
                    && p.get("type").and_then(Value::as_str) == Some("message")
                    && let Some(role) = p.get("role").and_then(Value::as_str)
                    && let Some(text) = extract_message_content_text(p.get("content"))
                {
                    match role {
                        "user" => {
                            if title.is_none() {
                                title = Some(compact_title(&text, 80));
                            }
                            raw_messages.push((true, text));
                        }
                        "assistant" => {
                            raw_messages.push((false, text));
                        }
                        _ => {}
                    }
                }
            }
            "event_msg" => {
                if let Some(p) = payload {
                    match p.get("type").and_then(Value::as_str).unwrap_or("") {
                        "user_message" => {
                            if let Some(text) = p
                                .get("message")
                                .or_else(|| p.get("text"))
                                .and_then(Value::as_str)
                            {
                                let trimmed_text = text.trim();
                                if !trimmed_text.is_empty() {
                                    if title.is_none() {
                                        title = Some(compact_title(trimmed_text, 80));
                                    }
                                    raw_messages.push((true, trimmed_text.to_string()));
                                }
                            }
                        }
                        "agent_message" => {
                            if let Some(text) = p
                                .get("message")
                                .or_else(|| p.get("text"))
                                .and_then(Value::as_str)
                            {
                                let trimmed_text = text.trim();
                                if !trimmed_text.is_empty() {
                                    raw_messages.push((false, trimmed_text.to_string()));
                                }
                            }
                        }
                        "task_complete" | "turn_completed" | "turn_complete" => {
                            status = SessionStatus::Completed;
                        }
                        "error" | "turn_failed" => {
                            let message = p
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("Codex session error")
                                .to_string();
                            status = SessionStatus::Error { message };
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    let id = session_id?;
    let sid = SessionId::new(id.clone());
    let title = title
        .or_else(|| {
            cwd.as_deref()
                .and_then(|dir| Path::new(dir).file_name())
                .and_then(|name| name.to_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| id.clone());

    let mut transcript_events = Vec::new();
    for (is_user, text) in raw_messages {
        let ev = if is_user {
            SessionEvent::UserMessage {
                session_id: sid.clone(),
                harness: HarnessKind::Codex,
                text,
            }
        } else {
            SessionEvent::AssistantMessageCompleted {
                session_id: sid.clone(),
                harness: HarnessKind::Codex,
                text,
            }
        };
        push_dedup_transcript_event(&mut transcript_events, ev);
    }

    Some(ParsedRollout {
        summary: SessionSummary {
            id: sid,
            harness: HarnessKind::Codex,
            title,
            cwd,
            status,
            updated_at_epoch_ms,
        },
        transcript_events,
    })
}

fn extract_message_content_text(content: Option<&Value>) -> Option<String> {
    let items = content?.as_array()?;
    let mut parts = Vec::new();
    for item in items {
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed);
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ApprovalKind {
    CommandExecution,
    FileChange,
    Permissions { requested: Value },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedApprovalRequest {
    pub rpc_id: Value,
    pub kind: ApprovalKind,
    pub request: ApprovalRequest,
}

impl ParsedApprovalRequest {
    pub(crate) fn build_response_result(&self, decision: &ApprovalDecision) -> Value {
        match &self.kind {
            ApprovalKind::CommandExecution | ApprovalKind::FileChange => {
                let wire_decision = match decision {
                    ApprovalDecision::ApproveOnce => "accept",
                    ApprovalDecision::ApproveForSession => "acceptForSession",
                    ApprovalDecision::Deny { .. } => "decline",
                };
                serde_json::json!({ "decision": wire_decision })
            }
            ApprovalKind::Permissions { requested } => match decision {
                ApprovalDecision::ApproveOnce => {
                    serde_json::json!({ "permissions": requested, "scope": "turn" })
                }
                ApprovalDecision::ApproveForSession => {
                    serde_json::json!({ "permissions": requested, "scope": "session" })
                }
                ApprovalDecision::Deny { .. } => {
                    serde_json::json!({ "permissions": {}, "scope": "turn" })
                }
            },
        }
    }
}

/// Translates a Codex `app-server` JSON-RPC notification into zero or more [`SessionEvent`]s.
pub fn parse_app_server_notification(message: &Value) -> Vec<SessionEvent> {
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return Vec::new();
    };
    let params = message.get("params").unwrap_or(&Value::Null);
    let thread_id = params
        .get("threadId")
        .or_else(|| params.get("thread_id"))
        .and_then(Value::as_str);

    match method {
        "turn/started" => {
            let Some(tid) = thread_id else {
                return Vec::new();
            };
            vec![SessionEvent::StatusChanged {
                session_id: SessionId::new(tid),
                harness: HarnessKind::Codex,
                status: SessionStatus::Running,
            }]
        }
        "turn/completed" => {
            let Some(tid) = thread_id else {
                return Vec::new();
            };
            let turn = params.get("turn").unwrap_or(&Value::Null);
            let status_str = turn
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            let status = match status_str {
                "completed" => SessionStatus::Completed,
                "interrupted" => SessionStatus::Idle,
                "failed" => {
                    let message = turn
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("Codex turn failed")
                        .to_string();
                    SessionStatus::Error { message }
                }
                "inProgress" => SessionStatus::Running,
                _ => SessionStatus::Completed,
            };
            vec![SessionEvent::StatusChanged {
                session_id: SessionId::new(tid),
                harness: HarnessKind::Codex,
                status,
            }]
        }
        "thread/status/changed" => {
            let Some(tid) = thread_id else {
                return Vec::new();
            };
            let status_obj = params.get("status").unwrap_or(&Value::Null);
            let status_type = status_obj
                .get("type")
                .and_then(Value::as_str)
                .or_else(|| status_obj.as_str())
                .unwrap_or("");
            let status = match status_type {
                "active" => SessionStatus::Running,
                "idle" | "notLoaded" => SessionStatus::Idle,
                "systemError" => SessionStatus::Error {
                    message: "Codex thread system error".into(),
                },
                _ => return Vec::new(),
            };
            vec![SessionEvent::StatusChanged {
                session_id: SessionId::new(tid),
                harness: HarnessKind::Codex,
                status,
            }]
        }
        "item/agentMessage/delta" => {
            let (Some(tid), Some(delta)) = (thread_id, params.get("delta").and_then(Value::as_str))
            else {
                return Vec::new();
            };
            if delta.is_empty() {
                return Vec::new();
            }
            vec![SessionEvent::AssistantMessageDelta {
                session_id: SessionId::new(tid),
                harness: HarnessKind::Codex,
                text: delta.to_string(),
            }]
        }
        "item/started" => {
            let (Some(tid), Some(item)) = (thread_id, params.get("item")) else {
                return Vec::new();
            };
            map_item_started(SessionId::new(tid), item)
                .into_iter()
                .collect()
        }
        "item/completed" => {
            let (Some(tid), Some(item)) = (thread_id, params.get("item")) else {
                return Vec::new();
            };
            map_item_completed(SessionId::new(tid), item)
                .into_iter()
                .collect()
        }
        "error" => {
            let message = params
                .get("error")
                .and_then(|e| e.get("message").or(Some(e)))
                .and_then(Value::as_str)
                .or_else(|| params.get("message").and_then(Value::as_str))
                .unwrap_or("Codex error")
                .to_string();
            vec![SessionEvent::Error {
                session_id: thread_id.map(SessionId::new),
                harness: HarnessKind::Codex,
                message,
            }]
        }
        _ => Vec::new(),
    }
}

/// Parses a server-initiated Codex `app-server` JSON-RPC approval request.
pub(crate) fn parse_app_server_approval_request(message: &Value) -> Option<ParsedApprovalRequest> {
    let rpc_id = message.get("id")?.clone();
    let method = message.get("method").and_then(Value::as_str)?;
    let params = message.get("params")?;
    let thread_id = params.get("threadId").and_then(Value::as_str)?;

    let request_id = params
        .get("approvalId")
        .or_else(|| params.get("itemId"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| rpc_id.to_string());

    let (kind, tool_name, summary, command_or_args) = match method {
        "item/commandExecution/requestApproval" => {
            let command = params
                .get("command")
                .and_then(Value::as_str)
                .map(str::to_string);
            let reason = params
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| command.clone())
                .unwrap_or_else(|| "Approve command execution".into());
            (
                ApprovalKind::CommandExecution,
                "commandExecution".to_string(),
                reason,
                command,
            )
        }
        "item/fileChange/requestApproval" => {
            let grant_root = params
                .get("grantRoot")
                .and_then(Value::as_str)
                .map(str::to_string);
            let reason = params
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| grant_root.clone())
                .unwrap_or_else(|| "Approve file change".into());
            (
                ApprovalKind::FileChange,
                "fileChange".to_string(),
                reason,
                grant_root,
            )
        }
        "item/permissions/requestApproval" => {
            let requested = params.get("permissions").cloned().unwrap_or(Value::Null);
            let reason = params
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| "Approve additional permissions".into());
            let details = params
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::to_string);
            (
                ApprovalKind::Permissions { requested },
                "permissions".to_string(),
                reason,
                details,
            )
        }
        _ => return None,
    };

    Some(ParsedApprovalRequest {
        rpc_id,
        kind,
        request: ApprovalRequest {
            id: request_id,
            session_id: SessionId::new(thread_id),
            harness: HarnessKind::Codex,
            tool_name,
            summary,
            command_or_args,
        },
    })
}

/// Translates a single JSONL line from `codex exec --json` into [`SessionEvent`]s,
/// tracking the active `thread_id` across lines.
pub fn parse_exec_json_line(
    line: &str,
    active_session: &mut Option<SessionId>,
) -> Vec<SessionEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return Vec::new();
    };
    let Some(event_type) = val.get("type").and_then(Value::as_str) else {
        return Vec::new();
    };

    match event_type {
        "thread.started" => {
            if let Some(tid) = val.get("thread_id").and_then(Value::as_str) {
                *active_session = Some(SessionId::new(tid));
            }
            Vec::new()
        }
        "turn.started" => {
            let Some(sid) = active_session.clone() else {
                return Vec::new();
            };
            vec![SessionEvent::StatusChanged {
                session_id: sid,
                harness: HarnessKind::Codex,
                status: SessionStatus::Running,
            }]
        }
        "turn.completed" => {
            let Some(sid) = active_session.clone() else {
                return Vec::new();
            };
            vec![SessionEvent::StatusChanged {
                session_id: sid,
                harness: HarnessKind::Codex,
                status: SessionStatus::Completed,
            }]
        }
        "turn.failed" | "error" => {
            let message = val
                .get("error")
                .and_then(|e| e.get("message").or(Some(e)))
                .and_then(Value::as_str)
                .or_else(|| val.get("message").and_then(Value::as_str))
                .unwrap_or("Codex exec error")
                .to_string();
            vec![SessionEvent::Error {
                session_id: active_session.clone(),
                harness: HarnessKind::Codex,
                message,
            }]
        }
        "item.started" => {
            let (Some(sid), Some(item)) = (active_session.clone(), val.get("item")) else {
                return Vec::new();
            };
            map_item_started(sid, item).into_iter().collect()
        }
        "item.completed" => {
            let (Some(sid), Some(item)) = (active_session.clone(), val.get("item")) else {
                return Vec::new();
            };
            map_item_completed(sid, item).into_iter().collect()
        }
        _ => Vec::new(),
    }
}

fn map_item_started(session_id: SessionId, item: &Value) -> Option<SessionEvent> {
    let item_type = item.get("type").and_then(Value::as_str)?;
    let call_id = item
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("item")
        .to_string();

    match item_type {
        "userMessage" | "user_message" => {
            let text = item
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| extract_message_content_text(item.get("content")))?;
            Some(SessionEvent::UserMessage {
                session_id,
                harness: HarnessKind::Codex,
                text,
            })
        }
        "commandExecution" | "command_execution" => {
            let summary = item
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("command")
                .to_string();
            Some(SessionEvent::ToolCallStarted {
                session_id,
                harness: HarnessKind::Codex,
                call_id,
                tool_name: item_type.to_string(),
                summary,
            })
        }
        "fileChange" | "file_change" => {
            let summary = item
                .get("changes")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("path"))
                .and_then(Value::as_str)
                .unwrap_or("file change")
                .to_string();
            Some(SessionEvent::ToolCallStarted {
                session_id,
                harness: HarnessKind::Codex,
                call_id,
                tool_name: item_type.to_string(),
                summary,
            })
        }
        "mcpToolCall" | "mcp_tool_call" | "dynamicToolCall" => {
            let tool_name = item
                .get("tool")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(item_type)
                .to_string();
            let summary = item
                .get("server")
                .and_then(Value::as_str)
                .map(|s| format!("{s}:{tool_name}"))
                .unwrap_or_else(|| tool_name.clone());
            Some(SessionEvent::ToolCallStarted {
                session_id,
                harness: HarnessKind::Codex,
                call_id,
                tool_name,
                summary,
            })
        }
        _ => None,
    }
}

fn map_item_completed(session_id: SessionId, item: &Value) -> Option<SessionEvent> {
    let item_type = item.get("type").and_then(Value::as_str)?;
    let call_id = item
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("item")
        .to_string();

    match item_type {
        "agentMessage" | "agent_message" => {
            let text = item
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| extract_message_content_text(item.get("content")))
                .unwrap_or_default();
            Some(SessionEvent::AssistantMessageCompleted {
                session_id,
                harness: HarnessKind::Codex,
                text,
            })
        }
        "commandExecution" | "command_execution" => {
            let output = item
                .get("aggregatedOutput")
                .or_else(|| item.get("aggregated_output"))
                .or_else(|| item.get("output"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let exit_code = item
                .get("exitCode")
                .or_else(|| item.get("exit_code"))
                .and_then(Value::as_i64);
            let status_failed = item.get("status").and_then(Value::as_str) == Some("failed");
            let is_error = status_failed || exit_code.is_some_and(|code| code != 0);
            Some(SessionEvent::ToolCallCompleted {
                session_id,
                harness: HarnessKind::Codex,
                call_id,
                tool_name: item_type.to_string(),
                output,
                is_error,
            })
        }
        "fileChange" | "file_change" => {
            let status_str = item
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            let is_error = status_str == "failed" || status_str == "declined";
            Some(SessionEvent::ToolCallCompleted {
                session_id,
                harness: HarnessKind::Codex,
                call_id,
                tool_name: item_type.to_string(),
                output: status_str.to_string(),
                is_error,
            })
        }
        "mcpToolCall" | "mcp_tool_call" | "dynamicToolCall" => {
            let tool_name = item
                .get("tool")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(item_type)
                .to_string();
            let is_error = item.get("status").and_then(Value::as_str) == Some("failed")
                || item.get("error").is_some_and(|e| !e.is_null());
            let output = item
                .get("error")
                .and_then(|e| e.get("message").or(Some(e)))
                .and_then(Value::as_str)
                .or_else(|| item.get("result").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            Some(SessionEvent::ToolCallCompleted {
                session_id,
                harness: HarnessKind::Codex,
                call_id,
                tool_name,
                output,
                is_error,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scroll_core::{SessionId, SessionStatus};

    #[test]
    fn discovers_local_codex_sessions_from_rollout_jsonl_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let day_dir = dir.path().join("2026").join("11").join("24");
        std::fs::create_dir_all(&day_dir).expect("mkdir");

        let work_rollout =
            day_dir.join("rollout-2026-11-24T15-16-06-01a20f33-8d92-7b82-b733-6eb423280cec.jsonl");
        let work_fixture = [
            r#"{"timestamp":"2026-11-24T20:16:06.741Z","type":"session_meta","payload":{"id":"01a20f33-8d92-7b82-b733-6eb423280cec","session_id":"01a20f33-8d92-7b82-b733-6eb423280cec","timestamp":"2026-11-24T20:16:06.741Z","cwd":"/Users/dev/work/api-service","originator":"codex_cli_rs"}}"#,
            r#"{"timestamp":"2026-11-24T20:16:07.000Z","type":"event_msg","payload":{"type":"task_started","turn_id":"turn-1"}}"#,
            r#"{"timestamp":"2026-11-24T20:16:08.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Fix the flaky integration test"}]}}"#,
            r#"{"timestamp":"2026-11-24T20:16:11.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Fixed the race condition in the integration test."}]}}"#,
            r#"{"timestamp":"2026-11-24T20:16:12.500Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-1"}}"#,
        ]
        .join("\n");
        std::fs::write(&work_rollout, work_fixture).expect("write work rollout");

        let home_rollout =
            day_dir.join("rollout-2026-11-24T16-00-00-01b20f33-8d92-7b82-b733-6eb423280ced.jsonl");
        let home_fixture = [
            r#"{"timestamp":"2026-11-24T21:00:00.000Z","type":"session_meta","payload":{"id":"01b20f33-8d92-7b82-b733-6eb423280ced","cwd":"/Users/dev/personal/notes"}}"#,
            r#"{"timestamp":"2026-11-24T21:00:01.000Z","type":"event_msg","payload":{"type":"user_message","message":"Summarize today's notes"}}"#,
        ]
        .join("\n");
        std::fs::write(&home_rollout, home_fixture).expect("write home rollout");

        // Malformed and non-jsonl files should be skipped without failing discovery.
        std::fs::write(day_dir.join("rollout-corrupt.jsonl"), "{not valid json\n")
            .expect("write corrupt");
        std::fs::write(day_dir.join("notes.txt"), "ignore me").expect("write txt");

        let adapter = CodexAdapter::with_sessions_dir(dir.path().to_path_buf());
        let mut sessions = adapter
            .discover_sessions(&HarnessConfig::default())
            .expect("discover sessions");
        sessions.sort_by(|a, b| a.id.cmp(&b.id));

        assert_eq!(sessions.len(), 2);

        assert_eq!(
            sessions[0].id,
            SessionId::new("01a20f33-8d92-7b82-b733-6eb423280cec")
        );
        assert_eq!(sessions[0].harness, HarnessKind::Codex);
        assert_eq!(
            sessions[0].cwd.as_deref(),
            Some("/Users/dev/work/api-service")
        );
        assert_eq!(sessions[0].title, "Fix the flaky integration test");
        assert_eq!(sessions[0].status, SessionStatus::Completed);
        assert!(sessions[0].updated_at_epoch_ms.is_some());

        assert_eq!(
            sessions[1].id,
            SessionId::new("01b20f33-8d92-7b82-b733-6eb423280ced")
        );
        assert_eq!(sessions[1].harness, HarnessKind::Codex);
        assert_eq!(
            sessions[1].cwd.as_deref(),
            Some("/Users/dev/personal/notes")
        );
        assert_eq!(sessions[1].title, "Summarize today's notes");
        assert_eq!(sessions[1].status, SessionStatus::Idle);

        // First poll hydrates transcript messages from rollout files; second poll does not duplicate.
        let hydrated = adapter.poll_events();
        assert!(hydrated.contains(&SessionEvent::UserMessage {
            session_id: SessionId::new("01a20f33-8d92-7b82-b733-6eb423280cec"),
            harness: HarnessKind::Codex,
            text: "Fix the flaky integration test".into(),
        }));
        assert!(hydrated.contains(&SessionEvent::AssistantMessageCompleted {
            session_id: SessionId::new("01a20f33-8d92-7b82-b733-6eb423280cec"),
            harness: HarnessKind::Codex,
            text: "Fixed the race condition in the integration test.".into(),
        }));
        assert!(hydrated.contains(&SessionEvent::UserMessage {
            session_id: SessionId::new("01b20f33-8d92-7b82-b733-6eb423280ced"),
            harness: HarnessKind::Codex,
            text: "Summarize today's notes".into(),
        }));

        let _ = adapter
            .discover_sessions(&HarnessConfig::default())
            .expect("second discover");
        assert!(
            adapter.poll_events().is_empty(),
            "subsequent discovery polls must not duplicate hydrated transcript entries"
        );
    }

    #[test]
    fn maps_recorded_app_server_notifications_and_approval_requests() {
        use scroll_core::{ApprovalRequest, SessionEvent};

        let fixtures = [
            r#"{"method":"turn/started","params":{"threadId":"thr-1","turn":{"id":"turn-1","status":"inProgress"}}}"#,
            r#"{"method":"item/started","params":{"threadId":"thr-1","turnId":"turn-1","startedAtMs":1,"item":{"type":"commandExecution","id":"cmd-1","command":"cargo test"}}}"#,
            r#"{"method":"item/completed","params":{"threadId":"thr-1","turnId":"turn-1","completedAtMs":2,"item":{"type":"commandExecution","id":"cmd-1","command":"cargo test","aggregatedOutput":"ok","exitCode":0,"status":"completed"}}}"#,
            r#"{"method":"item/agentMessage/delta","params":{"threadId":"thr-1","turnId":"turn-1","itemId":"msg-1","delta":"All tests "}}"#,
            r#"{"method":"item/agentMessage/delta","params":{"threadId":"thr-1","turnId":"turn-1","itemId":"msg-1","delta":"passed."}}"#,
            r#"{"method":"item/completed","params":{"threadId":"thr-1","turnId":"turn-1","completedAtMs":3,"item":{"type":"agentMessage","id":"msg-1","text":"All tests passed."}}}"#,
            r#"{"method":"turn/completed","params":{"threadId":"thr-1","turnId":"turn-1","turn":{"id":"turn-1","status":"completed"}}}"#,
            r#"{"method":"error","params":{"threadId":"thr-1","turnId":"turn-1","willRetry":false,"error":{"message":"rate limit exceeded"}}}"#,
        ];

        let mut events = Vec::new();
        for line in fixtures {
            let val: Value = serde_json::from_str(line).expect("parse fixture");
            events.extend(parse_app_server_notification(&val));
        }

        assert_eq!(
            events,
            vec![
                SessionEvent::StatusChanged {
                    session_id: SessionId::new("thr-1"),
                    harness: HarnessKind::Codex,
                    status: SessionStatus::Running,
                },
                SessionEvent::ToolCallStarted {
                    session_id: SessionId::new("thr-1"),
                    harness: HarnessKind::Codex,
                    call_id: "cmd-1".into(),
                    tool_name: "commandExecution".into(),
                    summary: "cargo test".into(),
                },
                SessionEvent::ToolCallCompleted {
                    session_id: SessionId::new("thr-1"),
                    harness: HarnessKind::Codex,
                    call_id: "cmd-1".into(),
                    tool_name: "commandExecution".into(),
                    output: "ok".into(),
                    is_error: false,
                },
                SessionEvent::AssistantMessageDelta {
                    session_id: SessionId::new("thr-1"),
                    harness: HarnessKind::Codex,
                    text: "All tests ".into(),
                },
                SessionEvent::AssistantMessageDelta {
                    session_id: SessionId::new("thr-1"),
                    harness: HarnessKind::Codex,
                    text: "passed.".into(),
                },
                SessionEvent::AssistantMessageCompleted {
                    session_id: SessionId::new("thr-1"),
                    harness: HarnessKind::Codex,
                    text: "All tests passed.".into(),
                },
                SessionEvent::StatusChanged {
                    session_id: SessionId::new("thr-1"),
                    harness: HarnessKind::Codex,
                    status: SessionStatus::Completed,
                },
                SessionEvent::Error {
                    session_id: Some(SessionId::new("thr-1")),
                    harness: HarnessKind::Codex,
                    message: "rate limit exceeded".into(),
                },
            ]
        );

        let approval_val: Value = serde_json::from_str(
            r#"{"id":42,"method":"item/commandExecution/requestApproval","params":{"threadId":"thr-1","turnId":"turn-1","itemId":"cmd-2","approvalId":"apr-9","command":"rm -rf build","reason":"Clean build output","startedAtMs":4}}"#,
        )
        .expect("parse approval fixture");
        let parsed = parse_app_server_approval_request(&approval_val).expect("approval");
        assert_eq!(
            parsed.request,
            ApprovalRequest {
                id: "apr-9".into(),
                session_id: SessionId::new("thr-1"),
                harness: HarnessKind::Codex,
                tool_name: "commandExecution".into(),
                summary: "Clean build output".into(),
                command_or_args: Some("rm -rf build".into()),
            }
        );
    }

    #[test]
    fn maps_recorded_exec_json_jsonl_events() {
        use scroll_core::SessionEvent;

        let lines = [
            r#"{"type":"thread.started","thread_id":"exec-thr-1"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"item.started","item":{"id":"item-1","type":"command_execution","command":"git status"}}"#,
            r#"{"type":"item.completed","item":{"id":"item-1","type":"command_execution","command":"git status","aggregated_output":"clean","exit_code":0,"status":"completed"}}"#,
            r#"{"type":"item.completed","item":{"id":"item-2","type":"agent_message","text":"Working tree is clean."}}"#,
            r#"{"type":"turn.completed","usage":{"input_tokens":10,"output_tokens":5}}"#,
        ];

        let mut active_session = None;
        let mut events = Vec::new();
        for line in lines {
            events.extend(parse_exec_json_line(line, &mut active_session));
        }

        assert_eq!(active_session, Some(SessionId::new("exec-thr-1")));
        assert_eq!(
            events,
            vec![
                SessionEvent::StatusChanged {
                    session_id: SessionId::new("exec-thr-1"),
                    harness: HarnessKind::Codex,
                    status: SessionStatus::Running,
                },
                SessionEvent::ToolCallStarted {
                    session_id: SessionId::new("exec-thr-1"),
                    harness: HarnessKind::Codex,
                    call_id: "item-1".into(),
                    tool_name: "command_execution".into(),
                    summary: "git status".into(),
                },
                SessionEvent::ToolCallCompleted {
                    session_id: SessionId::new("exec-thr-1"),
                    harness: HarnessKind::Codex,
                    call_id: "item-1".into(),
                    tool_name: "command_execution".into(),
                    output: "clean".into(),
                    is_error: false,
                },
                SessionEvent::AssistantMessageCompleted {
                    session_id: SessionId::new("exec-thr-1"),
                    harness: HarnessKind::Codex,
                    text: "Working tree is clean.".into(),
                },
                SessionEvent::StatusChanged {
                    session_id: SessionId::new("exec-thr-1"),
                    harness: HarnessKind::Codex,
                    status: SessionStatus::Completed,
                },
            ]
        );
    }

    #[cfg(unix)]
    fn write_mock_codex_app_server(dir: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        let script_path = dir.join("mock-codex");
        let args_log = dir.join("args.json");
        let requests_log = dir.join("requests.jsonl");
        let pid_file = dir.join("pid.txt");

        let script = format!(
            r#"#!/usr/bin/env python3
import json, os, sys

with open({args_log:?}, "w") as f:
    json.dump(sys.argv[1:], f)
with open({pid_file:?}, "w") as f:
    f.write(str(os.getpid()))

req_log = open({requests_log:?}, "a", buffering=1)

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

turn_counter = 0

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    req_log.write(json.dumps(msg) + "\n")
    method = msg.get("method")
    msg_id = msg.get("id")
    params = msg.get("params", {{}})

    if method == "initialize":
        send({{"id": msg_id, "result": {{"userAgent": "codex-mock/0.172.0"}}}})
    elif method == "initialized":
        continue
    elif method == "thread/start":
        cwd = params.get("cwd", "/tmp")
        send({{"id": msg_id, "result": {{"thread": {{"id": "thr-live-1"}}, "cwd": cwd}}}})
    elif method == "thread/resume":
        tid = params["threadId"]
        send({{"id": msg_id, "result": {{"thread": {{"id": tid}}}}}})
    elif method == "turn/start":
        turn_counter += 1
        tid = params["threadId"]
        turn_id = f"turn-{{turn_counter}}"
        prompt_text = ""
        for item in params.get("input", []):
            if item.get("type") == "text":
                prompt_text += item.get("text", "")
        send({{"id": msg_id, "result": {{"turn": {{"id": turn_id, "status": "inProgress"}}}}}})
        send({{"method": "turn/started", "params": {{"threadId": tid, "turn": {{"id": turn_id, "status": "inProgress"}}}}}})
        if prompt_text == "needs-approval":
            send({{
                "id": 900 + turn_counter,
                "method": "item/commandExecution/requestApproval",
                "params": {{
                    "threadId": tid,
                    "turnId": turn_id,
                    "itemId": "cmd-apr-1",
                    "approvalId": "apr-1",
                    "command": "cargo clippy",
                    "reason": "Run linter",
                    "startedAtMs": 100
                }}
            }})
        elif prompt_text == "long-turn":
            pass
        else:
            send({{"method": "item/agentMessage/delta", "params": {{"threadId": tid, "turnId": turn_id, "itemId": f"msg-{{turn_counter}}", "delta": f"Echo: {{prompt_text}}"}}}})
            send({{"method": "item/completed", "params": {{"threadId": tid, "turnId": turn_id, "completedAtMs": 101, "item": {{"type": "agentMessage", "id": f"msg-{{turn_counter}}", "text": f"Echo: {{prompt_text}}"}}}}}})
            send({{"method": "turn/completed", "params": {{"threadId": tid, "turnId": turn_id, "turn": {{"id": turn_id, "status": "completed"}}}}}})
    elif method == "turn/interrupt":
        tid = params["threadId"]
        turn_id = params["turnId"]
        send({{"id": msg_id, "result": {{}}}})
        send({{"method": "turn/completed", "params": {{"threadId": tid, "turnId": turn_id, "turn": {{"id": turn_id, "status": "interrupted"}}}}}})
    elif method is None and "result" in msg:
        # Client reply to server-initiated approval request.
        send({{"method": "turn/completed", "params": {{"threadId": "thr-live-1", "turnId": f"turn-{{turn_counter}}", "turn": {{"id": f"turn-{{turn_counter}}", "status": "completed"}}}}}})
"#,
            args_log = args_log.to_string_lossy(),
            pid_file = pid_file.to_string_lossy(),
            requests_log = requests_log.to_string_lossy(),
        );

        std::fs::write(&script_path, script).expect("write mock codex");
        let mut perms = std::fs::metadata(&script_path)
            .expect("metadata")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).expect("chmod");
        (script_path, args_log, requests_log, pid_file)
    }

    #[cfg(unix)]
    fn wait_for_events(
        adapter: &CodexAdapter,
        predicate: impl Fn(&[SessionEvent]) -> bool,
    ) -> Vec<SessionEvent> {
        let mut collected = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            collected.extend(adapter.poll_events());
            if predicate(&collected) {
                return collected;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        collected
    }

    #[cfg(unix)]
    #[test]
    fn start_and_resume_session_uses_safe_launch_args_and_streams_events() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mock_bin, args_log, requests_log, _pid_file) = write_mock_codex_app_server(dir.path());
        let config = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };

        let adapter = CodexAdapter::with_sessions_dir(dir.path().join("sessions"));
        let started = adapter
            .start_session(&config, "/Users/dev/work/app", "hello codex")
            .expect("start session");
        assert_eq!(started.id, SessionId::new("thr-live-1"));
        assert_eq!(started.harness, HarnessKind::Codex);
        assert_eq!(started.cwd.as_deref(), Some("/Users/dev/work/app"));
        assert_eq!(started.status, SessionStatus::Running);

        let events = wait_for_events(&adapter, |ev| {
            ev.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::StatusChanged {
                        status: SessionStatus::Completed,
                        ..
                    }
                )
            })
        });
        assert!(events.contains(&SessionEvent::AssistantMessageDelta {
            session_id: SessionId::new("thr-live-1"),
            harness: HarnessKind::Codex,
            text: "Echo: hello codex".into(),
        }));
        assert!(events.contains(&SessionEvent::AssistantMessageCompleted {
            session_id: SessionId::new("thr-live-1"),
            harness: HarnessKind::Codex,
            text: "Echo: hello codex".into(),
        }));

        // Verify safe launch args: `app-server --listen stdio://` and never bypass flags.
        let argv: Vec<String> =
            serde_json::from_str(&std::fs::read_to_string(&args_log).expect("read args"))
                .expect("parse args");
        assert_eq!(argv, vec!["app-server", "--listen", "stdio://"]);
        assert!(!argv.iter().any(|a| a.contains("dangerously-bypass")));

        // Sending a follow-up prompt to a previously unloaded session sends `thread/resume` + `turn/start`.
        let resumed_id = SessionId::new("thr-existing-99");
        adapter
            .send_prompt(&config, &resumed_id, "follow up")
            .expect("send prompt");
        let resume_events = wait_for_events(&adapter, |ev| {
            ev.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::AssistantMessageCompleted { session_id, text, .. }
                        if session_id == &resumed_id && text == "Echo: follow up"
                )
            })
        });
        assert!(resume_events.iter().any(|e| {
            matches!(
                e,
                SessionEvent::AssistantMessageCompleted { session_id, text, .. }
                    if session_id == &resumed_id && text == "Echo: follow up"
            )
        }));

        let raw_reqs = std::fs::read_to_string(&requests_log).expect("read requests");
        assert!(raw_reqs.contains(r#""method": "initialize""#));
        assert!(raw_reqs.contains(r#""method": "initialized""#));
        assert!(raw_reqs.contains(r#""method": "thread/start""#));
        assert!(raw_reqs.contains(r#""method": "thread/resume""#));
        assert!(!raw_reqs.contains("danger-full-access"));
        assert!(!raw_reqs.contains(r#""approvalPolicy": "never""#));
    }

    #[cfg(unix)]
    #[test]
    fn interactive_approval_round_trips_over_app_server_json_rpc() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mock_bin, _args_log, requests_log, _pid_file) =
            write_mock_codex_app_server(dir.path());
        let config = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };

        let adapter = CodexAdapter::with_sessions_dir(dir.path().join("sessions"));
        assert!(adapter.supports_interactive_approvals());

        let started = adapter
            .start_session(&config, "/Users/dev/work/app", "needs-approval")
            .expect("start session");

        let events = wait_for_events(&adapter, |ev| {
            ev.iter()
                .any(|e| matches!(e, SessionEvent::ApprovalRequested(_)))
        });
        let req = events
            .iter()
            .find_map(|e| match e {
                SessionEvent::ApprovalRequested(r) => Some(r),
                _ => None,
            })
            .expect("approval request event");
        assert_eq!(req.id, "apr-1");
        assert_eq!(req.session_id, started.id);
        assert_eq!(req.tool_name, "commandExecution");
        assert_eq!(req.command_or_args.as_deref(), Some("cargo clippy"));

        adapter
            .respond_approval(&config, &started.id, &req.id, ApprovalDecision::ApproveOnce)
            .expect("respond approval");

        let resolved_events = wait_for_events(&adapter, |ev| {
            ev.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::StatusChanged {
                        status: SessionStatus::Completed,
                        ..
                    }
                )
            })
        });
        assert!(resolved_events.contains(&SessionEvent::ApprovalResolved {
            session_id: started.id.clone(),
            harness: HarnessKind::Codex,
            request_id: "apr-1".into(),
            decision: ApprovalDecision::ApproveOnce,
        }));

        let raw_reqs = std::fs::read_to_string(&requests_log).expect("read requests");
        assert!(raw_reqs.contains(r#""id": 901"#));
        assert!(raw_reqs.contains(r#""decision": "accept""#));
    }

    #[cfg(unix)]
    #[test]
    fn cancel_turn_interrupts_active_turn_and_drop_reaps_child_process() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mock_bin, _args_log, requests_log, pid_file) = write_mock_codex_app_server(dir.path());
        let config = HarnessConfig {
            enabled: true,
            binary_override: Some(mock_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };

        let adapter = CodexAdapter::with_sessions_dir(dir.path().join("sessions"));
        let started = adapter
            .start_session(&config, "/Users/dev/work/app", "long-turn")
            .expect("start session");

        let _ = wait_for_events(&adapter, |ev| {
            ev.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::StatusChanged {
                        status: SessionStatus::Running,
                        ..
                    }
                )
            })
        });

        adapter
            .cancel_turn(&config, &started.id)
            .expect("cancel turn");

        let cancel_events = wait_for_events(&adapter, |ev| {
            ev.iter().any(|e| {
                matches!(
                    e,
                    SessionEvent::StatusChanged {
                        status: SessionStatus::Idle,
                        ..
                    }
                )
            })
        });
        assert!(cancel_events.iter().any(|e| {
            matches!(
                e,
                SessionEvent::StatusChanged {
                    session_id,
                    status: SessionStatus::Idle,
                    ..
                } if session_id == &started.id
            )
        }));

        let raw_reqs = std::fs::read_to_string(&requests_log).expect("read requests");
        assert!(raw_reqs.contains(r#""method": "turn/interrupt""#));
        assert!(raw_reqs.contains(r#""turnId": "turn-1""#));

        let pid_str = std::fs::read_to_string(&pid_file)
            .expect("read pid")
            .trim()
            .to_string();
        assert!(!pid_str.is_empty());

        // Dropping the adapter must terminate and reap the background app-server process.
        drop(adapter);

        let still_running = Command::new("kill")
            .args(["-0", &pid_str])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(
            !still_running,
            "codex app-server child process {pid_str} leaked after adapter drop"
        );
    }
}
