#![forbid(unsafe_code)]

//! Domain model and state transitions for Scroll.
//!
//! Vocabulary follows `GLOSSARY.md`:
//! - **Space**: top-level isolated context (e.g. Home, Work) owning a single **Board**.
//! - **Board**: dashboard surface holding **Widgets** and **Panes**.
//! - **Widget**: compact, glanceable card.
//! - **Pane**: rich, interactive surface.

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppState {
    spaces: Vec<Space>,
    active_space: usize,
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

    /// Selects a Space by zero-based index. Out-of-range indices are silent no-ops.
    /// Returns `true` if the active Space changed.
    pub fn select_space_by_index(&mut self, index: usize) -> bool {
        if index >= self.spaces.len() || index == self.active_space {
            return false;
        }
        self.active_space = index;
        true
    }

    /// Selects a Space by its [`SpaceId`]. Unknown IDs are silent no-ops.
    /// Returns `true` if the active Space changed.
    pub fn select_space_by_id(&mut self, id: &SpaceId) -> bool {
        let Some(index) = self.spaces.iter().position(|space| &space.id == id) else {
            return false;
        };
        self.select_space_by_index(index)
    }

    /// Cycles to the next Space, wrapping from the last back to the first.
    /// Returns `true` if the active Space changed.
    pub fn next_space(&mut self) -> bool {
        if self.spaces.len() <= 1 {
            return false;
        }
        self.active_space = (self.active_space + 1) % self.spaces.len();
        true
    }

    /// Cycles to the previous Space, wrapping from the first back to the last.
    /// Returns `true` if the active Space changed.
    pub fn prev_space(&mut self) -> bool {
        if self.spaces.len() <= 1 {
            return false;
        }
        self.active_space = (self.active_space + self.spaces.len() - 1) % self.spaces.len();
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
}
