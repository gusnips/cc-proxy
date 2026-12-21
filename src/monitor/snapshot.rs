//! Immutable dashboard read models. Process-local clocks and mutable accounting
//! stay in the monitor store; viewers receive elapsed durations and computed rates.
use super::{
    ActiveRequest, CompletedRequest, EndpointKind, MonitorState, RequestStatus, SessionSummary,
    Throughput,
    accounting::{AccountUsage, UsageTotals},
};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    time::{Duration, SystemTime},
};

pub const PROTOCOL_VERSION: u32 = 1;

fn default_snapshot_at() -> SystemTime {
    SystemTime::now()
}

fn default_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorResponse {
    pub version: u32,
    pub snapshot: MonitorSnapshot,
}

impl From<MonitorState> for MonitorResponse {
    fn from(state: MonitorState) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            snapshot: state.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum SnapshotUpdate {
    Live(MonitorSnapshot),
    Disconnected {
        snapshot: MonitorSnapshot,
        error: String,
    },
}

impl SnapshotUpdate {
    pub fn snapshot(&self) -> &MonitorSnapshot {
        match self {
            Self::Live(snapshot) | Self::Disconnected { snapshot, .. } => snapshot,
        }
    }

    pub fn connection_error(&self) -> Option<&str> {
        match self {
            Self::Live(_) => None,
            Self::Disconnected { error, .. } => Some(error),
        }
    }

    pub(super) fn updated(self, result: Result<MonitorSnapshot, String>) -> Self {
        match result {
            Ok(snapshot) => Self::Live(snapshot),
            Err(error) => {
                let snapshot = match self {
                    Self::Live(snapshot) | Self::Disconnected { snapshot, .. } => snapshot,
                };
                Self::Disconnected { snapshot, error }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorSnapshot {
    pub started_at: SystemTime,
    #[serde(default = "default_snapshot_at")]
    pub snapshot_at: SystemTime,
    /// Version of the proxy serving this snapshot.
    #[serde(default = "default_app_version")]
    pub app_version: String,
    pub uptime: Duration,
    #[serde(default)]
    pub requests_paused: bool,
    #[serde(default)]
    pub wait_for_reset: bool,
    pub sessions: Vec<SessionSnapshot>,
    pub active: Vec<ActiveSnapshot>,
    pub recent: Vec<CompletedSnapshot>,
    #[serde(default)]
    pub account_usage: Vec<AccountUsage>,
}

impl MonitorSnapshot {
    /// What the dashboard shows before any proxy has answered.
    pub fn empty() -> Self {
        let now = SystemTime::now();
        Self {
            started_at: now,
            snapshot_at: now,
            app_version: default_app_version(),
            uptime: Duration::ZERO,
            requests_paused: false,
            wait_for_reset: false,
            sessions: Vec::new(),
            active: Vec::new(),
            recent: Vec::new(),
            account_usage: Vec::new(),
        }
    }
}

impl From<MonitorState> for MonitorSnapshot {
    fn from(state: MonitorState) -> Self {
        Self {
            started_at: state.started_at,
            snapshot_at: SystemTime::now(),
            app_version: default_app_version(),
            uptime: state.uptime,
            requests_paused: state.requests_paused,
            wait_for_reset: state.wait_for_reset,
            sessions: state.sessions.into_iter().map(Into::into).collect(),
            active: state.active.into_iter().map(Into::into).collect(),
            recent: state.recent.into_iter().map(Into::into).collect(),
            account_usage: state.account_usage,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveSnapshot {
    pub request_id: String,
    pub session_id: Option<String>,
    pub session_seq: Option<u64>,
    pub project: Option<String>,
    pub provider: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub account: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub endpoint: EndpointKind,
    pub started_at: SystemTime,
    pub generation_started_at: Option<SystemTime>,
    pub generation_finished_at: Option<SystemTime>,
    pub generation_duration: Option<Duration>,
    pub status: RequestStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_until_ms: Option<u64>,
    pub streamed_bytes: u64,
    pub stream_chunks: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub usage: UsageTotals,
    pub error: Option<String>,
    pub traffic_capture_path: Option<PathBuf>,
    elapsed: Duration,
    throughput: Throughput,
}

impl ActiveSnapshot {
    pub fn elapsed(&self) -> Duration {
        self.elapsed
    }
    pub fn rate(&self) -> Throughput {
        self.throughput.clone()
    }
}

impl From<ActiveRequest> for ActiveSnapshot {
    fn from(value: ActiveRequest) -> Self {
        let throughput = value.rate();
        let elapsed = value.elapsed();
        Self {
            request_id: value.request_id,
            session_id: value.session_id,
            session_seq: value.session_seq,
            project: value.project,
            provider: value.provider,
            account_id: value.account_id,
            account: value.account,
            model: value.model,
            effort: value.effort,
            endpoint: value.endpoint,
            started_at: value.started_at,
            generation_started_at: value.generation_started_at,
            generation_finished_at: value.generation_finished_at,
            generation_duration: value.generation_duration,
            status: value.status,
            wait_until_ms: value.wait_until_ms,
            streamed_bytes: value.streamed_bytes,
            stream_chunks: value.stream_chunks,
            input_tokens: value.usage.input_or(value.input_tokens),
            output_tokens: value.usage.output_or(value.output_tokens),
            usage: value.usage,
            error: value.error,
            traffic_capture_path: value.traffic_capture_path,
            elapsed,
            throughput,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletedSnapshot {
    pub request_id: String,
    pub session_id: Option<String>,
    pub session_seq: Option<u64>,
    pub project: Option<String>,
    pub provider: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub account: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub endpoint: EndpointKind,
    pub started_at: SystemTime,
    pub generation_started_at: Option<SystemTime>,
    pub generation_finished_at: Option<SystemTime>,
    pub generation_duration: Option<Duration>,
    pub status: RequestStatus,
    pub streamed_bytes: u64,
    pub stream_chunks: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub usage: UsageTotals,
    pub error: Option<String>,
    pub traffic_capture_path: Option<PathBuf>,
    pub finished_at: SystemTime,
    pub http_status: Option<u16>,
    pub latency: Duration,
    throughput: Throughput,
}

impl CompletedSnapshot {
    pub fn rate(&self) -> Throughput {
        self.throughput.clone()
    }
}

impl From<CompletedRequest> for CompletedSnapshot {
    fn from(value: CompletedRequest) -> Self {
        let throughput = value.rate();
        Self {
            request_id: value.request_id,
            session_id: value.session_id,
            session_seq: value.session_seq,
            project: value.project,
            provider: value.provider,
            account_id: value.account_id,
            account: value.account,
            model: value.model,
            effort: value.effort,
            endpoint: value.endpoint,
            started_at: value.started_at,
            generation_started_at: value.generation_started_at,
            generation_finished_at: value.generation_finished_at,
            generation_duration: value.generation_duration,
            status: value.status,
            streamed_bytes: value.streamed_bytes,
            stream_chunks: value.stream_chunks,
            input_tokens: value.usage.input_or(value.input_tokens),
            output_tokens: value.usage.output_or(value.output_tokens),
            usage: value.usage,
            error: value.error,
            traffic_capture_path: value.traffic_capture_path,
            finished_at: value.finished_at,
            http_status: value.http_status,
            latency: value.latency,
            throughput,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub session_id: Option<String>,
    pub project: Option<String>,
    pub active_count: usize,
    pub request_count: usize,
    pub failure_count: usize,
    pub provider: Option<String>,
    #[serde(default)]
    pub account: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub last_seen: SystemTime,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub usage: UsageTotals,
    pub output_token_samples: Vec<(SystemTime, u64)>,
    pub generation_duration: Duration,
    pub last_status: String,
    throughput: Throughput,
}

impl SessionSnapshot {
    pub fn rate(&self) -> Throughput {
        self.throughput.clone()
    }
}

impl From<SessionSummary> for SessionSnapshot {
    fn from(value: SessionSummary) -> Self {
        let throughput = value.rate();
        Self {
            session_id: value.session_id,
            project: value.project,
            active_count: value.active_count,
            request_count: value.request_count,
            failure_count: value.failure_count,
            provider: value.provider,
            account: value.account,
            model: value.model,
            effort: value.effort,
            last_seen: value.last_seen,
            input_tokens: value.input_tokens,
            output_tokens: value.output_tokens,
            usage: value.usage,
            output_token_samples: value.output_token_samples,
            generation_duration: value.generation_duration,
            last_status: value.last_status,
            throughput,
        }
    }
}

impl SessionSnapshot {
    pub fn label(&self) -> String {
        self.session_id
            .clone()
            .unwrap_or_else(|| "no-session".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::MonitorHandle;

    #[test]
    fn account_names_follow_the_attempt_and_survive_completion() {
        let monitor = MonitorHandle::default();
        monitor.request_started(
            "first",
            Some("session".into()),
            Some(1),
            EndpointKind::Messages,
        );
        monitor.account_selected("first", "home-id", "home");
        assert_eq!(
            monitor.snapshot().active[0].account.as_deref(),
            Some("home")
        );
        monitor.account_selected("first", "work-id", "work");
        monitor.request_completed("first", 200, None, None);
        monitor.request_started(
            "second",
            Some("session".into()),
            Some(2),
            EndpointKind::Messages,
        );
        monitor.account_selected("second", "home-id", "home");
        let snapshot: MonitorSnapshot = monitor.snapshot().into();
        assert_eq!(snapshot.recent[0].account.as_deref(), Some("work"));
        assert_eq!(snapshot.recent[0].account_id.as_deref(), Some("work-id"));
        assert_eq!(snapshot.active[0].account.as_deref(), Some("home"));
        assert_eq!(snapshot.active[0].account_id.as_deref(), Some("home-id"));
        let encoded = serde_json::to_string(&snapshot).unwrap();
        let decoded: MonitorSnapshot = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, snapshot);
        assert_eq!(decoded.sessions[0].account.as_deref(), Some("home"));
    }

    #[test]
    fn a_fallback_provider_replaces_the_first_one_and_its_account() {
        let monitor = MonitorHandle::default();
        monitor.request_started("r", None, None, EndpointKind::Messages);
        monitor.provider_selected("r", "codex", "gpt-6.1-sol", None);
        monitor.account_selected("r", "codex-id", "account-5");
        monitor.provider_switched("r", "claude", "claude-opus-5-5");
        let switched = monitor.snapshot();
        assert_eq!(switched.active[0].provider.as_deref(), Some("claude"));
        assert_eq!(switched.active[0].model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(switched.active[0].account, None);
        monitor.account_selected("r", "claude-id", "contato@openwings.com.br");
        monitor.request_completed("r", 200, None, None);
        let done: MonitorSnapshot = monitor.snapshot().into();
        assert_eq!(done.recent[0].provider.as_deref(), Some("claude"));
        assert_eq!(done.recent[0].account_id.as_deref(), Some("claude-id"));
    }

    #[test]
    fn snapshot_round_trip_preserves_accounting_without_process_clocks() {
        let monitor = MonitorHandle::default();
        monitor.request_started(
            "active",
            Some("session".into()),
            Some(2),
            EndpointKind::Messages,
        );
        monitor.provider_selected("active", "codex", "gpt-6-astra", Some("high".into()));
        monitor.stream_progress("active", 40, 1, Some(8), Some(3));
        monitor.request_started(
            "done",
            Some("session".into()),
            Some(1),
            EndpointKind::CountTokens,
        );
        monitor.request_completed("done", 200, Some(11), None);
        let snapshot = MonitorSnapshot::from(monitor.snapshot());
        let encoded = serde_json::to_string(&snapshot).unwrap();
        assert!(!encoded.contains("instant"));
        let decoded: MonitorSnapshot = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, snapshot);
        assert_eq!(decoded.snapshot_at, snapshot.snapshot_at);
        assert_eq!(decoded.uptime, snapshot.uptime);
        assert_eq!(decoded.active[0].elapsed(), snapshot.active[0].elapsed());
        assert_eq!(decoded.active[0].rate(), snapshot.active[0].rate());
        assert_eq!(decoded.sessions[0].rate(), snapshot.sessions[0].rate());
        assert_eq!(decoded.recent[0].http_status, Some(200));
    }

    #[test]
    fn snapshot_deserialization_accepts_legacy_and_newer_fields() {
        let snapshot: MonitorSnapshot = MonitorHandle::default().snapshot().into();
        let mut legacy = serde_json::to_value(&snapshot).unwrap();
        legacy.as_object_mut().unwrap().remove("snapshot_at");
        let decoded: MonitorSnapshot = serde_json::from_value(legacy).unwrap();
        assert!(decoded.snapshot_at >= snapshot.started_at);

        let mut newer = serde_json::to_value(&snapshot).unwrap();
        newer
            .as_object_mut()
            .unwrap()
            .insert("future_field".into(), serde_json::json!(true));
        let decoded: MonitorSnapshot = serde_json::from_value(newer).unwrap();
        assert_eq!(decoded.snapshot_at, snapshot.snapshot_at);
    }
}
