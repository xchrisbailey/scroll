#![forbid(unsafe_code)]

//! Domain model and state transitions for Scroll.
//!
//! Vocabulary follows `GLOSSARY.md`:
//! - **Space**: top-level isolated context (e.g. Home, Work) owning a single **Board**.
//! - **Board**: dashboard surface holding **Widgets** and **Panes**.
//! - **Widget**: compact, glanceable card.
//! - **Pane**: rich, interactive surface.
//! - **Harness**: external agentic tool connected to Scroll.
//! - **Session**: single conversation or task run inside a **Harness**.

use std::collections::BTreeMap;

mod harness;

pub use harness::{
    ApprovalDecision, ApprovalRequest, HarnessAvailability, HarnessCommand, HarnessConfig,
    HarnessKind, RoutingRule, ScrollConfig, Session, SessionCounts, SessionEvent, SessionId,
    SessionStatus, SessionSummary, TranscriptEntry,
};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SpaceId(pub String);

impl SpaceId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WidgetId(pub String);

impl WidgetId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PaneId(pub String);

impl PaneId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceAccent {
    Amber,
    Indigo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Widget {
    pub id: WidgetId,
    pub title: String,
    pub value: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pane {
    pub id: PaneId,
    pub title: String,
    pub subtitle: String,
    pub placeholder: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Board {
    pub widgets: Vec<Widget>,
    pub panes: Vec<Pane>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Space {
    pub id: SpaceId,
    pub name: String,
    pub badge: String,
    pub accent: SpaceAccent,
    pub board: Board,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveSurface {
    Board,
    Connections,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppState {
    spaces: Vec<Space>,
    active_space: usize,
    active_surface: ActiveSurface,
    config: ScrollConfig,
    harness_availability: BTreeMap<HarnessKind, HarnessAvailability>,
    sessions: BTreeMap<SessionId, Session>,
    selected_sessions: BTreeMap<SpaceId, SessionId>,
    harness_errors: BTreeMap<HarnessKind, String>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::new(default_spaces())
    }
}

impl AppState {
    pub fn new(spaces: Vec<Space>) -> Self {
        assert!(!spaces.is_empty(), "Scroll requires at least one Space");
        Self {
            spaces,
            active_space: 0,
            active_surface: ActiveSurface::Board,
            config: ScrollConfig::default(),
            harness_availability: BTreeMap::new(),
            sessions: BTreeMap::new(),
            selected_sessions: BTreeMap::new(),
            harness_errors: BTreeMap::new(),
        }
    }

    pub fn spaces(&self) -> &[Space] {
        &self.spaces
    }

    pub fn active_index(&self) -> usize {
        self.active_space
    }

    pub fn active_space(&self) -> &Space {
        &self.spaces[self.active_space]
    }

    pub fn active_surface(&self) -> ActiveSurface {
        self.active_surface
    }

    pub fn is_connections_open(&self) -> bool {
        self.active_surface == ActiveSurface::Connections
    }

    /// Opens the global Connections surface. Returns `true` if the active surface changed.
    pub fn open_connections(&mut self) -> bool {
        if self.active_surface == ActiveSurface::Connections {
            return false;
        }
        self.active_surface = ActiveSurface::Connections;
        true
    }

    pub fn config(&self) -> &ScrollConfig {
        &self.config
    }

    pub fn config_mut(&mut self) -> &mut ScrollConfig {
        &mut self.config
    }

    pub fn set_config(&mut self, config: ScrollConfig) {
        self.config = config;
        self.recompute_session_routing();
    }

    pub fn recompute_session_routing(&mut self) {
        for session in self.sessions.values_mut() {
            session.space_id = self
                .config
                .route_session(&session.summary.id, session.summary.cwd.as_deref());
        }
        let sessions = &self.sessions;
        let config = &self.config;
        self.selected_sessions.retain(|space_id, session_id| {
            sessions.get(session_id).is_some_and(|s| {
                &s.space_id == space_id && config.harness_config(s.summary.harness).enabled
            })
        });
    }

    pub fn selected_session_for_space(&self, space_id: &SpaceId) -> Option<&Session> {
        let session_id = self.selected_sessions.get(space_id)?;
        let session = self.sessions.get(session_id)?;
        if &session.space_id == space_id
            && self.config.harness_config(session.summary.harness).enabled
        {
            Some(session)
        } else {
            None
        }
    }

    /// Selects a Session to mount/focus in its Space's Session Pane, switching
    /// to that Space's Board if needed.
    pub fn select_session(&mut self, session_id: &SessionId) -> bool {
        let Some(session) = self.sessions.get(session_id) else {
            return false;
        };
        if !self.config.harness_config(session.summary.harness).enabled {
            return false;
        }
        let space_id = session.space_id.clone();
        let prev_selected = self
            .selected_sessions
            .insert(space_id.clone(), session_id.clone());
        let space_switched = self.select_space_by_id(&space_id);
        prev_selected.as_ref() != Some(session_id) || space_switched
    }

    pub fn clear_selected_session(&mut self, space_id: &SpaceId) -> bool {
        self.selected_sessions.remove(space_id).is_some()
    }

    /// Manually overrides a Session's Space routing, relocating it to `target_space`.
    /// Unknown target Spaces are ignored. Returns `true` if the override or routing changed.
    pub fn move_session_to_space(&mut self, session_id: &SessionId, target_space: SpaceId) -> bool {
        if !self.spaces.iter().any(|sp| sp.id == target_space) {
            return false;
        }
        let prev_override = self.config.session_space_overrides.get(session_id).cloned();
        let prev_space = self.sessions.get(session_id).map(|s| s.space_id.clone());
        if prev_override.as_ref() == Some(&target_space)
            && prev_space.as_ref() == Some(&target_space)
        {
            return false;
        }
        self.config
            .set_session_space_override(session_id.clone(), target_space.clone());
        if let Some(session) = self.sessions.get_mut(session_id) {
            let old_space = std::mem::replace(&mut session.space_id, target_space);
            if self.selected_sessions.get(&old_space) == Some(session_id) {
                self.selected_sessions.remove(&old_space);
            }
        }
        true
    }

    pub fn session(&self, session_id: &SessionId) -> Option<&Session> {
        self.sessions.get(session_id)
    }

    pub fn harness_error(&self, kind: HarnessKind) -> Option<&str> {
        self.harness_errors.get(&kind).map(String::as_str)
    }

    fn ensure_session_mut(&mut self, session_id: &SessionId, harness: HarnessKind) -> &mut Session {
        if !self.sessions.contains_key(session_id) {
            let space_id = self.config.route_session(session_id, None);
            let summary = SessionSummary {
                id: session_id.clone(),
                harness,
                title: session_id.as_str().to_string(),
                cwd: None,
                status: SessionStatus::Running,
                updated_at_epoch_ms: None,
            };
            self.sessions
                .insert(session_id.clone(), Session::from_summary(summary, space_id));
        }
        self.sessions
            .get_mut(session_id)
            .expect("session inserted above")
    }

    fn finish_streaming_assistant(session: &mut Session) {
        if let Some(TranscriptEntry::AssistantMessage { streaming, .. }) =
            session.transcript.last_mut()
        {
            *streaming = false;
        }
    }

    pub fn apply_session_event(&mut self, event: SessionEvent) -> bool {
        match event {
            SessionEvent::SessionDiscovered(mut summary) => {
                let space_id = self
                    .config
                    .route_session(&summary.id, summary.cwd.as_deref());
                match self.sessions.get_mut(&summary.id) {
                    Some(existing) => {
                        summary.status = merge_discovered_status(existing, summary.status);
                        let changed = existing.summary != summary || existing.space_id != space_id;
                        if let SessionStatus::Error { message } = &summary.status {
                            existing.last_error = Some(message.clone());
                        }
                        existing.summary = summary;
                        existing.space_id = space_id;
                        changed
                    }
                    None => {
                        let id = summary.id.clone();
                        self.sessions
                            .insert(id, Session::from_summary(summary, space_id));
                        true
                    }
                }
            }
            SessionEvent::StatusChanged {
                session_id,
                harness,
                status,
            } => {
                let session = self.ensure_session_mut(&session_id, harness);
                if session.summary.status == status {
                    return false;
                }
                if !matches!(status, SessionStatus::Running) {
                    Self::finish_streaming_assistant(session);
                }
                if let SessionStatus::Error { message } = &status {
                    session.last_error = Some(message.clone());
                }
                session.summary.status = status;
                true
            }
            SessionEvent::UserMessage {
                session_id,
                harness,
                text,
            } => {
                let session = self.ensure_session_mut(&session_id, harness);
                Self::finish_streaming_assistant(session);
                session
                    .transcript
                    .push(TranscriptEntry::UserMessage { text });
                true
            }
            SessionEvent::AssistantMessageDelta {
                session_id,
                harness,
                text,
            } => {
                let session = self.ensure_session_mut(&session_id, harness);
                if let Some(TranscriptEntry::AssistantMessage {
                    text: existing,
                    streaming: true,
                }) = session.transcript.last_mut()
                {
                    existing.push_str(&text);
                } else {
                    session.transcript.push(TranscriptEntry::AssistantMessage {
                        text,
                        streaming: true,
                    });
                }
                true
            }
            SessionEvent::AssistantMessageCompleted {
                session_id,
                harness,
                text,
            } => {
                let session = self.ensure_session_mut(&session_id, harness);
                if let Some(TranscriptEntry::AssistantMessage {
                    text: existing,
                    streaming,
                }) = session.transcript.last_mut()
                    && *streaming
                {
                    if !text.is_empty() {
                        *existing = text;
                    }
                    *streaming = false;
                } else {
                    session.transcript.push(TranscriptEntry::AssistantMessage {
                        text,
                        streaming: false,
                    });
                }
                true
            }
            SessionEvent::ToolCallStarted {
                session_id,
                harness,
                call_id,
                tool_name,
                summary,
            } => {
                let session = self.ensure_session_mut(&session_id, harness);
                Self::finish_streaming_assistant(session);
                session.transcript.push(TranscriptEntry::ToolCall {
                    call_id,
                    tool_name,
                    summary,
                    output: None,
                    is_error: false,
                    completed: false,
                });
                true
            }
            SessionEvent::ToolCallCompleted {
                session_id,
                harness,
                call_id,
                tool_name,
                output,
                is_error,
            } => {
                let session = self.ensure_session_mut(&session_id, harness);
                if let Some(TranscriptEntry::ToolCall {
                    output: existing_output,
                    is_error: existing_err,
                    completed,
                    ..
                }) = session.transcript.iter_mut().rev().find(|entry| {
                    matches!(
                        entry,
                        TranscriptEntry::ToolCall { call_id: id, .. } if id == &call_id
                    )
                }) {
                    *existing_output = Some(output);
                    *existing_err = is_error;
                    *completed = true;
                } else {
                    session.transcript.push(TranscriptEntry::ToolCall {
                        call_id,
                        tool_name,
                        summary: String::new(),
                        output: Some(output),
                        is_error,
                        completed: true,
                    });
                }
                true
            }
            SessionEvent::ApprovalRequested(request) => {
                let session = self.ensure_session_mut(&request.session_id, request.harness);
                Self::finish_streaming_assistant(session);
                session.summary.status = SessionStatus::WaitingForApproval;
                if !session
                    .pending_approvals
                    .iter()
                    .any(|existing| existing.id == request.id)
                {
                    session.pending_approvals.push(request.clone());
                }
                session.transcript.push(TranscriptEntry::Approval {
                    request,
                    decision: None,
                });
                true
            }
            SessionEvent::ApprovalResolved {
                session_id,
                harness,
                request_id,
                decision,
            } => {
                let session = self.ensure_session_mut(&session_id, harness);
                session.pending_approvals.retain(|r| r.id != request_id);
                if let Some(TranscriptEntry::Approval {
                    decision: existing_decision,
                    ..
                }) = session.transcript.iter_mut().rev().find(|entry| {
                    matches!(
                        entry,
                        TranscriptEntry::Approval { request, .. } if request.id == request_id
                    )
                }) {
                    *existing_decision = Some(decision);
                }
                if session.pending_approvals.is_empty()
                    && session.summary.status == SessionStatus::WaitingForApproval
                {
                    session.summary.status = SessionStatus::Running;
                }
                true
            }
            SessionEvent::Error {
                session_id,
                harness,
                message,
            } => {
                if let Some(sid) = session_id {
                    let session = self.ensure_session_mut(&sid, harness);
                    Self::finish_streaming_assistant(session);
                    session.summary.status = SessionStatus::Error {
                        message: message.clone(),
                    };
                    session.last_error = Some(message.clone());
                    session.transcript.push(TranscriptEntry::Error { message });
                } else {
                    self.harness_errors.insert(harness, message);
                }
                true
            }
        }
    }

    /// Returns enabled-Harness Sessions routed to `space_id`, sorted with
    /// attention-needed Sessions first, then Running, then most recently updated.
    pub fn sessions_for_space(&self, space_id: &SpaceId) -> Vec<&Session> {
        let mut list: Vec<&Session> = self
            .sessions
            .values()
            .filter(|s| {
                &s.space_id == space_id && self.config.harness_config(s.summary.harness).enabled
            })
            .collect();
        list.sort_by(|a, b| {
            let a_attn = a.summary.status.needs_attention();
            let b_attn = b.summary.status.needs_attention();
            b_attn
                .cmp(&a_attn)
                .then_with(|| {
                    let a_run = matches!(a.summary.status, SessionStatus::Running);
                    let b_run = matches!(b.summary.status, SessionStatus::Running);
                    b_run.cmp(&a_run)
                })
                .then_with(|| {
                    b.summary
                        .updated_at_epoch_ms
                        .cmp(&a.summary.updated_at_epoch_ms)
                })
                .then_with(|| a.summary.id.cmp(&b.summary.id))
        });
        list
    }

    pub fn session_counts_for_space(&self, space_id: &SpaceId) -> SessionCounts {
        let mut counts = SessionCounts::default();
        for session in self.sessions_for_space(space_id) {
            counts.total += 1;
            match &session.summary.status {
                SessionStatus::Running => counts.running += 1,
                SessionStatus::Idle | SessionStatus::Completed => counts.idle += 1,
                SessionStatus::WaitingForApproval | SessionStatus::WaitingForInput => {
                    counts.attention += 1;
                }
                SessionStatus::Error { .. } => {
                    counts.attention += 1;
                    counts.error += 1;
                }
            }
        }
        counts
    }

    pub fn harness_availability(&self, kind: HarnessKind) -> Option<&HarnessAvailability> {
        self.harness_availability.get(&kind)
    }

    pub fn set_harness_availability(
        &mut self,
        kind: HarnessKind,
        availability: HarnessAvailability,
    ) {
        self.harness_availability.insert(kind, availability);
    }

    pub fn set_all_harness_availability(
        &mut self,
        availability: BTreeMap<HarnessKind, HarnessAvailability>,
    ) {
        self.harness_availability = availability;
    }

    /// Selects a Space by zero-based index and switches to its Board.
    /// Out-of-range indices are silent no-ops.
    /// Returns `true` if the active Space or surface changed.
    pub fn select_space_by_index(&mut self, index: usize) -> bool {
        if index >= self.spaces.len() {
            return false;
        }
        if index == self.active_space && self.active_surface == ActiveSurface::Board {
            return false;
        }
        self.active_space = index;
        self.active_surface = ActiveSurface::Board;
        true
    }

    /// Selects a Space by its [`SpaceId`] and switches to its Board.
    /// Unknown IDs are silent no-ops.
    /// Returns `true` if the active Space or surface changed.
    pub fn select_space_by_id(&mut self, id: &SpaceId) -> bool {
        let Some(index) = self.spaces.iter().position(|space| &space.id == id) else {
            return false;
        };
        self.select_space_by_index(index)
    }

    /// Cycles to the next Space, wrapping from the last back to the first.
    /// Returns `true` if the active Space or surface changed.
    pub fn next_space(&mut self) -> bool {
        if self.spaces.len() <= 1 {
            if self.active_surface == ActiveSurface::Connections {
                self.active_surface = ActiveSurface::Board;
                return true;
            }
            return false;
        }
        self.active_space = (self.active_space + 1) % self.spaces.len();
        self.active_surface = ActiveSurface::Board;
        true
    }

    /// Cycles to the previous Space, wrapping from the first back to the last.
    /// Returns `true` if the active Space or surface changed.
    pub fn prev_space(&mut self) -> bool {
        if self.spaces.len() <= 1 {
            if self.active_surface == ActiveSurface::Connections {
                self.active_surface = ActiveSurface::Board;
                return true;
            }
            return false;
        }
        self.active_space = (self.active_space + self.spaces.len() - 1) % self.spaces.len();
        self.active_surface = ActiveSurface::Board;
        true
    }
}

pub fn default_spaces() -> Vec<Space> {
    vec![
        Space {
            id: SpaceId::new("home"),
            name: "Home".into(),
            badge: "H".into(),
            accent: SpaceAccent::Amber,
            board: Board {
                widgets: vec![
                    Widget {
                        id: WidgetId::new("home-focus"),
                        title: "Today".into(),
                        value: "Personal".into(),
                        detail: "Home space widgets live here".into(),
                    },
                    Widget {
                        id: WidgetId::new("home-inbox"),
                        title: "Captures".into(),
                        value: "3 notes".into(),
                        detail: "Placeholder widget card".into(),
                    },
                ],
                panes: vec![Pane {
                    id: PaneId::new("home-primary"),
                    title: "Home Pane".into(),
                    subtitle: "Interactive surface · Home Space".into(),
                    placeholder:
                        "Select a Session in the Sessions Widget to inspect its live transcript."
                            .into(),
                }],
            },
        },
        Space {
            id: SpaceId::new("work"),
            name: "Work".into(),
            badge: "W".into(),
            accent: SpaceAccent::Indigo,
            board: Board {
                widgets: vec![
                    Widget {
                        id: WidgetId::new("work-sprint"),
                        title: "Focus".into(),
                        value: "Work".into(),
                        detail: "Work space widgets live here".into(),
                    },
                    Widget {
                        id: WidgetId::new("work-reviews"),
                        title: "Queue".into(),
                        value: "2 items".into(),
                        detail: "Placeholder widget card".into(),
                    },
                ],
                panes: vec![Pane {
                    id: PaneId::new("work-primary"),
                    title: "Work Pane".into(),
                    subtitle: "Interactive surface · Work Space".into(),
                    placeholder:
                        "Select a Session in the Sessions Widget to inspect its live transcript."
                            .into(),
                }],
            },
        },
    ]
}

fn merge_discovered_status(existing: &Session, incoming: SessionStatus) -> SessionStatus {
    let awaiting_approval = !existing.pending_approvals.is_empty()
        || matches!(existing.summary.status, SessionStatus::WaitingForApproval);
    if awaiting_approval {
        return match incoming {
            SessionStatus::Error { .. } => incoming,
            _ => SessionStatus::WaitingForApproval,
        };
    }

    if matches!(existing.summary.status, SessionStatus::Running)
        && matches!(incoming, SessionStatus::Idle)
    {
        return SessionStatus::Running;
    }

    incoming
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_state_starts_on_home_with_home_and_work_spaces() {
        let state = AppState::default();
        assert_eq!(state.spaces().len(), 2);
        assert_eq!(state.active_index(), 0);
        assert_eq!(state.active_space().id, SpaceId::new("home"));
        assert_eq!(state.active_space().name, "Home");
        assert!(!state.active_space().board.widgets.is_empty());
        assert!(!state.active_space().board.panes.is_empty());
        assert_eq!(state.spaces()[1].id, SpaceId::new("work"));
        assert_eq!(state.spaces()[1].name, "Work");
    }

    #[test]
    fn select_space_by_index_switches_and_ignores_out_of_range() {
        let mut state = AppState::default();
        assert!(state.select_space_by_index(1));
        assert_eq!(state.active_space().id, SpaceId::new("work"));

        // Re-selecting active Space is a no-op.
        assert!(!state.select_space_by_index(1));
        assert_eq!(state.active_space().id, SpaceId::new("work"));

        // Out-of-range index is a silent no-op.
        assert!(!state.select_space_by_index(5));
        assert_eq!(state.active_space().id, SpaceId::new("work"));
    }

    #[test]
    fn select_space_by_id_switches_and_ignores_unknown() {
        let mut state = AppState::default();
        assert!(state.select_space_by_id(&SpaceId::new("work")));
        assert_eq!(state.active_space().id, SpaceId::new("work"));

        assert!(!state.select_space_by_id(&SpaceId::new("missing")));
        assert_eq!(state.active_space().id, SpaceId::new("work"));
    }

    #[test]
    fn cycling_wraps_around_in_both_directions() {
        let mut state = AppState::default();
        assert_eq!(state.active_space().id, SpaceId::new("home"));

        assert!(state.next_space());
        assert_eq!(state.active_space().id, SpaceId::new("work"));

        assert!(state.next_space());
        assert_eq!(state.active_space().id, SpaceId::new("home"));

        assert!(state.prev_space());
        assert_eq!(state.active_space().id, SpaceId::new("work"));

        assert!(state.prev_space());
        assert_eq!(state.active_space().id, SpaceId::new("home"));
    }

    #[test]
    fn harness_kind_metadata_and_default_binaries() {
        assert_eq!(
            HarnessKind::ALL,
            [
                HarnessKind::ClaudeCode,
                HarnessKind::Antigravity,
                HarnessKind::Codex,
                HarnessKind::OpenCode,
            ]
        );
        assert_eq!(HarnessKind::ClaudeCode.id(), "claude-code");
        assert_eq!(HarnessKind::Antigravity.id(), "antigravity");
        assert_eq!(HarnessKind::Codex.id(), "codex");
        assert_eq!(HarnessKind::OpenCode.id(), "opencode");

        for kind in HarnessKind::ALL {
            assert_eq!(HarnessKind::from_id(kind.id()), Some(kind));
        }
        assert_eq!(HarnessKind::from_id("unknown"), None);

        assert_eq!(HarnessKind::ClaudeCode.default_binaries(), &["claude"]);
        assert_eq!(
            HarnessKind::Antigravity.default_binaries(),
            &["agy", "antigravity"]
        );
        assert_eq!(HarnessKind::Codex.default_binaries(), &["codex"]);
        assert_eq!(HarnessKind::OpenCode.default_binaries(), &["opencode"]);
    }

    #[test]
    fn scroll_config_seeds_enabled_harnesses_from_detection() {
        let mut detected = std::collections::BTreeMap::new();
        detected.insert(
            HarnessKind::ClaudeCode,
            HarnessAvailability::Available {
                binary_path: "/usr/local/bin/claude".into(),
                version: Some("2.1.333".into()),
                endpoint: None,
            },
        );
        detected.insert(
            HarnessKind::Antigravity,
            HarnessAvailability::Unavailable {
                reason: "not found".into(),
            },
        );

        let config = ScrollConfig::default_from_detection(&detected);
        assert!(config.harness_config(HarnessKind::ClaudeCode).enabled);
        assert!(!config.harness_config(HarnessKind::Antigravity).enabled);
        assert!(!config.harness_config(HarnessKind::Codex).enabled);
        assert!(!config.harness_config(HarnessKind::OpenCode).enabled);
    }

    #[test]
    fn directory_prefix_routing_uses_longest_path_boundary_match_with_home_fallback() {
        let mut config = ScrollConfig {
            routing_rules: vec![
                RoutingRule {
                    space_id: SpaceId::new("work"),
                    directory_prefix: "/Users/dev/work".into(),
                },
                RoutingRule {
                    space_id: SpaceId::new("home"),
                    directory_prefix: "/Users/dev/work/personal-lab/".into(),
                },
            ],
            ..ScrollConfig::default()
        };

        // Exact match and nested path match Work.
        assert_eq!(
            config.route_directory("/Users/dev/work"),
            SpaceId::new("work")
        );
        assert_eq!(
            config.route_directory("/Users/dev/work/service-api"),
            SpaceId::new("work")
        );

        // Path-boundary safety: "/Users/dev/workshop" must NOT match "/Users/dev/work".
        assert_eq!(
            config.route_directory("/Users/dev/workshop"),
            SpaceId::new("home")
        );

        // Longest matching prefix wins (trailing slash normalized).
        assert_eq!(
            config.route_directory("/Users/dev/work/personal-lab/experiment"),
            SpaceId::new("home")
        );

        // Unmatched path defaults to Home.
        assert_eq!(
            config.route_directory("/Users/dev/side-project"),
            SpaceId::new("home")
        );

        // Manual Session override takes precedence over directory rules.
        let session_id = SessionId::new("sess-1");
        config.set_session_space_override(session_id.clone(), SpaceId::new("home"));
        assert_eq!(
            config.route_session(&session_id, Some("/Users/dev/work/service-api")),
            SpaceId::new("home")
        );
    }

    #[test]
    fn app_state_toggles_between_connections_and_space_boards() {
        let mut state = AppState::default();
        assert_eq!(state.active_surface(), ActiveSurface::Board);
        assert!(!state.is_connections_open());

        assert!(state.open_connections());
        assert_eq!(state.active_surface(), ActiveSurface::Connections);
        assert!(state.is_connections_open());

        // Re-opening connections is a no-op.
        assert!(!state.open_connections());

        // Selecting the already-active Space returns to its Board.
        assert!(state.select_space_by_index(0));
        assert_eq!(state.active_surface(), ActiveSurface::Board);
        assert_eq!(state.active_space().id, SpaceId::new("home"));
    }

    #[test]
    fn discovered_sessions_route_by_directory_rules_filter_disabled_harnesses_and_count_statuses() {
        let mut state = AppState::default();
        let mut config = ScrollConfig::default();
        config.set_harness_enabled(HarnessKind::ClaudeCode, true);
        config.set_harness_enabled(HarnessKind::Codex, true);
        config.set_harness_enabled(HarnessKind::OpenCode, false);
        config.set_space_routing_prefixes(&SpaceId::new("work"), vec!["/Users/dev/work".into()]);
        state.set_config(config);

        // Work session (Running)
        assert!(
            state.apply_session_event(SessionEvent::SessionDiscovered(SessionSummary {
                id: SessionId::new("work-1"),
                harness: HarnessKind::ClaudeCode,
                title: "Refactor API".into(),
                cwd: Some("/Users/dev/work/api".into()),
                status: SessionStatus::Running,
                updated_at_epoch_ms: Some(200),
            }))
        );

        // Work session (WaitingForApproval -> attention)
        assert!(
            state.apply_session_event(SessionEvent::SessionDiscovered(SessionSummary {
                id: SessionId::new("work-2"),
                harness: HarnessKind::Codex,
                title: "Deploy script".into(),
                cwd: Some("/Users/dev/work/infra".into()),
                status: SessionStatus::WaitingForApproval,
                updated_at_epoch_ms: Some(100),
            }))
        );

        // Unmatched path defaults to Home (Idle)
        assert!(
            state.apply_session_event(SessionEvent::SessionDiscovered(SessionSummary {
                id: SessionId::new("home-1"),
                harness: HarnessKind::ClaudeCode,
                title: "Personal notes".into(),
                cwd: Some("/Users/dev/personal".into()),
                status: SessionStatus::Idle,
                updated_at_epoch_ms: Some(150),
            }))
        );

        // Disabled Harness session should not appear in Space listings
        assert!(
            state.apply_session_event(SessionEvent::SessionDiscovered(SessionSummary {
                id: SessionId::new("disabled-1"),
                harness: HarnessKind::OpenCode,
                title: "Hidden session".into(),
                cwd: Some("/Users/dev/work/hidden".into()),
                status: SessionStatus::Running,
                updated_at_epoch_ms: Some(300),
            }))
        );

        let work_sessions = state.sessions_for_space(&SpaceId::new("work"));
        assert_eq!(work_sessions.len(), 2);
        // Attention-needed session sorts first.
        assert_eq!(work_sessions[0].summary.id, SessionId::new("work-2"));
        assert_eq!(work_sessions[1].summary.id, SessionId::new("work-1"));

        let work_counts = state.session_counts_for_space(&SpaceId::new("work"));
        assert_eq!(
            work_counts,
            SessionCounts {
                total: 2,
                running: 1,
                idle: 0,
                attention: 1,
                error: 0,
            }
        );

        let home_sessions = state.sessions_for_space(&SpaceId::new("home"));
        assert_eq!(home_sessions.len(), 1);
        assert_eq!(home_sessions[0].summary.id, SessionId::new("home-1"));

        let home_counts = state.session_counts_for_space(&SpaceId::new("home"));
        assert_eq!(
            home_counts,
            SessionCounts {
                total: 1,
                running: 0,
                idle: 1,
                attention: 0,
                error: 0,
            }
        );
    }

    #[test]
    fn session_events_stream_transcript_tool_calls_approvals_and_errors() {
        let mut state = AppState::default();
        let mut config = ScrollConfig::default();
        config.set_harness_enabled(HarnessKind::ClaudeCode, true);
        state.set_config(config);

        let sid = SessionId::new("sess-stream");
        state.apply_session_event(SessionEvent::SessionDiscovered(SessionSummary {
            id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            title: "Build parser".into(),
            cwd: Some("/Users/dev/personal/parser".into()),
            status: SessionStatus::Running,
            updated_at_epoch_ms: Some(100),
        }));

        assert!(state.apply_session_event(SessionEvent::UserMessage {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            text: "Add unit tests".into(),
        }));
        assert!(
            state.apply_session_event(SessionEvent::AssistantMessageDelta {
                session_id: sid.clone(),
                harness: HarnessKind::ClaudeCode,
                text: "Working ".into(),
            })
        );
        assert!(
            state.apply_session_event(SessionEvent::AssistantMessageDelta {
                session_id: sid.clone(),
                harness: HarnessKind::ClaudeCode,
                text: "on it.".into(),
            })
        );
        assert!(
            state.apply_session_event(SessionEvent::AssistantMessageCompleted {
                session_id: sid.clone(),
                harness: HarnessKind::ClaudeCode,
                text: "Working on it.".into(),
            })
        );
        assert!(state.apply_session_event(SessionEvent::ToolCallStarted {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            call_id: "call-1".into(),
            tool_name: "cargo_test".into(),
            summary: "Run cargo test".into(),
        }));
        assert!(state.apply_session_event(SessionEvent::ToolCallCompleted {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            call_id: "call-1".into(),
            tool_name: "cargo_test".into(),
            output: "12 passed".into(),
            is_error: false,
        }));
        let req = ApprovalRequest {
            id: "req-1".into(),
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            tool_name: "bash".into(),
            summary: "Run git commit".into(),
            command_or_args: Some("git commit -m test".into()),
        };
        assert!(state.apply_session_event(SessionEvent::ApprovalRequested(req.clone())));
        assert_eq!(
            state.session(&sid).expect("session").summary.status,
            SessionStatus::WaitingForApproval
        );
        assert_eq!(
            state
                .session(&sid)
                .expect("session")
                .pending_approvals
                .len(),
            1
        );

        assert!(state.apply_session_event(SessionEvent::ApprovalResolved {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            request_id: "req-1".into(),
            decision: ApprovalDecision::ApproveOnce,
        }));
        assert_eq!(
            state.session(&sid).expect("session").summary.status,
            SessionStatus::Running
        );
        assert!(
            state
                .session(&sid)
                .expect("session")
                .pending_approvals
                .is_empty()
        );

        assert!(state.apply_session_event(SessionEvent::Error {
            session_id: Some(sid.clone()),
            harness: HarnessKind::ClaudeCode,
            message: "Rate limit hit".into(),
        }));

        let session = state.session(&sid).expect("session");
        assert_eq!(
            session.summary.status,
            SessionStatus::Error {
                message: "Rate limit hit".into()
            }
        );
        assert_eq!(session.last_error.as_deref(), Some("Rate limit hit"));
        assert_eq!(
            session.transcript,
            vec![
                TranscriptEntry::UserMessage {
                    text: "Add unit tests".into()
                },
                TranscriptEntry::AssistantMessage {
                    text: "Working on it.".into(),
                    streaming: false,
                },
                TranscriptEntry::ToolCall {
                    call_id: "call-1".into(),
                    tool_name: "cargo_test".into(),
                    summary: "Run cargo test".into(),
                    output: Some("12 passed".into()),
                    is_error: false,
                    completed: true,
                },
                TranscriptEntry::Approval {
                    request: req,
                    decision: Some(ApprovalDecision::ApproveOnce),
                },
                TranscriptEntry::Error {
                    message: "Rate limit hit".into(),
                },
            ]
        );
    }

    #[test]
    fn selecting_and_moving_sessions_updates_space_routing_overrides_and_pane_selection() {
        let mut state = AppState::default();
        let mut config = ScrollConfig::default();
        config.set_harness_enabled(HarnessKind::ClaudeCode, true);
        config.set_space_routing_prefixes(&SpaceId::new("work"), vec!["/Users/dev/work".into()]);
        state.set_config(config);

        let sid = SessionId::new("sess-move");
        state.apply_session_event(SessionEvent::SessionDiscovered(SessionSummary {
            id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            title: "Cross-context task".into(),
            cwd: Some("/Users/dev/work/proj".into()),
            status: SessionStatus::Idle,
            updated_at_epoch_ms: Some(100),
        }));

        // Initially routed to Work, no Session Pane selected.
        assert_eq!(state.sessions_for_space(&SpaceId::new("work")).len(), 1);
        assert!(
            state
                .selected_session_for_space(&SpaceId::new("work"))
                .is_none()
        );

        // Selecting the Session focuses Work and mounts its Session Pane.
        assert!(state.select_session(&sid));
        assert_eq!(state.active_space().id, SpaceId::new("work"));
        assert_eq!(
            state
                .selected_session_for_space(&SpaceId::new("work"))
                .map(|s| &s.summary.id),
            Some(&sid)
        );

        // Moving to an unknown Space is a no-op.
        assert!(!state.move_session_to_space(&sid, SpaceId::new("nonexistent")));

        // Moving to Home relocates the Session, records override in config, and clears Work selection.
        assert!(state.move_session_to_space(&sid, SpaceId::new("home")));
        assert!(state.sessions_for_space(&SpaceId::new("work")).is_empty());
        assert_eq!(state.sessions_for_space(&SpaceId::new("home")).len(), 1);
        assert!(
            state
                .selected_session_for_space(&SpaceId::new("work"))
                .is_none()
        );
        assert_eq!(
            state.config().session_space_overrides.get(&sid),
            Some(&SpaceId::new("home"))
        );

        // Closing selected Session clears the Space's Session Pane.
        assert!(state.select_session(&sid));
        assert!(state.clear_selected_session(&SpaceId::new("home")));
        assert!(
            state
                .selected_session_for_space(&SpaceId::new("home"))
                .is_none()
        );
    }

    #[test]
    fn status_change_out_of_running_finishes_streaming_assistant_message() {
        let mut state = AppState::default();
        let mut config = ScrollConfig::default();
        config.set_harness_enabled(HarnessKind::ClaudeCode, true);
        state.set_config(config);

        let sid = SessionId::new("sess-cancel");
        state.apply_session_event(SessionEvent::SessionDiscovered(SessionSummary {
            id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            title: "Cancelable task".into(),
            cwd: Some("/Users/dev/personal/app".into()),
            status: SessionStatus::Running,
            updated_at_epoch_ms: Some(100),
        }));
        state.apply_session_event(SessionEvent::AssistantMessageDelta {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            text: "Partial response...".into(),
        });

        assert!(state.apply_session_event(SessionEvent::StatusChanged {
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            status: SessionStatus::Idle,
        }));

        let session = state.session(&sid).expect("session");
        assert_eq!(session.summary.status, SessionStatus::Idle);
        assert_eq!(
            session.transcript,
            vec![TranscriptEntry::AssistantMessage {
                text: "Partial response...".into(),
                streaming: false,
            }]
        );
    }

    #[test]
    fn session_discovered_idle_does_not_clobber_live_running_or_waiting_for_approval() {
        let mut state = AppState::default();
        let mut config = ScrollConfig::default();
        config.set_harness_enabled(HarnessKind::ClaudeCode, true);
        state.set_config(config);

        let sid = SessionId::new("sess-live");
        state.apply_session_event(SessionEvent::SessionDiscovered(SessionSummary {
            id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            title: "Live task".into(),
            cwd: Some("/Users/dev/work/app".into()),
            status: SessionStatus::Running,
            updated_at_epoch_ms: Some(100),
        }));

        // Background poll reports stale Idle — live Running status must be preserved.
        state.apply_session_event(SessionEvent::SessionDiscovered(SessionSummary {
            id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            title: "Live task".into(),
            cwd: Some("/Users/dev/work/app".into()),
            status: SessionStatus::Idle,
            updated_at_epoch_ms: Some(101),
        }));
        assert_eq!(
            state.session(&sid).expect("session").summary.status,
            SessionStatus::Running
        );

        // Approval requested transitions to WaitingForApproval with a pending approval.
        state.apply_session_event(SessionEvent::ApprovalRequested(ApprovalRequest {
            id: "req-1".into(),
            session_id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            tool_name: "Bash".into(),
            summary: "cargo test".into(),
            command_or_args: Some("cargo test".into()),
        }));
        assert_eq!(
            state.session(&sid).expect("session").summary.status,
            SessionStatus::WaitingForApproval
        );

        // Stale Idle or Running discovery poll must not overwrite WaitingForApproval.
        state.apply_session_event(SessionEvent::SessionDiscovered(SessionSummary {
            id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            title: "Live task".into(),
            cwd: Some("/Users/dev/work/app".into()),
            status: SessionStatus::Idle,
            updated_at_epoch_ms: Some(102),
        }));
        assert_eq!(
            state.session(&sid).expect("session").summary.status,
            SessionStatus::WaitingForApproval
        );

        state.apply_session_event(SessionEvent::SessionDiscovered(SessionSummary {
            id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            title: "Live task".into(),
            cwd: Some("/Users/dev/work/app".into()),
            status: SessionStatus::Running,
            updated_at_epoch_ms: Some(103),
        }));
        assert_eq!(
            state.session(&sid).expect("session").summary.status,
            SessionStatus::WaitingForApproval
        );

        // Higher-priority Error status from discovery still updates.
        state.apply_session_event(SessionEvent::SessionDiscovered(SessionSummary {
            id: sid.clone(),
            harness: HarnessKind::ClaudeCode,
            title: "Live task".into(),
            cwd: Some("/Users/dev/work/app".into()),
            status: SessionStatus::Error {
                message: "process crashed".into(),
            },
            updated_at_epoch_ms: Some(104),
        }));
        assert_eq!(
            state.session(&sid).expect("session").summary.status,
            SessionStatus::Error {
                message: "process crashed".into(),
            }
        );
    }
}
