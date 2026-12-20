//! Google Gemini `v1beta` (`generateContent` / `streamGenerateContent?alt=sse`)
//! wire translator. Shared by OpenCode (`opencode`, `opencode-zen`), the
//! native `gemini` provider and `antigravity`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::Arc;

use axum::body::Body;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::{Map, Value, json};

use crate::anthropic::{
    schema::MessagesRequest,
    sse::{encode_sse_event, parse_sse_events},
};
use crate::monitor::MonitorHandle;
use crate::providers::{
    gemini_signatures::{
        MIN_SIGNATURE_LENGTH, ReplySignatureContext, SignatureFamily, SignatureStore,
        extend_history_hash, reply_text, with_text_signature,
    },
    grok::translate::stream::{SseDecoder, stream_error},
    translate_shared::{ContentBlock, flatten_system_text, normalize_content},
};
use crate::traffic::{StreamTrafficCapture, TrafficCapture};

const DEFAULT_MAX_TOKENS: u32 = 32_000;
/// Gemini 3.8 / Gemini 4 accept at most this many output tokens.
const GEMINI_MAX_OUTPUT_TOKENS: u32 = 65_536;
/// Gemini accepts at most 5 stop sequences.
const MAX_STOP_SEQUENCES: usize = 5;
/// Tells Cloud Code to skip signature validation on a call we have no
/// signature for. From Google's thought-signature documentation.
const SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";
const GEMINI_DEFAULT_THINKING_BUDGET: u64 = 16_000;
const GEMINI_DEFAULT_THINKING_BUDGET_LIMIT: u64 = 128_000;

fn emit_sse(out: &mut Vec<u8>, event: &str, payload: &Value) {
    let data = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
    out.extend(encode_sse_event(Some(event), &data));
}

/// The field a Google backend reads tool schemas from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolSchemas {
    /// `parametersJsonSchema`, standard JSON Schema: the Gemini API and the
    /// OpenCode gateways in front of it.
    JsonSchema,
    /// `parameters`, Google's OpenAPI subset: Cloud Code Assist (Antigravity),
    /// which turns it into Claude's `input_schema`.
    OpenApi,
}

/// Gemini-only behaviour for Cloud Code Assist (Antigravity): signed thinking
/// parts, cached thought signatures, thinking config, tool choice and the
/// `error` shape for failed tool results.
pub struct GeminiWire<'a> {
    pub store: &'a SignatureStore,
    pub model: &'a str,
    pub system: Option<&'a Value>,
}

pub fn prepare_request(body: &MessagesRequest, schemas: ToolSchemas) -> anyhow::Result<Value> {
    prepare_request_with(body, schemas, None)
}

pub fn prepare_request_with(
    body: &MessagesRequest,
    schemas: ToolSchemas,
    gemini: Option<GeminiWire<'_>>,
) -> anyhow::Result<Value> {
    let mut tool_names_by_id: HashMap<String, String> = HashMap::new();
    for message in &body.messages {
        for block in normalize_content(&message.content, json!({})) {
            if let ContentBlock::ToolUse { id, name, .. } = block {
                tool_names_by_id.insert(id, name);
            }
        }
    }

    let restored = match &gemini {
        Some(wire) => restored_text_signatures(body, wire),
        None => Vec::new(),
    };

    let mut contents = Vec::new();
    for (index, message) in body.messages.iter().enumerate() {
        let role = if message.role == "assistant" {
            "model"
        } else {
            "user"
        };
        let parts = match &gemini {
            Some(wire) => {
                let content = match restored.get(index).and_then(|sig| sig.as_deref()) {
                    Some(signature) => Cow::Owned(with_text_signature(&message.content, signature)),
                    None => Cow::Borrowed(&message.content),
                };
                gemini_parts(&content, &tool_names_by_id, wire.store)
            }
            None => plain_parts(&message.content, &tool_names_by_id),
        };
        if !parts.is_empty() {
            contents.push(json!({
                "role": role,
                "parts": parts
            }));
        }
    }

    let mut payload = Map::new();
    payload.insert("contents".to_string(), Value::Array(contents));

    if let Some(system_text) = flatten_system_text(body.extra.get("system"))
        && !system_text.trim().is_empty()
    {
        payload.insert(
            "systemInstruction".to_string(),
            json!({
                "parts": [{ "text": system_text }]
            }),
        );
    }

    if let Some(tools) = body.extra.get("tools").and_then(Value::as_array) {
        let mut declared_names = HashSet::new();
        let declarations: Vec<Value> = tools
            .iter()
            .filter_map(|tool| {
                let name = tool.get("name")?.as_str()?;
                if tool.get("input_schema").is_none()
                    && tool
                        .get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|kind| kind != "custom" && kind != "function")
                {
                    return None;
                }
                declared_names.insert(name.to_string());
                let mut decl = Map::new();
                decl.insert("name".to_string(), Value::String(name.to_string()));
                if let Some(desc) = tool.get("description").and_then(Value::as_str)
                    && !desc.is_empty()
                {
                    decl.insert("description".to_string(), Value::String(desc.to_string()));
                }
                if let Some(schema) = tool.get("input_schema") {
                    let (field, schema) = match schemas {
                        ToolSchemas::JsonSchema => {
                            ("parametersJsonSchema", gemini_json_schema(schema))
                        }
                        ToolSchemas::OpenApi => ("parameters", clean_json_schema(schema)),
                    };
                    decl.insert(field.to_string(), schema);
                }
                Some(Value::Object(decl))
            })
            .collect();
        if !declarations.is_empty() {
            payload.insert(
                "tools".to_string(),
                json!([{ "functionDeclarations": declarations }]),
            );
            if gemini.is_some()
                && let Some(config) = gemini_tool_config(body, &declared_names)
            {
                payload.insert(
                    "toolConfig".to_string(),
                    json!({ "functionCallingConfig": config }),
                );
            }
        }
    }

    let mut gen_cfg = Map::new();
    let mut max_tokens = body
        .max_tokens
        .filter(|v| *v > 0)
        .unwrap_or(DEFAULT_MAX_TOKENS);
    if gemini.is_some() {
        max_tokens = max_tokens.min(GEMINI_MAX_OUTPUT_TOKENS);
    }
    gen_cfg.insert("maxOutputTokens".to_string(), json!(max_tokens));
    if let Some(temp) = body.extra.get("temperature").and_then(Value::as_f64) {
        gen_cfg.insert("temperature".to_string(), json!(temp));
    }
    if let Some(top_p) = body.extra.get("top_p").and_then(Value::as_f64) {
        gen_cfg.insert("topP".to_string(), json!(top_p));
    }
    if let Some(top_k) = body.extra.get("top_k").and_then(Value::as_u64) {
        gen_cfg.insert("topK".to_string(), json!(top_k));
    }
    if let Some(stops) = stop_sequences(body) {
        gen_cfg.insert("stopSequences".to_string(), json!(stops));
    }
    if let Some(wire) = &gemini {
        if is_thinking_model(wire.model) {
            let (thinking, adjusted) = gemini_thinking_config(body, wire.model, max_tokens);
            gen_cfg.insert("thinkingConfig".to_string(), thinking);
            gen_cfg.insert("maxOutputTokens".to_string(), json!(adjusted));
        }
        if let Some(schema) = gemini_output_schema(body)? {
            gen_cfg.insert("responseMimeType".to_string(), json!("application/json"));
            gen_cfg.insert("responseSchema".to_string(), schema);
        }
    }
    payload.insert("generationConfig".to_string(), Value::Object(gen_cfg));

    Ok(Value::Object(payload))
}

/// The non-Gemini path, shared by OpenCode and the native Gemini provider.
fn plain_parts(content: &Value, tool_names_by_id: &HashMap<String, String>) -> Vec<Value> {
    let mut parts = Vec::new();
    let mut saw_call_in_turn = false;
    for block in normalize_content(content, json!({})) {
        match block {
            ContentBlock::Text { text } => {
                if !text.is_empty() {
                    parts.push(json!({ "text": text }));
                }
            }
            ContentBlock::Thinking { .. } => {}
            ContentBlock::Image { source } => {
                if source.source_type == "base64" && !source.data.is_empty() {
                    parts.push(json!({
                        "inlineData": {
                            "mimeType": source.media_type,
                            "data": source.data
                        }
                    }));
                }
            }
            ContentBlock::ToolUse { id, name, input } => {
                let args = if input.is_object() { input } else { json!({}) };
                let mut part = json!({
                    "functionCall": {
                        "id": id,
                        "name": name,
                        "args": args
                    }
                });
                if !saw_call_in_turn {
                    saw_call_in_turn = true;
                    part["thoughtSignature"] = json!(SKIP_THOUGHT_SIGNATURE);
                }
                parts.push(part);
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let name = tool_names_by_id
                    .get(&tool_use_id)
                    .cloned()
                    .unwrap_or_else(|| tool_use_id.clone());
                parts.extend(tool_result_parts(
                    &tool_use_id,
                    &name,
                    &content,
                    is_error.unwrap_or(false),
                    false,
                ));
            }
        }
    }
    parts
}

/// The Gemini path: signed thinking parts, thought signatures on calls and
/// text, and the failure shape Gemini reads for a failed tool result.
fn gemini_parts(
    content: &Value,
    tool_names_by_id: &HashMap<String, String>,
    store: &SignatureStore,
) -> Vec<Value> {
    let mut parts = Vec::new();
    let blocks = match content {
        Value::String(text) => {
            if !text.is_empty() {
                parts.push(json!({ "text": text }));
            }
            return parts;
        }
        Value::Array(items) => items,
        _ => return parts,
    };
    for block in blocks {
        match block.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                if text.is_empty() {
                    continue;
                }
                let mut part = json!({ "text": text });
                if let Some(signature) = long_signature(block.get("thoughtSignature")) {
                    part["thoughtSignature"] = Value::String(signature.to_string());
                }
                parts.push(part);
            }
            "image" => {
                let Some(source) = block.get("source") else {
                    continue;
                };
                let source_type = source
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("base64");
                let data = source
                    .get("data")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if source_type == "base64" && !data.is_empty() {
                    let media_type = source
                        .get("media_type")
                        .and_then(Value::as_str)
                        .unwrap_or("image/png");
                    parts.push(json!({
                        "inlineData": { "mimeType": media_type, "data": data }
                    }));
                }
            }
            "thinking" => {
                let Some(signature) = long_signature(block.get("signature")) else {
                    continue;
                };
                // Only reasoning this proxy saw Gemini produce is replayed; a
                // signature from another model is dropped.
                if store.signature_family(signature) != Some(SignatureFamily::Gemini) {
                    continue;
                }
                let thinking = block.get("thinking").and_then(Value::as_str).unwrap_or("");
                parts.push(json!({
                    "text": thinking,
                    "thought": true,
                    "thoughtSignature": signature
                }));
            }
            "tool_use" => {
                let id = block.get("id").and_then(Value::as_str).unwrap_or("");
                let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                let args = if input.is_object() { input } else { json!({}) };
                let signature = block
                    .get("thoughtSignature")
                    .and_then(Value::as_str)
                    .filter(|signature| !signature.is_empty())
                    .map(str::to_string)
                    .or_else(|| store.tool_signature(id))
                    .unwrap_or_else(|| SKIP_THOUGHT_SIGNATURE.to_string());
                parts.push(json!({
                    "functionCall": { "id": id, "name": name, "args": args },
                    "thoughtSignature": signature
                }));
            }
            "tool_result" => {
                let tool_use_id = block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let content = block
                    .get("content")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new()));
                let is_error = block
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let name = tool_names_by_id
                    .get(tool_use_id)
                    .cloned()
                    .unwrap_or_else(|| tool_use_id.to_string());
                parts.extend(tool_result_parts(
                    tool_use_id,
                    &name,
                    &content,
                    is_error,
                    true,
                ));
            }
            _ => {}
        }
    }
    parts
}

fn long_signature(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|signature| signature.len() >= MIN_SIGNATURE_LENGTH)
}

/// Restores cached trailing text signatures onto the assistant turns they
/// came from, in the same order as `body.messages`.
fn restored_text_signatures(body: &MessagesRequest, wire: &GeminiWire<'_>) -> Vec<Option<String>> {
    let mut prefix = String::new();
    let mut out = Vec::with_capacity(body.messages.len());
    for message in &body.messages {
        let signature = if message.role == "assistant" {
            let text = reply_text(&message.content);
            if text.is_empty() {
                None
            } else {
                wire.store
                    .restore_trailing_text_signature(wire.model, wire.system, &prefix, &text)
            }
        } else {
            None
        };
        out.push(signature);
        prefix = extend_history_hash(&prefix, message);
    }
    out
}

/// Anthropic `tool_choice` mapped to Gemini's `functionCallingConfig`.
fn gemini_tool_config(body: &MessagesRequest, declared: &HashSet<String>) -> Option<Value> {
    let choice = body.extra.get("tool_choice")?;
    let (kind, name) = match choice {
        Value::String(kind) => (kind.as_str(), None),
        Value::Object(map) => (
            map.get("type").and_then(Value::as_str).unwrap_or(""),
            map.get("name").and_then(Value::as_str),
        ),
        _ => return None,
    };
    match kind {
        "tool" => {
            let name = name?;
            declared
                .contains(name)
                .then(|| json!({ "mode": "ANY", "allowedFunctionNames": [name] }))
        }
        "any" | "required" => Some(json!({ "mode": "ANY" })),
        "none" => Some(json!({ "mode": "NONE" })),
        "auto" => Some(json!({ "mode": "AUTO" })),
        _ => None,
    }
}

fn stop_sequences(body: &MessagesRequest) -> Option<Vec<String>> {
    let mut merged: Vec<String> = Vec::new();
    let list = body.extra.get("stop_sequences").and_then(Value::as_array)?;
    for sequence in list {
        let Some(sequence) = sequence.as_str().filter(|sequence| !sequence.is_empty()) else {
            continue;
        };
        if !merged.iter().any(|existing| existing == sequence) {
            merged.push(sequence.to_string());
        }
        if merged.len() == MAX_STOP_SEQUENCES {
            break;
        }
    }
    (!merged.is_empty()).then_some(merged)
}

/// The version digits after `gemini-`, such as `4` or `2.5`.
fn gemini_version(model: &str) -> Option<String> {
    let lower = model.to_lowercase();
    let rest = lower.split("gemini-").nth(1)?;
    let mut version = String::new();
    for (index, ch) in rest.chars().enumerate() {
        if ch.is_ascii_digit() || (ch == '.' && index > 0 && !version.ends_with('.')) {
            version.push(ch);
        } else {
            break;
        }
    }
    let version = version.trim_end_matches('.');
    if version.is_empty() {
        None
    } else {
        Some(version.to_string())
    }
}

fn is_thinking_model(model: &str) -> bool {
    let lower = model.to_lowercase();
    if lower.contains("thinking") {
        return true;
    }
    gemini_version(model)
        .and_then(|version| version.split('.').next()?.parse::<u32>().ok())
        .is_some_and(|major| major >= 3)
}

fn clamp_gemini_thinking_budget(model: &str, requested: Option<u64>) -> u64 {
    let requested = requested.unwrap_or(GEMINI_DEFAULT_THINKING_BUDGET);
    let max = match gemini_version(model).as_deref() {
        Some("2.5") => 24_576,
        _ => GEMINI_DEFAULT_THINKING_BUDGET_LIMIT,
    };
    requested.min(max)
}

fn gemini_thinking_config(body: &MessagesRequest, model: &str, max_tokens: u32) -> (Value, u32) {
    let thinking = body.extra.get("thinking");
    let budget_tokens = thinking
        .and_then(|value| value.get("budget_tokens"))
        .and_then(Value::as_u64);
    let thinking_type = thinking
        .and_then(|value| value.get("type"))
        .and_then(Value::as_str);
    let requested_max = body.max_tokens.filter(|value| *value > 0);
    // Callers asking for a small answer with no explicit budget get minimal
    // thinking, so thinking cannot spend the whole max_tokens and leave no text.
    let budget = match budget_tokens {
        Some(budget) => clamp_gemini_thinking_budget(model, Some(budget)),
        None if requested_max.is_some_and(|max| max <= 1024) => 32,
        None => clamp_gemini_thinking_budget(model, None),
    };
    let include_thoughts = thinking_type == Some("enabled")
        || budget_tokens.is_some()
        || requested_max.is_none_or(|max| max > 256);
    let adjusted = if u64::from(max_tokens) <= budget {
        (budget + u64::from(max_tokens.max(8192))).min(u64::from(GEMINI_MAX_OUTPUT_TOKENS)) as u32
    } else {
        max_tokens
    };
    (
        json!({
            "includeThoughts": include_thoughts,
            "thinkingBudget": budget
        }),
        adjusted,
    )
}

const OUTPUT_SCHEMA_TYPES: [&str; 6] =
    ["object", "array", "string", "number", "integer", "boolean"];
const OUTPUT_SCHEMA_KEYS: [&str; 8] = [
    "type",
    "description",
    "title",
    "properties",
    "required",
    "items",
    "enum",
    "additionalProperties",
];

/// Cloud Code takes the older Gemini `responseSchema`, not
/// `responseJsonSchema`. Only the subset observed to work is translated;
/// streaming drops an unsupported format instead of failing Claude Code's
/// side queries.
fn gemini_output_schema(body: &MessagesRequest) -> anyhow::Result<Option<Value>> {
    let Some(format) = body
        .extra
        .get("output_config")
        .and_then(|config| config.get("format"))
    else {
        return Ok(None);
    };
    if format.is_null() {
        return Ok(None);
    }
    match strict_output_schema(body, format) {
        Ok(schema) => Ok(Some(schema)),
        Err(_) if body.stream => Ok(None),
        Err(error) => Err(error),
    }
}

fn strict_output_schema(body: &MessagesRequest, format: &Value) -> anyhow::Result<Value> {
    let unsupported = |reason: &str| {
        anyhow::anyhow!(
            "output_config is unsupported for this Gemini request on Cloud Code ({reason}); use a schema-in-prompt or native JSON Schema-capable provider"
        )
    };
    if format.get("type").and_then(Value::as_str) != Some("json_schema") {
        return Err(unsupported("unknown format"));
    }
    if body
        .extra
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| !tools.is_empty())
    {
        return Err(unsupported(
            "native tools with structured output not verified",
        ));
    }
    let schema = format
        .get("schema")
        .ok_or_else(|| unsupported("invalid or too deep schema"))?;
    translate_output_schema(schema, 0).map_err(unsupported)
}

fn translate_output_schema(schema: &Value, depth: usize) -> Result<Value, &'static str> {
    let map = schema.as_object().ok_or("invalid or too deep schema")?;
    if depth > 40 {
        return Err("invalid or too deep schema");
    }
    if map
        .keys()
        .any(|key| !OUTPUT_SCHEMA_KEYS.contains(&key.as_str()))
    {
        return Err("unsupported JSON Schema keyword");
    }
    let ty = map
        .get("type")
        .and_then(Value::as_str)
        .filter(|ty| OUTPUT_SCHEMA_TYPES.contains(ty))
        .ok_or("unsupported JSON Schema type")?;
    let mut out = Map::new();
    out.insert("type".to_string(), Value::String(ty.to_ascii_uppercase()));
    if let Some(description) = map.get("description").and_then(Value::as_str) {
        out.insert(
            "description".to_string(),
            Value::String(description.to_string()),
        );
    }
    if let Some(values) = map.get("enum") {
        let values = values.as_array().ok_or("unsupported enum")?;
        if ty != "string"
            || values.is_empty()
            || values.iter().any(|value| value.as_str().is_none())
        {
            return Err("unsupported enum");
        }
        out.insert("enum".to_string(), Value::Array(values.clone()));
    }
    match ty {
        "object" => {
            let properties = map
                .get("properties")
                .and_then(Value::as_object)
                .filter(|properties| !properties.is_empty())
                .ok_or("object requires declared properties")?;
            if let Some(additional) = map.get("additionalProperties")
                && additional.as_bool() != Some(false)
            {
                return Err("unsupported additionalProperties");
            }
            let mut translated = Map::new();
            for (name, property) in properties {
                translated.insert(name.clone(), translate_output_schema(property, depth + 1)?);
            }
            out.insert("properties".to_string(), Value::Object(translated));
            if let Some(required) = map.get("required") {
                let names = required.as_array().ok_or("invalid required properties")?;
                let mut kept = Vec::new();
                for name in names {
                    let name = name
                        .as_str()
                        .filter(|name| properties.contains_key(*name))
                        .ok_or("invalid required properties")?;
                    kept.push(Value::String(name.to_string()));
                }
                out.insert("required".to_string(), Value::Array(kept));
            }
            if map.contains_key("items") {
                return Err("object has items");
            }
        }
        "array" => {
            if map.contains_key("properties")
                || map.contains_key("required")
                || map.contains_key("additionalProperties")
            {
                return Err("array has object constraints");
            }
            let items = map.get("items").ok_or("invalid or too deep schema")?;
            out.insert(
                "items".to_string(),
                translate_output_schema(items, depth + 1)?,
            );
        }
        _ => {
            if ["properties", "required", "items", "additionalProperties"]
                .iter()
                .any(|key| map.contains_key(*key))
            {
                return Err("incompatible schema constraints");
            }
        }
    }
    Ok(Value::Object(out))
}

/// Builds the `functionResponse` part and any sibling `inlineData` image parts
/// for a tool result. Keeping base64 images out of `response.result` avoids
/// turning a screenshot into hundreds of thousands of text tokens.
fn tool_result_parts(
    tool_use_id: &str,
    name: &str,
    content: &Value,
    is_error: bool,
    gemini_shapes: bool,
) -> Vec<Value> {
    let mut texts = Vec::new();
    let mut images = Vec::new();
    match content {
        Value::Null => {}
        Value::String(s) => texts.push(s.clone()),
        Value::Array(items) => {
            for item in items {
                if item.get("type").and_then(Value::as_str) == Some("image") {
                    if let Some(source) = item.get("source") {
                        let source_type = source
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("base64");
                        let media_type = source
                            .get("media_type")
                            .and_then(Value::as_str)
                            .unwrap_or("image/png");
                        let data = source
                            .get("data")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if source_type == "base64" && !data.is_empty() {
                            images.push(json!({
                                "inlineData": {
                                    "mimeType": media_type,
                                    "data": data
                                }
                            }));
                        }
                    }
                    texts.push("[image]".to_string());
                } else if let Some(text) = item.get("text").and_then(Value::as_str) {
                    texts.push(text.to_string());
                } else if let Ok(serialized) = serde_json::to_string(item) {
                    texts.push(serialized);
                }
            }
        }
        other => {
            if let Ok(serialized) = serde_json::to_string(other) {
                texts.push(serialized);
            }
        }
    }
    let text = texts.join("\n");
    // Gemini reads an "error" key in functionResponse.response as the failure
    // details. Claude keeps the plain result shape Cloud Code passes through.
    let response = if gemini_shapes {
        if is_error {
            json!({ "error": text })
        } else {
            json!({ "result": text })
        }
    } else {
        json!({ "result": text, "is_error": is_error })
    };
    let mut out = Vec::with_capacity(1 + images.len());
    out.push(json!({
        "functionResponse": {
            "id": tool_use_id,
            "name": name,
            "response": response
        }
    }));
    out.extend(images);
    out
}

/// Keys whose value maps names to schemas.
const SCHEMA_MAPS: [&str; 6] = [
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
    "dependencies",
];
/// Keys whose value is literal data, never a schema to rewrite.
const SCHEMA_VALUES: [&str; 5] = ["const", "default", "enum", "examples", "dependentRequired"];

/// A tool schema for `parametersJsonSchema`. Gemini takes standard JSON
/// Schema there, arrays without `items` included, and rejects only a few
/// shapes that published tool schemas often contain. Those are rewritten the
/// way opencode's `GeminiJsonSchema.normalize` does, and the rest goes as is.
fn gemini_json_schema(schema: &Value) -> Value {
    let Value::Object(mut root) = normalize_json_schema(schema) else {
        return json!({ "type": "object" });
    };
    // Function arguments are always an object.
    root.entry("type").or_insert_with(|| json!("object"));
    for defs in ["$defs", "definitions"] {
        if let Some(Value::Object(entries)) = root.get_mut(defs) {
            for (name, def) in entries.iter_mut() {
                *def = cut_ref_loops(def, &format!("#/{defs}/{name}"), false);
            }
        }
    }
    cut_ref_loops(&Value::Object(root), "#", false)
}

fn normalize_json_schema(schema: &Value) -> Value {
    let node = match schema {
        Value::Array(items) => {
            return Value::Array(items.iter().map(normalize_json_schema).collect());
        }
        Value::Object(node) => node,
        other => return other.clone(),
    };
    let properties = node.get("properties").and_then(Value::as_object);
    let tuple = node.get("items").is_some_and(Value::is_array);
    let mut out = Map::new();
    for (key, value) in node {
        match (key.as_str(), value) {
            (key, _) if SCHEMA_VALUES.contains(&key) => {
                out.insert(key.to_string(), value.clone());
            }
            (key, Value::Object(children)) if SCHEMA_MAPS.contains(&key) => {
                let children = children
                    .iter()
                    .map(|(name, child)| (name.clone(), normalize_json_schema(child)))
                    .collect();
                out.insert(key.to_string(), Value::Object(children));
            }
            // `required` may only name declared properties. Gemini refuses a
            // name it can't find, even when there is no `properties` at all.
            ("required", Value::Array(names)) => {
                let declared = names
                    .iter()
                    .filter(|name| {
                        name.as_str()
                            .is_some_and(|name| properties.is_some_and(|p| p.contains_key(name)))
                    })
                    .cloned()
                    .collect();
                out.insert(key.clone(), Value::Array(declared));
            }
            // Draft-04 boolean exclusive bounds become the numeric form.
            ("exclusiveMinimum" | "exclusiveMaximum", Value::Bool(exclusive)) => {
                let bound = if key == "exclusiveMinimum" {
                    "minimum"
                } else {
                    "maximum"
                };
                if let Some(limit) = node
                    .get(bound)
                    .filter(|limit| *exclusive && limit.is_number())
                {
                    out.insert(key.clone(), limit.clone());
                }
            }
            ("minimum", _) if node.get("exclusiveMinimum") == Some(&Value::Bool(true)) => {}
            ("maximum", _) if node.get("exclusiveMaximum") == Some(&Value::Bool(true)) => {}
            // Draft-07 tuples (`items` array plus `additionalItems`) are
            // `prefixItems` plus `items` in 2020-12.
            ("items", Value::Array(_)) => {
                out.insert("prefixItems".to_string(), normalize_json_schema(value));
            }
            ("additionalItems", _) if tuple => {
                out.insert("items".to_string(), normalize_json_schema(value));
            }
            _ => {
                out.insert(key.clone(), normalize_json_schema(value));
            }
        }
    }
    Value::Object(out)
}

/// Gemini takes a recursive `$ref` only when the loop passes through an
/// optional property or an `items` that may be empty. Any other
/// self-reference to `target` becomes an unconstrained schema.
fn cut_ref_loops(schema: &Value, target: &str, safe: bool) -> Value {
    let node = match schema {
        Value::Array(items) => {
            return Value::Array(
                items
                    .iter()
                    .map(|item| cut_ref_loops(item, target, safe))
                    .collect(),
            );
        }
        Value::Object(node) => node,
        other => return other.clone(),
    };
    if !safe && node.get("$ref").and_then(Value::as_str) == Some(target) {
        return json!({});
    }
    let required: Vec<&str> = node
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let may_be_empty = !node
        .get("minItems")
        .and_then(Value::as_f64)
        .is_some_and(|min| min > 0.0);
    let out = node
        .iter()
        .map(|(key, value)| {
            let value = match (key.as_str(), value) {
                (key, _) if SCHEMA_VALUES.contains(&key) => value.clone(),
                ("items", _) => cut_ref_loops(value, target, safe || may_be_empty),
                ("properties", Value::Object(children)) => Value::Object(
                    children
                        .iter()
                        .map(|(name, child)| {
                            let optional = !required.contains(&name.as_str());
                            (name.clone(), cut_ref_loops(child, target, safe || optional))
                        })
                        .collect(),
                ),
                (key, Value::Object(children)) if SCHEMA_MAPS.contains(&key) => Value::Object(
                    children
                        .iter()
                        .map(|(name, child)| (name.clone(), cut_ref_loops(child, target, safe)))
                        .collect(),
                ),
                _ => cut_ref_loops(value, target, safe),
            };
            (key.clone(), value)
        })
        .collect();
    Value::Object(out)
}

/// Merges `anyOf` branches that only narrow a string enum, the one union
/// shape CCA's Claude bridge carries over intact. Anything else widens away
/// (returns `None`, caller emits no union).
fn merge_string_enum_union(branches: &[Value]) -> Option<Map<String, Value>> {
    let first_ty = branches.first()?.get("type").and_then(Value::as_str);
    if first_ty == Some("null") {
        return None;
    }
    if !branches
        .iter()
        .all(|b| b.get("type").and_then(Value::as_str) == first_ty)
    {
        return None;
    }
    let mut merged: Vec<String> = Vec::new();
    for branch in branches {
        let obj = branch.as_object()?;
        for key in obj.keys() {
            if key == "enum" {
                continue;
            }
            if key == "type" && first_ty.is_some() {
                continue;
            }
            return None;
        }
        let enums = obj.get("enum").and_then(Value::as_array)?;
        for value in enums {
            let Some(s) = value.as_str() else {
                continue;
            };
            if !merged.iter().any(|e| e == s) {
                merged.push(s.to_string());
            }
        }
    }
    if merged.is_empty() {
        return None;
    }
    let mut out = Map::new();
    if let Some(ty) = first_ty {
        out.insert("type".to_string(), Value::String(ty.to_string()));
    }
    out.insert(
        "enum".to_string(),
        Value::Array(merged.into_iter().map(Value::String).collect()),
    );
    Some(out)
}

/// Sanitizes a JSON Schema to the subset Google's `parameters` field accepts
/// (`type`, `nullable`, `description`, `format`, `enum`, `properties`,
/// `items`, `required`, `anyOf`). Only Cloud Code Assist gets this dialect.
fn clean_json_schema(value: &Value) -> Value {
    let Some(map) = value.as_object() else {
        return json!({ "type": "object" });
    };
    let mut out = Map::new();
    // Set when a union widens away: the node stays deliberately unconstrained
    // (an empty schema is valid), so the `type: string` fallback must not fire.
    let mut widened = false;
    let mut nullable = map
        .get("nullable")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if let Some(ty) = map.get("type") {
        match ty {
            Value::String(s) => {
                if s == "null" {
                    nullable = true;
                } else {
                    out.insert("type".to_string(), Value::String(s.clone()));
                }
            }
            Value::Array(arr) => {
                let mut picked = None;
                for item in arr {
                    if let Some(s) = item.as_str() {
                        if s == "null" {
                            nullable = true;
                        } else if picked.is_none() {
                            picked = Some(s.to_string());
                        }
                    }
                }
                if let Some(s) = picked {
                    out.insert("type".to_string(), Value::String(s));
                }
            }
            _ => {}
        }
    }
    if nullable {
        out.insert("nullable".to_string(), Value::Bool(true));
    }
    if let Some(desc) = map.get("description").and_then(Value::as_str)
        && !desc.is_empty()
    {
        out.insert("description".to_string(), Value::String(desc.to_string()));
    }
    if let Some(fmt) = map.get("format").and_then(Value::as_str)
        && matches!(fmt, "enum" | "date-time")
    {
        out.insert("format".to_string(), Value::String(fmt.to_string()));
    }
    if let Some(en) = map.get("enum").and_then(Value::as_array) {
        let strings: Vec<Value> = en
            .iter()
            .filter_map(|v| v.as_str().map(|s| Value::String(s.to_string())))
            .collect();
        if !strings.is_empty() {
            out.insert("enum".to_string(), Value::Array(strings));
        }
    } else if let Some(c) = map.get("const").and_then(Value::as_str) {
        out.insert("enum".to_string(), json!([c]));
    }
    if let Some(props) = map.get("properties").and_then(Value::as_object) {
        let mut clean_props = Map::new();
        for (prop_name, prop_schema) in props {
            clean_props.insert(prop_name.clone(), clean_json_schema(prop_schema));
        }
        if let Some(req) = map.get("required").and_then(Value::as_array) {
            let valid_req: Vec<Value> = req
                .iter()
                .filter_map(Value::as_str)
                .filter(|k| clean_props.contains_key(*k))
                .map(|k| Value::String(k.to_string()))
                .collect();
            if !valid_req.is_empty() {
                out.insert("required".to_string(), Value::Array(valid_req));
            }
        }
        out.insert("properties".to_string(), Value::Object(clean_props));
        if !out.contains_key("type") {
            out.insert("type".to_string(), Value::String("object".to_string()));
        }
    }
    if let Some(items) = map.get("items") {
        let clean_items = match items {
            Value::Array(arr) => arr
                .first()
                .map(clean_json_schema)
                .unwrap_or_else(|| json!({ "type": "string" })),
            other => clean_json_schema(other),
        };
        out.insert("items".to_string(), clean_items);
        if !out.contains_key("type") {
            out.insert("type".to_string(), Value::String("array".to_string()));
        }
    }
    if let Some(any_of) = map
        .get("anyOf")
        .or_else(|| map.get("oneOf"))
        .and_then(Value::as_array)
    {
        // CCA's Claude bridge turns `anyOf` branches into an invalid
        // `input_schema`, so a union either collapses (nullable or a merged
        // string enum) or widens away entirely. No `anyOf` is ever emitted.
        let mut branches = Vec::new();
        let mut saw_null = false;
        for branch in any_of {
            if branch.get("type").and_then(Value::as_str) == Some("null") {
                out.insert("nullable".to_string(), Value::Bool(true));
                saw_null = true;
                continue;
            }
            branches.push(clean_json_schema(branch));
        }
        if branches.len() == 1 {
            if let Some(single) = branches.pop().and_then(|v| v.as_object().cloned()) {
                for (k, v) in single {
                    out.entry(k).or_insert(v);
                }
            }
        } else if !branches.is_empty() {
            if let Some(merged) = merge_string_enum_union(&branches) {
                for (k, v) in merged {
                    out.entry(k).or_insert(v);
                }
            } else {
                widened = true;
            }
        } else if saw_null {
            widened = true;
        }
    }
    if !widened && !out.contains_key("type") {
        out.insert("type".to_string(), Value::String("string".to_string()));
    }
    // `parameters` rejects an array without `items` for the whole request, so
    // a string item keeps it valid, as opencodex's `completeArrayItems` does.
    if out.get("type").and_then(Value::as_str) == Some("array") && !out.contains_key("items") {
        out.insert("items".to_string(), json!({ "type": "string" }));
    }
    Value::Object(out)
}

const FILTER_FINISH_REASONS: [&str; 8] = [
    "SAFETY",
    "RECITATION",
    "BLOCKLIST",
    "PROHIBITED_CONTENT",
    "SPII",
    "IMAGE_SAFETY",
    "IMAGE_PROHIBITED_CONTENT",
    "IMAGE_RECITATION",
];

fn is_filter_finish_reason(reason: &str) -> bool {
    FILTER_FINISH_REASONS.contains(&reason)
}

fn has_prompt_block(root: &Value) -> bool {
    root.pointer("/promptFeedback/blockReason")
        .and_then(Value::as_str)
        .is_some_and(|reason| !reason.is_empty())
}

/// Token counts from a Google `usageMetadata`. Antigravity's prompt count
/// includes cached tokens; Anthropic's `input_tokens` does not. Thinking
/// tokens are billed as output.
#[derive(Default, Clone, Copy)]
struct GoogleUsage {
    prompt_tokens: u64,
    cached_tokens: u64,
    candidates_tokens: u64,
    thoughts_tokens: u64,
}

impl GoogleUsage {
    fn read(&mut self, usage: &Value) {
        if let Some(value) = usage.get("promptTokenCount").and_then(Value::as_u64) {
            self.prompt_tokens = value;
        }
        if let Some(value) = usage.get("cachedContentTokenCount").and_then(Value::as_u64) {
            self.cached_tokens = value;
        }
        if let Some(value) = usage.get("candidatesTokenCount").and_then(Value::as_u64) {
            self.candidates_tokens = value;
        }
        if let Some(value) = usage.get("thoughtsTokenCount").and_then(Value::as_u64) {
            self.thoughts_tokens = value;
        }
    }

    fn input_tokens(self) -> u64 {
        self.prompt_tokens.saturating_sub(self.cached_tokens)
    }

    fn output_tokens(self) -> u64 {
        self.candidates_tokens + self.thoughts_tokens
    }
}

pub fn accumulate_response(
    provider: &str,
    bytes: &[u8],
    message_id: &str,
    requested_model: &str,
    signature_context: Option<&ReplySignatureContext>,
) -> anyhow::Result<Value> {
    let chunks: Vec<Value> = if let Ok(single) = serde_json::from_slice::<Value>(bytes) {
        if let Some(arr) = single.as_array() {
            arr.clone()
        } else {
            vec![single]
        }
    } else {
        let mut out = Vec::new();
        for event in parse_sse_events(bytes) {
            if event.data.trim().is_empty() || event.data.trim() == "[DONE]" {
                continue;
            }
            out.push(serde_json::from_str::<Value>(&event.data)?);
        }
        if out.is_empty() {
            anyhow::bail!("empty Google response payload");
        }
        out
    };

    let mut thinking_blocks: Vec<Value> = Vec::new();
    let mut text_acc = String::new();
    let mut tool_uses = Vec::new();
    let mut finish_reason: Option<String> = None;
    let mut filtered = false;
    let mut usage = GoogleUsage::default();
    let mut trailing_signature: Option<String> = None;

    for chunk in &chunks {
        let root = chunk.get("response").unwrap_or(chunk);
        if let Some(error) = root.get("error").filter(|error| !error.is_null()) {
            return Err(crate::providers::upstream_error::from_stream(error, provider).into());
        }
        if let Some(metadata) = root.get("usageMetadata") {
            usage.read(metadata);
        }
        if has_prompt_block(root) {
            filtered = true;
        }
        let Some(candidate) = root
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        else {
            continue;
        };
        if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
            if is_filter_finish_reason(reason) {
                filtered = true;
            }
            finish_reason = Some(reason.to_string());
        }
        if let Some(parts) = candidate
            .pointer("/content/parts")
            .and_then(Value::as_array)
        {
            for part in parts {
                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                    let signature = part
                        .get("thoughtSignature")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if signature.len() >= MIN_SIGNATURE_LENGTH
                        && let Some(context) = signature_context
                    {
                        context
                            .store
                            .cache_signature_family(signature, SignatureFamily::Gemini);
                    }
                    let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                    thinking_blocks.push(json!({
                        "type": "thinking",
                        "thinking": text,
                        "signature": signature
                    }));
                } else if let Some(text) = part.get("text").and_then(Value::as_str) {
                    if let Some(signature) = part
                        .get("thoughtSignature")
                        .and_then(Value::as_str)
                        .filter(|signature| signature.len() >= MIN_SIGNATURE_LENGTH)
                    {
                        trailing_signature = Some(signature.to_string());
                    }
                    text_acc.push_str(text);
                } else if let Some(call) = part.get("functionCall")
                    && let Some(name) = call.get("name").and_then(Value::as_str)
                {
                    let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                    let id = call
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("toolu_{}", uuid::Uuid::new_v4().simple()));
                    let signature = part
                        .get("thoughtSignature")
                        .and_then(Value::as_str)
                        .filter(|signature| signature.len() >= MIN_SIGNATURE_LENGTH);
                    let mut block = json!({
                        "type": "tool_use",
                        "id": id,
                        "name": name,
                        "input": args
                    });
                    if let Some(signature) = signature {
                        block["thoughtSignature"] = Value::String(signature.to_string());
                        if let Some(context) = signature_context {
                            context.store.cache_tool_signature(&id, signature);
                        }
                    }
                    tool_uses.push(block);
                }
            }
        }
    }

    if let (Some(signature), Some(context)) = (trailing_signature.as_deref(), signature_context) {
        context.store.cache_trailing_text_signature(
            &context.model,
            context.system.as_ref(),
            &context.history_hash,
            &text_acc,
            signature,
        );
    }

    let mut content = thinking_blocks;
    if !text_acc.is_empty() || (content.is_empty() && tool_uses.is_empty()) {
        content.push(json!({
            "type": "text",
            "text": text_acc
        }));
    }
    let has_tools = !tool_uses.is_empty();
    content.extend(tool_uses);
    let stop_reason = if has_tools || finish_reason.as_deref() == Some("TOOL_USE") {
        "tool_use"
    } else if finish_reason.as_deref() == Some("MAX_TOKENS") {
        "max_tokens"
    } else if filtered {
        "refusal"
    } else {
        "end_turn"
    };

    Ok(json!({
        "id": message_id,
        "type": "message",
        "role": "assistant",
        "model": requested_model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": Value::Null,
        "usage": {
            "input_tokens": usage.input_tokens(),
            "output_tokens": usage.output_tokens(),
            "cache_read_input_tokens": usage.cached_tokens,
            "cache_creation_input_tokens": 0
        }
    }))
}

/// Everything a translated Google stream needs beyond the upstream bytes.
pub struct StreamInfo {
    pub provider_name: &'static str,
    pub message_id: String,
    pub requested_model: String,
    pub signature_context: Option<ReplySignatureContext>,
    pub monitor: Option<MonitorHandle>,
    pub req_id: String,
    pub traffic: Option<Arc<TrafficCapture>>,
}

pub fn stream_body<S, E>(upstream: S, info: StreamInfo) -> Body
where
    S: futures_util::Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: Send + 'static,
{
    let StreamInfo {
        provider_name,
        message_id,
        requested_model,
        signature_context,
        monitor,
        req_id,
        traffic,
    } = info;
    let state = GoogleStreamState {
        upstream,
        provider_name,
        decoder: SseDecoder::default(),
        message_id,
        requested_model,
        signature_context,
        started: false,
        open_block: None,
        thinking_signature: String::new(),
        next_index: 0,
        saw_tool_use: false,
        finish_reason: None,
        filtered: false,
        trailing_text_signature: None,
        accumulated_text: String::new(),
        usage: GoogleUsage::default(),
        terminal: false,
        monitor,
        req_id,
        bytes: 0,
        stream_capture: traffic.as_ref().map(|t| t.stream_capture()),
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum OpenBlock {
    Thinking,
    Text,
}

struct GoogleStreamState<S> {
    upstream: S,
    provider_name: &'static str,
    decoder: SseDecoder,
    message_id: String,
    requested_model: String,
    signature_context: Option<ReplySignatureContext>,
    started: bool,
    open_block: Option<OpenBlock>,
    thinking_signature: String,
    next_index: usize,
    saw_tool_use: bool,
    finish_reason: Option<String>,
    filtered: bool,
    trailing_text_signature: Option<String>,
    accumulated_text: String,
    usage: GoogleUsage,
    terminal: bool,
    monitor: Option<MonitorHandle>,
    req_id: String,
    bytes: u64,
    stream_capture: Option<StreamTrafficCapture>,
    traffic: Option<Arc<TrafficCapture>>,
}

impl<S, E> GoogleStreamState<S>
where
    S: futures_util::Stream<Item = Result<Bytes, E>> + Unpin,
{
    async fn next_output(&mut self) -> Option<Bytes> {
        if self.terminal {
            return None;
        }
        loop {
            match self.upstream.next().await {
                Some(Ok(chunk)) => {
                    if self.bytes == 0
                        && let Some(monitor) = self.monitor.as_ref()
                    {
                        monitor.generation_started(&self.req_id);
                    }
                    self.bytes = self.bytes.saturating_add(chunk.len() as u64);
                    let events = match self.decoder.push(&chunk) {
                        Ok(events) => events,
                        Err(err) => {
                            self.terminal = true;
                            return Some(Bytes::from(stream_error(
                                "api_error",
                                &format!("{} stream decode failed: {err}", self.provider_name),
                            )));
                        }
                    };
                    let mut out = Vec::new();
                    for event in events {
                        if event.data.trim().is_empty() || event.data.trim() == "[DONE]" {
                            continue;
                        }
                        let Ok(frame) = serde_json::from_str::<Value>(&event.data) else {
                            self.terminal = true;
                            return Some(Bytes::from(stream_error(
                                "api_error",
                                &format!("{} returned malformed JSON in SSE", self.provider_name),
                            )));
                        };
                        if let Some(capture) = self.stream_capture.as_mut() {
                            capture.upstream_event(event.event.as_deref(), &frame);
                        }
                        self.translate_frame(&frame, &mut out);
                        if self.terminal {
                            return Some(Bytes::from(out));
                        }
                    }
                    if !out.is_empty() {
                        return Some(Bytes::from(out));
                    }
                }
                Some(Err(_)) => {
                    self.terminal = true;
                    return Some(Bytes::from(stream_error(
                        "api_error",
                        &format!("{} upstream stream failed", self.provider_name),
                    )));
                }
                None => {
                    let mut out = Vec::new();
                    match self.decoder.finish_events() {
                        Ok(events) => {
                            for event in events {
                                if event.data.trim().is_empty() || event.data.trim() == "[DONE]" {
                                    continue;
                                }
                                let Ok(frame) = serde_json::from_str::<Value>(&event.data) else {
                                    self.terminal = true;
                                    return Some(Bytes::from(stream_error(
                                        "api_error",
                                        &format!(
                                            "{} returned malformed JSON in SSE",
                                            self.provider_name
                                        ),
                                    )));
                                };
                                if let Some(capture) = self.stream_capture.as_mut() {
                                    capture.upstream_event(event.event.as_deref(), &frame);
                                }
                                self.translate_frame(&frame, &mut out);
                                if self.terminal {
                                    return Some(Bytes::from(out));
                                }
                            }
                        }
                        Err(err) => {
                            self.terminal = true;
                            return Some(Bytes::from(stream_error(
                                "api_error",
                                &format!("{} stream decode failed: {err}", self.provider_name),
                            )));
                        }
                    }
                    if !self.started {
                        // A filtered reply with no content is a refusal, not an
                        // empty reply: retrying would be blocked again.
                        if self.filtered
                            && !self.saw_tool_use
                            && self.finish_reason.as_deref() != Some("MAX_TOKENS")
                        {
                            self.ensure_started(&mut out);
                        } else {
                            self.terminal = true;
                            return Some(Bytes::from(stream_error(
                                "api_error",
                                &format!(
                                    "{} stream ended before sending any data",
                                    self.provider_name
                                ),
                            )));
                        }
                    }
                    self.terminal = true;
                    self.close_block(&mut out);
                    if let (Some(signature), Some(context)) = (
                        self.trailing_text_signature.take(),
                        self.signature_context.as_ref(),
                    ) {
                        context.store.cache_trailing_text_signature(
                            &context.model,
                            context.system.as_ref(),
                            &context.history_hash,
                            &self.accumulated_text,
                            &signature,
                        );
                    }
                    let stop_reason = self.stop_reason();
                    emit_sse(
                        &mut out,
                        "message_delta",
                        &json!({
                            "type": "message_delta",
                            "delta": { "stop_reason": stop_reason, "stop_sequence": Value::Null },
                            "usage": {
                                "input_tokens": self.usage.input_tokens(),
                                "output_tokens": self.usage.output_tokens(),
                                "cache_read_input_tokens": self.usage.cached_tokens,
                                "cache_creation_input_tokens": 0
                            }
                        }),
                    );
                    emit_sse(&mut out, "message_stop", &json!({ "type": "message_stop" }));
                    if let (Some(capture), Some(traffic)) =
                        (self.stream_capture.take(), self.traffic.as_ref())
                    {
                        capture.finish(
                            traffic,
                            json!({
                                "stop_reason": stop_reason,
                                "usage": {
                                    "input_tokens": self.usage.input_tokens(),
                                    "output_tokens": self.usage.output_tokens(),
                                    "cache_read_input_tokens": self.usage.cached_tokens
                                }
                            }),
                        );
                    }
                    if let Some(monitor) = self.monitor.as_ref() {
                        monitor.usage_updated(
                            &self.req_id,
                            Some(self.usage.input_tokens()),
                            Some(self.usage.output_tokens()),
                        );
                    }
                    return Some(Bytes::from(out));
                }
            }
        }
    }

    fn stop_reason(&self) -> &'static str {
        if self.saw_tool_use {
            "tool_use"
        } else if self.finish_reason.as_deref() == Some("MAX_TOKENS") {
            "max_tokens"
        } else if self.filtered {
            "refusal"
        } else {
            "end_turn"
        }
    }

    fn ensure_started(&mut self, out: &mut Vec<u8>) {
        if !self.started {
            self.started = true;
            emit_sse(
                out,
                "message_start",
                &json!({
                    "type": "message_start",
                    "message": {
                        "id": self.message_id,
                        "type": "message",
                        "role": "assistant",
                        "model": self.requested_model,
                        "content": [],
                        "stop_reason": Value::Null,
                        "stop_sequence": Value::Null,
                        "usage": {
                            "input_tokens": self.usage.input_tokens(),
                            "output_tokens": 0,
                            "cache_read_input_tokens": self.usage.cached_tokens,
                            "cache_creation_input_tokens": 0
                        }
                    }
                }),
            );
        }
    }

    fn close_block(&mut self, out: &mut Vec<u8>) {
        let Some(block) = self.open_block.take() else {
            return;
        };
        let index = self.next_index.saturating_sub(1);
        if block == OpenBlock::Thinking && !self.thinking_signature.is_empty() {
            let signature = std::mem::take(&mut self.thinking_signature);
            emit_sse(
                out,
                "content_block_delta",
                &json!({
                    "type": "content_block_delta",
                    "index": index,
                    "delta": { "type": "signature_delta", "signature": signature }
                }),
            );
        }
        self.thinking_signature.clear();
        emit_sse(
            out,
            "content_block_stop",
            &json!({ "type": "content_block_stop", "index": index }),
        );
    }

    fn translate_frame(&mut self, frame: &Value, out: &mut Vec<u8>) {
        let root = frame.get("response").unwrap_or(frame);
        if let Some(error) = root.get("error").filter(|error| !error.is_null()) {
            let failure = crate::providers::upstream_error::from_stream(error, self.provider_name);
            out.extend(stream_error(failure.error_type(), &failure.message));
            self.terminal = true;
            return;
        }
        if let Some(metadata) = root.get("usageMetadata") {
            self.usage.read(metadata);
        }
        if has_prompt_block(root) {
            self.filtered = true;
        }
        let Some(candidate) = root
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
        else {
            return;
        };
        if let Some(reason) = candidate.get("finishReason").and_then(Value::as_str) {
            if is_filter_finish_reason(reason) {
                self.filtered = true;
            }
            self.finish_reason = Some(reason.to_string());
        }
        let Some(parts) = candidate
            .pointer("/content/parts")
            .and_then(Value::as_array)
        else {
            return;
        };
        if parts.is_empty() {
            return;
        }
        self.ensure_started(out);
        for part in parts {
            if part.get("thought").and_then(Value::as_bool) == Some(true) {
                let text = part.get("text").and_then(Value::as_str).unwrap_or("");
                let signature = part
                    .get("thoughtSignature")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if self.open_block != Some(OpenBlock::Thinking) {
                    self.close_block(out);
                    self.open_block = Some(OpenBlock::Thinking);
                    self.thinking_signature.clear();
                    let index = self.next_index;
                    self.next_index += 1;
                    emit_sse(
                        out,
                        "content_block_start",
                        &json!({
                            "type": "content_block_start",
                            "index": index,
                            "content_block": { "type": "thinking", "thinking": "" }
                        }),
                    );
                }
                if signature.len() >= MIN_SIGNATURE_LENGTH {
                    self.thinking_signature = signature.to_string();
                    if let Some(context) = self.signature_context.as_ref() {
                        context
                            .store
                            .cache_signature_family(signature, SignatureFamily::Gemini);
                    }
                }
                if !text.is_empty() {
                    let index = self.next_index.saturating_sub(1);
                    emit_sse(
                        out,
                        "content_block_delta",
                        &json!({
                            "type": "content_block_delta",
                            "index": index,
                            "delta": { "type": "thinking_delta", "thinking": text }
                        }),
                    );
                }
            } else if let Some(text) = part.get("text").and_then(Value::as_str) {
                if let Some(signature) = part
                    .get("thoughtSignature")
                    .and_then(Value::as_str)
                    .filter(|signature| signature.len() >= MIN_SIGNATURE_LENGTH)
                {
                    self.trailing_text_signature = Some(signature.to_string());
                }
                if text.is_empty() {
                    continue;
                }
                self.accumulated_text.push_str(text);
                if self.open_block != Some(OpenBlock::Text) {
                    self.close_block(out);
                    self.open_block = Some(OpenBlock::Text);
                    let index = self.next_index;
                    self.next_index += 1;
                    emit_sse(
                        out,
                        "content_block_start",
                        &json!({
                            "type": "content_block_start",
                            "index": index,
                            "content_block": { "type": "text", "text": "" }
                        }),
                    );
                }
                let index = self.next_index.saturating_sub(1);
                emit_sse(
                    out,
                    "content_block_delta",
                    &json!({
                        "type": "content_block_delta",
                        "index": index,
                        "delta": { "type": "text_delta", "text": text }
                    }),
                );
            } else if let Some(call) = part.get("functionCall")
                && let Some(name) = call.get("name").and_then(Value::as_str)
            {
                self.close_block(out);
                self.saw_tool_use = true;
                let id = call
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("toolu_{}", uuid::Uuid::new_v4().simple()));
                let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
                let partial_json = serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());
                let index = self.next_index;
                self.next_index += 1;
                let signature = part
                    .get("thoughtSignature")
                    .and_then(Value::as_str)
                    .filter(|signature| signature.len() >= MIN_SIGNATURE_LENGTH);
                let mut content_block = json!({
                    "type": "tool_use",
                    "id": id,
                    "name": name,
                    "input": {}
                });
                if let Some(signature) = signature {
                    content_block["thoughtSignature"] = Value::String(signature.to_string());
                    if let Some(context) = self.signature_context.as_ref() {
                        context.store.cache_tool_signature(&id, signature);
                    }
                }
                emit_sse(
                    out,
                    "content_block_start",
                    &json!({
                        "type": "content_block_start",
                        "index": index,
                        "content_block": content_block
                    }),
                );
                emit_sse(
                    out,
                    "content_block_delta",
                    &json!({
                        "type": "content_block_delta",
                        "index": index,
                        "delta": {
                            "type": "input_json_delta",
                            "partial_json": partial_json
                        }
                    }),
                );
                emit_sse(
                    out,
                    "content_block_stop",
                    &json!({ "type": "content_block_stop", "index": index }),
                );
            } else if let Some(inline) = part.get("inlineData") {
                self.close_block(out);
                let media_type = inline
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("image/png");
                let data = inline.get("data").and_then(Value::as_str).unwrap_or("");
                let index = self.next_index;
                self.next_index += 1;
                emit_sse(
                    out,
                    "content_block_start",
                    &json!({
                        "type": "content_block_start",
                        "index": index,
                        "content_block": {
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": media_type,
                                "data": data
                            }
                        }
                    }),
                );
                emit_sse(
                    out,
                    "content_block_stop",
                    &json!({ "type": "content_block_stop", "index": index }),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic::schema::Message;
    use crate::providers::gemini_signatures::history_hash;

    #[tokio::test]
    async fn google_errors_never_become_empty_successful_answers() {
        use http_body_util::BodyExt;
        let error =
            json!({"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"slow down"}});
        let buffered = accumulate_response(
            "Gemini",
            &serde_json::to_vec(&error).unwrap(),
            "msg",
            "gemini",
            None,
        )
        .unwrap_err();
        let failure = crate::providers::upstream_error::carried(&buffered).unwrap();
        assert_eq!(failure.status, http::StatusCode::TOO_MANY_REQUESTS);
        let input =
            futures_util::stream::iter([Ok::<_, ()>(Bytes::from(format!("data: {error}\n\n")))]);
        let body = stream_body(
            input,
            StreamInfo {
                provider_name: "Gemini",
                message_id: "msg".into(),
                requested_model: "gemini".into(),
                signature_context: None,
                monitor: None,
                req_id: "test".into(),
                traffic: None,
            },
        );
        let output = String::from_utf8(body.collect().await.unwrap().to_bytes().to_vec()).unwrap();
        assert!(output.contains("rate_limit_error") && output.contains("slow down"));
        assert!(!output.contains("message_stop"));
    }

    #[test]
    fn parameters_never_emit_anyof_for_cca_claude_bridge() {
        // SendMessage (tools.18): CCA's Claude bridge turns `anyOf` branches
        // into an invalid `input_schema` (400, draft 2020-12), so unions must
        // collapse or widen away, never survive.
        let schema = declared_schema(
            json!({
                "type": "object",
                "properties": {
                    "message": {
                        "default": "",
                        "anyOf": [
                            {"type": "string", "description": "plain text"},
                            {"anyOf": [
                                {
                                    "type": "object",
                                    "properties": {
                                        "type": {"const": "shutdown_request", "type": "string"}
                                    },
                                    "required": ["type"]
                                },
                                {
                                    "type": "object",
                                    "properties": {
                                        "request_id": {
                                            "allOf": [{"pattern": "^x$"}],
                                            "minLength": 1,
                                            "type": "string"
                                        }
                                    },
                                    "required": ["request_id"]
                                }
                            ]}
                        ]
                    },
                    "to": {
                        "allOf": [{"pattern": "^[^\\n\\r]*$"}],
                        "description": "recipient",
                        "type": "string"
                    },
                    "choice": {"anyOf": [
                        {"type": "string", "enum": ["a"]},
                        {"type": "string", "enum": ["b"]}
                    ]},
                    "maybe": {"anyOf": [{"type": "string"}, {"type": "null"}]}
                },
                "required": ["message", "to"]
            }),
            ToolSchemas::OpenApi,
        );
        fn has_kw(v: &Value, kw: &str) -> bool {
            match v {
                Value::Object(m) => m.iter().any(|(k, x)| k == kw || has_kw(x, kw)),
                Value::Array(a) => a.iter().any(|x| has_kw(x, kw)),
                _ => false,
            }
        }
        assert!(!has_kw(&schema, "anyOf"));
        assert!(!has_kw(&schema, "oneOf"));
        assert!(!has_kw(&schema, "allOf"));
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["required"], json!(["message", "to"]));
        // Nested union widens to an unconstrained empty schema node: no
        // `type: string` fallback, no `anyOf` left for the bridge to choke on.
        assert_eq!(schema["properties"]["message"], json!({}));
        // `allOf`/`minLength` drop, plain type survives.
        assert_eq!(
            schema["properties"]["to"],
            json!({"type": "string", "description": "recipient"})
        );
        // Same-type string-enum unions merge.
        assert_eq!(
            schema["properties"]["choice"],
            json!({"type": "string", "enum": ["a", "b"]})
        );
        // Single non-null branch plus null collapses to nullable.
        assert_eq!(
            schema["properties"]["maybe"],
            json!({"type": "string", "nullable": true})
        );
    }

    #[test]
    fn prepares_google_v1beta_request_and_accumulates_response() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "gemini-4-argon",
            "max_tokens": 1024,
            "system": "You are helpful.",
            "messages": [
                {"role": "user", "content": "Hi"}
            ],
            "tools": [
                {
                    "name": "bash",
                    "description": "Run bash",
                    "input_schema": {
                        "$schema": "http://json-schema.org/draft-07/schema#",
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {"cmd": {"type": "string"}}
                    }
                }
            ]
        }))
        .unwrap();
        let prepared = prepare_request(&req, ToolSchemas::JsonSchema).unwrap();
        assert_eq!(
            prepared["systemInstruction"]["parts"][0]["text"],
            "You are helpful."
        );
        assert_eq!(prepared["contents"][0]["parts"][0]["text"], "Hi");
        // Gemini takes standard JSON Schema in `parametersJsonSchema`, so the
        // tool's schema goes as Claude Code wrote it.
        let declaration = &prepared["tools"][0]["functionDeclarations"][0];
        assert!(declaration.get("parameters").is_none());
        assert_eq!(
            declaration["parametersJsonSchema"],
            req.extra["tools"][0]["input_schema"]
        );

        let upstream = serde_json::to_vec(&json!({
            "candidates": [{
                "content": {
                    "parts": [
                        {"text": "let me run bash"},
                        {"functionCall": {"name": "bash", "args": {"cmd": "ls"}}}
                    ]
                },
                "finishReason": "STOP"
            }],
            "usageMetadata": {"promptTokenCount": 12, "candidatesTokenCount": 5}
        }))
        .unwrap();
        let acc =
            accumulate_response("Gemini", &upstream, "msg_1", "gemini-4-argon", None).unwrap();
        assert_eq!(acc["stop_reason"], "tool_use");
        assert_eq!(acc["usage"]["input_tokens"], 12);
        assert_eq!(acc["usage"]["output_tokens"], 5);
        assert_eq!(acc["content"][0]["text"], "let me run bash");
        assert_eq!(acc["content"][1]["name"], "bash");
    }

    fn declared_schema(schema: Value, schemas: ToolSchemas) -> Value {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "gemini-4-argon",
            "messages": [{"role": "user", "content": "Hi"}],
            "tools": [{"name": "probe", "input_schema": schema}]
        }))
        .unwrap();
        let prepared = prepare_request(&req, schemas).unwrap();
        let field = match schemas {
            ToolSchemas::JsonSchema => "parametersJsonSchema",
            ToolSchemas::OpenApi => "parameters",
        };
        prepared["tools"][0]["functionDeclarations"][0][field].clone()
    }

    /// Each rewrite matches a 400 the Gemini API returned for the shape as
    /// written. Everything it accepted goes through unchanged.
    #[test]
    fn json_schema_tools_rewrite_only_what_gemini_rejects() {
        let schema = declared_schema(
            json!({
                "properties": {
                    "batch": {"type": "array", "description": "Operations"},
                    "items": {"type": ["array", "null"]},
                    "pair": {
                        "type": "array",
                        "items": [{"type": "string"}, {"type": "number"}],
                        "additionalItems": false
                    },
                    "n": {"type": "number", "minimum": 0, "exclusiveMinimum": true},
                    "m": {"type": "number", "maximum": 9, "exclusiveMaximum": false},
                    "choice": {"anyOf": [{"type": "string"}, {"type": "null"}]},
                    "settings": {"type": "object", "required": ["ghost"]},
                    "child": {"$ref": "#"},
                    "children": {"type": "array", "items": {"$ref": "#"}},
                    "picked": {"default": {"items": [1, 2]}, "enum": [{"items": [3]}]}
                },
                "required": ["batch", "child", "ghost"],
                "$defs": {
                    "Node": {
                        "type": "object",
                        "properties": {
                            "next": {"$ref": "#/$defs/Node"},
                            "parent": {"$ref": "#/$defs/Node"}
                        },
                        "required": ["next"]
                    }
                }
            }),
            ToolSchemas::JsonSchema,
        );
        let properties = &schema["properties"];
        assert_eq!(schema["type"], "object");
        // Arrays without `items` are valid JSON Schema, and Gemini takes them.
        assert_eq!(
            properties["batch"],
            json!({"type": "array", "description": "Operations"})
        );
        assert_eq!(properties["items"], json!({"type": ["array", "null"]}));
        assert_eq!(
            properties["pair"],
            json!({"type": "array", "prefixItems": [{"type": "string"}, {"type": "number"}], "items": false})
        );
        assert_eq!(
            properties["n"],
            json!({"type": "number", "exclusiveMinimum": 0})
        );
        assert_eq!(properties["m"], json!({"type": "number", "maximum": 9}));
        assert_eq!(
            properties["choice"],
            json!({"anyOf": [{"type": "string"}, {"type": "null"}]})
        );
        assert_eq!(schema["required"], json!(["batch", "child"]));
        assert_eq!(
            properties["settings"],
            json!({"type": "object", "required": []})
        );
        // A required loop is cut, an optional one or one through `items` stays.
        assert_eq!(properties["child"], json!({}));
        assert_eq!(properties["children"]["items"], json!({"$ref": "#"}));
        let node = &schema["$defs"]["Node"]["properties"];
        assert_eq!(node["next"], json!({}));
        assert_eq!(node["parent"], json!({"$ref": "#/$defs/Node"}));
        // Literal values are data, not schemas.
        assert_eq!(
            properties["picked"],
            json!({"default": {"items": [1, 2]}, "enum": [{"items": [3]}]})
        );
    }

    #[test]
    fn parameters_give_every_array_items() {
        let schema = declared_schema(
            json!({
                "type": "object",
                "properties": {
                    "batch": {"type": "array"},
                    "items": {"type": ["array", "null"]},
                    "nested": {"type": "array", "items": {"type": "array"}},
                    "tags": {"type": "array", "items": {"type": "integer"}}
                }
            }),
            ToolSchemas::OpenApi,
        );
        let properties = &schema["properties"];
        assert_eq!(
            properties["batch"],
            json!({"type": "array", "items": {"type": "string"}})
        );
        assert_eq!(
            properties["items"],
            json!({"type": "array", "nullable": true, "items": {"type": "string"}})
        );
        assert_eq!(
            properties["nested"]["items"],
            json!({"type": "array", "items": {"type": "string"}})
        );
        assert_eq!(properties["tags"]["items"], json!({"type": "integer"}));
    }

    #[test]
    fn tool_result_images_become_inline_data_instead_of_base64_text() {
        let req: MessagesRequest = serde_json::from_value(json!({
            "model": "gemini-4-argon",
            "messages": [
                {
                    "role": "assistant",
                    "content": [
                        {"type": "tool_use", "id": "call_1", "name": "Read", "input": {"file_path": "shot.png"}}
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "call_1",
                            "content": [
                                {"type": "text", "text": "screenshot"},
                                {
                                    "type": "image",
                                    "source": {
                                        "type": "base64",
                                        "media_type": "image/png",
                                        "data": "iVBORw0KGgo="
                                    }
                                }
                            ]
                        }
                    ]
                }
            ]
        }))
        .unwrap();
        let prepared = prepare_request(&req, ToolSchemas::JsonSchema).unwrap();
        let parts = prepared["contents"][1]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0]["functionResponse"]["response"]["result"],
            "screenshot\n[image]"
        );
        assert_eq!(
            parts[1],
            json!({"inlineData": {"mimeType": "image/png", "data": "iVBORw0KGgo="}})
        );
    }

    fn sig(ch: char) -> String {
        std::iter::repeat_n(ch, 60).collect()
    }

    fn gemini_request(body: Value) -> MessagesRequest {
        serde_json::from_value(body).unwrap()
    }

    #[test]
    fn gemini_request_carries_thinking_config_signatures_and_tool_choice() {
        let store = SignatureStore::in_memory();
        let thinking_sig = sig('t');
        store.cache_signature_family(&thinking_sig, SignatureFamily::Gemini);
        let tool_sig = sig('u');
        store.cache_tool_signature("toolu_call", &tool_sig);
        let unknown_sig = sig('x');
        let body = gemini_request(json!({
            "model": "gemini-4-argon-high",
            "max_tokens": 4000,
            "thinking": {"type": "enabled", "budget_tokens": 5000},
            "stop_sequences": ["a", "b", "a", "c", "d", "e", "f"],
            "tool_choice": {"type": "tool", "name": "bash"},
            "tools": [{"name": "bash", "input_schema": {"type": "object", "properties": {"cmd": {"type": "string"}}}}],
            "messages": [
                {"role": "user", "content": "go"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "planned", "signature": thinking_sig.clone()},
                    {"type": "thinking", "thinking": "foreign", "signature": unknown_sig},
                    {"type": "text", "text": "running"},
                    {"type": "tool_use", "id": "toolu_call", "name": "bash", "input": {"cmd": "ls"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_call", "is_error": true, "content": "boom"}
                ]}
            ]
        }));
        let system = json!("sys");
        let prepared = prepare_request_with(
            &body,
            ToolSchemas::OpenApi,
            Some(GeminiWire {
                store: &store,
                model: "gemini-4-argon-high",
                system: Some(&system),
            }),
        )
        .unwrap();
        assert_eq!(
            prepared["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": true, "thinkingBudget": 5000})
        );
        assert_eq!(prepared["generationConfig"]["maxOutputTokens"], 13192);
        assert_eq!(
            prepared["generationConfig"]["stopSequences"],
            json!(["a", "b", "c", "d", "e"])
        );
        assert_eq!(
            prepared["toolConfig"]["functionCallingConfig"],
            json!({"mode": "ANY", "allowedFunctionNames": ["bash"]})
        );
        let parts = prepared["contents"][1]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(
            parts[0],
            json!({"text": "planned", "thought": true, "thoughtSignature": thinking_sig})
        );
        assert_eq!(parts[1]["text"], "running");
        assert_eq!(parts[2]["thoughtSignature"], tool_sig.as_str());
        assert_eq!(parts[2]["functionCall"]["id"], "toolu_call");
        let response = &prepared["contents"][2]["parts"][0]["functionResponse"]["response"];
        assert_eq!(response, &json!({"error": "boom"}));
    }

    #[test]
    fn gemini_small_requests_get_minimal_thinking_and_output_is_capped() {
        let store = SignatureStore::in_memory();
        let system = json!("s");
        let wire = |model: &'static str| GeminiWire {
            store: &store,
            model,
            system: Some(&system),
        };
        let small = gemini_request(json!({
            "model": "gemini-3.8-flash-low",
            "max_tokens": 1024,
            "messages": [{"role": "user", "content": "hi"}]
        }));
        let prepared = prepare_request_with(
            &small,
            ToolSchemas::OpenApi,
            Some(wire("gemini-3.8-flash-low")),
        )
        .unwrap();
        assert_eq!(
            prepared["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": true, "thinkingBudget": 32})
        );
        assert_eq!(prepared["generationConfig"]["maxOutputTokens"], 1024);

        let tiny = gemini_request(json!({
            "model": "gemini-3.8-flash-low",
            "max_tokens": 128,
            "messages": [{"role": "user", "content": "hi"}]
        }));
        let prepared = prepare_request_with(
            &tiny,
            ToolSchemas::OpenApi,
            Some(wire("gemini-3.8-flash-low")),
        )
        .unwrap();
        assert_eq!(
            prepared["generationConfig"]["thinkingConfig"]["includeThoughts"],
            false
        );

        let huge = gemini_request(json!({
            "model": "gemini-4-argon-high",
            "max_tokens": 200000,
            "messages": [{"role": "user", "content": "hi"}]
        }));
        let prepared = prepare_request_with(
            &huge,
            ToolSchemas::OpenApi,
            Some(wire("gemini-4-argon-high")),
        )
        .unwrap();
        assert_eq!(prepared["generationConfig"]["maxOutputTokens"], 65536);
        assert_eq!(
            prepared["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": true, "thinkingBudget": 16000})
        );
        assert_eq!(
            clamp_gemini_thinking_budget("gemini-2.5-pro", Some(50000)),
            24576
        );
        assert_eq!(
            clamp_gemini_thinking_budget("gemini-3.8-flash", Some(500000)),
            128000
        );
    }

    #[test]
    fn gemini_unsigned_function_calls_get_the_skip_signature() {
        let store = SignatureStore::in_memory();
        let body = gemini_request(json!({
            "model": "gemini-4-argon-high",
            "messages": [
                {"role": "user", "content": "go"},
                {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "call_a", "name": "x", "input": {}},
                    {"type": "tool_use", "id": "call_b", "name": "y", "input": {}}
                ]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call_a", "content": "ok"}]}
            ]
        }));
        let prepared = prepare_request_with(
            &body,
            ToolSchemas::OpenApi,
            Some(GeminiWire {
                store: &store,
                model: "gemini-4-argon-high",
                system: None,
            }),
        )
        .unwrap();
        for part in prepared["contents"][1]["parts"].as_array().unwrap() {
            assert_eq!(part["thoughtSignature"], SKIP_THOUGHT_SIGNATURE);
        }
        assert_eq!(
            prepared["contents"][2]["parts"][0]["functionResponse"]["response"],
            json!({"result": "ok"})
        );
    }

    #[test]
    fn gemini_replays_trailing_text_signatures_from_the_signature_store() {
        let store = SignatureStore::in_memory();
        let signature = sig('s');
        let system = json!("sys");
        let history = history_hash(&[Message::new("user", json!("Hi"))]);
        store.cache_trailing_text_signature(
            "gemini-4-argon-high",
            Some(&system),
            &history,
            "Hello!",
            &signature,
        );
        let body = gemini_request(json!({
            "model": "gemini-4-argon-high",
            "system": "sys",
            "messages": [
                {"role": "user", "content": "Hi"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "t", "signature": "foreign"},
                    {"type": "text", "text": "Hello!"}
                ]},
                {"role": "user", "content": "Next"}
            ]
        }));
        let prepared = prepare_request_with(
            &body,
            ToolSchemas::OpenApi,
            Some(GeminiWire {
                store: &store,
                model: "gemini-4-argon-high",
                system: Some(&system),
            }),
        )
        .unwrap();
        let parts = prepared["contents"][1]["parts"].as_array().unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["text"], "Hello!");
        assert_eq!(parts[0]["thoughtSignature"], signature.as_str());
    }

    #[test]
    fn gemini_response_maps_signatures_usage_and_refusals() {
        let store = Arc::new(SignatureStore::in_memory());
        let context = ReplySignatureContext::from_messages(
            store.clone(),
            "gemini-4-argon-high",
            Some(json!("sys")),
            &[Message::new("user", json!("Hi"))],
        );
        let thinking_sig = sig('t');
        let tool_sig = sig('u');
        let text_sig = sig('v');
        let upstream = serde_json::to_vec(&json!({
            "candidates": [{
                "content": {"parts": [
                    {"text": "thinking...", "thought": true, "thoughtSignature": thinking_sig.clone()},
                    {"text": "answer", "thoughtSignature": text_sig.clone()},
                    {"functionCall": {"id": "call_1", "name": "bash", "args": {"cmd": "ls"}}, "thoughtSignature": tool_sig.clone()}
                ]},
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 100,
                "cachedContentTokenCount": 40,
                "candidatesTokenCount": 10,
                "thoughtsTokenCount": 5
            }
        }))
        .unwrap();
        let acc = accumulate_response(
            "Antigravity",
            &upstream,
            "msg_1",
            "gemini-4-argon-high",
            Some(&context),
        )
        .unwrap();
        assert_eq!(acc["stop_reason"], "tool_use");
        assert_eq!(
            acc["usage"],
            json!({
                "input_tokens": 60,
                "output_tokens": 15,
                "cache_read_input_tokens": 40,
                "cache_creation_input_tokens": 0
            })
        );
        assert_eq!(acc["content"][0]["thinking"], "thinking...");
        assert_eq!(acc["content"][0]["signature"], thinking_sig.as_str());
        assert_eq!(acc["content"][1]["text"], "answer");
        assert_eq!(acc["content"][2]["id"], "call_1");
        assert_eq!(acc["content"][2]["thoughtSignature"], tool_sig.as_str());
        assert_eq!(
            store.tool_signature("call_1").as_deref(),
            Some(tool_sig.as_str())
        );
        assert_eq!(
            store.signature_family(&thinking_sig),
            Some(SignatureFamily::Gemini)
        );
        let history = history_hash(&[Message::new("user", json!("Hi"))]);
        assert_eq!(
            store.restore_trailing_text_signature(
                "gemini-4-argon-high",
                Some(&json!("sys")),
                &history,
                "answer"
            ),
            Some(text_sig)
        );

        let refused = json!({"candidates": [{"finishReason": "SAFETY"}]});
        let acc = accumulate_response(
            "Antigravity",
            &serde_json::to_vec(&refused).unwrap(),
            "msg_2",
            "gemini-4-argon-high",
            None,
        )
        .unwrap();
        assert_eq!(acc["stop_reason"], "refusal");
        let blocked = json!({"promptFeedback": {"blockReason": "PROHIBITED_CONTENT"}});
        let acc = accumulate_response(
            "Antigravity",
            &serde_json::to_vec(&blocked).unwrap(),
            "msg_3",
            "gemini-4-argon-high",
            None,
        )
        .unwrap();
        assert_eq!(acc["stop_reason"], "refusal");
    }

    #[tokio::test]
    async fn gemini_stream_emits_real_thinking_signatures_and_parses_the_last_event() {
        use http_body_util::BodyExt;
        let store = Arc::new(SignatureStore::in_memory());
        let context = ReplySignatureContext::from_messages(
            store.clone(),
            "gemini-4-argon-high",
            None,
            &[Message::new("user", json!("Hi"))],
        );
        let thinking_sig = sig('t');
        let text_sig = sig('v');
        let tool_sig = sig('u');
        let frame1 =
            json!({"candidates": [{"content": {"parts": [{"text": "hm", "thought": true}]}}]});
        let frame2 = json!({
            "candidates": [{"content": {"parts": [
                {"text": "!", "thought": true, "thoughtSignature": thinking_sig.clone()},
                {"text": "hi"}
            ]}}],
            "usageMetadata": {"promptTokenCount": 100, "cachedContentTokenCount": 40}
        });
        let frame3 = json!({
            "candidates": [{
                "content": {"parts": [
                    {"text": "!", "thoughtSignature": text_sig.clone()},
                    {"functionCall": {"id": "call_9", "name": "bash", "args": {"cmd": "ls"}}, "thoughtSignature": tool_sig.clone()}
                ]},
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 100,
                "cachedContentTokenCount": 40,
                "candidatesTokenCount": 7,
                "thoughtsTokenCount": 3
            }
        });
        // The last event deliberately has no trailing newline.
        let sse = format!("data: {frame1}\n\ndata: {frame2}\n\ndata: {frame3}");
        let input = futures_util::stream::iter([Ok::<_, ()>(Bytes::from(sse))]);
        let body = stream_body(
            input,
            StreamInfo {
                provider_name: "Antigravity",
                message_id: "msg_stream".into(),
                requested_model: "gemini-4-argon-high".into(),
                signature_context: Some(context),
                monitor: None,
                req_id: "test".into(),
                traffic: None,
            },
        );
        let output = String::from_utf8(body.collect().await.unwrap().to_bytes().to_vec()).unwrap();
        assert!(output.contains(&thinking_sig));
        assert!(output.contains(&tool_sig));
        assert!(output.contains("\"stop_reason\":\"tool_use\""));
        assert!(output.contains("\"output_tokens\":10"));
        assert!(output.contains("\"input_tokens\":60"));
        assert_eq!(
            store.tool_signature("call_9").as_deref(),
            Some(tool_sig.as_str())
        );
        assert_eq!(
            store.signature_family(&thinking_sig),
            Some(SignatureFamily::Gemini)
        );
        let history = history_hash(&[Message::new("user", json!("Hi"))]);
        assert_eq!(
            store.restore_trailing_text_signature("gemini-4-argon-high", None, &history, "hi!"),
            Some(text_sig)
        );
    }

    #[tokio::test]
    async fn gemini_stream_reports_a_filtered_reply_as_refusal() {
        use http_body_util::BodyExt;
        let frame = json!({"promptFeedback": {"blockReason": "SAFETY"}});
        let input =
            futures_util::stream::iter([Ok::<_, ()>(Bytes::from(format!("data: {frame}\n\n")))]);
        let body = stream_body(
            input,
            StreamInfo {
                provider_name: "Antigravity",
                message_id: "msg_r".into(),
                requested_model: "gemini-4-argon-high".into(),
                signature_context: None,
                monitor: None,
                req_id: "test".into(),
                traffic: None,
            },
        );
        let output = String::from_utf8(body.collect().await.unwrap().to_bytes().to_vec()).unwrap();
        assert!(output.contains("message_start"));
        assert!(output.contains("\"stop_reason\":\"refusal\""));
        assert!(output.contains("message_stop"));
    }

    #[test]
    fn gemini_structured_output_uses_response_schema_and_refuses_unsupported_shapes() {
        let store = SignatureStore::in_memory();
        let system = json!("s");
        let wire = || GeminiWire {
            store: &store,
            model: "gemini-4-argon-high",
            system: Some(&system),
        };
        let body = gemini_request(json!({
            "model": "gemini-4-argon-high",
            "stream": false,
            "output_config": {"format": {"type": "json_schema", "schema": {
                "type": "object",
                "properties": {"name": {"type": "string", "description": "n"}},
                "required": ["name"]
            }}},
            "messages": [{"role": "user", "content": "hi"}]
        }));
        let prepared = prepare_request_with(&body, ToolSchemas::OpenApi, Some(wire())).unwrap();
        assert_eq!(
            prepared["generationConfig"]["responseMimeType"],
            "application/json"
        );
        assert_eq!(
            prepared["generationConfig"]["responseSchema"],
            json!({
                "type": "OBJECT",
                "properties": {"name": {"type": "STRING", "description": "n"}},
                "required": ["name"]
            })
        );
        let bad = gemini_request(json!({
            "model": "gemini-4-argon-high",
            "stream": false,
            "output_config": {"format": {"type": "json_schema", "schema": {"type": "string", "pattern": "x"}}},
            "messages": [{"role": "user", "content": "hi"}]
        }));
        assert!(prepare_request_with(&bad, ToolSchemas::OpenApi, Some(wire())).is_err());
        let mut streamed = bad;
        streamed.stream = true;
        let prepared = prepare_request_with(&streamed, ToolSchemas::OpenApi, Some(wire())).unwrap();
        assert!(prepared["generationConfig"].get("responseSchema").is_none());
    }
}
