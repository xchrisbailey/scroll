use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use rune::tok::{self, TextStyle, motion, radius, space, type_};
use rune::{Color, El, ScrollSpec, TextEdit, Tx, col, el, oklch, row, text, text_input};
use scroll_core::{
    AppState, ApprovalDecision, HarnessAvailability, HarnessKind, SessionEvent, SessionId,
    SessionStatus, SpaceAccent, SpaceId,
};
use scroll_harness::HarnessRegistry;
use scroll_harness::config::{load_or_seed_config, save_config};

const HEADING_TYPE: TextStyle = TextStyle::new(22.0, 650.0);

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

fn available_color() -> Color {
    oklch(0.74, 0.16, 148.0)
}

fn accent_color(accent: SpaceAccent) -> Color {
    match accent {
        SpaceAccent::Amber => oklch(0.76, 0.15, 65.0),
        SpaceAccent::Indigo => oklch(0.68, 0.16, 265.0),
    }
}

pub fn connections_surface(s: &ScrollAppState, t: tok::Theme) -> El {
    let connections_accent = oklch(0.72, 0.14, 195.0);

    let header = row()
        .key("connections-header")
        .w_full()
        .center_y()
        .gap(space::S3)
        .child(
            el().key("connections-accent-dot")
                .size(10.0, 10.0)
                .radius(5.0)
                .fill(connections_accent)
                .a11y_hidden(),
        )
        .child(
            col()
                .key("connections-heading")
                .grow(1.0)
                .gap(2.0)
                .child(
                    text("Connections")
                        .key("connections-title")
                        .font(HEADING_TYPE)
                        .color(t.text),
                )
                .child(
                    text(format!(
                        "{}/{} Harnesses detected · {}/{} enabled · {}",
                        s.detected_count(),
                        HarnessKind::ALL.len(),
                        s.enabled_count(),
                        HarnessKind::ALL.len(),
                        s.config_path.display()
                    ))
                    .key("connections-subtitle")
                    .font(type_::LABEL)
                    .color(t.text_secondary),
                ),
        )
        .child(
            el().key("connections-redetect")
                .role("button")
                .label("Re-detect Harnesses")
                .focusable(true)
                .px(space::S3)
                .py(space::S2)
                .radius(radius::SM)
                .fill(t.card)
                .border(1.0, t.card_border)
                .hover(t.hover)
                .on_press(|state: &mut ScrollAppState| {
                    state.redetect_all();
                })
                .child(
                    text("Re-detect")
                        .key("connections-redetect-label")
                        .font(type_::LABEL)
                        .color(t.text),
                ),
        );

    let row_one = row()
        .key("harnesses-grid-row-1")
        .w_full()
        .gap(16.0)
        .child(harness_card(s, HarnessKind::ClaudeCode, t))
        .child(harness_card(s, HarnessKind::Antigravity, t));

    let row_two = row()
        .key("harnesses-grid-row-2")
        .w_full()
        .gap(16.0)
        .child(harness_card(s, HarnessKind::Codex, t))
        .child(harness_card(s, HarnessKind::OpenCode, t));

    let mut content = col()
        .key("connections-content")
        .w_full()
        .gap(16.0)
        .child(header);

    if let Some(err) = &s.save_error {
        content = content.child(
            el().key("connections-save-error")
                .w_full()
                .padding(space::S3)
                .radius(radius::SM)
                .fill(oklch(0.32, 0.12, 25.0))
                .border(1.0, oklch(0.65, 0.18, 25.0))
                .child(
                    text(format!("Config save error: {err}"))
                        .key("connections-save-error-text")
                        .font(type_::LABEL)
                        .color(t.text),
                ),
        );
    }

    content = content
        .child(row_one)
        .child(row_two)
        .child(routing_rules_section(s, t));

    col()
        .key("connections-view")
        .grow(1.0)
        .h_full()
        .min_h(0.0)
        .padding(space::S6)
        .scroll(ScrollSpec::default())
        .child(content)
}

fn harness_card(s: &ScrollAppState, kind: HarnessKind, t: tok::Theme) -> El {
    let id = kind.id();
    let cfg = s.core.config().harness_config(kind);
    let availability = s.core.harness_availability(kind);
    let is_available = availability.is_some_and(HarnessAvailability::is_available);
    let status_text = availability
        .map(HarnessAvailability::status_label)
        .unwrap_or_else(|| "Unavailable · Not checked".into());

    let detail_path = match availability {
        Some(HarnessAvailability::Available { binary_path, .. }) if !binary_path.is_empty() => {
            Some(binary_path.as_str())
        }
        _ => None,
    };

    let dot_color = if is_available {
        available_color()
    } else {
        t.control_off
    };

    let toggle = row()
        .key(format!("harness-toggle-{id}"))
        .role("switch")
        .label(format!("Enable {}", kind.display_name()))
        .checked(cfg.enabled)
        .focusable(true)
        .center_y()
        .px(space::S2)
        .py(space::S1)
        .gap(space::S2)
        .radius(radius::SM)
        .fill(if cfg.enabled {
            available_color().alpha(0.20)
        } else {
            t.control_track
        })
        .border(
            1.0,
            if cfg.enabled {
                available_color().alpha(0.65)
            } else {
                t.card_border
            },
        )
        .motion(motion::SNAPPY)
        .on_press(move |state: &mut ScrollAppState| {
            state.toggle_harness(kind);
        })
        .child(
            el().key("toggle-dot")
                .size(8.0, 8.0)
                .radius(4.0)
                .fill(if cfg.enabled {
                    available_color()
                } else {
                    t.control_off
                })
                .a11y_hidden(),
        )
        .child(
            text(if cfg.enabled { "Enabled" } else { "Disabled" })
                .key("toggle-label")
                .font(type_::LABEL)
                .color(if cfg.enabled {
                    t.text
                } else {
                    t.text_secondary
                })
                .a11y_hidden(),
        );

    let card_header = row()
        .key(format!("harness-header-{id}"))
        .w_full()
        .center_y()
        .gap(space::S2)
        .child(
            el().key(format!("harness-dot-{id}"))
                .size(8.0, 8.0)
                .radius(4.0)
                .fill(dot_color)
                .a11y_hidden(),
        )
        .child(
            text(kind.display_name())
                .key(format!("harness-name-{id}"))
                .font(type_::TITLE)
                .color(t.text)
                .grow(1.0),
        )
        .child(toggle);

    let mut status_block = col()
        .key(format!("harness-status-block-{id}"))
        .gap(2.0)
        .child(
            text(status_text)
                .key(format!("harness-status-{id}"))
                .font(type_::MONO_CAPTION.mono())
                .color(if is_available {
                    available_color()
                } else {
                    t.text_secondary
                }),
        );

    if let Some(bin_path) = detail_path {
        status_block = status_block.child(
            text(bin_path)
                .key(format!("harness-path-{id}"))
                .font(type_::MONO_CAPTION.mono())
                .color(t.text_secondary),
        );
    }

    let binary_edit = s
        .binary_edits
        .get(&kind)
        .expect("binary_edit initialized for HarnessKind");
    let endpoint_edit = s
        .endpoint_edits
        .get(&kind)
        .expect("endpoint_edit initialized for HarnessKind");

    let binary_field = labeled_input(
        "Binary override",
        text_input(binary_edit, type_::BODY)
            .key(format!("harness-binary-{id}"))
            .label(format!("{} binary override", kind.display_name()))
            .single_line()
            .placeholder(
                format!("Auto-detect ({})", kind.default_binaries().join(" / ")),
                t.text_secondary,
            )
            .on_edit(move |state: &mut ScrollAppState| state.binary_edit_mut(kind))
            .on_input_change(move |state: &mut ScrollAppState, _tx: &mut Tx| {
                state.apply_binary_override(kind);
            })
            .on_submit(move |state: &mut ScrollAppState, _tx: &mut Tx| {
                state.apply_binary_override(kind);
            }),
        t,
    );

    let endpoint_field = labeled_input(
        "Local endpoint URL",
        text_input(endpoint_edit, type_::BODY)
            .key(format!("harness-endpoint-{id}"))
            .label(format!("{} local endpoint URL", kind.display_name()))
            .single_line()
            .placeholder("Optional (e.g. http://127.0.0.1:4096)", t.text_secondary)
            .on_edit(move |state: &mut ScrollAppState| state.endpoint_edit_mut(kind))
            .on_input_change(move |state: &mut ScrollAppState, _tx: &mut Tx| {
                state.apply_endpoint_override(kind);
            })
            .on_submit(move |state: &mut ScrollAppState, _tx: &mut Tx| {
                state.apply_endpoint_override(kind);
            }),
        t,
    );

    col()
        .key(format!("harness-card-{id}"))
        .grow(1.0)
        .padding(16.0)
        .gap(space::S3)
        .radius(radius::MD)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(card_header)
        .child(status_block)
        .child(binary_field)
        .child(endpoint_field)
}

fn routing_rules_section(s: &ScrollAppState, t: tok::Theme) -> El {
    let mut section = col()
        .key("routing-rules-section")
        .w_full()
        .padding(16.0)
        .gap(space::S3)
        .radius(radius::MD)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(
            col()
                .key("routing-rules-header")
                .gap(2.0)
                .child(
                    text("Space Directory Routing")
                        .key("routing-rules-title")
                        .font(type_::TITLE)
                        .color(t.text),
                )
                .child(
                    text("Comma-separated directory prefixes per Space. Longest matching prefix wins; unmatched Sessions default to Home.")
                        .key("routing-rules-subtitle")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        );

    for sp in s.core.spaces() {
        let space_id = sp.id.clone();
        let space_id_edit = space_id.clone();
        let space_id_change = space_id.clone();
        let space_id_submit = space_id.clone();
        let accent = accent_color(sp.accent);
        let edit = s
            .routing_edits
            .get(&space_id)
            .expect("routing_edit initialized for Space");

        let field = text_input(edit, type_::BODY)
            .key(format!("routing-prefixes-{}", space_id.as_str()))
            .label(format!("{} Space directory routing prefixes", sp.name))
            .single_line()
            .placeholder(
                if space_id.as_str() == "work" {
                    "/Users/you/work, /Users/you/company"
                } else {
                    "/Users/you/personal (unmatched defaults here)"
                },
                t.text_secondary,
            )
            .on_edit(move |state: &mut ScrollAppState| state.routing_edit_mut(&space_id_edit))
            .on_input_change(move |state: &mut ScrollAppState, _tx: &mut Tx| {
                state.apply_routing_prefixes(&space_id_change);
            })
            .on_submit(move |state: &mut ScrollAppState, _tx: &mut Tx| {
                state.apply_routing_prefixes(&space_id_submit);
            });

        let space_row = row()
            .key(format!("routing-row-{}", space_id.as_str()))
            .w_full()
            .center_y()
            .gap(space::S3)
            .child(
                row()
                    .key(format!("routing-space-label-{}", space_id.as_str()))
                    .w(96.0)
                    .center_y()
                    .gap(space::S2)
                    .child(
                        el().key("dot")
                            .size(8.0, 8.0)
                            .radius(4.0)
                            .fill(accent)
                            .a11y_hidden(),
                    )
                    .child(
                        text(sp.name.as_str())
                            .key("name")
                            .font(type_::LABEL)
                            .color(t.text),
                    ),
            )
            .child(
                el().key(format!("routing-input-wrap-{}", space_id.as_str()))
                    .grow(1.0)
                    .px(space::S2)
                    .py(space::S2)
                    .radius(radius::SM)
                    .fill(t.control_track)
                    .border(1.0, t.card_border)
                    .child(field),
            );

        section = section.child(space_row);
    }

    section
}

fn labeled_input(label: &str, input: El, t: tok::Theme) -> El {
    col()
        .w_full()
        .gap(4.0)
        .child(text(label).font(type_::LABEL).color(t.text_secondary))
        .child(
            el().w_full()
                .px(space::S2)
                .py(space::S2)
                .radius(radius::SM)
                .fill(t.control_track)
                .border(1.0, t.card_border)
                .child(input),
        )
}
