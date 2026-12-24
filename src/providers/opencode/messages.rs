use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;

use axum::body::Body;
use bytes::Bytes;
use futures_util::StreamExt;

use crate::anthropic::schema::MessagesRequest;
use crate::anthropic::sse::{encode_sse_event, parse_sse_events};
use crate::monitor::{MonitorHandle, UsageObservation};
use crate::providers::grok::translate::stream::SseDecoder;
use crate::providers::upstream_error;
use crate::traffic::{StreamTrafficCapture, TrafficCapture};

const DEFAULT_MAX_TOKENS: u32 = 32_000;

pub fn prepare_request(
    body: &MessagesRequest,
    model: &str,
) -> Result<serde_json::Value, serde_json::Error> {
    let mut translated = serde_json::to_value(body)?;
    translated["model"] = serde_json::Value::String(model.to_string());
    translated["max_tokens"] = serde_json::json!(
        body.max_tokens
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_MAX_TOKENS)
    );
    if model == "minimax-m3" && translated.get("thinking").is_none() {
        translated["thinking"] = serde_json::json!({"type": "adaptive"});
    }
    strip_thought_signatures(&mut translated);
    Ok(translated)
}

/// Gemini replies from cc-proxy before v0.4.30 left a `thoughtSignature` on
/// tool calls. Clients saved it, and Anthropic answers 400 "Extra inputs are
/// not permitted" to a history that carries it.
fn strip_thought_signatures(body: &mut serde_json::Value) {
    let messages = body
        .get_mut("messages")
        .and_then(serde_json::Value::as_array_mut);
    for block in messages
        .into_iter()
        .flatten()
        .filter_map(|message| message.get_mut("content")?.as_array_mut())
        .flatten()
        .filter_map(serde_json::Value::as_object_mut)
    {
        block.remove("thoughtSignature");
    }
}

/// Collects an Anthropic Messages SSE stream into the non-streaming message
/// object. Some providers require the upstream call to stream even when the
/// caller asked for one JSON reply.
pub fn accumulate_response(bytes: &[u8]) -> anyhow::Result<serde_json::Value> {
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes)
        && value.is_object()
    {
        return Ok(value);
    }
    let mut message: Option<serde_json::Value> = None;
    let mut partial_inputs: HashMap<usize, String> = HashMap::new();
    for event in parse_sse_events(bytes) {
        let data = event.data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(data)?;
        match value.get("type").and_then(serde_json::Value::as_str) {
            Some("message_start") => {
                message = Some(
                    value
                        .get("message")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({})),
                );
            }
            Some("content_block_start") => {
                let block = value
                    .get("content_block")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let index = value
                    .get("index")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                let message = message.get_or_insert_with(|| serde_json::json!({}));
                let content = content_array(message);
                let index = index as usize;
                if index < content.len() {
                    content[index] = block;
                } else {
                    content.push(block);
                }
            }
            Some("content_block_delta") => {
                let Some(message) = message.as_mut() else {
                    continue;
                };
                let index = value
                    .get("index")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as usize;
                let Some(block) = content_array(message).get_mut(index) else {
                    continue;
                };
                let Some(delta) = value.get("delta") else {
                    continue;
                };
                match delta.get("type").and_then(serde_json::Value::as_str) {
                    Some("text_delta") => {
                        append_string(block, "text", delta.get("text"));
                    }
                    Some("thinking_delta") => {
                        append_string(block, "thinking", delta.get("thinking"));
                    }
                    Some("signature_delta") => {
                        append_string(block, "signature", delta.get("signature"));
                    }
                    Some("input_json_delta") => {
                        if let Some(partial) = delta
                            .get("partial_json")
                            .and_then(serde_json::Value::as_str)
                        {
                            partial_inputs.entry(index).or_default().push_str(partial);
                        }
                    }
                    _ => {}
                }
            }
            Some("content_block_stop") => {
                let Some(message) = message.as_mut() else {
                    continue;
                };
                let index = value
                    .get("index")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as usize;
                let Some(text) = partial_inputs.remove(&index) else {
                    continue;
                };
                let input: serde_json::Value =
                    serde_json::from_str(&text).unwrap_or_else(|_| serde_json::json!({}));
                if let Some(block) = content_array(message).get_mut(index) {
                    block["input"] = input;
                }
            }
            Some("message_delta") => {
                let Some(message) = message.as_mut() else {
                    continue;
                };
                if let Some(delta) = value.get("delta") {
                    for field in ["stop_reason", "stop_sequence"] {
                        if let Some(field_value) = delta.get(field) {
                            message[field] = field_value.clone();
                        }
                    }
                }
                if let Some(usage) = value.get("usage").and_then(serde_json::Value::as_object) {
                    if !message
                        .get("usage")
                        .is_some_and(serde_json::Value::is_object)
                    {
                        message["usage"] = serde_json::json!({});
                    }
                    if let Some(target) = message
                        .get_mut("usage")
                        .and_then(serde_json::Value::as_object_mut)
                    {
                        for (key, field_value) in usage {
                            target.insert(key.clone(), field_value.clone());
                        }
                    }
                }
            }
            Some("error") => {
                let detail = value
                    .pointer("/error/message")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("upstream error");
                anyhow::bail!("{detail}");
            }
            _ => {}
        }
    }
    let mut message =
        message.ok_or_else(|| anyhow::anyhow!("stream ended without message_start"))?;
    if !message
        .get("content")
        .is_some_and(serde_json::Value::is_array)
    {
        message["content"] = serde_json::json!([]);
    }
    if let Some(role) = message.get_mut("role")
        && !role.is_string()
    {
        *role = serde_json::json!("assistant");
    }
    if message.get("role").is_none() {
        message["role"] = serde_json::json!("assistant");
    }
    Ok(message)
}

fn content_array(message: &mut serde_json::Value) -> &mut Vec<serde_json::Value> {
    if !message
        .get("content")
        .is_some_and(serde_json::Value::is_array)
    {
        message["content"] = serde_json::json!([]);
    }
    message["content"]
        .as_array_mut()
        .expect("content was just made an array")
}

fn append_string(block: &mut serde_json::Value, field: &str, addition: Option<&serde_json::Value>) {
    let Some(text) = addition.and_then(serde_json::Value::as_str) else {
        return;
    };
    let existing = block
        .get(field)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    block[field] = serde_json::Value::String(format!("{existing}{text}"));
}

/// Passes an upstream that already speaks Anthropic Messages SSE through to
/// Claude Code as it arrives, and turns any stream that is not whole (a read
/// that fails, a frame that is not JSON, an end without `message_stop`) into
/// an `error` event. GLM shares it: the checks are about the wire shape, not
/// about who sent it.
///
/// Only whole frames go out, each written again from its decoded event. A
/// read can end halfway through a frame; forwarding it as it came glued the
/// next `error` event onto that half, and Claude Code could read neither.
pub fn stream_body<S, E>(
    upstream: S,
    provider: &'static str,
    monitor: Option<MonitorHandle>,
    req_id: String,
    traffic: Option<Arc<TrafficCapture>>,
) -> Body
where
    S: futures_util::Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Send + 'static,
{
    stream_body_with_transform(upstream, provider, monitor, req_id, traffic, None)
}

pub fn stream_body_with_transform<S, E>(
    upstream: S,
    provider: &'static str,
    monitor: Option<MonitorHandle>,
    req_id: String,
    traffic: Option<Arc<TrafficCapture>>,
    transform: Option<fn(&mut serde_json::Value)>,
) -> Body
where
    S: futures_util::Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Send + 'static,
{
    let state = MessagesStreamState {
        upstream,
        provider,
        transform,
        decoder: SseDecoder::default(),
        terminal: false,
        error_sent: false,
        monitor,
        req_id,
        bytes: 0,
        chunks: 0,
        stream_capture: traffic.as_ref().map(|traffic| traffic.stream_capture()),
        traffic,
    };
    let stream = futures_util::stream::unfold(state, |mut state| async move {
        state
            .next_output()
            .await
            .map(|bytes| (Ok::<Bytes, Infallible>(bytes), state))
    });
    Body::from_stream(stream)
}

struct MessagesStreamState<S> {
    upstream: S,
    provider: &'static str,
    transform: Option<fn(&mut serde_json::Value)>,
    decoder: SseDecoder,
    terminal: bool,
    error_sent: bool,
    monitor: Option<MonitorHandle>,
    req_id: String,
    bytes: u64,
    chunks: u64,
    stream_capture: Option<StreamTrafficCapture>,
    traffic: Option<Arc<TrafficCapture>>,
}

impl<S, E> MessagesStreamState<S>
where
    S: futures_util::Stream<Item = Result<Bytes, E>> + Unpin,
{
    async fn next_output(&mut self) -> Option<Bytes> {
        if self.terminal {
            return None;
        }
        if self.error_sent {
            self.terminal = true;
            return None;
        }

        loop {
            let chunk = match self.upstream.next().await {
                Some(Ok(chunk)) => chunk,
                Some(Err(_)) => return Some(self.cut_off("transport", "upstream_stream")),
                None => {
                    if self.decoder.finish().is_err() {
                        return Some(self.cut_off("decoder", "incomplete_stream"));
                    }
                    return Some(self.cut_off("protocol", "missing_message_stop"));
                }
            };
            if self.bytes == 0
                && let Some(monitor) = self.monitor.as_ref()
            {
                monitor.generation_started(&self.req_id);
            }
            self.bytes = self.bytes.saturating_add(chunk.len() as u64);
            self.chunks = self.chunks.saturating_add(1);
            if let Some(output) = self.relay(&chunk) {
                return Some(Bytes::from(output));
            }
        }
    }

    /// The whole frames `chunk` completes, or None when it completes none. A
    /// failure comes after the frames before it, which reached cc-proxy whole
    /// and are still worth sending.
    fn relay(&mut self, chunk: &[u8]) -> Option<Vec<u8>> {
        let events = match self.decoder.push(chunk) {
            Ok(events) => events,
            Err(_) => return Some(self.fail_at("decoder", "malformed_sse")),
        };
        let mut output = Vec::new();
        let mut input_tokens = None;
        let mut output_tokens = None;
        let mut terminal = false;
        for event in events {
            // Some Anthropic-compatible gateways end with OpenAI's `data:
            // [DONE]`, even after message_stop. GLM forwarded z.ai's bytes
            // raw before it came through here, so nothing shows z.ai never
            // sends one, and failing a finished answer over a terminator
            // costs the whole turn. It is skipped, not parsed, and still
            // forwarded, as GLM always did.
            if event.data.trim() == "[DONE]" {
                output.extend(encode_sse_event(event.event.as_deref(), &event.data));
                continue;
            }
            if terminal {
                output.extend(self.fail_at("protocol", "event_after_message_stop"));
                return Some(output);
            }
            let mut value: serde_json::Value = match serde_json::from_str(&event.data) {
                Ok(value) => value,
                Err(_) => {
                    output.extend(self.fail_at("json", "malformed_event"));
                    return Some(output);
                }
            };
            if let Some(capture) = self.stream_capture.as_mut() {
                capture.upstream_event(event.event.as_deref(), &value);
            }
            if let Some(transform) = self.transform {
                transform(&mut value);
            }
            if let Some(capture) = self.stream_capture.as_mut() {
                capture
                    .downstream_event(event.event.as_deref().unwrap_or("message"), value.clone());
            }
            input_tokens = value
                .pointer("/message/usage/input_tokens")
                .or_else(|| value.pointer("/usage/input_tokens"))
                .and_then(serde_json::Value::as_u64)
                .or(input_tokens);
            if let Some(monitor) = self.monitor.as_ref()
                && let Some(usage) = value
                    .pointer("/message/usage")
                    .or_else(|| value.get("usage"))
            {
                monitor.usage_observed(&self.req_id, UsageObservation::anthropic(usage));
            }
            output_tokens = value
                .pointer("/message/usage/output_tokens")
                .or_else(|| value.pointer("/usage/output_tokens"))
                .and_then(serde_json::Value::as_u64)
                .or(output_tokens);
            let kind = value.get("type").and_then(serde_json::Value::as_str);
            if event.event.as_deref() == Some("error") || kind == Some("error") {
                // Forward what failed, not that something did: Claude Code
                // retries an overload, waits out a throttle, and compacts a
                // prompt that is too long, but only when the type says so.
                let failure = upstream_error::from_stream(
                    value.get("error").unwrap_or(&value),
                    self.provider,
                );
                output.extend(self.fail(
                    "upstream",
                    "error_event",
                    failure.error_type(),
                    &failure.message,
                ));
                return Some(output);
            }
            let data = self.transform.map(|_| value.to_string());
            output.extend(encode_sse_event(
                event.event.as_deref(),
                data.as_deref().unwrap_or(&event.data),
            ));
            if event.event.as_deref() == Some("message_stop") || kind == Some("message_stop") {
                terminal = true;
            }
        }
        if let Some(monitor) = self.monitor.as_ref() {
            monitor.stream_progress(
                &self.req_id,
                chunk.len() as u64,
                1,
                input_tokens,
                output_tokens,
            );
        }
        if terminal {
            // The answer is whole once message_stop is out. A read can end
            // partway through what trails it (z.ai's `data: [DONE]`), and
            // failing the finished turn over that half frame would cost the
            // whole answer, so the half frame is dropped.
            self.terminal = true;
            self.finish_capture(true);
        }
        (!output.is_empty()).then_some(output)
    }

    /// The answer stopped partway: the read failed or timed out, or the
    /// stream closed before `message_stop`. Saying so, rather than "invalid",
    /// tells the reader that sending it again is the fix.
    fn cut_off(&mut self, stage: &str, kind: &str) -> Bytes {
        let message = format!(
            "{} stopped before the answer finished. Try again.",
            self.provider
        );
        Bytes::from(self.fail(stage, kind, "api_error", &message))
    }

    fn fail_at(&mut self, stage: &str, kind: &str) -> Vec<u8> {
        let message = format!("{} sent a stream cc-proxy could not read.", self.provider);
        self.fail(stage, kind, "api_error", &message)
    }

    fn fail(&mut self, stage: &str, kind: &str, error_type: &str, message: &str) -> Vec<u8> {
        self.error_sent = true;
        if let Some(capture) = self.stream_capture.as_mut() {
            capture.malformed(stage, kind);
        }
        if let Some(traffic) = self.traffic.as_ref() {
            traffic.write_json(
                "060-messages-stream-error",
                &serde_json::json!({
                    "stage": stage,
                    "kind": kind,
                    "bytes": self.bytes,
                    "chunks": self.chunks,
                }),
            );
        }
        let value = serde_json::json!({
            "type": "error",
            "error": {
                "type": error_type,
                "message": message
            }
        });
        if let Some(capture) = self.stream_capture.as_mut() {
            capture.downstream_event("error", value.clone());
        }
        self.finish_capture(false);
        encode_sse_event(Some("error"), &value.to_string())
    }

    fn finish_capture(&mut self, completed: bool) {
        if let (Some(capture), Some(traffic)) = (self.stream_capture.take(), self.traffic.as_ref())
        {
            capture.finish_named(
                traffic,
                serde_json::json!({
                    "kind": if completed { "stream_completion" } else { "stream_error" },
                    "bytes": self.bytes,
                    "chunks": self.chunks,
                }),
                "061-messages-stream-summary",
            );
        }
    }
}

impl<S> Drop for MessagesStreamState<S> {
    fn drop(&mut self) {
        if self.terminal || self.stream_capture.is_none() {
            return;
        }
        if let (Some(capture), Some(traffic)) = (self.stream_capture.take(), self.traffic.as_ref())
        {
            capture.finish_named(
                traffic,
                serde_json::json!({
                    "kind": "stream_abandoned",
                    "reason": "downstream_body_dropped",
                    "bytes": self.bytes,
                    "chunks": self.chunks,
                }),
                "061-messages-stream-summary",
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn saved_gemini_tool_calls_lose_their_signature() {
        let body: MessagesRequest = serde_json::from_value(json!({
            "model": "claude-opus-5-6",
            "messages": [
                {"role": "user", "content": "go"},
                {"role": "assistant", "content": [{
                    "type": "tool_use", "id": "call_1", "name": "Bash",
                    "input": {"thoughtSignature": "caller data"}, "thoughtSignature": "sig"
                }]}
            ]
        }))
        .unwrap();
        let translated = prepare_request(&body, "claude-opus-5-6").unwrap();
        assert_eq!(translated["messages"][0]["content"], "go");
        assert_eq!(
            translated["messages"][1]["content"],
            json!([{
                "type": "tool_use", "id": "call_1", "name": "Bash",
                "input": {"thoughtSignature": "caller data"}
            }])
        );
    }

    #[test]
    fn minimax_m3_defaults_to_adaptive_thinking_without_overriding_the_caller() {
        let body: MessagesRequest = serde_json::from_value(json!({
            "model": "minimax-m3",
            "messages": [{"role": "user", "content": "hello"}]
        }))
        .unwrap();
        let translated = prepare_request(&body, "minimax-m3").unwrap();
        assert_eq!(translated["thinking"], json!({"type": "adaptive"}));
        assert_eq!(translated["max_tokens"], DEFAULT_MAX_TOKENS);

        let body: MessagesRequest = serde_json::from_value(json!({
            "model": "minimax-m3",
            "max_tokens": 2048,
            "messages": [{"role": "user", "content": "hello"}],
            "thinking": {"type": "enabled", "budget_tokens": 2048}
        }))
        .unwrap();
        let translated = prepare_request(&body, "minimax-m3").unwrap();
        assert_eq!(
            translated["thinking"],
            json!({"type": "enabled", "budget_tokens": 2048})
        );
        assert_eq!(translated["max_tokens"], 2048);
    }

    fn relay<const N: usize>(
        reads: [&'static [u8]; N],
    ) -> MessagesStreamState<impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Unpin>
    {
        MessagesStreamState {
            upstream: futures_util::stream::iter(reads.map(|read| Ok(Bytes::from_static(read)))),
            provider: "OpenCode Go",
            transform: None,
            decoder: SseDecoder::default(),
            terminal: false,
            error_sent: false,
            monitor: None,
            req_id: "req".into(),
            bytes: 0,
            chunks: 0,
            stream_capture: None,
            traffic: None,
        }
    }

    #[tokio::test]
    async fn oauth_transform_runs_after_a_split_frame_is_complete() {
        let mut state = relay([
            b"event: content_block_start\ndata: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"tool_use\",\"name\":\"custom_",
            b"Read\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        ]);
        state.transform = Some(|value| {
            if let Some(block) = value.get_mut("content_block") {
                block["name"] = "Read".into();
            }
        });
        let bytes = state.next_output().await.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("\"name\":\"Read\""), "{text}");
        assert!(!text.contains("custom_"));
        assert!(text.contains("message_stop"));
        assert!(state.next_output().await.is_none());
    }

    #[tokio::test]
    async fn live_stream_ends_cleanly_when_half_a_frame_trails_message_stop() {
        let message_stop = "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let mut state =
            relay([b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\ndata: [DO"]);
        let output = state.next_output().await.expect("message_stop");
        assert_eq!(String::from_utf8_lossy(&output), message_stop);
        assert!(state.next_output().await.is_none());
    }

    #[tokio::test]
    async fn live_stream_forwards_the_upstream_error_type() {
        let mut state = relay([
            b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n",
        ]);
        let output = state.next_output().await.expect("error event");
        let output = String::from_utf8_lossy(&output);
        assert!(output.contains("overloaded_error"), "{output}");
        assert!(output.contains("Overloaded"), "{output}");
    }

    #[tokio::test]
    async fn live_stream_rejects_a_complete_event_after_message_stop() {
        let mut state = relay([concat!(
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"late\"}}\n\n"
        )
        .as_bytes()]);
        let output = state.next_output().await.expect("error event");
        assert!(
            String::from_utf8_lossy(&output)
                .contains("OpenCode Go sent a stream cc-proxy could not read.")
        );
    }

    #[test]
    fn accumulate_response_collects_sse_blocks_and_usage() {
        let stream = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"m\",\"stop_reason\":null,\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"Read\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"file_path\\\":\\\"a\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":3}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let message = accumulate_response(stream.as_bytes()).unwrap();
        assert_eq!(message["content"][0]["text"], "hi");
        assert_eq!(message["content"][1]["name"], "Read");
        assert_eq!(
            message["content"][1]["input"],
            serde_json::json!({"file_path": "a"})
        );
        assert_eq!(message["stop_reason"], "tool_use");
        assert_eq!(message["usage"]["input_tokens"], 5);
        assert_eq!(message["usage"]["output_tokens"], 3);
    }

    #[tokio::test]
    async fn live_stream_sends_a_split_frame_whole_before_the_error_after_it() {
        // The first read ends halfway through the delta. Sent as it came,
        // the error event in the next read was glued onto that half.
        let mut state = relay([
            b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,",
            b"\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\r\n\r\nevent: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"Slow down\"}}\n\n",
        ]);
        let output = state.next_output().await.expect("frames");
        let output = String::from_utf8_lossy(&output);
        let delta = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n";
        assert!(output.starts_with(delta), "{output}");
        let error = &output[delta.len()..];
        assert!(error.starts_with("event: error\ndata: "), "{output}");
        assert!(error.contains("rate_limit_error") && error.contains("Slow down"));
        assert!(state.next_output().await.is_none());
    }
}
