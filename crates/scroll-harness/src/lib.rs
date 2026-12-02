#![forbid(unsafe_code)]

//! Harness adapters, local binary detection, and TOML configuration persistence.

pub(crate) mod acp;
mod adapter;
pub mod antigravity;
pub mod claude_code;
pub mod codex;
pub mod config;
pub mod detect;
mod error;
pub mod opencode;
pub(crate) mod util;

pub use adapter::{HarnessAdapter, HarnessRegistry};
pub use antigravity::AntigravityAdapter;
pub use claude_code::ClaudeCodeAdapter;
pub use codex::CodexAdapter;
pub use error::{HarnessError, HarnessResult};
pub use opencode::OpenCodeAdapter;

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use scroll_core::{
        HarnessAvailability, HarnessConfig, HarnessKind, RoutingRule, ScrollConfig, SessionId,
        SpaceId,
    };

    use crate::config::{
        deserialize_config, load_config, load_or_seed_config, resolve_config_path_with,
        save_config, serialize_config,
    };

    #[test]
    fn toml_config_round_trips_harnesses_routing_rules_and_session_overrides() {
        let mut config = ScrollConfig::default();
        config.harnesses.insert(
            HarnessKind::ClaudeCode,
            HarnessConfig {
                enabled: true,
                binary_override: Some("/opt/custom/claude".into()),
                endpoint_override: None,
            },
        );
        config.harnesses.insert(
            HarnessKind::OpenCode,
            HarnessConfig {
                enabled: true,
                binary_override: None,
                endpoint_override: Some("http://127.0.0.1:4096".into()),
            },
        );
        config.routing_rules.push(RoutingRule {
            space_id: SpaceId::new("work"),
            directory_prefix: "/Users/dev/work".into(),
        });
        config.set_session_space_override(SessionId::new("sess-42"), SpaceId::new("work"));

        let encoded = serialize_config(&config).expect("serialize config");
        assert!(encoded.contains("claude-code"));
        assert!(encoded.contains("/opt/custom/claude"));
        assert!(encoded.contains("http://127.0.0.1:4096"));
        assert!(encoded.contains("/Users/dev/work"));

        let decoded = deserialize_config(&encoded).expect("deserialize config");
        assert_eq!(decoded, config);
    }

    #[test]
    fn load_or_seed_config_creates_file_from_detection_and_preserves_on_reload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("scroll").join("config.toml");

        assert!(load_config(&path).expect("load missing").is_none());

        let mut detected = BTreeMap::new();
        detected.insert(
            HarnessKind::Antigravity,
            HarnessAvailability::Available {
                binary_path: "/usr/local/bin/agy".into(),
                version: Some("1.5.22".into()),
                endpoint: None,
            },
        );

        let seeded = load_or_seed_config(&path, &detected).expect("seed config");
        assert!(path.exists());
        assert!(seeded.harness_config(HarnessKind::Antigravity).enabled);
        assert!(!seeded.harness_config(HarnessKind::Codex).enabled);

        // Mutate and save, then reload via load_or_seed_config to ensure existing file wins.
        let mut updated = seeded;
        updated.set_harness_enabled(HarnessKind::Codex, true);
        save_config(&path, &updated).expect("save config");

        let reloaded = load_or_seed_config(&path, &BTreeMap::new()).expect("reload config");
        assert!(reloaded.harness_config(HarnessKind::Codex).enabled);
        assert!(reloaded.harness_config(HarnessKind::Antigravity).enabled);
    }

    #[test]
    fn config_path_prefers_xdg_config_home_then_home_dot_config() {
        assert_eq!(
            resolve_config_path_with(Some("/tmp/xdg"), Some("/Users/dev")),
            std::path::PathBuf::from("/tmp/xdg/scroll/config.toml")
        );
        assert_eq!(
            resolve_config_path_with(Some(""), Some("/Users/dev")),
            std::path::PathBuf::from("/Users/dev/.config/scroll/config.toml")
        );
        assert_eq!(
            resolve_config_path_with(None, Some("/Users/dev")),
            std::path::PathBuf::from("/Users/dev/.config/scroll/config.toml")
        );
    }

    #[cfg(unix)]
    fn write_fake_binary(
        dir: &std::path::Path,
        name: &str,
        version_output: &str,
    ) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        let script = format!("#!/bin/sh\necho '{version_output}'\n");
        std::fs::write(&path, script).expect("write script");
        let mut perms = std::fs::metadata(&path).expect("metadata").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).expect("chmod");
        path
    }

    #[cfg(unix)]
    #[test]
    fn detect_harness_finds_binary_and_antigravity_falls_back_from_agy() {
        let bin_dir = tempfile::tempdir().expect("tempdir");
        let claude_path = write_fake_binary(bin_dir.path(), "claude", "2.1.333 (Claude Code)");
        let agy_fallback = write_fake_binary(bin_dir.path(), "antigravity", "1.5.22");
        let search_paths = vec![bin_dir.path().to_path_buf()];

        let claude_avail = crate::detect::detect_harness_in_paths(
            HarnessKind::ClaudeCode,
            &HarnessConfig::default(),
            &search_paths,
        );
        assert_eq!(
            claude_avail,
            HarnessAvailability::Available {
                binary_path: claude_path.to_string_lossy().into_owned(),
                version: Some("2.1.333 (Claude Code)".into()),
                endpoint: None,
            }
        );

        // Antigravity falls back to `antigravity` when `agy` is absent.
        let agy_avail = crate::detect::detect_harness_in_paths(
            HarnessKind::Antigravity,
            &HarnessConfig::default(),
            &search_paths,
        );
        assert_eq!(
            agy_avail,
            HarnessAvailability::Available {
                binary_path: agy_fallback.to_string_lossy().into_owned(),
                version: Some("1.5.22".into()),
                endpoint: None,
            }
        );

        // Missing binary without endpoint override reports Unavailable.
        let codex_avail = crate::detect::detect_harness_in_paths(
            HarnessKind::Codex,
            &HarnessConfig::default(),
            &search_paths,
        );
        assert!(!codex_avail.is_available());
    }

    #[cfg(unix)]
    #[test]
    fn detect_harness_honors_binary_and_endpoint_overrides() {
        let bin_dir = tempfile::tempdir().expect("tempdir");
        let custom_bin = write_fake_binary(bin_dir.path(), "custom-codex", "codex-cli 0.172.0");

        let custom_cfg = HarnessConfig {
            enabled: true,
            binary_override: Some(custom_bin.to_string_lossy().into_owned()),
            endpoint_override: None,
        };
        let avail = crate::detect::detect_harness_in_paths(HarnessKind::Codex, &custom_cfg, &[]);
        assert_eq!(
            avail,
            HarnessAvailability::Available {
                binary_path: custom_bin.to_string_lossy().into_owned(),
                version: Some("codex-cli 0.172.0".into()),
                endpoint: None,
            }
        );

        let missing_override = HarnessConfig {
            enabled: true,
            binary_override: Some(
                bin_dir
                    .path()
                    .join("does-not-exist")
                    .to_string_lossy()
                    .into_owned(),
            ),
            endpoint_override: None,
        };
        assert!(
            !crate::detect::detect_harness_in_paths(HarnessKind::Codex, &missing_override, &[])
                .is_available()
        );

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let endpoint = format!("http://{}", listener.local_addr().expect("local addr"));
        let endpoint_cfg = HarnessConfig {
            enabled: true,
            binary_override: None,
            endpoint_override: Some(endpoint.clone()),
        };
        assert_eq!(
            crate::detect::detect_harness_in_paths(HarnessKind::OpenCode, &endpoint_cfg, &[]),
            HarnessAvailability::Available {
                binary_path: String::new(),
                version: None,
                endpoint: Some(endpoint),
            }
        );
        drop(listener);
    }

    #[test]
    fn harness_registry_detects_all_using_injected_adapters() {
        struct FakeAdapter {
            kind: HarnessKind,
            availability: HarnessAvailability,
        }

        impl crate::HarnessAdapter for FakeAdapter {
            fn kind(&self) -> HarnessKind {
                self.kind
            }

            fn detect(&self, _config: &HarnessConfig) -> HarnessAvailability {
                self.availability.clone()
            }
        }

        let registry = crate::HarnessRegistry::from_adapters(vec![Box::new(FakeAdapter {
            kind: HarnessKind::ClaudeCode,
            availability: HarnessAvailability::Available {
                binary_path: "/fake/claude".into(),
                version: Some("2.1.333".into()),
                endpoint: None,
            },
        })]);

        let detected = registry.detect_all(&ScrollConfig::default());
        assert!(detected[&HarnessKind::ClaudeCode].is_available());
        assert!(!detected[&HarnessKind::Codex].is_available());
    }

    #[test]
    fn harness_registry_discovers_and_polls_only_enabled_harnesses() {
        use scroll_core::{SessionEvent, SessionStatus, SessionSummary};
        use std::sync::Mutex;

        struct FakeSessionAdapter {
            kind: HarnessKind,
            sessions: Result<Vec<SessionSummary>, String>,
            events: Mutex<Vec<SessionEvent>>,
        }

        impl crate::HarnessAdapter for FakeSessionAdapter {
            fn kind(&self) -> HarnessKind {
                self.kind
            }

            fn detect(&self, _config: &HarnessConfig) -> HarnessAvailability {
                HarnessAvailability::Available {
                    binary_path: format!("/fake/{}", self.kind.id()),
                    version: Some("1.0".into()),
                    endpoint: None,
                }
            }

            fn discover_sessions(
                &self,
                _config: &HarnessConfig,
            ) -> crate::HarnessResult<Vec<SessionSummary>> {
                match &self.sessions {
                    Ok(list) => Ok(list.clone()),
                    Err(msg) => Err(crate::HarnessError::Protocol(msg.clone())),
                }
            }

            fn poll_events(&self) -> Vec<SessionEvent> {
                std::mem::take(&mut *self.events.lock().expect("lock"))
            }
        }

        let enabled_summary = SessionSummary {
            id: SessionId::new("s-claude"),
            harness: HarnessKind::ClaudeCode,
            title: "Active".into(),
            cwd: Some("/Users/dev/work/app".into()),
            status: SessionStatus::Running,
            updated_at_epoch_ms: Some(10),
        };
        let disabled_summary = SessionSummary {
            id: SessionId::new("s-codex"),
            harness: HarnessKind::Codex,
            title: "Disabled".into(),
            cwd: Some("/Users/dev/work/app".into()),
            status: SessionStatus::Idle,
            updated_at_epoch_ms: Some(20),
        };

        let registry = crate::HarnessRegistry::from_adapters(vec![
            Box::new(FakeSessionAdapter {
                kind: HarnessKind::ClaudeCode,
                sessions: Ok(vec![enabled_summary.clone()]),
                events: Mutex::new(vec![SessionEvent::AssistantMessageDelta {
                    session_id: SessionId::new("s-claude"),
                    harness: HarnessKind::ClaudeCode,
                    text: "hello".into(),
                }]),
            }),
            Box::new(FakeSessionAdapter {
                kind: HarnessKind::Codex,
                sessions: Ok(vec![disabled_summary]),
                events: Mutex::new(vec![SessionEvent::AssistantMessageDelta {
                    session_id: SessionId::new("s-codex"),
                    harness: HarnessKind::Codex,
                    text: "should-not-poll".into(),
                }]),
            }),
            Box::new(FakeSessionAdapter {
                kind: HarnessKind::OpenCode,
                sessions: Err("connection refused".into()),
                events: Mutex::new(Vec::new()),
            }),
        ]);

        let mut config = ScrollConfig::default();
        config.set_harness_enabled(HarnessKind::ClaudeCode, true);
        config.set_harness_enabled(HarnessKind::Codex, false);
        config.set_harness_enabled(HarnessKind::OpenCode, true);

        let discovered = registry.discover_enabled_sessions(&config);
        assert_eq!(discovered.len(), 2);
        assert_eq!(
            discovered[0],
            SessionEvent::SessionDiscovered(enabled_summary)
        );
        assert!(matches!(
            &discovered[1],
            SessionEvent::Error {
                session_id: None,
                harness: HarnessKind::OpenCode,
                message,
            } if message.contains("connection refused")
        ));

        let polled = registry.poll_enabled_events(&config);
        assert_eq!(polled.len(), 1);
        assert_eq!(
            polled[0],
            SessionEvent::AssistantMessageDelta {
                session_id: SessionId::new("s-claude"),
                harness: HarnessKind::ClaudeCode,
                text: "hello".into(),
            }
        );
    }

    #[test]
    fn harness_registry_dispatches_control_commands_and_reports_approval_capability() {
        use scroll_core::{ApprovalDecision, SessionStatus, SessionSummary};
        use std::sync::Mutex;

        let default_registry = crate::HarnessRegistry::with_default_adapters();
        for kind in HarnessKind::ALL {
            assert!(default_registry.adapter(kind).is_some());
        }
        assert!(default_registry.supports_interactive_approvals(HarnessKind::Antigravity));
        assert!(default_registry.supports_interactive_approvals(HarnessKind::ClaudeCode));
        assert!(default_registry.supports_interactive_approvals(HarnessKind::Codex));
        assert!(default_registry.supports_interactive_approvals(HarnessKind::OpenCode));

        struct ControlFakeAdapter {
            kind: HarnessKind,
            interactive: bool,
            calls: Mutex<Vec<String>>,
        }

        impl crate::HarnessAdapter for ControlFakeAdapter {
            fn kind(&self) -> HarnessKind {
                self.kind
            }

            fn detect(&self, _config: &HarnessConfig) -> HarnessAvailability {
                HarnessAvailability::Available {
                    binary_path: format!("/fake/{}", self.kind.id()),
                    version: Some("1.0".into()),
                    endpoint: None,
                }
            }

            fn supports_interactive_approvals(&self) -> bool {
                self.interactive
            }

            fn start_session(
                &self,
                _config: &HarnessConfig,
                cwd: &str,
                prompt: &str,
            ) -> crate::HarnessResult<SessionSummary> {
                self.calls
                    .lock()
                    .expect("lock")
                    .push(format!("start:{cwd}:{prompt}"));
                Ok(SessionSummary {
                    id: SessionId::new("started-1"),
                    harness: self.kind,
                    title: prompt.into(),
                    cwd: Some(cwd.into()),
                    status: SessionStatus::Running,
                    updated_at_epoch_ms: Some(1),
                })
            }

            fn send_prompt(
                &self,
                _config: &HarnessConfig,
                session_id: &SessionId,
                prompt: &str,
            ) -> crate::HarnessResult<()> {
                self.calls
                    .lock()
                    .expect("lock")
                    .push(format!("send:{}:{prompt}", session_id.as_str()));
                Ok(())
            }

            fn cancel_turn(
                &self,
                _config: &HarnessConfig,
                session_id: &SessionId,
            ) -> crate::HarnessResult<()> {
                self.calls
                    .lock()
                    .expect("lock")
                    .push(format!("cancel:{}", session_id.as_str()));
                Ok(())
            }

            fn respond_approval(
                &self,
                _config: &HarnessConfig,
                session_id: &SessionId,
                request_id: &str,
                decision: ApprovalDecision,
            ) -> crate::HarnessResult<()> {
                self.calls.lock().expect("lock").push(format!(
                    "approval:{}:{request_id}:{decision:?}",
                    session_id.as_str()
                ));
                Ok(())
            }
        }

        let registry = crate::HarnessRegistry::from_adapters(vec![
            Box::new(ControlFakeAdapter {
                kind: HarnessKind::ClaudeCode,
                interactive: true,
                calls: Mutex::new(Vec::new()),
            }),
            Box::new(ControlFakeAdapter {
                kind: HarnessKind::Codex,
                interactive: false,
                calls: Mutex::new(Vec::new()),
            }),
        ]);

        assert!(registry.supports_interactive_approvals(HarnessKind::ClaudeCode));
        assert!(!registry.supports_interactive_approvals(HarnessKind::Codex));
        assert!(!registry.supports_interactive_approvals(HarnessKind::OpenCode));

        let mut config = ScrollConfig::default();
        config.set_harness_enabled(HarnessKind::ClaudeCode, true);
        config.set_harness_enabled(HarnessKind::Codex, false);

        // Disabled Harness rejects commands cleanly.
        assert!(matches!(
            registry.start_session(&config, HarnessKind::Codex, "/tmp", "hi"),
            Err(crate::HarnessError::Unavailable {
                harness: HarnessKind::Codex,
                ..
            })
        ));

        // Enabled Harness executes Start, Send, Cancel, and Approve/Deny.
        let started = registry
            .start_session(&config, HarnessKind::ClaudeCode, "/Users/dev/work", "hello")
            .expect("start_session");
        assert_eq!(started.id, SessionId::new("started-1"));
        registry
            .send_prompt(&config, HarnessKind::ClaudeCode, &started.id, "follow up")
            .expect("send_prompt");
        registry
            .cancel_turn(&config, HarnessKind::ClaudeCode, &started.id)
            .expect("cancel_turn");
        registry
            .respond_approval(
                &config,
                HarnessKind::ClaudeCode,
                &started.id,
                "req-1",
                ApprovalDecision::ApproveOnce,
            )
            .expect("respond_approval");
    }
}
