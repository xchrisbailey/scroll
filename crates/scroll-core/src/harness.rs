use std::collections::BTreeMap;

use crate::SpaceId;

/// External agentic tool connected to Scroll that executes Sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HarnessKind {
    ClaudeCode,
    Antigravity,
    Codex,
    OpenCode,
}

impl HarnessKind {
    pub const ALL: [Self; 4] = [
        Self::ClaudeCode,
        Self::Antigravity,
        Self::Codex,
        Self::OpenCode,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Antigravity => "antigravity",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "claude-code" | "claude_code" => Some(Self::ClaudeCode),
            "antigravity" => Some(Self::Antigravity),
            "codex" => Some(Self::Codex),
            "opencode" => Some(Self::OpenCode),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Antigravity => "Antigravity",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
        }
    }

    pub fn default_binaries(self) -> &'static [&'static str] {
        match self {
            Self::ClaudeCode => &["claude"],
            Self::Antigravity => &["agy", "antigravity"],
            Self::Codex => &["codex"],
            Self::OpenCode => &["opencode"],
        }
    }
}

/// Result of checking whether a Harness is locally installed or reachable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessAvailability {
    Available {
        binary_path: String,
        version: Option<String>,
        endpoint: Option<String>,
    },
    Unavailable {
        reason: String,
    },
}

impl HarnessAvailability {
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available { .. })
    }

    pub fn version(&self) -> Option<&str> {
        match self {
            Self::Available { version, .. } => version.as_deref(),
            Self::Unavailable { .. } => None,
        }
    }

    pub fn status_label(&self) -> String {
        match self {
            Self::Available {
                version: Some(ver), ..
            } => format!("Available · {ver}"),
            Self::Available {
                endpoint: Some(ep), ..
            } => format!("Available · {ep}"),
            Self::Available { .. } => "Available".into(),
            Self::Unavailable { reason } => format!("Unavailable · {reason}"),
        }
    }
}

/// Per-Harness persisted configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HarnessConfig {
    pub enabled: bool,
    pub binary_override: Option<String>,
    pub endpoint_override: Option<String>,
}

/// Maps Sessions whose working directory starts with `directory_prefix` to `space_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingRule {
    pub space_id: SpaceId,
    pub directory_prefix: String,
}

/// Unique identifier for a Session owned by a Harness.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(pub String);

impl SessionId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Scroll's persisted configuration (stored as TOML outside `scroll-core`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScrollConfig {
    pub harnesses: BTreeMap<HarnessKind, HarnessConfig>,
    pub routing_rules: Vec<RoutingRule>,
    pub session_space_overrides: BTreeMap<SessionId, SpaceId>,
}

impl ScrollConfig {
    /// Seeds a default config from locally detected Harnesses: detected Harnesses
    /// start enabled, unavailable ones start disabled.
    pub fn default_from_detection(detected: &BTreeMap<HarnessKind, HarnessAvailability>) -> Self {
        let mut harnesses = BTreeMap::new();
        for kind in HarnessKind::ALL {
            let enabled = detected
                .get(&kind)
                .is_some_and(HarnessAvailability::is_available);
            harnesses.insert(
                kind,
                HarnessConfig {
                    enabled,
                    binary_override: None,
                    endpoint_override: None,
                },
            );
        }
        Self {
            harnesses,
            routing_rules: Vec::new(),
            session_space_overrides: BTreeMap::new(),
        }
    }

    pub fn harness_config(&self, kind: HarnessKind) -> HarnessConfig {
        self.harnesses.get(&kind).cloned().unwrap_or_default()
    }

    pub fn set_harness_enabled(&mut self, kind: HarnessKind, enabled: bool) -> bool {
        let entry = self.harnesses.entry(kind).or_default();
        if entry.enabled == enabled {
            return false;
        }
        entry.enabled = enabled;
        true
    }

    pub fn set_binary_override(&mut self, kind: HarnessKind, path: Option<String>) -> bool {
        let normalized = normalize_optional_field(path);
        let entry = self.harnesses.entry(kind).or_default();
        if entry.binary_override == normalized {
            return false;
        }
        entry.binary_override = normalized;
        true
    }

    pub fn set_endpoint_override(&mut self, kind: HarnessKind, endpoint: Option<String>) -> bool {
        let normalized = normalize_optional_field(endpoint);
        let entry = self.harnesses.entry(kind).or_default();
        if entry.endpoint_override == normalized {
            return false;
        }
        entry.endpoint_override = normalized;
        true
    }

    pub fn routing_prefixes_for_space(&self, space_id: &SpaceId) -> Vec<&str> {
        self.routing_rules
            .iter()
            .filter(|rule| &rule.space_id == space_id)
            .map(|rule| rule.directory_prefix.as_str())
            .collect()
    }

    pub fn set_space_routing_prefixes(&mut self, space_id: &SpaceId, prefixes: Vec<String>) {
        self.routing_rules.retain(|rule| &rule.space_id != space_id);
        for prefix in prefixes {
            let trimmed = prefix.trim();
            if !trimmed.is_empty() {
                self.routing_rules.push(RoutingRule {
                    space_id: space_id.clone(),
                    directory_prefix: trimmed.to_string(),
                });
            }
        }
    }

    /// Routes a working directory to a Space using longest path-boundary prefix match,
    /// falling back to `home`.
    pub fn route_directory(&self, cwd: &str) -> SpaceId {
        let normalized_cwd = normalize_dir_path(cwd);
        let mut best_match: Option<(usize, &SpaceId)> = None;

        for rule in &self.routing_rules {
            let prefix = normalize_dir_path(&rule.directory_prefix);
            if prefix.is_empty() {
                continue;
            }
            if path_matches_prefix(normalized_cwd, prefix) {
                let len = prefix.len();
                if best_match.is_none_or(|(best_len, _)| len > best_len) {
                    best_match = Some((len, &rule.space_id));
                }
            }
        }

        best_match
            .map(|(_, space_id)| space_id.clone())
            .unwrap_or_else(|| SpaceId::new("home"))
    }

    /// Routes a Session to a Space: manual override takes precedence over directory rules,
    /// falling back to `home`.
    pub fn route_session(&self, session_id: &SessionId, cwd: Option<&str>) -> SpaceId {
        if let Some(space_id) = self.session_space_overrides.get(session_id) {
            return space_id.clone();
        }
        match cwd {
            Some(dir) => self.route_directory(dir),
            None => SpaceId::new("home"),
        }
    }

    pub fn set_session_space_override(&mut self, session_id: SessionId, space_id: SpaceId) {
        self.session_space_overrides.insert(session_id, space_id);
    }

    pub fn clear_session_space_override(&mut self, session_id: &SessionId) -> bool {
        self.session_space_overrides.remove(session_id).is_some()
    }
}

fn normalize_optional_field(value: Option<String>) -> Option<String> {
    value.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn normalize_dir_path(path: &str) -> &str {
    let trimmed = path.trim();
    if trimmed == "/" {
        return "/";
    }
    trimmed.trim_end_matches('/')
}

fn path_matches_prefix(path: &str, prefix: &str) -> bool {
    if prefix == "/" {
        return path.starts_with('/');
    }
    if path == prefix {
        return true;
    }
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Live lifecycle status of a Session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionStatus {
    Idle,
    Running,
    WaitingForApproval,
    WaitingForInput,
    Completed,
    Error { message: String },
}

impl SessionStatus {
    pub fn needs_attention(&self) -> bool {
        matches!(
            self,
            Self::WaitingForApproval | Self::WaitingForInput | Self::Error { .. }
        )
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Running => "Running",
            Self::WaitingForApproval => "Approval needed",
            Self::WaitingForInput => "Input needed",
            Self::Completed => "Completed",
            Self::Error { .. } => "Error",
        }
    }
}

/// Summary metadata for a Session owned by a Harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: SessionId,
    pub harness: HarnessKind,
    pub title: String,
    pub cwd: Option<String>,
    pub status: SessionStatus,
    pub updated_at_epoch_ms: Option<u64>,
}

/// Single structured item in a Session's transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptEntry {
    UserMessage {
        text: String,
    },
    AssistantMessage {
        text: String,
        streaming: bool,
    },
    ToolCall {
        call_id: String,
        tool_name: String,
        summary: String,
        output: Option<String>,
        is_error: bool,
        completed: bool,
    },
    Approval {
        request: ApprovalRequest,
        decision: Option<ApprovalDecision>,
    },
    Error {
        message: String,
    },
}

/// Live Session state tracked by Scroll and routed to a Space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub summary: SessionSummary,
    pub space_id: SpaceId,
    pub transcript: Vec<TranscriptEntry>,
    pub pending_approvals: Vec<ApprovalRequest>,
    pub last_error: Option<String>,
}

impl Session {
    pub fn from_summary(summary: SessionSummary, space_id: SpaceId) -> Self {
        let last_error = match &summary.status {
            SessionStatus::Error { message } => Some(message.clone()),
            _ => None,
        };
        Self {
            summary,
            space_id,
            transcript: Vec::new(),
            pending_approvals: Vec::new(),
            last_error,
        }
    }
}

/// Aggregate status counts for Sessions belonging to a Space.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionCounts {
    pub total: usize,
    pub running: usize,
    pub idle: usize,
    pub attention: usize,
    pub error: usize,
}

/// Pending tool permission request emitted by a Harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub id: String,
    pub session_id: SessionId,
    pub harness: HarnessKind,
    pub tool_name: String,
    pub summary: String,
    pub command_or_args: Option<String>,
}

/// User decision in response to an [`ApprovalRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    ApproveOnce,
    ApproveForSession,
    Deny { reason: Option<String> },
}

/// Structured event streamed from a Harness adapter into Scroll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    SessionDiscovered(SessionSummary),
    StatusChanged {
        session_id: SessionId,
        harness: HarnessKind,
        status: SessionStatus,
    },
    UserMessage {
        session_id: SessionId,
        harness: HarnessKind,
        text: String,
    },
    AssistantMessageDelta {
        session_id: SessionId,
        harness: HarnessKind,
        text: String,
    },
    AssistantMessageCompleted {
        session_id: SessionId,
        harness: HarnessKind,
        text: String,
    },
    ToolCallStarted {
        session_id: SessionId,
        harness: HarnessKind,
        call_id: String,
        tool_name: String,
        summary: String,
    },
    ToolCallCompleted {
        session_id: SessionId,
        harness: HarnessKind,
        call_id: String,
        tool_name: String,
        output: String,
        is_error: bool,
    },
    ApprovalRequested(ApprovalRequest),
    ApprovalResolved {
        session_id: SessionId,
        harness: HarnessKind,
        request_id: String,
        decision: ApprovalDecision,
    },
    Error {
        session_id: Option<SessionId>,
        harness: HarnessKind,
        message: String,
    },
}

/// Control command sent from Scroll to a Harness adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessCommand {
    StartSession {
        harness: HarnessKind,
        cwd: String,
        prompt: String,
    },
    SendPrompt {
        harness: HarnessKind,
        session_id: SessionId,
        prompt: String,
    },
    CancelTurn {
        harness: HarnessKind,
        session_id: SessionId,
    },
    RespondApproval {
        harness: HarnessKind,
        session_id: SessionId,
        request_id: String,
        decision: ApprovalDecision,
    },
}
