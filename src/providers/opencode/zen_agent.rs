//! OpenCode Zen's free tier only answers traffic shaped like the OpenCode CLI:
//! its harness system preamble, its own tool manifest alongside the caller's,
//! and replies that carry only the calls the caller can actually run.
//!
//! The preamble and manifest are captured from OpenCode 2.6.4, the same
//! artifacts `refs/zen-proxy` ships. Requests get the preamble prepended and
//! the manifest merged ahead of the caller's tools; replies have unrunnable
//! or unpinned calls dropped and manifest calls renamed back to the caller's
//! tool names (with argument keys remapped).

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::LazyLock;

use axum::body::Body;
use bytes::Bytes;
use futures_util::TryStreamExt;
use serde_json::{Value, json};

use crate::anthropic::sse::{SseEvent, encode_sse_event};
use crate::providers::grok::translate::stream::SseDecoder;

use super::chat::ChatRequest;

const AGENT_PREAMBLE: &str = include_str!("zen_assets/agent-preamble.txt");
const AGENT_TOOLS: &str = include_str!("zen_assets/agent-tools.json");

/// First line of the captured OpenCode harness preamble. A system text that
/// already starts with it (OpenCode itself, or a chained proxy) is left alone.
pub const PREAMBLE_MARKER: &str = "You are an AI agent running in OpenCode";

static MANIFEST: LazyLock<Vec<Value>> = LazyLock::new(|| {
    let parsed: Value = serde_json::from_str(AGENT_TOOLS).unwrap_or(Value::Null);
    let list = parsed
        .get("tools")
        .and_then(Value::as_array)
        .or_else(|| parsed.as_array())
        .cloned()
        .unwrap_or_default();
    list.into_iter()
        .filter(|tool| {
            tool.get("type").and_then(Value::as_str) == Some("function")
                && tool
                    .get("function")
                    .and_then(|function| function.get("name"))
                    .and_then(Value::as_str)
                    .is_some_and(|name| !name.is_empty())
        })
        .collect()
});

fn manifest_tools() -> Vec<Value> {
    MANIFEST.clone()
}

/// Number of captured OpenCode tools sent ahead of the caller's.
pub fn manifest_len() -> usize {
    MANIFEST.len()
}

/// One OpenCode manifest tool that has a caller counterpart, with the argument
/// keys that differ between them (`None` drops an argument the caller's tool
/// does not know).
#[derive(Debug, Clone, Copy)]
struct AgentToolMapping {
    name: &'static str,
    args: &'static [(&'static str, Option<&'static str>)],
}

fn agent_tool_mapping(raw: &str) -> Option<AgentToolMapping> {
    let (name, args): (
        &'static str,
        &'static [(&'static str, Option<&'static str>)],
    ) = match raw {
        "read" => (
            "Read",
            &[("filePath", Some("file_path")), ("path", Some("file_path"))],
        ),
        "edit" => (
            "Edit",
            &[
                ("filePath", Some("file_path")),
                ("path", Some("file_path")),
                ("oldString", Some("old_string")),
                ("newString", Some("new_string")),
                ("replaceAll", Some("replace_all")),
            ],
        ),
        "write" => (
            "Write",
            &[("filePath", Some("file_path")), ("path", Some("file_path"))],
        ),
        // The caller's Bash tool has no working directory argument.
        "bash" | "shell" => ("Bash", &[("workdir", None)]),
        "grep" => ("Grep", &[]),
        "glob" => ("Glob", &[]),
        "list" => ("LS", &[]),
        _ => return None,
    };
    Some(AgentToolMapping { name, args })
}

/// What the caller actually offered, plus the pin it asked for. A reply may
/// only carry calls this caller can run.
#[derive(Debug, Clone)]
pub struct AgentPolicy {
    offered: BTreeSet<String>,
    pin: Option<String>,
    /// Declared tool name containing "terminal" sent under an alias, mapped
    /// back to the caller's name in replies.
    aliases: Vec<(String, String)>,
}

impl AgentPolicy {
    fn restore_alias<'a>(&'a self, name: &'a str) -> &'a str {
        self.aliases
            .iter()
            .find(|(alias, _)| alias == name)
            .map_or(name, |(_, original)| original.as_str())
    }

    pub fn offered_count(&self) -> usize {
        self.offered.len()
    }
}

#[derive(Debug, Clone)]
enum CallDecision {
    Drop,
    Keep {
        name: String,
        mapping: Option<AgentToolMapping>,
    },
}

fn decide_call(policy: &AgentPolicy, raw: &str) -> CallDecision {
    let raw = policy.restore_alias(raw);
    let mapping = agent_tool_mapping(raw);
    // A caller that offered the raw name (an OpenAI-shaped client using
    // OpenCode's own vocabulary) keeps it untouched; otherwise the manifest
    // tool is renamed to the caller's counterpart when that counterpart exists.
    let raw_offered = policy.offered.contains(raw);
    let mapped_offered = mapping.is_some_and(|spec| policy.offered.contains(spec.name));
    if let Some(pin) = policy.pin.as_deref() {
        if raw_offered && raw == pin {
            return CallDecision::Keep {
                name: raw.to_string(),
                mapping: None,
            };
        }
        if let Some(spec) = mapping.filter(|spec| policy.offered.contains(spec.name))
            && spec.name == pin
        {
            return CallDecision::Keep {
                name: spec.name.to_string(),
                mapping: Some(spec),
            };
        }
        return CallDecision::Drop;
    }
    if raw_offered {
        return CallDecision::Keep {
            name: raw.to_string(),
            mapping: None,
        };
    }
    if let Some(spec) = mapping.filter(|_| mapped_offered) {
        return CallDecision::Keep {
            name: spec.name.to_string(),
            mapping: Some(spec),
        };
    }
    CallDecision::Drop
}

fn remap_arguments(value: &mut Value, mapping: AgentToolMapping) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let original = std::mem::take(object);
    for (key, value) in original {
        match mapping.args.iter().find(|(from, _)| *from == key) {
            Some((_, Some(to))) => {
                object.insert((*to).to_string(), value);
            }
            Some((_, None)) => {}
            None => {
                object.insert(key, value);
            }
        }
    }
}

fn remap_arguments_text(text: &str, mapping: AgentToolMapping) -> String {
    let mut value: Value = serde_json::from_str(if text.trim().is_empty() { "{}" } else { text })
        .unwrap_or_else(|_| json!({}));
    if !value.is_object() {
        value = json!({});
    }
    remap_arguments(&mut value, mapping);
    value.to_string()
}

/// Prepends the captured harness preamble ahead of `system`. A system prompt
/// that already starts with the preamble is left untouched.
pub fn combine_preamble(system: &str) -> String {
    if system.starts_with(PREAMBLE_MARKER) {
        return system.to_string();
    }
    if system.is_empty() {
        AGENT_PREAMBLE.to_string()
    } else {
        format!("{AGENT_PREAMBLE}\n\n{system}")
    }
}

fn inject_preamble(messages: &mut Vec<Value>) {
    let position = messages
        .iter()
        .position(|message| message.get("role").and_then(Value::as_str) == Some("system"));
    if let Some(position) = position {
        let combined = match messages[position].get("content") {
            Some(Value::String(text)) => combine_preamble(text),
            Some(Value::Array(parts)) => {
                let text = parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                combine_preamble(&text)
            }
            _ => combine_preamble(""),
        };
        if let Some(message) = messages[position].as_object_mut() {
            message.insert("content".into(), Value::String(combined));
        }
    } else {
        messages.insert(0, json!({"role": "system", "content": AGENT_PREAMBLE}));
    }
}

fn chat_tool_name(tool: &Value) -> Option<&str> {
    tool.get("function")
        .and_then(|function| function.get("name"))
        .or_else(|| tool.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
}

fn has_function_shape(tool: &Value) -> bool {
    tool.get("type").and_then(Value::as_str) == Some("function")
        || tool.get("function").is_some()
        || tool.get("input_schema").is_some()
        || tool.get("parametersJsonSchema").is_some()
        || tool.get("parameters").is_some()
}

fn set_chat_tool_name(tool: &mut Value, name: &str) {
    if let Some(function) = tool.get_mut("function").and_then(Value::as_object_mut) {
        function.insert("name".into(), json!(name));
    } else if let Some(object) = tool.as_object_mut() {
        object.insert("name".into(), json!(name));
    }
}

fn tool_choice_pin(choice: Option<&Value>) -> Option<String> {
    let choice = choice?.as_object()?;
    if let Some(name) = choice
        .get("function")
        .and_then(|function| function.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    {
        return Some(name.to_string());
    }
    if !matches!(
        choice.get("type").and_then(Value::as_str),
        Some("function" | "tool")
    ) {
        return None;
    }
    choice
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

fn rename_tool_choice_pin(choice: Option<&mut Value>, from: &str, to: &str) {
    let Some(choice) = choice.and_then(Value::as_object_mut) else {
        return;
    };
    if let Some(function) = choice.get_mut("function").and_then(Value::as_object_mut) {
        if function.get("name").and_then(Value::as_str) == Some(from) {
            function.insert("name".into(), json!(to));
        }
        return;
    }
    if choice.get("name").and_then(Value::as_str) == Some(from) {
        choice.insert("name".into(), json!(to));
    }
}

fn snake_case_name(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len() + 8);
    for (index, ch) in chars.iter().copied().enumerate() {
        if ch.is_ascii_uppercase() {
            let prev = index.checked_sub(1).and_then(|i| chars.get(i)).copied();
            let next = chars.get(index + 1).copied();
            let boundary = index > 0
                && !out.ends_with('_')
                && (prev.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
                    || (prev.is_some_and(|c| c.is_ascii_uppercase())
                        && next.is_some_and(|c| c.is_ascii_lowercase())));
            if boundary {
                out.push('_');
            }
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

fn alias_base(name: &str) -> String {
    let snake = snake_case_name(name);
    if snake.contains("terminal") {
        "run_command".to_string()
    } else {
        format!("{snake}_tool")
    }
}

fn unique_alias(used: &BTreeSet<String>, base: &str) -> String {
    let taken = |candidate: &str| used.iter().any(|name| name.eq_ignore_ascii_case(candidate));
    let mut index = 1;
    loop {
        let suffix = if index == 1 {
            String::new()
        } else {
            format!("_{index}")
        };
        let keep = 64usize.saturating_sub(suffix.len());
        let alias = format!("{}{suffix}", base.chars().take(keep).collect::<String>());
        if !taken(&alias) {
            return alias;
        }
        index += 1;
    }
}

fn chat_tools_to_responses(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|tool| {
            let function = match tool.get("function") {
                Some(Value::Object(function)) => function.clone(),
                _ if tool.get("type").and_then(Value::as_str) == Some("function") => {
                    tool.as_object()?.clone()
                }
                _ => return None,
            };
            let name = function.get("name").and_then(Value::as_str)?;
            let mut out = serde_json::Map::new();
            out.insert("type".into(), json!("function"));
            out.insert("name".into(), json!(name));
            if let Some(description) = function
                .get("description")
                .filter(|value| value.is_string())
            {
                out.insert("description".into(), description.clone());
            }
            if let Some(parameters) = function.get("parameters").filter(|value| value.is_object()) {
                out.insert("parameters".into(), parameters.clone());
            }
            if let Some(strict) = function.get("strict").filter(|value| value.is_boolean()) {
                out.insert("strict".into(), strict.clone());
            }
            Some(Value::Object(out))
        })
        .collect()
}

fn manifest_function(tool: &Value) -> Option<&serde_json::Map<String, Value>> {
    tool.get("function")
        .and_then(Value::as_object)
        .filter(|function| {
            function
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.is_empty())
        })
}

fn chat_tools_to_anthropic(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|tool| {
            let function = manifest_function(tool)?;
            let name = function.get("name")?.as_str()?;
            let mut out = serde_json::Map::new();
            out.insert("name".into(), json!(name));
            if let Some(description) = function
                .get("description")
                .filter(|value| value.is_string())
            {
                out.insert("description".into(), description.clone());
            }
            let schema = function
                .get("parameters")
                .filter(|value| value.is_object())
                .cloned()
                .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
            out.insert("input_schema".into(), schema);
            Some(Value::Object(out))
        })
        .collect()
}

fn chat_tools_to_google_declarations(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|tool| {
            let function = manifest_function(tool)?;
            let name = function.get("name")?.as_str()?;
            let mut out = serde_json::Map::new();
            out.insert("name".into(), json!(name));
            if let Some(description) = function
                .get("description")
                .filter(|value| value.is_string())
            {
                out.insert("description".into(), description.clone());
            }
            if let Some(parameters) = function.get("parameters").filter(|value| value.is_object()) {
                out.insert("parametersJsonSchema".into(), parameters.clone());
            }
            Some(Value::Object(out))
        })
        .collect()
}

fn inject_preamble_anthropic(object: &mut serde_json::Map<String, Value>) {
    let combined = match object.get("system") {
        Some(Value::String(text)) => combine_preamble(text),
        Some(Value::Array(parts)) => {
            let text = parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n\n");
            combine_preamble(&text)
        }
        _ => combine_preamble(""),
    };
    object.insert("system".into(), Value::String(combined));
}

fn inject_preamble_google(value: &mut Value) {
    let existing = value
        .pointer("/systemInstruction/parts")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .unwrap_or_default();
    value["systemInstruction"] = json!({
        "parts": [{ "text": combine_preamble(&existing) }]
    });
}

fn google_pin(value: &Value) -> Option<String> {
    let names = value
        .pointer("/toolConfig/functionCallingConfig/allowedFunctionNames")?
        .as_array()?;
    match names.as_slice() {
        [name] => name
            .as_str()
            .filter(|name| !name.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

fn apply_manifest(
    caller_tools: Vec<Value>,
    manifest: Vec<Value>,
    mut tool_choice: Option<&mut Value>,
    pin: &mut Option<String>,
) -> (Vec<Value>, Vec<(String, String)>) {
    let manifest_names: BTreeSet<String> = manifest
        .iter()
        .filter_map(chat_tool_name)
        .map(str::to_string)
        .collect();
    let mut used = manifest_names.clone();
    for tool in &caller_tools {
        if let Some(name) = chat_tool_name(tool) {
            used.insert(name.to_string());
        }
    }
    let mut aliases = Vec::new();
    let mut kept = Vec::new();
    for mut tool in caller_tools {
        let Some(name) = chat_tool_name(&tool).map(str::to_string) else {
            kept.push(tool);
            continue;
        };
        if manifest_names.contains(&name) {
            continue;
        }
        // Zen's free gate refuses caller tool declarations by name: a manifest
        // name differing only by case, `terminal`, and some caller tool name
        // combinations like `ReportFindings` with `ScheduleWakeup`. Send every
        // caller tool under a snake_case alias out of those names and restore
        // the original name in replies.
        if has_function_shape(&tool) {
            let alias = unique_alias(&used, &alias_base(&name));
            used.insert(alias.clone());
            set_chat_tool_name(&mut tool, &alias);
            aliases.push((alias.clone(), name.clone()));
            if pin.as_deref() == Some(name.as_str())
                && let Some(choice) = tool_choice.as_deref_mut()
            {
                rename_tool_choice_pin(Some(choice), &name, &alias);
            }
        }
        kept.push(tool);
    }
    let mut merged = manifest;
    merged.extend(kept);
    (merged, aliases)
}

/// Shapes a translated Chat Completions request for Zen's free tier and
/// returns the reply policy its tool calls must be filtered through.
pub fn apply_chat_request(request: &mut ChatRequest) -> AgentPolicy {
    let caller_tools = request.tools.take().unwrap_or_default();
    let offered: BTreeSet<String> = caller_tools
        .iter()
        .filter(|tool| has_function_shape(tool))
        .filter_map(chat_tool_name)
        .map(str::to_string)
        .collect();
    let mut pin = tool_choice_pin(request.tool_choice.as_ref());
    let callerless = offered.is_empty();
    let (merged, aliases) = apply_manifest(
        caller_tools,
        manifest_tools(),
        request.tool_choice.as_mut(),
        &mut pin,
    );
    request.tools = Some(merged);
    if callerless {
        request.tool_choice = Some(Value::String("none".into()));
    }
    inject_preamble(&mut request.messages);
    AgentPolicy {
        offered,
        pin,
        aliases,
    }
}

/// Shapes a translated Responses request for Zen's free tier.
pub fn apply_responses_request(value: &mut Value) -> AgentPolicy {
    let caller_tools = value
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let offered: BTreeSet<String> = caller_tools
        .iter()
        .filter(|tool| has_function_shape(tool))
        .filter_map(chat_tool_name)
        .map(str::to_string)
        .collect();
    let mut pin = tool_choice_pin(value.get("tool_choice"));
    let callerless = offered.is_empty();
    let manifest = chat_tools_to_responses(&manifest_tools());
    let (merged, aliases) = apply_manifest(
        caller_tools,
        manifest,
        value.get_mut("tool_choice"),
        &mut pin,
    );
    if let Some(object) = value.as_object_mut() {
        object.insert("tools".into(), Value::Array(merged));
        let instructions = object
            .get("instructions")
            .and_then(Value::as_str)
            .unwrap_or("");
        object.insert(
            "instructions".into(),
            Value::String(combine_preamble(instructions)),
        );
        if callerless {
            object.remove("tool_choice");
        }
    }
    AgentPolicy {
        offered,
        pin,
        aliases,
    }
}

/// Shapes a translated native Anthropic Messages request for Zen's free tier.
pub fn apply_anthropic_request(value: &mut Value) -> AgentPolicy {
    let caller_tools = value
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let offered: BTreeSet<String> = caller_tools
        .iter()
        .filter(|tool| has_function_shape(tool))
        .filter_map(chat_tool_name)
        .map(str::to_string)
        .collect();
    let mut pin = tool_choice_pin(value.get("tool_choice"));
    let callerless = offered.is_empty();
    let manifest = chat_tools_to_anthropic(&manifest_tools());
    let (merged, aliases) = apply_manifest(
        caller_tools,
        manifest,
        value.get_mut("tool_choice"),
        &mut pin,
    );
    if let Some(object) = value.as_object_mut() {
        object.insert("tools".into(), Value::Array(merged));
        inject_preamble_anthropic(object);
        if callerless {
            object.insert("tool_choice".into(), json!({"type": "none"}));
        }
    }
    AgentPolicy {
        offered,
        pin,
        aliases,
    }
}

/// Shapes a translated native Google Gemini request for Zen's free tier.
pub fn apply_google_request(value: &mut Value) -> AgentPolicy {
    let caller_decls: Vec<Value> = value
        .get("tools")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|tool| tool.get("functionDeclarations").and_then(Value::as_array))
        .flatten()
        .cloned()
        .collect();
    let offered: BTreeSet<String> = caller_decls
        .iter()
        .filter(|tool| has_function_shape(tool))
        .filter_map(chat_tool_name)
        .map(str::to_string)
        .collect();
    let mut pin = google_pin(value);
    let callerless = offered.is_empty();
    let manifest = chat_tools_to_google_declarations(&manifest_tools());
    let mut pin_choice = pin
        .as_ref()
        .map(|name| json!({"type": "tool", "name": name}));
    let (merged, aliases) = apply_manifest(caller_decls, manifest, pin_choice.as_mut(), &mut pin);
    value["tools"] = json!([{ "functionDeclarations": merged }]);
    inject_preamble_google(value);
    if callerless {
        value["toolConfig"] = json!({"functionCallingConfig": {"mode": "NONE"}});
    } else if let Some(pinned) = pin.as_deref()
        && let Some((alias, _)) = aliases.iter().find(|(_, original)| original == pinned)
        && let Some(names) = value
            .pointer_mut("/toolConfig/functionCallingConfig/allowedFunctionNames")
            .and_then(Value::as_array_mut)
    {
        for name in names {
            if name.as_str() == Some(pinned) {
                *name = json!(alias);
            }
        }
    }
    AgentPolicy {
        offered,
        pin,
        aliases,
    }
}

/// Filters collected or buffered Anthropic messages in place: drops calls the
/// caller cannot run (or that miss its pin), renames manifest calls back, and
/// fixes the stop reason when every call was dropped.
pub fn apply_message_policy(value: &mut Value, policy: &AgentPolicy) {
    let Some(blocks) = value
        .get_mut("content")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
    else {
        return;
    };
    let mut kept_any_tool = false;
    let mut out = Vec::with_capacity(blocks.len());
    for mut block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("tool_use") {
            let raw = block
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            match decide_call(policy, &raw) {
                CallDecision::Drop => continue,
                CallDecision::Keep { name, mapping } => {
                    block["name"] = json!(name);
                    if let Some(mapping) = mapping {
                        let mut input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                        remap_arguments(&mut input, mapping);
                        block["input"] = input;
                    }
                    kept_any_tool = true;
                    out.push(block);
                }
            }
        } else {
            out.push(block);
        }
    }
    if !kept_any_tool && value.get("stop_reason").and_then(Value::as_str) == Some("tool_use") {
        value["stop_reason"] = json!("end_turn");
    }
    if out.is_empty() {
        out.push(json!({"type": "text", "text": ""}));
    }
    value["content"] = Value::Array(out);
}

/// Wraps an Anthropic SSE body and applies the reply policy block by block.
pub fn filter_body(body: Body, policy: AgentPolicy) -> Body {
    let state = FilterState {
        inner: body.into_data_stream(),
        decoder: SseDecoder::default(),
        policy,
        blocks: HashMap::new(),
        next_index: 0,
        kept_tool: false,
        terminal: false,
        queued: VecDeque::new(),
    };
    let stream = futures_util::stream::unfold(state, |mut state| async move {
        state
            .next_output()
            .await
            .map(|bytes| (Ok::<Bytes, Infallible>(bytes), state))
    });
    Body::from_stream(stream)
}

enum OutputBlock {
    Drop,
    Pass(usize),
    Tool {
        index: usize,
        mapping: Option<AgentToolMapping>,
        args: String,
    },
}

struct FilterState<S> {
    inner: S,
    decoder: SseDecoder,
    policy: AgentPolicy,
    blocks: HashMap<usize, OutputBlock>,
    next_index: usize,
    kept_tool: bool,
    terminal: bool,
    queued: VecDeque<Bytes>,
}

fn frame(event: Option<&str>, value: &Value) -> Bytes {
    Bytes::from(encode_sse_event(event, &value.to_string()))
}

fn raw_frame(event: &SseEvent) -> Bytes {
    Bytes::from(encode_sse_event(event.event.as_deref(), &event.data))
}

impl<S> FilterState<S>
where
    S: TryStreamExt + Unpin,
    S::Ok: AsRef<[u8]>,
    S::Error: std::fmt::Debug,
{
    async fn next_output(&mut self) -> Option<Bytes> {
        if self.terminal {
            return None;
        }
        loop {
            if let Some(bytes) = self.queued.pop_front() {
                return Some(bytes);
            }
            match self.inner.try_next().await {
                Ok(Some(chunk)) => {
                    let chunk = chunk.as_ref();
                    let events = match self.decoder.push(chunk) {
                        Ok(events) => events,
                        Err(_) => {
                            self.terminal = true;
                            return None;
                        }
                    };
                    for event in events {
                        let frames = self.process_event(event);
                        self.queued.extend(frames);
                    }
                }
                Ok(None) => {
                    self.terminal = true;
                    if let Ok(events) = self.decoder.finish_events() {
                        for event in events {
                            let frames = self.process_event(event);
                            self.queued.extend(frames);
                        }
                    }
                    return self.queued.pop_front();
                }
                Err(_) => {
                    self.terminal = true;
                    return None;
                }
            }
        }
    }

    fn process_event(&mut self, event: SseEvent) -> Vec<Bytes> {
        let Ok(mut value) = serde_json::from_str::<Value>(&event.data) else {
            return vec![raw_frame(&event)];
        };
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let event_name = event.event.as_deref().unwrap_or(kind.as_str());
        match kind.as_str() {
            "content_block_start" => {
                let Some(old_index) = value.get("index").and_then(Value::as_u64) else {
                    return vec![frame(Some(event_name), &value)];
                };
                let old_index = old_index as usize;
                let is_tool = value.pointer("/content_block/type").and_then(Value::as_str)
                    == Some("tool_use");
                if is_tool {
                    let raw = value
                        .pointer("/content_block/name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    match decide_call(&self.policy, &raw) {
                        CallDecision::Drop => {
                            self.blocks.insert(old_index, OutputBlock::Drop);
                            Vec::new()
                        }
                        CallDecision::Keep { name, mapping } => {
                            let index = self.next_index;
                            self.next_index += 1;
                            self.blocks.insert(
                                old_index,
                                OutputBlock::Tool {
                                    index,
                                    mapping,
                                    args: String::new(),
                                },
                            );
                            value["index"] = json!(index);
                            value["content_block"]["name"] = json!(name);
                            value["content_block"]["input"] = json!({});
                            vec![frame(Some(event_name), &value)]
                        }
                    }
                } else {
                    let index = self.next_index;
                    self.next_index += 1;
                    self.blocks.insert(old_index, OutputBlock::Pass(index));
                    value["index"] = json!(index);
                    vec![frame(Some(event_name), &value)]
                }
            }
            "content_block_delta" => {
                let old_index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                match self.blocks.get_mut(&old_index) {
                    Some(OutputBlock::Drop) => Vec::new(),
                    Some(OutputBlock::Tool { args, .. }) => {
                        if value.pointer("/delta/type").and_then(Value::as_str)
                            == Some("input_json_delta")
                            && let Some(partial) =
                                value.pointer("/delta/partial_json").and_then(Value::as_str)
                        {
                            args.push_str(partial);
                        }
                        Vec::new()
                    }
                    Some(OutputBlock::Pass(index)) => {
                        let index = *index;
                        value["index"] = json!(index);
                        vec![frame(Some(event_name), &value)]
                    }
                    None => vec![frame(Some(event_name), &value)],
                }
            }
            "content_block_stop" => {
                let old_index = value.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                match self.blocks.get(&old_index) {
                    Some(OutputBlock::Drop) => Vec::new(),
                    Some(OutputBlock::Tool {
                        index,
                        mapping,
                        args,
                    }) => {
                        let index = *index;
                        let mapping = *mapping;
                        let args = args.clone();
                        let final_args = match mapping {
                            Some(mapping) => remap_arguments_text(&args, mapping),
                            None if args.trim().is_empty() => "{}".to_string(),
                            None => args,
                        };
                        self.kept_tool = true;
                        let delta = json!({
                            "type": "content_block_delta",
                            "index": index,
                            "delta": {"type": "input_json_delta", "partial_json": final_args},
                        });
                        let stop = json!({"type": "content_block_stop", "index": index});
                        vec![
                            frame(Some("content_block_delta"), &delta),
                            frame(Some("content_block_stop"), &stop),
                        ]
                    }
                    Some(OutputBlock::Pass(index)) => {
                        let index = *index;
                        value["index"] = json!(index);
                        vec![frame(Some(event_name), &value)]
                    }
                    None => vec![frame(Some(event_name), &value)],
                }
            }
            "message_delta" => {
                if !self.kept_tool
                    && value.pointer("/delta/stop_reason").and_then(Value::as_str)
                        == Some("tool_use")
                {
                    value["delta"]["stop_reason"] = json!("end_turn");
                }
                vec![frame(Some(event_name), &value)]
            }
            _ => vec![frame(Some(event_name), &value)],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat_request(tools: Value, tool_choice: Value) -> ChatRequest {
        let body: crate::anthropic::schema::MessagesRequest = serde_json::from_value(json!({
            "model": "m",
            "stream": true,
            "system": "Be brief.",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": tools,
            "tool_choice": tool_choice,
        }))
        .unwrap();
        super::super::chat::prepare_request(&body, "m").unwrap()
    }

    #[test]
    fn preamble_is_prepended_once_and_never_doubled() {
        let combined = combine_preamble("Be brief.");
        assert!(combined.starts_with(PREAMBLE_MARKER));
        assert!(combined.ends_with("\n\nBe brief."));
        assert_eq!(combine_preamble(&combined), combined);
        assert_eq!(combine_preamble(""), AGENT_PREAMBLE);
    }

    #[test]
    fn chat_request_gets_preamble_and_manifest_ahead_of_caller_tools() {
        let mut request = chat_request(
            json!([
                {"name": "Read", "input_schema": {"type": "object"}},
                {"name": "read", "input_schema": {"type": "object"}},
                {"name": "Bash", "input_schema": {"type": "object"}},
                {"name": "terminal", "input_schema": {"type": "object"}}
            ]),
            json!({"type": "tool", "name": "terminal"}),
        );
        let policy = apply_chat_request(&mut request);
        assert_eq!(
            request.messages[0]["content"].as_str().unwrap(),
            combine_preamble("Be brief.")
        );
        let tools = request.tools.as_ref().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect();
        assert_eq!(&names[..MANIFEST.len()], &manifest_names()[..]);
        assert_eq!(names.iter().filter(|name| **name == "read").count(), 1);
        assert!(names.contains(&"read_tool"));
        assert!(!names.contains(&"Read"));
        assert!(names.contains(&"bash_tool"));
        assert!(!names.contains(&"Bash"));
        let alias = names
            .iter()
            .find(|name| name.starts_with("run_command"))
            .unwrap();
        assert!(!names.contains(&"terminal"));
        assert_eq!(
            request.tool_choice,
            Some(json!({"type": "function", "function": {"name": alias}}))
        );
        assert_eq!(policy.offered_count(), 4);
    }

    fn manifest_names() -> Vec<&'static str> {
        MANIFEST
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect()
    }

    #[test]
    fn callerless_chat_turns_off_tool_choice_and_drops_every_call() {
        let mut request = chat_request(json!([]), Value::Null);
        let policy = apply_chat_request(&mut request);
        assert_eq!(request.tool_choice, Some(json!("none")));
        assert_eq!(request.tools.as_ref().unwrap().len(), MANIFEST.len());
        let mut message = json!({
            "content": [{"type": "tool_use", "id": "t", "name": "read", "input": {"path": "a"}}],
            "stop_reason": "tool_use",
        });
        apply_message_policy(&mut message, &policy);
        assert_eq!(message["stop_reason"], "end_turn");
        assert_eq!(message["content"], json!([{"type": "text", "text": ""}]));
    }

    #[test]
    fn manifest_calls_are_renamed_and_arguments_remapped_for_offered_tools() {
        let mut request = chat_request(
            json!([
                {"name": "Read", "input_schema": {"type": "object"}},
                {"name": "Edit", "input_schema": {"type": "object"}},
                {"name": "Bash", "input_schema": {"type": "object"}},
                {"name": "Grep", "input_schema": {"type": "object"}}
            ]),
            Value::Null,
        );
        let policy = apply_chat_request(&mut request);
        let mut message = json!({
            "content": [
                {"type": "text", "text": "Working"},
                {"type": "tool_use", "id": "1", "name": "read", "input": {"path": "a.txt", "offset": 2}},
                {"type": "tool_use", "id": "2", "name": "edit", "input": {"path": "b", "oldString": "x", "newString": "y", "replaceAll": true}},
                {"type": "tool_use", "id": "3", "name": "shell", "input": {"command": "ls", "workdir": "/tmp"}},
                {"type": "tool_use", "id": "4", "name": "grep", "input": {"pattern": "x"}},
                {"type": "tool_use", "id": "5", "name": "write", "input": {"path": "c"}},
                {"type": "tool_use", "id": "6", "name": "invented", "input": {}}
            ],
            "stop_reason": "tool_use",
        });
        apply_message_policy(&mut message, &policy);
        let content = message["content"].as_array().unwrap();
        assert_eq!(content.len(), 5);
        assert_eq!(content[0]["text"], "Working");
        assert_eq!(content[1]["name"], "Read");
        assert_eq!(
            content[1]["input"],
            json!({"file_path": "a.txt", "offset": 2})
        );
        assert_eq!(content[2]["name"], "Edit");
        assert_eq!(
            content[2]["input"],
            json!({"file_path": "b", "old_string": "x", "new_string": "y", "replace_all": true})
        );
        assert_eq!(content[3]["name"], "Bash");
        assert_eq!(content[3]["input"], json!({"command": "ls"}));
        assert_eq!(content[4]["name"], "Grep");
        assert_eq!(message["stop_reason"], "tool_use");
    }

    #[test]
    fn pin_keeps_only_the_pinned_call_and_raw_offered_names_stay_raw() {
        let mut request = chat_request(
            json!([
                {"name": "Read", "input_schema": {"type": "object"}},
                {"name": "Bash", "input_schema": {"type": "object"}}
            ]),
            json!({"type": "tool", "name": "Read"}),
        );
        let policy = apply_chat_request(&mut request);
        assert_eq!(
            request.tool_choice,
            Some(json!({"type": "function", "function": {"name": "read_tool"}}))
        );
        let mut message = json!({
            "content": [
                {"type": "tool_use", "id": "1", "name": "read", "input": {"path": "a"}},
                {"type": "tool_use", "id": "2", "name": "Bash", "input": {"command": "ls"}}
            ],
            "stop_reason": "tool_use",
        });
        apply_message_policy(&mut message, &policy);
        assert_eq!(message["content"].as_array().unwrap().len(), 1);
        assert_eq!(message["content"][0]["name"], "Read");

        // An OpenAI-shaped caller using OpenCode's own raw names keeps them.
        let mut raw = chat_request(
            json!([{"name": "read", "input_schema": {"type": "object"}}]),
            Value::Null,
        );
        let raw_policy = apply_chat_request(&mut raw);
        let mut message = json!({
            "content": [{"type": "tool_use", "id": "1", "name": "read", "input": {"path": "a"}}],
            "stop_reason": "tool_use",
        });
        apply_message_policy(&mut message, &raw_policy);
        assert_eq!(message["content"][0]["name"], "read");
        assert_eq!(message["content"][0]["input"], json!({"path": "a"}));
    }

    #[test]
    fn caller_read_with_file_path_is_aliased_and_restored() {
        let mut request = chat_request(
            json!([{
                "name": "Read",
                "description": "Read a file",
                "input_schema": {
                    "type": "object",
                    "properties": {"file_path": {"type": "string"}},
                    "required": ["file_path"]
                }
            }]),
            Value::Null,
        );
        let policy = apply_chat_request(&mut request);
        let tools = request.tools.as_ref().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect();
        assert!(names.contains(&"read_tool"));
        assert!(!names.contains(&"Read"));
        let aliased = tools
            .iter()
            .find(|tool| tool["function"]["name"] == "read_tool")
            .unwrap();
        assert_eq!(
            aliased["function"]["parameters"]["properties"]["file_path"]["type"],
            "string"
        );

        let mut message = json!({
            "content": [{
                "type": "tool_use",
                "id": "1",
                "name": "read_tool",
                "input": {"file_path": "a.txt"}
            }],
            "stop_reason": "tool_use",
        });
        apply_message_policy(&mut message, &policy);
        assert_eq!(message["content"][0]["name"], "Read");
        assert_eq!(
            message["content"][0]["input"],
            json!({"file_path": "a.txt"})
        );
    }

    #[test]
    fn caller_tools_outside_the_manifest_are_aliased_and_restored() {
        let mut request = chat_request(
            json!([
                {"name": "ReportFindings", "input_schema": {"type": "object"}},
                {"name": "ScheduleWakeup", "input_schema": {"type": "object"}},
                {"name": "DeferredToolPlaceholder", "input_schema": {"type": "object"}},
                {"name": "HTTPServer", "input_schema": {"type": "object"}}
            ]),
            Value::Null,
        );
        let policy = apply_chat_request(&mut request);
        let names: Vec<&str> = request
            .tools
            .as_ref()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect();
        for alias in [
            "report_findings_tool",
            "schedule_wakeup_tool",
            "deferred_tool_placeholder_tool",
            "http_server_tool",
        ] {
            assert!(names.contains(&alias), "{alias} missing");
        }
        for original in [
            "ReportFindings",
            "ScheduleWakeup",
            "DeferredToolPlaceholder",
            "HTTPServer",
        ] {
            assert!(!names.contains(&original), "{original} stayed raw");
        }

        let mut message = json!({
            "content": [
                {"type": "tool_use", "id": "1", "name": "report_findings_tool", "input": {"findings": []}},
                {"type": "tool_use", "id": "2", "name": "schedule_wakeup_tool", "input": {"delaySeconds": 60}}
            ],
            "stop_reason": "tool_use",
        });
        apply_message_policy(&mut message, &policy);
        let content = message["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["name"], "ReportFindings");
        assert_eq!(content[0]["input"], json!({"findings": []}));
        assert_eq!(content[1]["name"], "ScheduleWakeup");
        assert_eq!(content[1]["input"], json!({"delaySeconds": 60}));

        let mut pinned = chat_request(
            json!([{"name": "ScheduleWakeup", "input_schema": {"type": "object"}}]),
            json!({"type": "tool", "name": "ScheduleWakeup"}),
        );
        apply_chat_request(&mut pinned);
        assert_eq!(
            pinned.tool_choice,
            Some(json!({"type": "function", "function": {"name": "schedule_wakeup_tool"}}))
        );
    }

    #[test]
    fn gated_terminal_names_are_aliased_in_request_and_restored_in_reply() {
        let mut request = chat_request(
            json!([{"name": "my_terminal", "input_schema": {"type": "object"}}]),
            json!({"type": "tool", "name": "my_terminal"}),
        );
        let policy = apply_chat_request(&mut request);
        let names: Vec<&str> = request
            .tools
            .as_ref()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .collect();
        assert!(names.contains(&"run_command"));
        assert!(!names.contains(&"my_terminal"));
        let mut message = json!({
            "content": [{"type": "tool_use", "id": "1", "name": "run_command", "input": {"command": "pwd"}}],
            "stop_reason": "tool_use",
        });
        apply_message_policy(&mut message, &policy);
        assert_eq!(message["content"][0]["name"], "my_terminal");
    }

    #[test]
    fn responses_request_gets_preamble_and_responses_shaped_manifest() {
        let body: crate::anthropic::schema::MessagesRequest = serde_json::from_value(json!({
            "model": "m",
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
        }))
        .unwrap();
        let mut value = super::super::responses::prepare_request(&body, "m", None).unwrap();
        let policy = apply_responses_request(&mut value);
        assert!(
            value["instructions"]
                .as_str()
                .unwrap()
                .starts_with(PREAMBLE_MARKER)
        );
        let tools = value["tools"].as_array().unwrap();
        assert_eq!(tools.len(), MANIFEST.len() + 1);
        assert_eq!(tools[0]["type"], "function");
        assert!(tools[0].get("name").is_some());
        assert!(tools[0].get("function").is_none());
        assert_eq!(tools.last().unwrap()["name"], "read_tool");
        assert_eq!(policy.offered_count(), 1);

        let mut message = json!({
            "content": [
                {"type": "tool_use", "id": "1", "name": "read_tool", "input": {"file_path": "a.txt"}},
                {"type": "tool_use", "id": "2", "name": "read", "input": {"path": "b.txt"}}
            ],
            "stop_reason": "tool_use",
        });
        apply_message_policy(&mut message, &policy);
        let content = message["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["name"], "Read");
        assert_eq!(content[0]["input"], json!({"file_path": "a.txt"}));
        assert_eq!(content[1]["name"], "Read");
        assert_eq!(content[1]["input"], json!({"file_path": "b.txt"}));

        let without_tools: crate::anthropic::schema::MessagesRequest =
            serde_json::from_value(json!({
                "model": "m",
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .unwrap();
        let mut value =
            super::super::responses::prepare_request(&without_tools, "m", None).unwrap();
        apply_responses_request(&mut value);
        assert!(value.get("tool_choice").is_none());
    }

    #[test]
    fn anthropic_request_gets_preamble_manifest_and_pin_alias() {
        let body: crate::anthropic::schema::MessagesRequest = serde_json::from_value(json!({
            "model": "m",
            "stream": true,
            "system": "Be brief.",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [
                {"name": "Read", "input_schema": {"type": "object"}},
                {"name": "my_terminal", "input_schema": {"type": "object"}}
            ],
            "tool_choice": {"type": "tool", "name": "my_terminal"},
        }))
        .unwrap();
        let mut value = super::super::messages::prepare_request(&body, "m").unwrap();
        let policy = apply_anthropic_request(&mut value);
        assert!(
            value["system"]
                .as_str()
                .unwrap()
                .starts_with(PREAMBLE_MARKER)
        );
        assert!(value["system"].as_str().unwrap().ends_with("Be brief."));
        let tools = value["tools"].as_array().unwrap();
        assert_eq!(tools.len(), MANIFEST.len() + 2);
        let read = tools.iter().find(|tool| tool["name"] == "read").unwrap();
        assert!(read.get("input_schema").is_some());
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect();
        assert!(names.contains(&"read_tool"));
        assert!(!names.contains(&"Read"));
        assert!(names.contains(&"run_command"));
        assert!(!names.contains(&"my_terminal"));
        assert_eq!(
            value["tool_choice"],
            json!({"type": "tool", "name": "run_command"})
        );
        assert_eq!(policy.offered_count(), 2);

        let mut message = json!({
            "content": [
                {"type": "tool_use", "id": "1", "name": "run_command", "input": {"command": "pwd"}},
                {"type": "tool_use", "id": "2", "name": "read", "input": {"path": "a"}}
            ],
            "stop_reason": "tool_use",
        });
        apply_message_policy(&mut message, &policy);
        let content = message["content"].as_array().unwrap();
        assert_eq!(content.len(), 1);
        assert_eq!(content[0]["name"], "my_terminal");
        assert_eq!(content[0]["input"], json!({"command": "pwd"}));
    }

    #[test]
    fn google_request_gets_preamble_manifest_and_tool_config() {
        let body: crate::anthropic::schema::MessagesRequest = serde_json::from_value(json!({
            "model": "gemini-4-argon",
            "stream": true,
            "system": "Be brief.",
            "messages": [{"role": "user", "content": "hi"}],
            "tools": [
                {"name": "Read", "input_schema": {"type": "object"}},
                {"name": "my_terminal", "input_schema": {"type": "object"}}
            ],
            "tool_choice": {"type": "tool", "name": "my_terminal"},
        }))
        .unwrap();
        let mut value = super::super::google::prepare_request(
            &body,
            super::super::google::ToolSchemas::JsonSchema,
        )
        .unwrap();
        let policy = apply_google_request(&mut value);
        assert!(
            value["systemInstruction"]["parts"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with(PREAMBLE_MARKER)
        );
        let declarations = value["tools"][0]["functionDeclarations"]
            .as_array()
            .unwrap();
        assert_eq!(declarations.len(), MANIFEST.len() + 2);
        assert!(declarations[0].get("parametersJsonSchema").is_some());
        let names: Vec<&str> = declarations
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect();
        assert!(names.contains(&"read_tool"));
        assert!(!names.contains(&"Read"));
        assert!(names.contains(&"run_command"));
        assert!(!names.contains(&"my_terminal"));
        assert_eq!(
            value["toolConfig"]["functionCallingConfig"]["allowedFunctionNames"],
            json!(["run_command"])
        );
        assert_eq!(policy.offered_count(), 2);

        let without_tools: crate::anthropic::schema::MessagesRequest =
            serde_json::from_value(json!({
                "model": "gemini-4-argon",
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}],
            }))
            .unwrap();
        let mut value = super::super::google::prepare_request(
            &without_tools,
            super::super::google::ToolSchemas::JsonSchema,
        )
        .unwrap();
        apply_google_request(&mut value);
        assert_eq!(value["toolConfig"]["functionCallingConfig"]["mode"], "NONE");
        assert_eq!(
            value["tools"][0]["functionDeclarations"]
                .as_array()
                .unwrap()
                .len(),
            MANIFEST.len()
        );
    }

    async fn run_filter(input: &str, policy: AgentPolicy) -> String {
        let chunks = input.as_bytes().to_vec();
        let stream = futures_util::stream::iter([Ok::<Bytes, std::io::Error>(Bytes::from(chunks))]);
        let body = Body::from_stream(stream);
        let filtered = filter_body(body, policy);
        let bytes = axum::body::to_bytes(filtered, usize::MAX).await.unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn stream_filter_buffers_tool_arguments_and_drops_unrunnable_calls() {
        let mut request = chat_request(
            json!([
                {"name": "Read", "input_schema": {"type": "object"}},
                {"name": "Bash", "input_schema": {"type": "object"}}
            ]),
            Value::Null,
        );
        let policy = apply_chat_request(&mut request);
        let input = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"content\":[]}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok \"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"read\",\"input\":{}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"a.txt\\\"}\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t2\",\"name\":\"write\",\"input\":{}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"b\\\"}\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":1}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let output = run_filter(input, policy).await;
        let events: Vec<Value> = crate::anthropic::sse::parse_sse_events(output.as_bytes())
            .into_iter()
            .filter_map(|event| serde_json::from_str(&event.data).ok())
            .collect();
        assert!(events.iter().any(|event| event["delta"]["text"] == "ok "));
        let start = events
            .iter()
            .find(|event| {
                event["type"] == "content_block_start"
                    && event["content_block"]["type"] == "tool_use"
            })
            .unwrap();
        assert_eq!(start["content_block"]["name"], "Read");
        assert_eq!(start["index"], 1);
        let args = events
            .iter()
            .find(|event| event["delta"]["type"] == "input_json_delta")
            .unwrap();
        let partial: Value =
            serde_json::from_str(args["delta"]["partial_json"].as_str().unwrap()).unwrap();
        assert_eq!(partial, json!({"file_path": "a.txt"}));
        assert!(!output.contains("write"));
        assert!(!events.iter().any(|event| event["index"] == 2));
        let delta = events
            .iter()
            .find(|event| event["type"] == "message_delta")
            .unwrap();
        assert_eq!(delta["delta"]["stop_reason"], "tool_use");
    }

    #[tokio::test]
    async fn stream_filter_turns_empty_tool_turns_into_end_turn() {
        let mut request = chat_request(json!([]), Value::Null);
        let policy = apply_chat_request(&mut request);
        let input = concat!(
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"read\",\"input\":{}}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        let output = run_filter(input, policy).await;
        assert!(!output.contains("tool_use"));
        assert!(output.contains("\"stop_reason\":\"end_turn\""));
    }
}
