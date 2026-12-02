use std::env;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use scroll_core::{HarnessAvailability, HarnessConfig, HarnessKind};

const ENDPOINT_PROBE_TIMEOUT: Duration = Duration::from_millis(200);

/// Returns directories from the current process `PATH` environment variable.
pub(crate) fn env_search_paths() -> Vec<PathBuf> {
    env::var_os("PATH")
        .map(|paths| env::split_paths(&paths).collect::<Vec<_>>())
        .unwrap_or_default()
}

/// Detects a Harness using the current process `PATH` and any configured overrides.
pub fn detect_harness(kind: HarnessKind, config: &HarnessConfig) -> HarnessAvailability {
    let search_paths = env_search_paths();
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

    if let Some(ep) = &endpoint
        && let Err(reason) = probe_endpoint(ep)
    {
        return HarnessAvailability::Unavailable { reason };
    }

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

fn parse_endpoint_host_port(endpoint: &str) -> Result<(String, u16), String> {
    let trimmed = endpoint.trim();
    let (rest, default_port) = if let Some(r) = trimmed.strip_prefix("http://") {
        (r, 80u16)
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        (r, 443u16)
    } else {
        return Err(format!(
            "Invalid endpoint '{trimmed}': expected http:// or https://"
        ));
    };

    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.chars().any(char::is_whitespace) {
        return Err(format!("Invalid endpoint '{trimmed}': missing host"));
    }

    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let Some(end_bracket) = stripped.find(']') else {
            return Err(format!(
                "Invalid endpoint '{trimmed}': unclosed IPv6 address"
            ));
        };
        let host = &stripped[..end_bracket];
        let after = &stripped[end_bracket + 1..];
        let port = if after.is_empty() {
            default_port
        } else if let Some(port_str) = after.strip_prefix(':') {
            port_str
                .parse::<u16>()
                .map_err(|_| format!("Invalid endpoint '{trimmed}': invalid port '{port_str}'"))?
        } else {
            return Err(format!("Invalid endpoint '{trimmed}': malformed authority"));
        };
        (host.to_string(), port)
    } else if let Some(colon) = authority.rfind(':') {
        let host = &authority[..colon];
        let port_str = &authority[colon + 1..];
        let port = port_str
            .parse::<u16>()
            .map_err(|_| format!("Invalid endpoint '{trimmed}': invalid port '{port_str}'"))?;
        (host.to_string(), port)
    } else {
        (authority.to_string(), default_port)
    };

    if host.is_empty() {
        return Err(format!("Invalid endpoint '{trimmed}': missing host"));
    }
    if port == 0 {
        return Err(format!("Invalid endpoint '{trimmed}': port cannot be 0"));
    }

    Ok((host, port))
}

fn probe_endpoint(endpoint: &str) -> Result<(), String> {
    let (host, port) = parse_endpoint_host_port(endpoint)?;
    let addrs: Vec<_> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|err| format!("Endpoint '{endpoint}' could not be resolved: {err}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("Endpoint '{endpoint}' resolved to no addresses"));
    }
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, ENDPOINT_PROBE_TIMEOUT) {
            Ok(_) => return Ok(()),
            Err(err) => last_err = Some(err),
        }
    }
    let err_msg = last_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| "connection refused".into());
    Err(format!("Endpoint '{endpoint}' unreachable: {err_msg}"))
}

pub(crate) fn resolve_binary(name_or_path: &str, search_paths: &[PathBuf]) -> Option<PathBuf> {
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

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use scroll_core::{HarnessAvailability, HarnessConfig, HarnessKind};

    use super::detect_harness_in_paths;

    #[test]
    fn endpoint_override_returns_available_when_loopback_listener_is_reachable() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("local addr");
        let endpoint = format!("http://{addr}");

        let cfg = HarnessConfig {
            enabled: true,
            binary_override: None,
            endpoint_override: Some(endpoint.clone()),
        };

        assert_eq!(
            detect_harness_in_paths(HarnessKind::OpenCode, &cfg, &[]),
            HarnessAvailability::Available {
                binary_path: String::new(),
                version: None,
                endpoint: Some(endpoint),
            }
        );
        drop(listener);
    }

    #[test]
    fn endpoint_override_returns_unavailable_when_port_is_closed() {
        // Bind and immediately drop a listener to obtain a free, closed loopback port.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind temp listener");
        let addr = listener.local_addr().expect("local addr");
        drop(listener);

        let endpoint = format!("http://{addr}");
        let cfg = HarnessConfig {
            enabled: true,
            binary_override: None,
            endpoint_override: Some(endpoint.clone()),
        };

        match detect_harness_in_paths(HarnessKind::OpenCode, &cfg, &[]) {
            HarnessAvailability::Unavailable { reason } => {
                assert!(
                    reason.contains("unreachable"),
                    "expected unreachable reason, got: {reason}"
                );
            }
            other => panic!("expected Unavailable for closed endpoint, got: {other:?}"),
        }
    }

    #[test]
    fn endpoint_override_returns_unavailable_when_url_is_malformed() {
        for bad in [
            "ftp://127.0.0.1:4096",
            "not-a-url",
            "http://:4096",
            "http://127.0.0.1:notaport",
            "http://127.0.0.1:0",
        ] {
            let cfg = HarnessConfig {
                enabled: true,
                binary_override: None,
                endpoint_override: Some(bad.into()),
            };
            match detect_harness_in_paths(HarnessKind::OpenCode, &cfg, &[]) {
                HarnessAvailability::Unavailable { reason } => {
                    assert!(
                        reason.contains("Invalid endpoint"),
                        "expected invalid endpoint reason for '{bad}', got: {reason}"
                    );
                }
                other => panic!("expected Unavailable for malformed '{bad}', got: {other:?}"),
            }
        }
    }
}
