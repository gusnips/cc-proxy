//! Who the proxy claims to be when it talks to Antigravity's Cloud Code.
//!
//! Cloud Code gates newer Gemini models (for example `gemini-4-argon-*`) on
//! the Antigravity Hub User-Agent: `antigravity/hub/<version> <os>/<arch>`.
//! The version comes from the Antigravity app installed on this machine when
//! there is one, so an up-to-date app keeps showing the newest models without
//! a cc-proxy update. The env vars exist for machines where detection fails.

use std::path::PathBuf;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};

const FALLBACK_USER_AGENT_VERSION: &str = "2.32.0";
const FALLBACK_CLIENT_VERSION: &str = "1.110.0";
const MIN_DETECTED_USER_AGENT_VERSION: &str = "2.0.3";

const GOOG_API_CLIENT: &str = "gl-node/18.18.2 fire/0.8.6 grpc/1.10.x";

/// `IdeType.ANTIGRAVITY` in the Cloud Code protobuf enum.
const IDE_TYPE_ANTIGRAVITY: i64 = 9;
/// `PluginType.GEMINI` in the Cloud Code protobuf enum.
const PLUGIN_TYPE_GEMINI: i64 = 2;

pub(crate) fn os_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        "linux"
    }
}

pub(crate) fn arch_name() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        "x86" => "ia32",
        other => other,
    }
}

/// The platform number in the Cloud Code `ClientMetadata` proto.
fn platform_enum() -> i64 {
    match (os_name(), arch_name()) {
        ("darwin", "x64") => 1,
        ("darwin", "arm64") => 2,
        ("linux", "x64") => 3,
        ("linux", "arm64") => 4,
        ("win32", "x64") => 5,
        _ => 0,
    }
}

/// Client metadata for `loadCodeAssist` and `onboardUser`.
pub(crate) fn client_metadata() -> Value {
    json!({
        "ideType": IDE_TYPE_ANTIGRAVITY,
        "platform": platform_enum(),
        "pluginType": PLUGIN_TYPE_GEMINI
    })
}

/// Compares dotted versions numerically (`2.32.0` is newer than `2.9.9`).
fn is_version_higher(left: &str, right: &str) -> bool {
    let mut left = left.split('.').map(|part| part.parse::<u64>().unwrap_or(0));
    let mut right = right
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0));
    loop {
        match (left.next(), right.next()) {
            (None, None) => return false,
            (a, b) => {
                let a = a.unwrap_or(0);
                let b = b.unwrap_or(0);
                if a != b {
                    return a > b;
                }
            }
        }
    }
}

fn product_json_paths() -> Vec<PathBuf> {
    if cfg!(target_os = "macos") {
        let mut paths = vec![PathBuf::from(
            "/Applications/Antigravity.app/Contents/Resources/app/product.json",
        )];
        if let Some(home) = std::env::var_os("HOME") {
            paths.push(
                PathBuf::from(home)
                    .join("Applications/Antigravity.app/Contents/Resources/app/product.json"),
            );
        }
        paths
    } else if cfg!(target_os = "windows") {
        let mut paths = Vec::new();
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            paths
                .push(PathBuf::from(local).join("Programs/Antigravity/resources/app/product.json"));
        }
        let program_files = std::env::var_os("ProgramFiles")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("C:\\Program Files"));
        paths.push(program_files.join("Antigravity/resources/app/product.json"));
        paths
    } else {
        let mut paths = vec![
            PathBuf::from("/usr/share/antigravity/resources/app/product.json"),
            PathBuf::from("/opt/antigravity/resources/app/product.json"),
            PathBuf::from("/opt/Antigravity/resources/app/product.json"),
            PathBuf::from("/snap/antigravity/current/resources/app/product.json"),
        ];
        if let Some(home) = std::env::var_os("HOME") {
            paths.push(
                PathBuf::from(home).join(".local/share/antigravity/resources/app/product.json"),
            );
        }
        paths
    }
}

/// The installed Antigravity app's `product.json`, when there is one.
fn product_json() -> Option<Value> {
    product_json_paths().into_iter().find_map(|path| {
        let bytes = std::fs::read(path).ok()?;
        let value: Value = serde_json::from_slice(&bytes).ok()?;
        (value.get("version").is_some() || value.get("ideVersion").is_some()).then_some(value)
    })
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// `X-Client-Version`: env > product.json `version` > fallback.
pub(crate) fn client_version() -> String {
    let product_version = product_json().and_then(|value| {
        value
            .get("version")
            .and_then(Value::as_str)
            .map(str::to_string)
    });
    env_value("ANTIGRAVITY_CLIENT_VERSION")
        .or(product_version)
        .unwrap_or_else(|| FALLBACK_CLIENT_VERSION.to_string())
}

/// The User-Agent version: env > product.json `ideVersion` (> 2.0.3) > fallback.
pub(crate) fn user_agent_version() -> String {
    if let Some(version) = env_value("FALLBACK_ANTIGRAVITY_VERSION") {
        return version;
    }
    if let Some(version) = product_json().and_then(|value| {
        value
            .get("ideVersion")
            .and_then(Value::as_str)
            .map(str::to_string)
    }) && is_version_higher(&version, MIN_DETECTED_USER_AGENT_VERSION)
    {
        return version;
    }
    FALLBACK_USER_AGENT_VERSION.to_string()
}

/// The Antigravity Hub User-Agent every Cloud Code call carries.
pub(crate) fn user_agent() -> String {
    format!(
        "antigravity/hub/{} {}/{}",
        user_agent_version(),
        os_name(),
        arch_name()
    )
}

/// Headers shared by every Cloud Code Assist call, plus the machine session
/// id on generation calls.
pub(crate) fn header_map(access_token: &str, session_id: Option<&str>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let mut insert = |name: &'static str, value: String| {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            headers.insert(name, value);
        }
    };
    insert("Authorization", format!("Bearer {access_token}"));
    insert("Content-Type", "application/json".to_string());
    insert("User-Agent", user_agent());
    insert("X-Client-Name", "antigravity".to_string());
    insert("X-Client-Version", client_version());
    insert("x-goog-api-client", GOOG_API_CLIENT.to_string());
    if let Some(session_id) = session_id.filter(|id| !id.is_empty()) {
        insert("X-Machine-Session-Id", session_id.to_string());
    }
    headers
}

/// A project id the reference client falls back to when onboarding cannot
/// discover a managed project.
pub(crate) const DEFAULT_PROJECT_ID: &str = "rising-fact-p41fc";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotted_versions_compare_numerically() {
        assert!(is_version_higher("2.32.0", "2.0.3"));
        assert!(is_version_higher("2.10.0", "2.9.9"));
        assert!(!is_version_higher("2.0.3", "2.0.3"));
        assert!(!is_version_higher("1.99.0", "2.0.3"));
    }

    #[test]
    fn headers_carry_the_hub_identity_and_optional_session() {
        let headers = header_map("token-1", Some("-42"));
        assert_eq!(headers["Authorization"], "Bearer token-1");
        assert_eq!(headers["X-Client-Name"], "antigravity");
        assert_eq!(headers["Content-Type"], "application/json");
        assert_eq!(
            headers["x-goog-api-client"],
            "gl-node/18.18.2 fire/0.8.6 grpc/1.10.x"
        );
        assert!(
            headers["User-Agent"]
                .to_str()
                .unwrap()
                .starts_with("antigravity/hub/")
        );
        assert!(headers["User-Agent"].to_str().unwrap().contains(&format!(
            " {}/{}",
            os_name(),
            arch_name()
        )));
        assert!(!headers["X-Client-Version"].is_empty());
        assert_eq!(headers["X-Machine-Session-Id"], "-42");
        assert!(!header_map("token-1", None).contains_key("X-Machine-Session-Id"));
    }

    #[test]
    fn client_metadata_uses_the_protobuf_enums() {
        let metadata = client_metadata();
        assert_eq!(metadata["ideType"], 9);
        assert_eq!(metadata["pluginType"], 2);
        assert!(metadata["platform"].is_i64());
    }
}
