use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use scroll_core::{
    HarnessAvailability, HarnessConfig, HarnessKind, RoutingRule, ScrollConfig, SessionId, SpaceId,
};
use serde::{Deserialize, Serialize};

use crate::{HarnessError, HarnessResult};

#[derive(Debug, Default, Serialize, Deserialize)]
struct ScrollConfigFile {
    #[serde(default)]
    harnesses: BTreeMap<String, HarnessConfigEntry>,
    #[serde(default)]
    routing_rules: Vec<RoutingRuleEntry>,
    #[serde(default)]
    session_space_overrides: BTreeMap<String, String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct HarnessConfigEntry {
    #[serde(default)]
    enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binary_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    endpoint_override: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct RoutingRuleEntry {
    space_id: String,
    directory_prefix: String,
}

impl From<&ScrollConfig> for ScrollConfigFile {
    fn from(config: &ScrollConfig) -> Self {
        let harnesses = config
            .harnesses
            .iter()
            .map(|(kind, cfg)| {
                (
                    kind.id().to_string(),
                    HarnessConfigEntry {
                        enabled: cfg.enabled,
                        binary_override: cfg.binary_override.clone(),
                        endpoint_override: cfg.endpoint_override.clone(),
                    },
                )
            })
            .collect();

        let routing_rules = config
            .routing_rules
            .iter()
            .map(|rule| RoutingRuleEntry {
                space_id: rule.space_id.as_str().to_string(),
                directory_prefix: rule.directory_prefix.clone(),
            })
            .collect();

        let session_space_overrides = config
            .session_space_overrides
            .iter()
            .map(|(session_id, space_id)| {
                (
                    session_id.as_str().to_string(),
                    space_id.as_str().to_string(),
                )
            })
            .collect();

        Self {
            harnesses,
            routing_rules,
            session_space_overrides,
        }
    }
}

impl From<ScrollConfigFile> for ScrollConfig {
    fn from(file: ScrollConfigFile) -> Self {
        let mut harnesses = BTreeMap::new();
        for (key, entry) in file.harnesses {
            if let Some(kind) = HarnessKind::from_id(&key) {
                harnesses.insert(
                    kind,
                    HarnessConfig {
                        enabled: entry.enabled,
                        binary_override: entry.binary_override.filter(|s| !s.trim().is_empty()),
                        endpoint_override: entry.endpoint_override.filter(|s| !s.trim().is_empty()),
                    },
                );
            }
        }

        let routing_rules = file
            .routing_rules
            .into_iter()
            .filter(|rule| !rule.directory_prefix.trim().is_empty())
            .map(|rule| RoutingRule {
                space_id: SpaceId::new(rule.space_id),
                directory_prefix: rule.directory_prefix,
            })
            .collect();

        let session_space_overrides = file
            .session_space_overrides
            .into_iter()
            .map(|(session_id, space_id)| (SessionId::new(session_id), SpaceId::new(space_id)))
            .collect();

        Self {
            harnesses,
            routing_rules,
            session_space_overrides,
        }
    }
}

/// Resolves the default XDG config path (`$XDG_CONFIG_HOME/scroll/config.toml` or
/// `$HOME/.config/scroll/config.toml`).
pub fn default_config_path() -> PathBuf {
    let xdg = std::env::var("XDG_CONFIG_HOME").ok();
    let home = std::env::var("HOME").ok();
    resolve_config_path_with(xdg.as_deref(), home.as_deref())
}

pub fn resolve_config_path_with(xdg_config_home: Option<&str>, home: Option<&str>) -> PathBuf {
    if let Some(xdg) = xdg_config_home.filter(|v| !v.trim().is_empty()) {
        return PathBuf::from(xdg).join("scroll").join("config.toml");
    }
    if let Some(home_dir) = home.filter(|v| !v.trim().is_empty()) {
        return PathBuf::from(home_dir)
            .join(".config")
            .join("scroll")
            .join("config.toml");
    }
    PathBuf::from(".config").join("scroll").join("config.toml")
}

pub fn serialize_config(config: &ScrollConfig) -> HarnessResult<String> {
    let file = ScrollConfigFile::from(config);
    toml::to_string_pretty(&file).map_err(|err| HarnessError::Config(err.to_string()))
}

pub fn deserialize_config(toml_str: &str) -> HarnessResult<ScrollConfig> {
    let file: ScrollConfigFile =
        toml::from_str(toml_str).map_err(|err| HarnessError::Config(err.to_string()))?;
    Ok(ScrollConfig::from(file))
}

pub fn load_config(path: &Path) -> HarnessResult<Option<ScrollConfig>> {
    match fs::read_to_string(path) {
        Ok(contents) => deserialize_config(&contents).map(Some),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(HarnessError::Io(err)),
    }
}

pub fn save_config(path: &Path, config: &ScrollConfig) -> HarnessResult<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let contents = serialize_config(config)?;
    fs::write(path, contents)?;
    Ok(())
}

/// Loads `config.toml` if present; otherwise seeds it from locally detected Harnesses and writes it.
pub fn load_or_seed_config(
    path: &Path,
    detected: &BTreeMap<HarnessKind, HarnessAvailability>,
) -> HarnessResult<ScrollConfig> {
    if let Some(existing) = load_config(path)? {
        return Ok(existing);
    }
    let seeded = ScrollConfig::default_from_detection(detected);
    save_config(path, &seeded)?;
    Ok(seeded)
}
