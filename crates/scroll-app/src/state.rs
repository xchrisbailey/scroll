use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rune::TextEdit;
use scroll_core::{
    AppState, ApprovalDecision, HarnessAvailability, HarnessKind, SessionEvent, SessionId,
    SessionStatus, SpaceId,
};
use scroll_harness::HarnessRegistry;
use scroll_harness::config::{load_or_seed_config, save_config};

pub struct ScrollAppState {
    pub core: AppState,
    config_path: PathBuf,
    registry: Arc<HarnessRegistry>,
    binary_edits: BTreeMap<HarnessKind, TextEdit>,
    endpoint_edits: BTreeMap<HarnessKind, TextEdit>,
    routing_edits: BTreeMap<SpaceId, TextEdit>,
    save_error: Option<String>,
    new_session_open: bool,
    new_session_harness: Option<HarnessKind>,
    new_session_cwd: TextEdit,
    new_session_prompt: TextEdit,
    new_session_error: Option<String>,
    session_prompt_edits: BTreeMap<SessionId, TextEdit>,
    empty_prompt_edit: TextEdit,
}

impl ScrollAppState {
    pub fn load(config_path: PathBuf, registry: Arc<HarnessRegistry>) -> Self {
        let mut core = AppState::default();

        // First pass detection with defaults so first-launch config can be auto-seeded.
        let initial_detected = registry.detect_all(core.config());
        let (config, save_error) = match load_or_seed_config(&config_path, &initial_detected) {
            Ok(cfg) => (cfg, None),
            Err(err) => (
                scroll_core::ScrollConfig::default_from_detection(&initial_detected),
                Some(err.to_string()),
            ),
        };

        // Re-detect honoring any binary/endpoint overrides loaded from config.toml.
        let detected = registry.detect_all(&config);
        core.set_config(config);
        core.set_all_harness_availability(detected);

        let mut binary_edits = BTreeMap::new();
        let mut endpoint_edits = BTreeMap::new();
        for kind in HarnessKind::ALL {
            let cfg = core.config().harness_config(kind);
            binary_edits.insert(kind, TextEdit::new(cfg.binary_override.unwrap_or_default()));
            endpoint_edits.insert(
                kind,
                TextEdit::new(cfg.endpoint_override.unwrap_or_default()),
            );
        }

        let mut routing_edits = BTreeMap::new();
        for sp in core.spaces() {
            let joined = core.config().routing_prefixes_for_space(&sp.id).join(", ");
            routing_edits.insert(sp.id.clone(), TextEdit::new(joined));
        }

        let mut state = Self {
            core,
            config_path,
            registry,
            binary_edits,
            endpoint_edits,
            routing_edits,
            save_error,
            new_session_open: false,
            new_session_harness: None,
            new_session_cwd: TextEdit::default(),
            new_session_prompt: TextEdit::default(),
            new_session_error: None,
            session_prompt_edits: BTreeMap::new(),
            empty_prompt_edit: TextEdit::default(),
        };
        state.refresh_sessions();
        state.poll_harness_events();
        state
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn save_error(&self) -> Option<&str> {
        self.save_error.as_deref()
    }

    pub fn binary_edit(&self, kind: HarnessKind) -> &TextEdit {
        self.binary_edits
            .get(&kind)
            .expect("binary_edit initialized for HarnessKind")
    }

    pub fn endpoint_edit(&self, kind: HarnessKind) -> &TextEdit {
        self.endpoint_edits
            .get(&kind)
            .expect("endpoint_edit initialized for HarnessKind")
    }

    pub fn routing_edit(&self, space_id: &SpaceId) -> &TextEdit {
        self.routing_edits
            .get(space_id)
            .expect("routing_edit initialized for Space")
    }

    pub fn enabled_harnesses(&self) -> Vec<HarnessKind> {
        HarnessKind::ALL
            .into_iter()
            .filter(|kind| self.core.config().harness_config(*kind).enabled)
            .collect()
    }

    pub fn is_new_session_open(&self) -> bool {
        self.new_session_open
    }

    pub fn open_new_session(&mut self) {
        self.new_session_open = true;
        self.new_session_error = None;
        self.new_session_prompt.clear();
        let enabled = self.enabled_harnesses();
        if self
            .new_session_harness
            .is_none_or(|kind| !enabled.contains(&kind))
        {
            self.new_session_harness = enabled.first().copied();
        }
        let active_space_id = self.core.active_space().id.clone();
        let default_cwd = self
            .core
            .config()
            .routing_prefixes_for_space(&active_space_id)
            .first()
            .copied()
            .unwrap_or_default();
        self.new_session_cwd = TextEdit::new(default_cwd);
    }

    pub fn close_new_session(&mut self) {
        self.new_session_open = false;
        self.new_session_error = None;
        self.new_session_prompt.clear();
    }

    pub fn new_session_harness(&self) -> Option<HarnessKind> {
        self.new_session_harness
    }

    pub fn select_new_session_harness(&mut self, kind: HarnessKind) {
        if self.core.config().harness_config(kind).enabled {
            self.new_session_harness = Some(kind);
            self.new_session_error = None;
        }
    }

    pub fn new_session_cwd_edit(&self) -> &TextEdit {
        &self.new_session_cwd
    }

    pub fn new_session_cwd_edit_mut(&mut self) -> &mut TextEdit {
        &mut self.new_session_cwd
    }

    pub fn new_session_prompt_edit(&self) -> &TextEdit {
        &self.new_session_prompt
    }

    pub fn new_session_prompt_edit_mut(&mut self) -> &mut TextEdit {
        &mut self.new_session_prompt
    }

    pub fn new_session_error(&self) -> Option<&str> {
        self.new_session_error.as_deref()
    }

    pub fn submit_new_session(&mut self) -> bool {
        let Some(harness) = self.new_session_harness else {
            self.new_session_error = Some("Enable a Harness in Connections first.".into());
            return false;
        };
        let cwd = self.new_session_cwd.text.trim().to_string();
        if cwd.is_empty() {
            self.new_session_error = Some("Enter a working directory.".into());
            return false;
        }
        let prompt = self.new_session_prompt.text.trim().to_string();
        if prompt.is_empty() {
            self.new_session_error = Some("Enter an initial prompt.".into());
            return false;
        }
        match self
            .registry
            .start_session(self.core.config(), harness, &cwd, &prompt)
        {
            Ok(summary) => {
                let sid = summary.id.clone();
                self.core
                    .apply_session_event(SessionEvent::SessionDiscovered(summary));
                self.core.select_session(&sid);
                self.poll_harness_events();
                self.close_new_session();
                true
            }
            Err(err) => {
                self.new_session_error = Some(err.to_string());
                false
            }
        }
    }

    pub fn session_prompt_edit(&self, session_id: &SessionId) -> &TextEdit {
        self.session_prompt_edits
            .get(session_id)
            .unwrap_or(&self.empty_prompt_edit)
    }

    pub fn session_prompt_edit_mut(&mut self, session_id: &SessionId) -> &mut TextEdit {
        self.session_prompt_edits
            .entry(session_id.clone())
            .or_default()
    }

    pub fn send_session_prompt(&mut self, session_id: &SessionId) -> bool {
        let Some(harness) = self.core.session(session_id).map(|s| s.summary.harness) else {
            return false;
        };
        let prompt = self
            .session_prompt_edits
            .get(session_id)
            .map(|e| e.text.trim().to_string())
            .unwrap_or_default();
        if prompt.is_empty() {
            return false;
        }
        match self
            .registry
            .send_prompt(self.core.config(), harness, session_id, &prompt)
        {
            Ok(()) => {
                if let Some(edit) = self.session_prompt_edits.get_mut(session_id) {
                    edit.clear();
                }
                self.core.apply_session_event(SessionEvent::StatusChanged {
                    session_id: session_id.clone(),
                    harness,
                    status: SessionStatus::Running,
                });
                self.poll_harness_events();
                true
            }
            Err(err) => {
                self.core.apply_session_event(SessionEvent::Error {
                    session_id: Some(session_id.clone()),
                    harness,
                    message: err.to_string(),
                });
                false
            }
        }
    }

    pub fn cancel_session_turn(&mut self, session_id: &SessionId) -> bool {
        let Some(harness) = self.core.session(session_id).map(|s| s.summary.harness) else {
            return false;
        };
        match self
            .registry
            .cancel_turn(self.core.config(), harness, session_id)
        {
            Ok(()) => {
                self.poll_harness_events();
                if self
                    .core
                    .session(session_id)
                    .is_some_and(|s| matches!(s.summary.status, SessionStatus::Running))
                {
                    self.core.apply_session_event(SessionEvent::StatusChanged {
                        session_id: session_id.clone(),
                        harness,
                        status: SessionStatus::Idle,
                    });
                }
                true
            }
            Err(err) => {
                self.core.apply_session_event(SessionEvent::Error {
                    session_id: Some(session_id.clone()),
                    harness,
                    message: err.to_string(),
                });
                false
            }
        }
    }

    pub fn supports_interactive_approvals(&self, kind: HarnessKind) -> bool {
        self.registry.supports_interactive_approvals(kind)
    }

    pub fn respond_approval(
        &mut self,
        session_id: &SessionId,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> bool {
        let Some(harness) = self.core.session(session_id).map(|s| s.summary.harness) else {
            return false;
        };
        match self.registry.respond_approval(
            self.core.config(),
            harness,
            session_id,
            request_id,
            decision.clone(),
        ) {
            Ok(()) => {
                self.core
                    .apply_session_event(SessionEvent::ApprovalResolved {
                        session_id: session_id.clone(),
                        harness,
                        request_id: request_id.to_string(),
                        decision,
                    });
                self.poll_harness_events();
                true
            }
            Err(err) => {
                self.core.apply_session_event(SessionEvent::Error {
                    session_id: Some(session_id.clone()),
                    harness,
                    message: err.to_string(),
                });
                false
            }
        }
    }

    pub fn refresh_sessions(&mut self) -> bool {
        let events = self.registry.discover_enabled_sessions(self.core.config());
        let mut changed = false;
        for event in events {
            changed |= self.core.apply_session_event(event);
        }
        changed
    }

    pub fn poll_harness_events(&mut self) -> bool {
        let events = self.registry.poll_enabled_events(self.core.config());
        let mut changed = false;
        for event in events {
            changed |= self.core.apply_session_event(event);
        }
        changed
    }

    pub fn move_session_to_space(&mut self, session_id: &SessionId, target_space: SpaceId) -> bool {
        if self.core.move_session_to_space(session_id, target_space) {
            self.persist_config();
            true
        } else {
            false
        }
    }

    pub fn persist_config(&mut self) {
        self.save_error = save_config(&self.config_path, self.core.config())
            .err()
            .map(|e| e.to_string());
    }

    pub fn redetect_all(&mut self) {
        let detected = self.registry.detect_all(self.core.config());
        self.core.set_all_harness_availability(detected);
    }

    pub fn toggle_harness(&mut self, kind: HarnessKind) {
        let currently_enabled = self.core.config().harness_config(kind).enabled;
        if self
            .core
            .config_mut()
            .set_harness_enabled(kind, !currently_enabled)
        {
            self.core.recompute_session_routing();
            if !currently_enabled {
                self.refresh_sessions();
            }
            self.persist_config();
        }
    }

    pub fn binary_edit_mut(&mut self, kind: HarnessKind) -> &mut TextEdit {
        self.binary_edits.entry(kind).or_default()
    }

    pub fn endpoint_edit_mut(&mut self, kind: HarnessKind) -> &mut TextEdit {
        self.endpoint_edits.entry(kind).or_default()
    }

    pub fn routing_edit_mut(&mut self, space_id: &SpaceId) -> &mut TextEdit {
        self.routing_edits.entry(space_id.clone()).or_default()
    }

    pub fn apply_binary_override(&mut self, kind: HarnessKind) {
        let value = self
            .binary_edits
            .get(&kind)
            .map(|e| e.text.clone())
            .unwrap_or_default();
        if self
            .core
            .config_mut()
            .set_binary_override(kind, Some(value))
        {
            let cfg = self.core.config().harness_config(kind);
            let avail = self.registry.detect_one(kind, &cfg);
            self.core.set_harness_availability(kind, avail);
            self.persist_config();
        }
    }

    pub fn apply_endpoint_override(&mut self, kind: HarnessKind) {
        let value = self
            .endpoint_edits
            .get(&kind)
            .map(|e| e.text.clone())
            .unwrap_or_default();
        if self
            .core
            .config_mut()
            .set_endpoint_override(kind, Some(value))
        {
            let cfg = self.core.config().harness_config(kind);
            let avail = self.registry.detect_one(kind, &cfg);
            self.core.set_harness_availability(kind, avail);
            self.persist_config();
        }
    }

    pub fn apply_routing_prefixes(&mut self, space_id: &SpaceId) {
        let raw = self
            .routing_edits
            .get(space_id)
            .map(|e| e.text.clone())
            .unwrap_or_default();
        let prefixes: Vec<String> = raw
            .split([',', '\n'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        self.core
            .config_mut()
            .set_space_routing_prefixes(space_id, prefixes);
        self.core.recompute_session_routing();
        self.persist_config();
    }

    pub fn detected_count(&self) -> usize {
        HarnessKind::ALL
            .into_iter()
            .filter(|kind| {
                self.core
                    .harness_availability(*kind)
                    .is_some_and(HarnessAvailability::is_available)
            })
            .count()
    }

    pub fn enabled_count(&self) -> usize {
        HarnessKind::ALL
            .into_iter()
            .filter(|kind| self.core.config().harness_config(*kind).enabled)
            .count()
    }
}
