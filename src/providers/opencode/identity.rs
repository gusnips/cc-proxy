//! OpenCode Zen's client identity: the User-Agent, the session/project pair
//! the free-tier gate reads, and the trace headers sent with every request.
//!
//! Mirrors `refs/zen-proxy` and the OpenCode CLI it was captured from. The
//! session id carries a creation timestamp in its first 12 hex digits (upstream
//! decodes it and refuses a missing or stale one), so it is minted from the
//! current 30-minute window and rotated with its project half.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::RngCore;
use sha1::{Digest as _, Sha1};
use sha2::Sha256;

const SESSION_MAX_AGE_MS: u64 = 30 * 60_000;
const BASE62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const UA_REFRESH: Duration = Duration::from_secs(6 * 60 * 60);
const VERSION_TIMEOUT: Duration = Duration::from_secs(3);
const REGISTRY_URL: &str = "https://registry.npmjs.org/@opencode%2Fcli/latest";

struct UaCache {
    at: Option<Instant>,
    version: String,
}

static UA_CACHE: LazyLock<Mutex<UaCache>> = LazyLock::new(|| {
    Mutex::new(UaCache {
        at: None,
        version: String::new(),
    })
});

/// The OpenCode CLI User-Agent. Follows the locally installed v2 binary, else
/// the published `@opencode/cli` release, refreshed in memory every 6 hours.
pub async fn user_agent() -> String {
    if let Some(version) = env_version() {
        return format_user_agent(&version);
    }
    if let Some(version) = cached_version(false) {
        return format_user_agent(&version);
    }
    let local = tokio::task::spawn_blocking(local_opencode_version)
        .await
        .unwrap_or_default();
    let version = if !local.is_empty() {
        local
    } else {
        match published_version().await {
            Some(version) => version,
            None => cached_version(true).unwrap_or_else(|| "0.0.0".to_string()),
        }
    };
    store_version(&version);
    format_user_agent(&version)
}

/// Blocking variant for the synchronous model-refresh path.
pub fn user_agent_blocking() -> String {
    if let Some(version) = env_version() {
        return format_user_agent(&version);
    }
    if let Some(version) = cached_version(false) {
        return format_user_agent(&version);
    }
    let local = local_opencode_version();
    if !local.is_empty() {
        store_version(&local);
        return format_user_agent(&local);
    }
    let version = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()
        .and_then(|runtime| runtime.block_on(published_version()))
        .or_else(|| cached_version(true))
        .unwrap_or_else(|| "0.0.0".to_string());
    store_version(&version);
    format_user_agent(&version)
}

fn env_version() -> Option<String> {
    std::env::var("CCP_OPENCODE_CLI_VERSION")
        .ok()
        .map(|value| parse_version(&value).unwrap_or(value))
        .filter(|value| !value.trim().is_empty())
}

fn format_user_agent(version: &str) -> String {
    format!("opencode/latest/{version}/cli")
}

fn cached_version(allow_stale: bool) -> Option<String> {
    let cache = UA_CACHE.lock().ok()?;
    if cache.version.is_empty() {
        return None;
    }
    if allow_stale || cache.at.is_some_and(|at| at.elapsed() < UA_REFRESH) {
        Some(cache.version.clone())
    } else {
        None
    }
}

fn store_version(version: &str) {
    if let Ok(mut cache) = UA_CACHE.lock() {
        cache.version = version.to_string();
        cache.at = Some(Instant::now());
    }
}

fn parse_version(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    for start in 0..bytes.len() {
        if !bytes[start].is_ascii_digit() {
            continue;
        }
        let rest = &text[start..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+')))
            .unwrap_or(rest.len());
        let candidate = &rest[..end];
        let parts: Vec<&str> = candidate
            .split(['-', '+'])
            .next()
            .unwrap_or("")
            .split('.')
            .collect();
        if parts.len() >= 3
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        {
            return Some(candidate.to_string());
        }
    }
    None
}

fn find_opencode_binary() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("CCP_OPENCODE_BIN")
        .or_else(|| std::env::var_os("OPENCODE_BIN"))
        .filter(|value| !value.is_empty())
    {
        let path = PathBuf::from(explicit);
        return is_executable(&path).then_some(path);
    }
    let name = if cfg!(windows) {
        "opencode.exe"
    } else {
        "opencode"
    };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).collect())
        .unwrap_or_default();
    if let Some(home) = home_dir() {
        dirs.push(home.join(".opencode").join("bin"));
        dirs.push(home.join(".local").join("bin"));
    }
    dirs.into_iter()
        .map(|dir| dir.join(name))
        .find(|path| is_executable(path))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn local_opencode_version() -> String {
    let Some(bin) = find_opencode_binary() else {
        return String::new();
    };
    let Ok(mut child) = Command::new(&bin)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return String::new();
    };
    let deadline = Instant::now() + VERSION_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return String::new();
            }
        }
    }
    let output = match child.wait_with_output() {
        Ok(output) => output,
        Err(_) => return String::new(),
    };
    let text = String::from_utf8_lossy(&output.stdout);
    parse_version(&text)
        .filter(|version| {
            version
                .split('.')
                .next()
                .and_then(|major| major.parse::<u32>().ok())
                .is_some_and(|major| major >= 2)
        })
        .unwrap_or_default()
}

async fn published_version() -> Option<String> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build()
        .ok()?;
    let response = client
        .get(REGISTRY_URL)
        .header(http::header::ACCEPT, "application/json")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let body: serde_json::Value = response.json().await.ok()?;
    body.get("version")
        .and_then(serde_json::Value::as_str)
        .and_then(parse_version)
}

/// The session id and project hash sent together on a Zen request. Both halves
/// rotate on the same 30-minute window and stay stable within it for one
/// conversation, so prompt caching sees the same client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZenSession {
    pub id: String,
    pub project: String,
}

pub fn zen_session(session_id: Option<&str>) -> ZenSession {
    let now = now_ms();
    zen_session_at(session_id, now)
}

fn zen_session_at(session_id: Option<&str>, now_ms: u64) -> ZenSession {
    let seed = session_id
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let bucket = now_ms / SESSION_MAX_AGE_MS;
    let bucket_ms = bucket * SESSION_MAX_AGE_MS;
    let mut hasher = Sha256::new();
    hasher.update(seed.as_bytes());
    hasher.update(b"\0");
    hasher.update(bucket.to_string().as_bytes());
    let digest = hasher.finalize();
    let counter = u64::from(digest[0]) << 4 | u64::from(digest[1] >> 4);
    let stamp = bucket_ms
        .saturating_mul(0x1000)
        .saturating_add(counter & 0x0fff);
    let masked = !stamp & ((1u64 << 48) - 1);
    let tail: String = digest[2..16]
        .iter()
        .map(|byte| BASE62[usize::from(*byte) % BASE62.len()] as char)
        .collect();
    let id = format!("ses_{masked:012x}{tail}");
    let mut directory = String::with_capacity(32);
    for byte in &digest[16..32] {
        directory.push_str(&format!("{byte:02x}"));
    }
    let project = Sha1::digest(format!("directory:{directory}").as_bytes());
    let project: String = project.iter().map(|byte| format!("{byte:02x}")).collect();
    ZenSession { id, project }
}

/// Fresh per-request W3C trace headers with one process-wide trace root,
/// matching the OpenCode CLI's propagation format.
pub fn trace_headers() -> [(&'static str, String); 2] {
    static TRACE_ROOT: LazyLock<String> = LazyLock::new(|| random_hex(16));
    let mut rng = rand::thread_rng();
    let mut span = [0u8; 8];
    let mut parent = [0u8; 8];
    rng.fill_bytes(&mut span);
    rng.fill_bytes(&mut parent);
    let span = hex(&span);
    let parent = hex(&parent);
    [
        ("b3", format!("{}-{}-1-{}", *TRACE_ROOT, span, parent)),
        ("traceparent", format!("00-{}-{}-01", *TRACE_ROOT, span)),
    ]
}

fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buffer);
    hex(&buffer)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// The timestamp the session id's leading 12 hex digits decode to. Exposed for
/// tests so the shape stays the one upstream decodes.
#[cfg(test)]
pub(crate) fn decoded_session_timestamp(id: &str) -> Option<u64> {
    let hex = id.strip_prefix("ses_")?.get(..12)?;
    let masked = u64::from_str_radix(hex, 16).ok()?;
    let stamp = !masked & ((1u64 << 48) - 1);
    Some(stamp >> 12)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_semver_out_of_version_output() {
        assert_eq!(parse_version("opencode v2.6.4"), Some("2.6.4".into()));
        assert_eq!(parse_version("1.2.3-beta.1\n"), Some("1.2.3-beta.1".into()));
        assert_eq!(parse_version("no version here"), None);
    }

    #[test]
    fn session_shape_decodes_and_rotates_with_its_project() {
        let now = 1_797_771_200_000;
        let first = zen_session_at(Some("conversation"), now);
        assert_eq!(first.id.len(), 30);
        assert!(first.id.starts_with("ses_"));
        assert_eq!(first.project.len(), 40);
        assert!(first.project.bytes().all(|b| b.is_ascii_hexdigit()));
        // The leading hex digits are the low 48 bits of ~(ms * 4096 + ctr),
        // the same field OpenCode's own generator writes.
        assert_eq!(
            decoded_session_timestamp(&first.id).map(|stamp| stamp & ((1u64 << 36) - 1)),
            Some((now / SESSION_MAX_AGE_MS * SESSION_MAX_AGE_MS) & ((1u64 << 36) - 1))
        );
        // Stable inside the window.
        assert_eq!(first, zen_session_at(Some("conversation"), now + 60_000));
        // Both halves rotate together in the next window.
        let next = zen_session_at(Some("conversation"), now + SESSION_MAX_AGE_MS);
        assert_ne!(first.id, next.id);
        assert_ne!(first.project, next.project);
        // Another conversation is another pair.
        assert_ne!(first.id, zen_session_at(Some("other"), now).id);
    }

    #[test]
    fn trace_headers_share_a_root_and_are_propagated() {
        let [b3, traceparent] = trace_headers();
        let parts: Vec<&str> = b3.1.split('-').collect();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0].len(), 32);
        assert_eq!(parts[1].len(), 16);
        assert_eq!(parts[2], "1");
        assert_eq!(parts[3].len(), 16);
        assert_eq!(traceparent.1, format!("00-{}-{}-01", parts[0], parts[1]));
        let [again, _] = trace_headers();
        assert!(again.1.starts_with(parts[0]));
        assert_ne!(again.1, b3.1);
    }
}
