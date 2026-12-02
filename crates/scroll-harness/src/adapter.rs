use std::collections::BTreeMap;

use scroll_core::{
    ApprovalDecision, HarnessAvailability, HarnessConfig, HarnessKind, ScrollConfig, SessionEvent,
    SessionId, SessionSummary,
};

use crate::detect::detect_harness;
use crate::{HarnessError, HarnessResult};

/// Unified interface implemented by each Harness adapter (Claude Code, Antigravity,
/// Codex, OpenCode) as well as fake adapters in headless tests.
pub trait HarnessAdapter: Send + Sync {
    fn kind(&self) -> HarnessKind;

    /// Checks whether this Harness is available locally, honoring any binary or endpoint override.
    fn detect(&self, config: &HarnessConfig) -> HarnessAvailability;

    /// Whether this adapter supports replying interactively to tool permission requests.
    /// When `false`, the Session Pane falls back to a passive "Awaiting approval" indicator.
    fn supports_interactive_approvals(&self) -> bool {
        false
    }

    /// Discovers existing Sessions owned by this Harness.
    fn discover_sessions(&self, config: &HarnessConfig) -> HarnessResult<Vec<SessionSummary>> {
        let _ = config;
        Ok(Vec::new())
    }

    /// Starts a new Session in `cwd` with an initial prompt.
    fn start_session(
        &self,
        config: &HarnessConfig,
        cwd: &str,
        prompt: &str,
    ) -> HarnessResult<SessionSummary> {
        let _ = (config, cwd, prompt);
        Err(HarnessError::Unsupported(
            "start_session not implemented for this adapter".into(),
        ))
    }

    /// Sends a follow-up prompt to an existing Session.
    fn send_prompt(
        &self,
        config: &HarnessConfig,
        session_id: &SessionId,
        prompt: &str,
    ) -> HarnessResult<()> {
        let _ = (config, session_id, prompt);
        Err(HarnessError::Unsupported(
            "send_prompt not implemented for this adapter".into(),
        ))
    }

    /// Cancels an active turn in a Session.
    fn cancel_turn(&self, config: &HarnessConfig, session_id: &SessionId) -> HarnessResult<()> {
        let _ = (config, session_id);
        Err(HarnessError::Unsupported(
            "cancel_turn not implemented for this adapter".into(),
        ))
    }

    /// Responds to a pending tool approval request.
    fn respond_approval(
        &self,
        config: &HarnessConfig,
        session_id: &SessionId,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> HarnessResult<()> {
        let _ = (config, session_id, request_id, decision);
        Err(HarnessError::Unsupported(
            "respond_approval not implemented for this adapter".into(),
        ))
    }

    /// Drains any pending structured events emitted by this adapter.
    fn poll_events(&self) -> Vec<SessionEvent> {
        Vec::new()
    }
}

/// Default local binary-detection adapter for a given [`HarnessKind`].
#[derive(Debug, Clone, Copy)]
pub struct LocalDetectionAdapter {
    kind: HarnessKind,
}

impl LocalDetectionAdapter {
    pub fn new(kind: HarnessKind) -> Self {
        Self { kind }
    }
}

impl HarnessAdapter for LocalDetectionAdapter {
    fn kind(&self) -> HarnessKind {
        self.kind
    }

    fn detect(&self, config: &HarnessConfig) -> HarnessAvailability {
        detect_harness(self.kind, config)
    }
}

/// Registry holding the active [`HarnessAdapter`] implementation for each [`HarnessKind`].
pub struct HarnessRegistry {
    adapters: BTreeMap<HarnessKind, Box<dyn HarnessAdapter>>,
}

impl HarnessRegistry {
    /// Creates a registry populated with the default adapter for each supported Harness.
    pub fn with_default_adapters() -> Self {
        Self::from_adapters(vec![
            default_claude_code_adapter(),
            default_antigravity_adapter(),
            default_codex_adapter(),
            default_opencode_adapter(),
        ])
    }

    /// Creates a registry using local binary detection for all four supported Harnesses.
    pub fn local_default() -> Self {
        Self::with_default_adapters()
    }

    /// Creates a registry from caller-supplied adapters (e.g. fakes in tests or live adapters).
    pub fn from_adapters(adapters: Vec<Box<dyn HarnessAdapter>>) -> Self {
        let mut map = BTreeMap::new();
        for adapter in adapters {
            map.insert(adapter.kind(), adapter);
        }
        Self { adapters: map }
    }

    pub fn adapter(&self, kind: HarnessKind) -> Option<&dyn HarnessAdapter> {
        self.adapters.get(&kind).map(Box::as_ref)
    }

    pub fn supports_interactive_approvals(&self, kind: HarnessKind) -> bool {
        self.adapters
            .get(&kind)
            .is_some_and(|adapter| adapter.supports_interactive_approvals())
    }

    fn enabled_adapter(
        &self,
        config: &ScrollConfig,
        kind: HarnessKind,
    ) -> HarnessResult<(&dyn HarnessAdapter, HarnessConfig)> {
        let harness_cfg = config.harness_config(kind);
        if !harness_cfg.enabled {
            return Err(HarnessError::Unavailable {
                harness: kind,
                reason: "Harness is disabled in Connections".into(),
            });
        }
        let adapter =
            self.adapters
                .get(&kind)
                .map(Box::as_ref)
                .ok_or_else(|| HarnessError::Unavailable {
                    harness: kind,
                    reason: "No adapter registered".into(),
                })?;
        Ok((adapter, harness_cfg))
    }

    pub fn start_session(
        &self,
        config: &ScrollConfig,
        harness: HarnessKind,
        cwd: &str,
        prompt: &str,
    ) -> HarnessResult<SessionSummary> {
        let (adapter, harness_cfg) = self.enabled_adapter(config, harness)?;
        adapter.start_session(&harness_cfg, cwd, prompt)
    }

    pub fn send_prompt(
        &self,
        config: &ScrollConfig,
        harness: HarnessKind,
        session_id: &SessionId,
        prompt: &str,
    ) -> HarnessResult<()> {
        let (adapter, harness_cfg) = self.enabled_adapter(config, harness)?;
        adapter.send_prompt(&harness_cfg, session_id, prompt)
    }

    pub fn cancel_turn(
        &self,
        config: &ScrollConfig,
        harness: HarnessKind,
        session_id: &SessionId,
    ) -> HarnessResult<()> {
        let (adapter, harness_cfg) = self.enabled_adapter(config, harness)?;
        adapter.cancel_turn(&harness_cfg, session_id)
    }

    pub fn respond_approval(
        &self,
        config: &ScrollConfig,
        harness: HarnessKind,
        session_id: &SessionId,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> HarnessResult<()> {
        let (adapter, harness_cfg) = self.enabled_adapter(config, harness)?;
        adapter.respond_approval(&harness_cfg, session_id, request_id, decision)
    }

    pub fn detect_one(&self, kind: HarnessKind, config: &HarnessConfig) -> HarnessAvailability {
        match self.adapters.get(&kind) {
            Some(adapter) => adapter.detect(config),
            None => HarnessAvailability::Unavailable {
                reason: "No adapter registered".into(),
            },
        }
    }

    pub fn detect_all(&self, config: &ScrollConfig) -> BTreeMap<HarnessKind, HarnessAvailability> {
        let mut result = BTreeMap::new();
        for kind in HarnessKind::ALL {
            let harness_cfg = config.harness_config(kind);
            result.insert(kind, self.detect_one(kind, &harness_cfg));
        }
        result
    }

    /// Discovers Sessions from every enabled Harness, converting adapter errors into
    /// harness-level [`SessionEvent::Error`] entries so one failing adapter never blocks others.
    pub fn discover_enabled_sessions(&self, config: &ScrollConfig) -> Vec<SessionEvent> {
        let mut events = Vec::new();
        for kind in HarnessKind::ALL {
            let harness_cfg = config.harness_config(kind);
            if !harness_cfg.enabled {
                continue;
            }
            let Some(adapter) = self.adapters.get(&kind) else {
                continue;
            };
            match adapter.discover_sessions(&harness_cfg) {
                Ok(summaries) => {
                    for summary in summaries {
                        events.push(SessionEvent::SessionDiscovered(summary));
                    }
                }
                Err(err) => {
                    events.push(SessionEvent::Error {
                        session_id: None,
                        harness: kind,
                        message: err.to_string(),
                    });
                }
            }
        }
        events
    }

    /// Polls pending structured events from every enabled Harness.
    pub fn poll_enabled_events(&self, config: &ScrollConfig) -> Vec<SessionEvent> {
        let mut events = Vec::new();
        for kind in HarnessKind::ALL {
            let harness_cfg = config.harness_config(kind);
            if !harness_cfg.enabled {
                continue;
            }
            if let Some(adapter) = self.adapters.get(&kind) {
                events.extend(adapter.poll_events());
            }
        }
        events
    }
}

fn default_claude_code_adapter() -> Box<dyn HarnessAdapter> {
    Box::new(LocalDetectionAdapter::new(HarnessKind::ClaudeCode))
}

fn default_antigravity_adapter() -> Box<dyn HarnessAdapter> {
    Box::new(LocalDetectionAdapter::new(HarnessKind::Antigravity))
}

fn default_codex_adapter() -> Box<dyn HarnessAdapter> {
    Box::new(LocalDetectionAdapter::new(HarnessKind::Codex))
}

fn default_opencode_adapter() -> Box<dyn HarnessAdapter> {
    Box::new(LocalDetectionAdapter::new(HarnessKind::OpenCode))
}
