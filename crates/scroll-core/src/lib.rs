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
    HarnessKind, RoutingRule, ScrollConfig, SessionEvent, SessionId, SessionStatus, SessionSummary,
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
                        id: WidgetId::new("home-agents"),
                        title: "Agents".into(),
                        value: "0 active".into(),
                        detail: "Idle · ready for personal tasks".into(),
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
                        "Panes for personal agent sessions, notes, and tools will mount here."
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
                        id: WidgetId::new("work-agents"),
                        title: "Agents".into(),
                        value: "0 running".into(),
                        detail: "Idle · ready for engineering tasks".into(),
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
                        "Panes for coding agent sessions, terminals, and repos will mount here."
                            .into(),
                }],
            },
        },
    ]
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
}
