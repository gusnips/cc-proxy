//! Share HTTP connection recovery across Codex accounts on the same endpoint.

use std::{future::Future, sync::Mutex, time::Duration};
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::provider::RequestContext;
use crate::retry::{compute_backoff_delay, sleep};

use super::client::{
    CodexError, CodexErrorOrigin, HTTP_CONNECT_ERROR_DETAIL, HTTP_CONNECT_TIMEOUT,
};

const WAIT_LIMIT: Duration = Duration::from_secs(180);
const PROBE_INTERVAL: Duration = Duration::from_secs(5);
pub(super) const RECONNECT_EXPIRED_DETAIL: &str = "codex_reconnect_expired";

#[derive(Default)]
pub(super) struct HttpReconnect {
    next_probe: Mutex<Option<Instant>>,
    probe: tokio::sync::Mutex<()>,
}

impl HttpReconnect {
    fn next_probe(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.next_probe.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) async fn send<T, F: Future<Output = Result<T, CodexError>>>(
        &self,
        ctx: &RequestContext,
        deadline: &mut Option<Instant>,
        mut send: impl FnMut() -> F,
    ) -> Result<T, CodexError> {
        let Some(monitor) = ctx.monitor.as_ref() else {
            return send().await;
        };
        let needs_probe = self.next_probe().is_some();
        if !needs_probe {
            match send().await {
                Err(error) if is_connect_failure(&error) => {
                    self.next_probe().get_or_insert_with(Instant::now);
                }
                result => return result,
            }
        }

        monitor.request_reconnecting(&ctx.req_id);
        let until = *deadline.get_or_insert_with(|| Instant::now() + WAIT_LIMIT);
        let result = self.resume(send, until).await;
        monitor.request_released(&ctx.req_id);
        result
    }

    async fn resume<T, F: Future<Output = Result<T, CodexError>>>(
        &self,
        mut send: impl FnMut() -> F,
        deadline: Instant,
    ) -> Result<T, CodexError> {
        loop {
            let probe = timeout_at(deadline, self.probe.lock())
                .await
                .map_err(|_| expired())?;
            let retry_at = *self.next_probe();
            let Some(retry_at) = retry_at else {
                drop(probe);
                // Spread the first sends after recovery without delaying healthy traffic.
                timeout_at(deadline, sleep(compute_backoff_delay(0, None).wait_ms))
                    .await
                    .map_err(|_| expired())?;
                if Instant::now() >= deadline {
                    return Err(expired());
                }
                if self.next_probe().is_some() {
                    continue;
                }
                match send().await {
                    Err(error) if is_connect_failure(&error) => {
                        self.next_probe().get_or_insert_with(Instant::now);
                        continue;
                    }
                    result => return result,
                }
            };
            if retry_at >= deadline || Instant::now() >= deadline {
                return Err(expired());
            }
            sleep_until(retry_at).await;
            if Instant::now() >= deadline {
                return Err(expired());
            }
            // Only serialize connection attempts. Once the connect timeout has
            // passed, the request may be waiting for the model, not the network.
            // Poll the same request to completion even after giving up the lane.
            let mut request = std::pin::pin!(send());
            let mut probe = Some(probe);
            let result = tokio::select! {
                biased;
                result = &mut request => result,
                () = tokio::time::sleep(HTTP_CONNECT_TIMEOUT) => {
                    drop(probe.take());
                    request.await
                }
            };
            match result {
                Err(error) if is_connect_failure(&error) => {
                    let mut next = self.next_probe();
                    if probe.is_some() {
                        *next = Some(Instant::now() + PROBE_INTERVAL);
                    } else {
                        next.get_or_insert_with(|| Instant::now() + PROBE_INTERVAL);
                    }
                }
                result => {
                    let mut next = self.next_probe();
                    if *next == Some(retry_at) {
                        *next = None;
                    }
                    return result;
                }
            }
        }
    }
}

fn is_connect_failure(error: &CodexError) -> bool {
    error.detail.as_deref() == Some(HTTP_CONNECT_ERROR_DETAIL)
}

fn expired() -> CodexError {
    CodexError {
        status: 503,
        message:
            "Still can't connect to Codex. Check your internet connection, then retry this turn."
                .into(),
        detail: Some(RECONNECT_EXPIRED_DETAIL.into()),
        retry_after: None,
        usage_limit: None,
        origin: CodexErrorOrigin::Http,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::{EndpointKind, MonitorHandle, RequestStatus};
    use std::sync::Arc;

    fn context(monitor: &MonitorHandle, id: &str) -> RequestContext {
        monitor.request_started(id, None, None, EndpointKind::Messages);
        RequestContext {
            req_id: id.into(),
            session_id: None,
            session_seq: None,
            provider: "codex".into(),
            account: None,
            traffic: None,
            monitor: Some(monitor.clone()),
        }
    }

    fn connection_refused() -> CodexError {
        CodexError {
            detail: Some(HTTP_CONNECT_ERROR_DETAIL.into()),
            ..CodexError::new(0, "test connection refused".into())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shared_reconnect_probes_once_at_a_time_and_resumes_only_open_chats() {
        let gate = Arc::new(HttpReconnect::default());
        let monitor = MonitorHandle::default();
        let start = Instant::now();
        let online_at = start + Duration::from_secs(120);
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let run = |id: &'static str| {
            let gate = gate.clone();
            let attempts = attempts.clone();
            let ctx = context(&monitor, id);
            tokio::spawn(async move {
                gate.send(&ctx, &mut None, || async {
                    attempts.lock().unwrap().push((id, Instant::now()));
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if Instant::now() < online_at {
                        Err(connection_refused())
                    } else {
                        Ok(id)
                    }
                })
                .await
            })
        };
        let first = run("first");
        monitor.wait_until_held("first", true).await;
        let second = run("second");
        let cancelled = run("cancelled");
        monitor.wait_until_held("cancelled", true).await;
        cancelled.abort();
        assert!(cancelled.await.unwrap_err().is_cancelled());
        assert_eq!(first.await.unwrap().unwrap(), "first");
        assert_eq!(second.await.unwrap().unwrap(), "second");
        let attempts = attempts.lock().unwrap();
        assert!(!attempts.iter().any(|(id, _)| *id == "cancelled"));
        let retries: Vec<_> = attempts
            .iter()
            .skip(1)
            .filter(|(_, at)| *at < online_at)
            .collect();
        assert!(retries.len() > 1);
        assert!(
            retries
                .windows(2)
                .all(|pair| pair[1].1 - pair[0].1 >= PROBE_INTERVAL)
        );
        assert!(
            monitor
                .snapshot()
                .active
                .iter()
                .filter(|row| row.request_id != "cancelled")
                .all(|row| row.status != RequestStatus::Retrying)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shared_reconnect_does_not_make_other_chats_wait_for_the_first_reply() {
        let gate = HttpReconnect::default();
        let monitor = MonitorHandle::default();
        let first = context(&monitor, "slow");
        let second = context(&monitor, "fast");
        let mut sends = 0;
        let mut deadline = None;
        let slow_reply = gate.send(&first, &mut deadline, || {
            sends += 1;
            let initial = sends == 1;
            async move {
                if initial {
                    return Err(connection_refused());
                }
                tokio::time::sleep(WAIT_LIMIT + Duration::from_secs(1)).await;
                Ok(())
            }
        });
        let fast_reply = async {
            monitor.wait_until_held("slow", true).await;
            let start = Instant::now();
            gate.send(&second, &mut None, || async { Ok(()) })
                .await
                .unwrap();
            assert!(start.elapsed() < WAIT_LIMIT);
        };
        let (result, ()) = tokio::join!(slow_reply, fast_reply);
        result.unwrap();
        assert_eq!(sends, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn shared_reconnect_does_not_restart_the_clock_after_another_drop() {
        let gate = HttpReconnect::default();
        let monitor = MonitorHandle::default();
        let ctx = context(&monitor, "two-drops");
        let mut deadline = None;
        let mut sends = 0;
        gate.send(&ctx, &mut deadline, || {
            sends += 1;
            async move {
                if sends == 1 {
                    Err(connection_refused())
                } else {
                    Ok(())
                }
            }
        })
        .await
        .unwrap();
        tokio::time::advance(WAIT_LIMIT - PROBE_INTERVAL).await;
        let error = gate
            .send(&ctx, &mut deadline, || async {
                Err::<(), _>(connection_refused())
            })
            .await
            .unwrap_err();
        assert_eq!(error.detail.as_deref(), Some(RECONNECT_EXPIRED_DETAIL));
        assert_eq!(Instant::now(), deadline.unwrap() - PROBE_INTERVAL);
    }

    #[tokio::test(start_paused = true)]
    async fn shared_reconnect_stops_a_turn_when_connection_stays_down() {
        let gate = HttpReconnect::default();
        let monitor = MonitorHandle::default();
        let ctx = context(&monitor, "timeout");
        let error = gate
            .send(&ctx, &mut None, || async {
                Err::<(), _>(connection_refused())
            })
            .await
            .unwrap_err();
        assert_eq!(error.status, 503);
        assert_eq!(error.detail.as_deref(), Some(RECONNECT_EXPIRED_DETAIL));
        assert!(
            super::super::codex_error_message(&error).contains("Check your internet connection")
        );
        assert_ne!(monitor.snapshot().active[0].status, RequestStatus::Retrying);
    }
}
