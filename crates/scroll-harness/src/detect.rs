use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

use scroll_core::{HarnessAvailability, HarnessConfig, HarnessKind};

/// Detects a Harness using the current process `PATH` and any configured overrides.
pub fn detect_harness(kind: HarnessKind, config: &HarnessConfig) -> HarnessAvailability {
    let search_paths = env::var_os("PATH")
        .map(|paths| env::split_paths(&paths).collect::<Vec<_>>())
        .unwrap_or_default();
    detect_harness_in_paths(kind, config, &search_paths)
}

/// Detects a Harness searching only `search_paths` (injectable for deterministic tests).
pub fn detect_harness_in_paths(
    kind: HarnessKind,
    config: &HarnessConfig,
    search_paths: &[PathBuf],
) -> HarnessAvailability {
    let endpoint = config
        .endpoint_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if let Some(override_bin) = config
        .binary_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return match resolve_binary(override_bin, search_paths) {
            Some(path) => {
                let version = probe_version(&path);
                HarnessAvailability::Available {
                    binary_path: path.to_string_lossy().into_owned(),
                    version,
                    endpoint,
                }
            }
            None => HarnessAvailability::Unavailable {
                reason: format!("Override binary '{override_bin}' not found"),
            },
        };
    }

    for candidate in kind.default_binaries() {
        if let Some(path) = resolve_binary(candidate, search_paths) {
            let version = probe_version(&path);
            return HarnessAvailability::Available {
                binary_path: path.to_string_lossy().into_owned(),
                version,
                endpoint,
            };
        }
    }

    if let Some(ep) = endpoint {
        return HarnessAvailability::Available {
            binary_path: String::new(),
            version: None,
            endpoint: Some(ep),
        };
    }

    let names = kind.default_binaries().join(" / ");
    HarnessAvailability::Unavailable {
        reason: format!("'{names}' not found in PATH"),
    }
}

fn resolve_binary(name_or_path: &str, search_paths: &[PathBuf]) -> Option<PathBuf> {
    let expanded = expand_tilde(name_or_path);
    let candidate = Path::new(&expanded);
    if candidate.components().count() > 1 || candidate.is_absolute() {
        return is_executable_file(candidate).then(|| candidate.to_path_buf());
    }

    for dir in search_paths {
        let joined = dir.join(candidate);
        if is_executable_file(&joined) {
            return Some(joined);
        }
    }
    None
}

fn expand_tilde(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = env::var("HOME")
        && !home.is_empty()
    {
        return format!("{home}/{rest}");
    }
    path.to_string()
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn probe_version(binary_path: &Path) -> Option<String> {
    let output = Command::new(binary_path).arg("--version").output().ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    if let Some(line) = first_non_empty_line(&stdout) {
        return Some(line);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    first_non_empty_line(&stderr)
}

fn first_non_empty_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}
