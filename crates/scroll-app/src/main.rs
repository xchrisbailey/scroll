#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::Arc;

use rune::tok::{self, TextStyle, motion, radius, space, type_};
use rune::{
    Align, App, AppSpec, Color, ColorScheme, Cx, El, Key, KeyEvent, Tx, WindowOptions, col, el,
    oklch, row, text,
};
use scroll_core::{ActiveSurface, HarnessKind, Pane, Space, SpaceAccent, Widget};
use scroll_harness::{HarnessRegistry, config::default_config_path};

mod connections;
mod sessions;
mod state;

use connections::connections_surface;
use sessions::{new_session_pane, session_pane, sessions_widget};
use state::ScrollAppState;

const WINDOW_SIZE: (f32, f32) = (1280.0, 800.0);
const MIN_WINDOW_SIZE: (f32, f32) = (800.0, 520.0);
const HEADING_TYPE: TextStyle = TextStyle::new(22.0, 650.0);
const METRIC_TYPE: TextStyle = TextStyle::new(20.0, 600.0);

pub(crate) fn accent_color(accent: SpaceAccent) -> Color {
    match accent {
        SpaceAccent::Amber => oklch(0.76, 0.15, 65.0),
        SpaceAccent::Indigo => oklch(0.68, 0.16, 265.0),
    }
}

fn handle_key_capture(s: &mut ScrollAppState, ev: &KeyEvent, _tx: &mut Tx) -> bool {
    match &ev.key {
        Key::Command(c) if ('1'..='9').contains(c) && !ev.mods.shift && !ev.mods.alt => {
            let index = (*c as usize) - ('1' as usize);
            s.core.select_space_by_index(index);
            true
        }
        Key::Command('[') if !ev.mods.shift && !ev.mods.alt => {
            s.core.prev_space();
            true
        }
        Key::Command(']') if !ev.mods.shift && !ev.mods.alt => {
            s.core.next_space();
            true
        }
        Key::Tab if ev.mods.ctrl && !ev.mods.alt => {
            if ev.mods.shift {
                s.core.prev_space();
            } else {
                s.core.next_space();
            }
            true
        }
        _ => false,
    }
}

fn view(s: &ScrollAppState, _cx: &mut Cx<ScrollAppState>) -> El {
    let t = tok::theme(true);
    let active = s.core.active_space();
    let accent = accent_color(active.accent);

    let main_surface = match s.core.active_surface() {
        ActiveSurface::Board => board_surface(s, active, accent, t),
        ActiveSurface::Connections => connections_surface(s, t),
    };

    row()
        .key("scroll-root")
        .w_full()
        .h_full()
        .fill(t.bg)
        .child(space_rail(s, t))
        .child(main_surface)
}

fn space_rail(s: &ScrollAppState, t: tok::Theme) -> El {
    let mut rail = col()
        .key("space-rail")
        .role("tablist")
        .label("Spaces")
        .w(84.0)
        .h_full()
        .padding(space::S3)
        .gap(space::S3)
        .fill(t.card)
        .border(1.0, t.card_border);

    let brand = col()
        .key("brand-mark")
        .w_full()
        .center()
        .py(space::S2)
        .gap(4.0)
        .child(
            text("SCROLL")
                .key("brand-label")
                .font(type_::MONO_CAPTION.mono())
                .color(t.text_secondary),
        );

    rail = rail.child(brand);

    let connections_open = s.core.is_connections_open();

    for (index, sp) in s.core.spaces().iter().enumerate() {
        let selected = !connections_open && index == s.core.active_index();
        let accent = accent_color(sp.accent);
        let shortcut = format!("⌘{}", index + 1);

        let badge = el()
            .key(format!("space-badge-{}", sp.id.as_str()))
            .size(40.0, 40.0)
            .center()
            .radius(radius::MD)
            .fill(if selected {
                accent.alpha(0.22)
            } else {
                t.control_track
            })
            .border(
                if selected { 1.5 } else { 1.0 },
                if selected { accent } else { t.card_border },
            )
            .motion(motion::SNAPPY)
            .child(
                text(sp.badge.as_str())
                    .key("letter")
                    .font(type_::TITLE)
                    .color(if selected { accent } else { t.text_secondary })
                    .a11y_hidden(),
            );

        let item = col()
            .key(format!("space-{}", sp.id.as_str()))
            .role("tab")
            .label(format!("{} Space", sp.name))
            .checked(selected)
            .focusable(true)
            .w_full()
            .center()
            .py(space::S2)
            .gap(4.0)
            .radius(radius::MD)
            .hover(if selected {
                Color::TRANSPARENT
            } else {
                t.hover
            })
            .on_press(move |state: &mut ScrollAppState| {
                state.core.select_space_by_index(index);
            })
            .child(badge)
            .child(
                text(sp.name.as_str())
                    .key("name")
                    .font(type_::LABEL)
                    .color(if selected { t.text } else { t.text_secondary })
                    .a11y_hidden(),
            )
            .child(
                text(shortcut)
                    .key("shortcut")
                    .font(type_::MONO_CAPTION.mono())
                    .color(t.text_secondary.alpha(0.75))
                    .a11y_hidden(),
            );

        rail = rail.child(item);
    }

    let connections_accent = oklch(0.72, 0.14, 195.0);
    let connections_badge = el()
        .key("nav-connections-badge")
        .size(40.0, 40.0)
        .center()
        .radius(radius::MD)
        .fill(if connections_open {
            connections_accent.alpha(0.22)
        } else {
            t.control_track
        })
        .border(
            if connections_open { 1.5 } else { 1.0 },
            if connections_open {
                connections_accent
            } else {
                t.card_border
            },
        )
        .motion(motion::SNAPPY)
        .child(
            text(format!("{}/{}", s.enabled_count(), HarnessKind::ALL.len()))
                .key("count")
                .font(type_::MONO_CAPTION.mono())
                .color(if connections_open {
                    connections_accent
                } else {
                    t.text_secondary
                })
                .a11y_hidden(),
        );

    let connections_item = col()
        .key("nav-connections")
        .role("tab")
        .label("Connections")
        .checked(connections_open)
        .focusable(true)
        .w_full()
        .center()
        .py(space::S2)
        .gap(4.0)
        .radius(radius::MD)
        .hover(if connections_open {
            Color::TRANSPARENT
        } else {
            t.hover
        })
        .on_press(|state: &mut ScrollAppState| {
            state.core.open_connections();
        })
        .child(connections_badge)
        .child(
            text("Harnesses")
                .key("label")
                .font(type_::LABEL)
                .color(if connections_open {
                    t.text
                } else {
                    t.text_secondary
                })
                .a11y_hidden(),
        );

    rail = rail.child(el().key("rail-spacer").grow(1.0));
    rail = rail.child(connections_item);

    rail
}

fn board_surface(s: &ScrollAppState, active: &Space, accent: Color, t: tok::Theme) -> El {
    let counts = s.core.session_counts_for_space(&active.id);
    let header = row()
        .key("board-header")
        .w_full()
        .center_y()
        .gap(space::S3)
        .child(
            el().key("board-accent-dot")
                .size(10.0, 10.0)
                .radius(5.0)
                .fill(accent)
                .motion(motion::SNAPPY)
                .a11y_hidden(),
        )
        .child(
            col()
                .key("board-heading")
                .grow(1.0)
                .gap(2.0)
                .child(
                    text(active.name.as_str())
                        .key("board-title")
                        .font(HEADING_TYPE)
                        .color(t.text),
                )
                .child(
                    text(format!(
                        "{} Space · {} sessions · {} widgets",
                        active.name,
                        counts.total,
                        active.board.widgets.len() + 1,
                    ))
                    .key("board-subtitle")
                    .font(type_::LABEL)
                    .color(t.text_secondary),
                ),
        )
        .child(
            el().key("new-session-button")
                .role("button")
                .label("New Session")
                .focusable(true)
                .px(space::S3)
                .py(space::S1)
                .radius(radius::SM)
                .fill(accent.alpha(0.22))
                .border(1.0, accent.alpha(0.65))
                .hover(accent.alpha(0.32))
                .on_press(|state: &mut ScrollAppState| {
                    state.open_new_session();
                })
                .child(
                    text("+ New Session")
                        .key("new-session-button-text")
                        .font(type_::LABEL)
                        .color(t.text),
                ),
        )
        .child(
            el().key("shortcut-hint")
                .px(space::S3)
                .py(space::S1)
                .radius(radius::SM)
                .fill(accent.alpha(0.14))
                .border(1.0, accent.alpha(0.35))
                .child(
                    text("⌘1 / ⌘2 · ⌃Tab · ⌘[ / ⌘]")
                        .key("shortcut-hint-text")
                        .font(type_::MONO_CAPTION.mono())
                        .color(accent),
                ),
        );

    let mut widgets_row = row()
        .key("board-widgets")
        .w_full()
        .gap(16.0)
        .child(sessions_widget(s, active, accent, t));
    for widget in &active.board.widgets {
        widgets_row = widgets_row.child(widget_card(widget, accent, t));
    }

    let mut panes_col = col()
        .key("board-panes")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(16.0);
    if s.is_new_session_open() {
        panes_col = panes_col.child(new_session_pane(s, accent, t));
    } else if let Some(selected_session) = s.core.selected_session_for_space(&active.id) {
        panes_col = panes_col.child(session_pane(s, selected_session, accent, t));
    } else {
        for pane in &active.board.panes {
            panes_col = panes_col.child(pane_surface(pane, accent, t));
        }
    }

    col()
        .key(format!("board-{}", active.id.as_str()))
        .grow(1.0)
        .h_full()
        .min_h(0.0)
        .padding(space::S6)
        .gap(20.0)
        .child(header)
        .child(widgets_row)
        .child(panes_col)
}

fn widget_card(widget: &Widget, accent: Color, t: tok::Theme) -> El {
    col()
        .key(format!("widget-{}", widget.id.as_str()))
        .grow(1.0)
        .padding(16.0)
        .gap(space::S2)
        .radius(radius::MD)
        .fill(t.card)
        .border(1.0, t.card_border)
        .child(
            row()
                .key("widget-header")
                .w_full()
                .center_y()
                .gap(space::S2)
                .child(
                    el().key("widget-dot")
                        .size(6.0, 6.0)
                        .radius(3.0)
                        .fill(accent)
                        .a11y_hidden(),
                )
                .child(
                    text(widget.title.as_str())
                        .key("widget-title")
                        .font(type_::LABEL)
                        .color(t.text_secondary),
                ),
        )
        .child(
            text(widget.value.as_str())
                .key("widget-value")
                .font(METRIC_TYPE)
                .color(t.text),
        )
        .child(
            text(widget.detail.as_str())
                .key("widget-detail")
                .font(type_::LABEL)
                .color(t.text_secondary),
        )
}

fn pane_surface(pane: &Pane, accent: Color, t: tok::Theme) -> El {
    let header = row()
        .key("pane-header")
        .w_full()
        .px(16.0)
        .py(space::S3)
        .center_y()
        .gap(space::S2)
        .border(1.0, t.card_border)
        .child(
            text(pane.title.as_str())
                .key("pane-title")
                .font(type_::TITLE)
                .color(t.text),
        )
        .child(
            text(pane.subtitle.as_str())
                .key("pane-subtitle")
                .font(type_::MONO_CAPTION.mono())
                .color(accent)
                .align(Align::End)
                .grow(1.0),
        );

    let body = col()
        .key("pane-body")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .center()
        .padding(space::S6)
        .child(
            text(pane.placeholder.as_str())
                .key("pane-placeholder")
                .font(type_::BODY)
                .color(t.text_secondary),
        );

    col()
        .key(format!("pane-{}", pane.id.as_str()))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .radius(radius::MD)
        .fill(t.card)
        .border(1.0, accent.alpha(0.30))
        .child(header)
        .child(body)
}

fn build_app() -> App<ScrollAppState> {
    build_app_with(
        default_config_path(),
        HarnessRegistry::with_default_adapters(),
    )
}

fn default_app_state() -> ScrollAppState {
    ScrollAppState::load(
        default_config_path(),
        Arc::new(HarnessRegistry::with_default_adapters()),
    )
}

fn build_app_with(config_path: PathBuf, registry: HarnessRegistry) -> App<ScrollAppState> {
    let registry = Arc::new(registry);

    let spec = AppSpec::<ScrollAppState> {
        scenes: &[
            ("home", |_| {}),
            ("work", |s| {
                s.core.select_space_by_index(1);
            }),
            ("connections", |s| {
                s.core.open_connections();
            }),
        ],
        ..AppSpec::new("Scroll", WINDOW_SIZE, default_app_state, view)
    };

    App::new(spec)
        .init(move || ScrollAppState::load(config_path, registry))
        .color_scheme(ColorScheme::Dark)
        .window_options(WindowOptions {
            min_size: Some(MIN_WINDOW_SIZE),
            resizable: true,
            ..Default::default()
        })
        .on_key_capture(handle_key_capture)
}

fn main() {
    rune::prewarm_gpu();
    rune::set_app_id("dev.scroll.app");
    let app = build_app();
    let handle = app.handle();
    std::thread::spawn(move || {
        let mut ticks: u64 = 0;
        loop {
            std::thread::sleep(std::time::Duration::from_millis(250));
            ticks = ticks.wrapping_add(1);
            let should_discover = ticks.is_multiple_of(12);
            handle.update_if(move |state, _tx| {
                let mut changed = state.poll_harness_events();
                if should_discover {
                    changed |= state.refresh_sessions();
                }
                changed
            });
        }
    });
    app.run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Mods, Runtime};
    use scroll_core::{HarnessAvailability, HarnessConfig, HarnessKind, SpaceId};
    use scroll_harness::{HarnessAdapter, HarnessRegistry};

    struct FakeHarnessAdapter {
        kind: HarnessKind,
        availability: HarnessAvailability,
    }

    impl HarnessAdapter for FakeHarnessAdapter {
        fn kind(&self) -> HarnessKind {
            self.kind
        }

        fn detect(&self, config: &HarnessConfig) -> HarnessAvailability {
            if let Some(bin) = config.binary_override.as_deref().filter(|s| !s.is_empty()) {
                return HarnessAvailability::Available {
                    binary_path: bin.to_string(),
                    version: Some("override-1.0".into()),
                    endpoint: config.endpoint_override.clone(),
                };
            }
            if let Some(ep) = config
                .endpoint_override
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                return HarnessAvailability::Available {
                    binary_path: String::new(),
                    version: None,
                    endpoint: Some(ep.to_string()),
                };
            }
            self.availability.clone()
        }
    }

    fn fake_registry() -> HarnessRegistry {
        HarnessRegistry::from_adapters(vec![
            Box::new(FakeHarnessAdapter {
                kind: HarnessKind::ClaudeCode,
                availability: HarnessAvailability::Available {
                    binary_path: "/fake/bin/claude".into(),
                    version: Some("2.1.333".into()),
                    endpoint: None,
                },
            }),
            Box::new(FakeHarnessAdapter {
                kind: HarnessKind::Antigravity,
                availability: HarnessAvailability::Available {
                    binary_path: "/fake/bin/agy".into(),
                    version: Some("1.5.22".into()),
                    endpoint: None,
                },
            }),
            Box::new(FakeHarnessAdapter {
                kind: HarnessKind::Codex,
                availability: HarnessAvailability::Unavailable {
                    reason: "'codex' not found in PATH".into(),
                },
            }),
            Box::new(FakeHarnessAdapter {
                kind: HarnessKind::OpenCode,
                availability: HarnessAvailability::Unavailable {
                    reason: "'opencode' not found in PATH".into(),
                },
            }),
        ])
    }

    fn click_key(rt: &mut Runtime<ScrollAppState>, key: &str) {
        let (x, y) = rt
            .find(key)
            .unwrap_or_else(|| panic!("expected element with key '{key}'"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
    }

    fn type_text(rt: &mut Runtime<ScrollAppState>, text_str: &str) {
        rt.key(KeyEvent {
            key: Key::Text(text_str.into()),
            mods: Mods::default(),
        });
        rt.frame(1.0 / 60.0);
    }

    fn test_runtime() -> (tempfile::TempDir, Runtime<ScrollAppState>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("config.toml");
        let mut rt = build_app_with(config_path, fake_registry())
            .headless_runtime(WINDOW_SIZE, Env::new(true, 2.0));
        rt.frame(0.0);
        (dir, rt)
    }

    #[test]
    fn launches_in_home_space_and_clicking_work_switches_board() {
        let (_dir, mut rt) = test_runtime();

        assert_eq!(rt.state.core.active_space().id, SpaceId::new("home"));
        assert!(rt.find("board-home").is_some());
        assert!(rt.find("widget-home-focus").is_some());
        assert!(rt.find("pane-home-primary").is_some());
        assert!(rt.find("board-work").is_none());

        click_key(&mut rt, "space-work");

        assert_eq!(rt.state.core.active_space().id, SpaceId::new("work"));
        assert!(rt.find("board-work").is_some());
        assert!(rt.find("widget-work-sprint").is_some());
        assert!(rt.find("pane-work-primary").is_some());
        assert!(rt.find("board-home").is_none());
    }

    #[test]
    fn keyboard_shortcuts_switch_and_wrap_spaces() {
        let (_dir, mut rt) = test_runtime();

        // Cmd+2 switches to Work.
        rt.key(KeyEvent {
            key: Key::Command('2'),
            mods: Mods {
                cmd: true,
                ..Mods::default()
            },
        });
        rt.frame(0.0);
        assert_eq!(rt.state.core.active_space().id, SpaceId::new("work"));

        // Out-of-range Cmd+9 is a silent no-op.
        rt.key(KeyEvent {
            key: Key::Command('9'),
            mods: Mods {
                cmd: true,
                ..Mods::default()
            },
        });
        rt.frame(0.0);
        assert_eq!(rt.state.core.active_space().id, SpaceId::new("work"));

        // Ctrl+Tab wraps from Work back to Home.
        rt.key(KeyEvent {
            key: Key::Tab,
            mods: Mods {
                ctrl: true,
                ..Mods::default()
            },
        });
        rt.frame(0.0);
        assert_eq!(rt.state.core.active_space().id, SpaceId::new("home"));

        // Cmd+[ wraps backwards from Home to Work.
        rt.key(KeyEvent {
            key: Key::Command('['),
            mods: Mods {
                cmd: true,
                ..Mods::default()
            },
        });
        rt.frame(0.0);
        assert_eq!(rt.state.core.active_space().id, SpaceId::new("work"));

        // Cmd+] wraps forwards from Work to Home.
        rt.key(KeyEvent {
            key: Key::Command(']'),
            mods: Mods {
                cmd: true,
                ..Mods::default()
            },
        });
        rt.frame(0.0);
        assert_eq!(rt.state.core.active_space().id, SpaceId::new("home"));
    }

    #[test]
    fn connections_surface_shows_harnesses_toggles_edits_overrides_and_persists_across_restarts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("scroll").join("config.toml");

        let mut rt = build_app_with(config_path.clone(), fake_registry())
            .headless_runtime(WINDOW_SIZE, Env::new(true, 2.0));
        rt.frame(0.0);

        // First launch auto-seeds config from local detection.
        assert!(config_path.exists());
        assert!(
            rt.state
                .core
                .config()
                .harness_config(HarnessKind::ClaudeCode)
                .enabled
        );
        assert!(
            rt.state
                .core
                .config()
                .harness_config(HarnessKind::Antigravity)
                .enabled
        );
        assert!(
            !rt.state
                .core
                .config()
                .harness_config(HarnessKind::Codex)
                .enabled
        );
        assert!(
            !rt.state
                .core
                .config()
                .harness_config(HarnessKind::OpenCode)
                .enabled
        );

        // Open Connections from the left rail.
        click_key(&mut rt, "nav-connections");
        assert!(rt.state.core.is_connections_open());
        assert!(rt.find("connections-view").is_some());
        assert!(rt.find("board-home").is_none());

        for kind in HarnessKind::ALL {
            assert!(rt.find(&format!("harness-card-{}", kind.id())).is_some());
            assert!(rt.find(&format!("harness-status-{}", kind.id())).is_some());
        }

        // Toggle Claude Code off and Codex on.
        click_key(&mut rt, "harness-toggle-claude-code");
        click_key(&mut rt, "harness-toggle-codex");
        assert!(
            !rt.state
                .core
                .config()
                .harness_config(HarnessKind::ClaudeCode)
                .enabled
        );
        assert!(
            rt.state
                .core
                .config()
                .harness_config(HarnessKind::Codex)
                .enabled
        );

        // Edit binary override for Codex and endpoint override for OpenCode.
        click_key(&mut rt, "harness-binary-codex");
        type_text(&mut rt, "/opt/custom/codex");
        assert_eq!(
            rt.state
                .core
                .config()
                .harness_config(HarnessKind::Codex)
                .binary_override
                .as_deref(),
            Some("/opt/custom/codex")
        );

        click_key(&mut rt, "harness-endpoint-opencode");
        type_text(&mut rt, "http://127.0.0.1:4096");
        assert_eq!(
            rt.state
                .core
                .config()
                .harness_config(HarnessKind::OpenCode)
                .endpoint_override
                .as_deref(),
            Some("http://127.0.0.1:4096")
        );

        // Edit Work Space directory prefix routing rules.
        click_key(&mut rt, "routing-prefixes-work");
        type_text(&mut rt, "/Users/dev/work, /Users/dev/corp");
        assert_eq!(
            rt.state
                .core
                .config()
                .route_directory("/Users/dev/work/api"),
            SpaceId::new("work")
        );
        assert_eq!(
            rt.state
                .core
                .config()
                .route_directory("/Users/dev/corp/app"),
            SpaceId::new("work")
        );
        assert_eq!(
            rt.state
                .core
                .config()
                .route_directory("/Users/dev/personal"),
            SpaceId::new("home")
        );

        // Clicking Home in the left rail returns to the Home Board.
        click_key(&mut rt, "space-home");
        assert!(!rt.state.core.is_connections_open());
        assert!(rt.find("board-home").is_some());

        // Reload in a fresh runtime to verify persistence across restarts.
        let mut rt2 = build_app_with(config_path, fake_registry())
            .headless_runtime(WINDOW_SIZE, Env::new(true, 2.0));
        rt2.frame(0.0);

        let reloaded = rt2.state.core.config();
        assert!(!reloaded.harness_config(HarnessKind::ClaudeCode).enabled);
        assert!(reloaded.harness_config(HarnessKind::Antigravity).enabled);
        assert!(reloaded.harness_config(HarnessKind::Codex).enabled);
        assert_eq!(
            reloaded
                .harness_config(HarnessKind::Codex)
                .binary_override
                .as_deref(),
            Some("/opt/custom/codex")
        );
        assert_eq!(
            reloaded
                .harness_config(HarnessKind::OpenCode)
                .endpoint_override
                .as_deref(),
            Some("http://127.0.0.1:4096")
        );
        assert_eq!(
            reloaded.route_directory("/Users/dev/work/api"),
            SpaceId::new("work")
        );
        assert_eq!(
            reloaded.route_directory("/Users/dev/corp/app"),
            SpaceId::new("work")
        );
    }

    #[test]
    fn sessions_route_to_spaces_highlight_attention_move_with_persistence_and_stream_in_session_pane()
     {
        use scroll_core::{
            RoutingRule, ScrollConfig, SessionEvent, SessionId, SessionStatus, SessionSummary,
        };
        use scroll_harness::config::save_config;
        use std::sync::Mutex;

        struct StreamingFakeAdapter {
            kind: HarnessKind,
            sessions: Vec<SessionSummary>,
            queued_events: Arc<Mutex<Vec<SessionEvent>>>,
        }

        impl HarnessAdapter for StreamingFakeAdapter {
            fn kind(&self) -> HarnessKind {
                self.kind
            }

            fn detect(&self, _config: &HarnessConfig) -> HarnessAvailability {
                HarnessAvailability::Available {
                    binary_path: format!("/fake/{}", self.kind.id()),
                    version: Some("1.0.0".into()),
                    endpoint: None,
                }
            }

            fn discover_sessions(
                &self,
                _config: &HarnessConfig,
            ) -> scroll_harness::HarnessResult<Vec<SessionSummary>> {
                Ok(self.sessions.clone())
            }

            fn poll_events(&self) -> Vec<SessionEvent> {
                std::mem::take(&mut *self.queued_events.lock().expect("lock"))
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("scroll").join("config.toml");

        // Pre-seed config with Work directory rule and Claude Code enabled, Codex disabled.
        let mut initial_cfg = ScrollConfig::default();
        initial_cfg.set_harness_enabled(HarnessKind::ClaudeCode, true);
        initial_cfg.set_harness_enabled(HarnessKind::Codex, false);
        initial_cfg.routing_rules.push(RoutingRule {
            space_id: SpaceId::new("work"),
            directory_prefix: "/Users/dev/work".into(),
        });
        save_config(&config_path, &initial_cfg).expect("save initial config");

        let claude_events = Arc::new(Mutex::new(Vec::<SessionEvent>::new()));
        let make_registry = |events: Arc<Mutex<Vec<SessionEvent>>>| {
            HarnessRegistry::from_adapters(vec![
                Box::new(StreamingFakeAdapter {
                    kind: HarnessKind::ClaudeCode,
                    sessions: vec![
                        SessionSummary {
                            id: SessionId::new("home-1"),
                            harness: HarnessKind::ClaudeCode,
                            title: "Personal blog".into(),
                            cwd: Some("/Users/dev/personal/blog".into()),
                            status: SessionStatus::Idle,
                            updated_at_epoch_ms: Some(100),
                        },
                        SessionSummary {
                            id: SessionId::new("work-1"),
                            harness: HarnessKind::ClaudeCode,
                            title: "Refactor API".into(),
                            cwd: Some("/Users/dev/work/api".into()),
                            status: SessionStatus::Running,
                            updated_at_epoch_ms: Some(200),
                        },
                        SessionSummary {
                            id: SessionId::new("work-2"),
                            harness: HarnessKind::ClaudeCode,
                            title: "Deploy prod".into(),
                            cwd: Some("/Users/dev/work/deploy".into()),
                            status: SessionStatus::WaitingForApproval,
                            updated_at_epoch_ms: Some(150),
                        },
                    ],
                    queued_events: events,
                }),
                Box::new(StreamingFakeAdapter {
                    kind: HarnessKind::Codex,
                    sessions: vec![SessionSummary {
                        id: SessionId::new("disabled-1"),
                        harness: HarnessKind::Codex,
                        title: "Hidden Codex".into(),
                        cwd: Some("/Users/dev/work/hidden".into()),
                        status: SessionStatus::Running,
                        updated_at_epoch_ms: Some(300),
                    }],
                    queued_events: Arc::new(Mutex::new(Vec::new())),
                }),
            ])
        };

        let mut rt = build_app_with(config_path.clone(), make_registry(claude_events.clone()))
            .headless_runtime(WINDOW_SIZE, Env::new(true, 2.0));
        rt.frame(0.0);

        // Home Board shows only Home Sessions and no attention badge.
        assert!(rt.find("sessions-widget-home").is_some());
        assert!(rt.find("session-select-home-1").is_some());
        assert!(rt.find("session-select-work-1").is_none());
        assert!(rt.find("session-select-work-2").is_none());
        assert!(rt.find("session-select-disabled-1").is_none());
        assert!(rt.find("sessions-attention-badge-home").is_none());

        // Switch to Work Board: shows both Work Sessions, attention badge, and highlighted item.
        click_key(&mut rt, "space-work");
        assert!(rt.find("sessions-widget-work").is_some());
        assert!(rt.find("session-select-work-1").is_some());
        assert!(rt.find("session-select-work-2").is_some());
        assert!(rt.find("session-select-home-1").is_none());
        assert!(rt.find("session-select-disabled-1").is_none());
        assert!(rt.find("sessions-attention-badge-work").is_some());
        assert!(rt.find("session-attention-work-2").is_some());

        // Click work-2 to mount its read-only Session Pane.
        click_key(&mut rt, "session-select-work-2");
        assert!(rt.find("session-pane-work-2").is_some());
        assert!(rt.find("session-pane-title").is_some());
        assert!(rt.find("session-pane-status").is_some());

        // Stream live transcript, tool call, and error events from the fake adapter.
        {
            let mut q = claude_events.lock().expect("lock");
            q.push(SessionEvent::UserMessage {
                session_id: SessionId::new("work-2"),
                harness: HarnessKind::ClaudeCode,
                text: "Ship release".into(),
            });
            q.push(SessionEvent::AssistantMessageDelta {
                session_id: SessionId::new("work-2"),
                harness: HarnessKind::ClaudeCode,
                text: "Preparing ".into(),
            });
            q.push(SessionEvent::AssistantMessageCompleted {
                session_id: SessionId::new("work-2"),
                harness: HarnessKind::ClaudeCode,
                text: "Preparing release.".into(),
            });
            q.push(SessionEvent::ToolCallStarted {
                session_id: SessionId::new("work-2"),
                harness: HarnessKind::ClaudeCode,
                call_id: "c1".into(),
                tool_name: "deploy_cli".into(),
                summary: "Run deploy --dry-run".into(),
            });
            q.push(SessionEvent::ToolCallCompleted {
                session_id: SessionId::new("work-2"),
                harness: HarnessKind::ClaudeCode,
                call_id: "c1".into(),
                tool_name: "deploy_cli".into(),
                output: "Dry run ok".into(),
                is_error: false,
            });
            q.push(SessionEvent::Error {
                session_id: Some(SessionId::new("work-2")),
                harness: HarnessKind::ClaudeCode,
                message: "Auth token expired".into(),
            });
        }
        rt.update(|s, _tx| {
            s.poll_harness_events();
        });
        rt.frame(1.0 / 60.0);

        assert!(rt.find("session-entry-0").is_some());
        assert!(rt.find("session-entry-1").is_some());
        assert!(rt.find("session-entry-2").is_some());
        assert!(rt.find("session-entry-3").is_some());
        assert_eq!(
            rt.state
                .core
                .session(&SessionId::new("work-2"))
                .expect("session")
                .transcript
                .len(),
            4
        );

        // Closing Session Pane returns to the default Work Pane placeholder.
        click_key(&mut rt, "session-pane-close");
        assert!(rt.find("session-pane-work-2").is_none());
        assert!(rt.find("pane-work-primary").is_some());

        // Manually move work-1 from Work to Home.
        click_key(&mut rt, "session-move-work-1-to-home");
        assert!(rt.find("session-select-work-1").is_none());

        // Switch to Home Board: work-1 is now listed under Home.
        click_key(&mut rt, "space-home");
        assert!(rt.find("session-select-work-1").is_some());

        // Restart with a fresh runtime: persisted override keeps work-1 in Home.
        let mut rt2 = build_app_with(config_path, make_registry(Arc::new(Mutex::new(Vec::new()))))
            .headless_runtime(WINDOW_SIZE, Env::new(true, 2.0));
        rt2.frame(0.0);
        assert!(rt2.find("session-select-work-1").is_some());
        click_key(&mut rt2, "space-work");
        assert!(rt2.find("session-select-work-1").is_none());
    }

    #[derive(Default)]
    struct InteractiveFakeState {
        started: Vec<(String, String)>,
        sent: Vec<(scroll_core::SessionId, String)>,
        cancelled: Vec<scroll_core::SessionId>,
        approvals: Vec<(
            scroll_core::SessionId,
            String,
            scroll_core::ApprovalDecision,
        )>,
        events: Vec<scroll_core::SessionEvent>,
        next_session_num: usize,
    }

    struct InteractiveFakeAdapter {
        kind: HarnessKind,
        interactive_approvals: bool,
        discovered: Vec<scroll_core::SessionSummary>,
        state: Arc<std::sync::Mutex<InteractiveFakeState>>,
    }

    impl HarnessAdapter for InteractiveFakeAdapter {
        fn kind(&self) -> HarnessKind {
            self.kind
        }

        fn detect(&self, _config: &HarnessConfig) -> HarnessAvailability {
            HarnessAvailability::Available {
                binary_path: format!("/fake/{}", self.kind.id()),
                version: Some("1.0.0".into()),
                endpoint: None,
            }
        }

        fn supports_interactive_approvals(&self) -> bool {
            self.interactive_approvals
        }

        fn discover_sessions(
            &self,
            _config: &HarnessConfig,
        ) -> scroll_harness::HarnessResult<Vec<scroll_core::SessionSummary>> {
            Ok(self.discovered.clone())
        }

        fn start_session(
            &self,
            _config: &HarnessConfig,
            cwd: &str,
            prompt: &str,
        ) -> scroll_harness::HarnessResult<scroll_core::SessionSummary> {
            let mut st = self.state.lock().expect("lock");
            st.next_session_num += 1;
            let sid = scroll_core::SessionId::new(format!(
                "{}-new-{}",
                self.kind.id(),
                st.next_session_num
            ));
            st.started.push((cwd.to_string(), prompt.to_string()));
            st.events.push(scroll_core::SessionEvent::UserMessage {
                session_id: sid.clone(),
                harness: self.kind,
                text: prompt.to_string(),
            });
            st.events
                .push(scroll_core::SessionEvent::AssistantMessageDelta {
                    session_id: sid.clone(),
                    harness: self.kind,
                    text: "Starting work...".into(),
                });
            Ok(scroll_core::SessionSummary {
                id: sid,
                harness: self.kind,
                title: prompt.to_string(),
                cwd: Some(cwd.to_string()),
                status: scroll_core::SessionStatus::Running,
                updated_at_epoch_ms: Some(1000),
            })
        }

        fn send_prompt(
            &self,
            _config: &HarnessConfig,
            session_id: &scroll_core::SessionId,
            prompt: &str,
        ) -> scroll_harness::HarnessResult<()> {
            let mut st = self.state.lock().expect("lock");
            st.sent.push((session_id.clone(), prompt.to_string()));
            st.events.push(scroll_core::SessionEvent::UserMessage {
                session_id: session_id.clone(),
                harness: self.kind,
                text: prompt.to_string(),
            });
            st.events
                .push(scroll_core::SessionEvent::AssistantMessageDelta {
                    session_id: session_id.clone(),
                    harness: self.kind,
                    text: format!("Reply to: {prompt}"),
                });
            Ok(())
        }

        fn cancel_turn(
            &self,
            _config: &HarnessConfig,
            session_id: &scroll_core::SessionId,
        ) -> scroll_harness::HarnessResult<()> {
            let mut st = self.state.lock().expect("lock");
            st.cancelled.push(session_id.clone());
            st.events.push(scroll_core::SessionEvent::StatusChanged {
                session_id: session_id.clone(),
                harness: self.kind,
                status: scroll_core::SessionStatus::Idle,
            });
            Ok(())
        }

        fn respond_approval(
            &self,
            _config: &HarnessConfig,
            session_id: &scroll_core::SessionId,
            request_id: &str,
            decision: scroll_core::ApprovalDecision,
        ) -> scroll_harness::HarnessResult<()> {
            let mut st = self.state.lock().expect("lock");
            st.approvals
                .push((session_id.clone(), request_id.to_string(), decision.clone()));
            st.events.push(scroll_core::SessionEvent::ApprovalResolved {
                session_id: session_id.clone(),
                harness: self.kind,
                request_id: request_id.to_string(),
                decision,
            });
            Ok(())
        }

        fn poll_events(&self) -> Vec<scroll_core::SessionEvent> {
            std::mem::take(&mut self.state.lock().expect("lock").events)
        }
    }

    #[test]
    fn new_session_from_board_starts_routes_to_matching_space_and_opens_session_pane() {
        use scroll_core::{RoutingRule, ScrollConfig};
        use scroll_harness::config::save_config;
        use std::sync::Mutex;

        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("scroll").join("config.toml");

        let mut cfg = ScrollConfig::default();
        cfg.set_harness_enabled(HarnessKind::ClaudeCode, true);
        cfg.set_harness_enabled(HarnessKind::Antigravity, true);
        cfg.set_harness_enabled(HarnessKind::Codex, false);
        cfg.routing_rules.push(RoutingRule {
            space_id: SpaceId::new("work"),
            directory_prefix: "/Users/dev/work".into(),
        });
        save_config(&config_path, &cfg).expect("save config");

        let claude_state = Arc::new(Mutex::new(InteractiveFakeState::default()));
        let agy_state = Arc::new(Mutex::new(InteractiveFakeState::default()));

        let registry = HarnessRegistry::from_adapters(vec![
            Box::new(InteractiveFakeAdapter {
                kind: HarnessKind::ClaudeCode,
                interactive_approvals: true,
                discovered: Vec::new(),
                state: claude_state.clone(),
            }),
            Box::new(InteractiveFakeAdapter {
                kind: HarnessKind::Antigravity,
                interactive_approvals: false,
                discovered: Vec::new(),
                state: agy_state,
            }),
        ]);

        let mut rt = build_app_with(config_path, registry)
            .headless_runtime(WINDOW_SIZE, Env::new(true, 2.0));
        rt.frame(0.0);

        // Start on Home Board and open the New Session form.
        assert_eq!(rt.state.core.active_space().id, SpaceId::new("home"));
        click_key(&mut rt, "new-session-button");
        assert!(rt.find("new-session-form").is_some());

        // Enabled Harnesses appear in picker; disabled Harness does not.
        assert!(rt.find("new-session-harness-claude-code").is_some());
        assert!(rt.find("new-session-harness-antigravity").is_some());
        assert!(rt.find("new-session-harness-codex").is_none());

        // Pick Claude Code, fill cwd matching Work routing rule and prompt, then submit.
        click_key(&mut rt, "new-session-harness-claude-code");
        click_key(&mut rt, "new-session-cwd");
        type_text(&mut rt, "/Users/dev/work/service");
        click_key(&mut rt, "new-session-prompt");
        type_text(&mut rt, "Fix flaky test");
        click_key(&mut rt, "new-session-submit");

        // Adapter received Start command.
        {
            let st = claude_state.lock().expect("lock");
            assert_eq!(
                st.started,
                vec![("/Users/dev/work/service".into(), "Fix flaky test".into())]
            );
        }

        // Form closed, routed to Work Board, Session appears in Widget and opens in Session Pane.
        assert!(rt.find("new-session-form").is_none());
        assert_eq!(rt.state.core.active_space().id, SpaceId::new("work"));
        assert!(rt.find("board-work").is_some());
        assert!(rt.find("session-select-claude-code-new-1").is_some());
        assert!(rt.find("session-pane-claude-code-new-1").is_some());
    }

    #[test]
    fn session_pane_sends_follow_up_resumes_external_session_and_cancels_running_turn() {
        use scroll_core::{
            ScrollConfig, SessionId, SessionStatus, SessionSummary, TranscriptEntry,
        };
        use scroll_harness::config::save_config;
        use std::sync::Mutex;

        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("scroll").join("config.toml");

        let mut cfg = ScrollConfig::default();
        cfg.set_harness_enabled(HarnessKind::ClaudeCode, true);
        save_config(&config_path, &cfg).expect("save config");

        let claude_state = Arc::new(Mutex::new(InteractiveFakeState::default()));
        let ext_id = SessionId::new("ext-1");
        let registry = HarnessRegistry::from_adapters(vec![Box::new(InteractiveFakeAdapter {
            kind: HarnessKind::ClaudeCode,
            interactive_approvals: true,
            discovered: vec![SessionSummary {
                id: ext_id.clone(),
                harness: HarnessKind::ClaudeCode,
                title: "External session".into(),
                cwd: Some("/Users/dev/personal/app".into()),
                status: SessionStatus::Idle,
                updated_at_epoch_ms: Some(100),
            }],
            state: claude_state.clone(),
        })]);

        let mut rt = build_app_with(config_path, registry)
            .headless_runtime(WINDOW_SIZE, Env::new(true, 2.0));
        rt.frame(0.0);

        // Open the idle external Session in the Session Pane.
        click_key(&mut rt, "session-select-ext-1");
        assert!(rt.find("session-pane-ext-1").is_some());
        assert!(rt.find("session-pane-cancel").is_none());

        // Type a follow-up prompt in the composer and click Send.
        click_key(&mut rt, "session-prompt-input");
        type_text(&mut rt, "Resume and add tests");
        click_key(&mut rt, "session-prompt-send");

        // Adapter received send_prompt, Session is Running, transcript streamed, Cancel is visible.
        {
            let st = claude_state.lock().expect("lock");
            assert_eq!(
                st.sent,
                vec![(ext_id.clone(), "Resume and add tests".into())]
            );
        }
        let session = rt.state.core.session(&ext_id).expect("session");
        assert_eq!(session.summary.status, SessionStatus::Running);
        assert_eq!(session.transcript.len(), 2);
        assert!(rt.find("session-pane-cancel").is_some());

        // Click Cancel / Stop to interrupt the active turn.
        click_key(&mut rt, "session-pane-cancel");
        {
            let st = claude_state.lock().expect("lock");
            assert_eq!(st.cancelled, vec![ext_id.clone()]);
        }
        let session = rt.state.core.session(&ext_id).expect("session");
        assert_eq!(session.summary.status, SessionStatus::Idle);
        assert!(matches!(
            session.transcript.last(),
            Some(TranscriptEntry::AssistantMessage {
                streaming: false,
                ..
            })
        ));
        assert!(rt.find("session-pane-cancel").is_none());
    }

    #[test]
    fn session_pane_approves_denies_and_falls_back_to_passive_indicator_when_unsupported() {
        use scroll_core::{
            ApprovalDecision, ApprovalRequest, ScrollConfig, SessionEvent, SessionId,
            SessionStatus, SessionSummary,
        };
        use scroll_harness::config::save_config;
        use std::sync::Mutex;

        let dir = tempfile::tempdir().expect("tempdir");
        let config_path = dir.path().join("scroll").join("config.toml");

        let mut cfg = ScrollConfig::default();
        cfg.set_harness_enabled(HarnessKind::ClaudeCode, true);
        cfg.set_harness_enabled(HarnessKind::Antigravity, true);
        save_config(&config_path, &cfg).expect("save config");

        let claude_id = SessionId::new("claude-1");
        let agy_id = SessionId::new("agy-1");

        let claude_state = Arc::new(Mutex::new(InteractiveFakeState {
            events: vec![
                SessionEvent::ApprovalRequested(ApprovalRequest {
                    id: "req-approve".into(),
                    session_id: claude_id.clone(),
                    harness: HarnessKind::ClaudeCode,
                    tool_name: "bash".into(),
                    summary: "Run cargo test".into(),
                    command_or_args: Some("cargo test".into()),
                }),
                SessionEvent::ApprovalRequested(ApprovalRequest {
                    id: "req-deny".into(),
                    session_id: claude_id.clone(),
                    harness: HarnessKind::ClaudeCode,
                    tool_name: "bash".into(),
                    summary: "Delete build cache".into(),
                    command_or_args: Some("rm -rf target".into()),
                }),
            ],
            ..InteractiveFakeState::default()
        }));

        let agy_state = Arc::new(Mutex::new(InteractiveFakeState {
            events: vec![SessionEvent::ApprovalRequested(ApprovalRequest {
                id: "req-passive".into(),
                session_id: agy_id.clone(),
                harness: HarnessKind::Antigravity,
                tool_name: "deploy".into(),
                summary: "Run deploy script".into(),
                command_or_args: Some("./deploy.sh".into()),
            })],
            ..InteractiveFakeState::default()
        }));

        let registry = HarnessRegistry::from_adapters(vec![
            Box::new(InteractiveFakeAdapter {
                kind: HarnessKind::ClaudeCode,
                interactive_approvals: true,
                discovered: vec![SessionSummary {
                    id: claude_id.clone(),
                    harness: HarnessKind::ClaudeCode,
                    title: "Interactive session".into(),
                    cwd: Some("/Users/dev/personal/a".into()),
                    status: SessionStatus::WaitingForApproval,
                    updated_at_epoch_ms: Some(200),
                }],
                state: claude_state.clone(),
            }),
            Box::new(InteractiveFakeAdapter {
                kind: HarnessKind::Antigravity,
                interactive_approvals: false,
                discovered: vec![SessionSummary {
                    id: agy_id.clone(),
                    harness: HarnessKind::Antigravity,
                    title: "Passive approval session".into(),
                    cwd: Some("/Users/dev/personal/b".into()),
                    status: SessionStatus::WaitingForApproval,
                    updated_at_epoch_ms: Some(100),
                }],
                state: agy_state,
            }),
        ]);

        let mut rt = build_app_with(config_path, registry)
            .headless_runtime(WINDOW_SIZE, Env::new(true, 2.0));
        rt.frame(0.0);

        // Open interactive Claude Code Session: inline Approve & Deny buttons render.
        click_key(&mut rt, "session-select-claude-1");
        assert!(rt.find("approval-approve-req-approve").is_some());
        assert!(rt.find("approval-deny-req-approve").is_some());
        assert!(rt.find("approval-passive-req-approve").is_none());

        // Approve the first request and Deny the second request.
        click_key(&mut rt, "approval-approve-req-approve");
        assert!(rt.find("approval-approve-req-approve").is_none());
        click_key(&mut rt, "approval-deny-req-deny");
        assert!(rt.find("approval-deny-req-deny").is_none());

        {
            let st = claude_state.lock().expect("lock");
            assert_eq!(
                st.approvals,
                vec![
                    (
                        claude_id.clone(),
                        "req-approve".into(),
                        ApprovalDecision::ApproveOnce,
                    ),
                    (
                        claude_id.clone(),
                        "req-deny".into(),
                        ApprovalDecision::Deny { reason: None },
                    ),
                ]
            );
        }
        let claude_sess = rt.state.core.session(&claude_id).expect("claude session");
        assert!(claude_sess.pending_approvals.is_empty());
        assert_eq!(claude_sess.summary.status, SessionStatus::Running);

        // Open non-interactive Antigravity Session: passive fallback indicator only, no buttons.
        click_key(&mut rt, "session-select-agy-1");
        assert!(rt.find("approval-approve-req-passive").is_none());
        assert!(rt.find("approval-deny-req-passive").is_none());
        assert!(rt.find("approval-passive-req-passive").is_some());
    }
}
