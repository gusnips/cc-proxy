//! Persistent memory for Gemini thought signatures.
//!
//! Gemini 3+ requires a `thoughtSignature` on function calls and thinking
//! parts. Anthropic has no field for it on tool calls and rejects a history
//! that carries one, so replies never include it. The proxy remembers it by
//! tool call id and by the reply that carried it, and puts it back on the
//! next request. Signatures stay valid for the life of a conversation, so
//! entries are bounded by an LRU cap rather than a clock, and the store
//! survives restarts.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::anthropic::schema::Message;

/// Shorter strings are placeholders, never a real Gemini signature.
pub const MIN_SIGNATURE_LENGTH: usize = 50;

const STORE_VERSION: u32 = 1;
const MAX_TOOL_SIGNATURES: usize = 20_000;
const MAX_THINKING_SIGNATURES: usize = 10_000;
const MAX_TEXT_SIGNATURES: usize = 10_000;
/// Disk writes are coalesced: the in-memory store answers every lookup, so
/// only a restart inside this window can miss the newest entry.
const DISK_WRITE_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignatureFamily {
    Gemini,
    Claude,
}

struct Lru<V> {
    cap: usize,
    order: VecDeque<String>,
    entries: HashMap<String, V>,
}

impl<V: Clone> Lru<V> {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            order: VecDeque::new(),
            entries: HashMap::new(),
        }
    }

    fn get(&mut self, key: &str) -> Option<V> {
        let value = self.entries.get(key)?.clone();
        self.touch(key);
        Some(value)
    }

    fn touch(&mut self, key: &str) {
        if let Some(pos) = self.order.iter().position(|entry| entry == key)
            && pos + 1 != self.order.len()
        {
            self.order.remove(pos);
            self.order.push_back(key.to_string());
        }
    }

    fn set(&mut self, key: String, value: V) {
        if self.entries.contains_key(&key) {
            self.order.retain(|entry| entry != &key);
        }
        self.entries.insert(key.clone(), value);
        self.order.push_back(key);
        while self.entries.len() > self.cap {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    fn iter(&self) -> impl Iterator<Item = (&String, &V)> {
        self.order
            .iter()
            .filter_map(|key| self.entries.get(key).map(|value| (key, value)))
    }
}

struct State {
    tool: Lru<String>,
    think: Lru<SignatureFamily>,
    text: Lru<String>,
    dirty: bool,
    last_write: Option<Instant>,
}

impl State {
    fn new() -> Self {
        Self {
            tool: Lru::new(MAX_TOOL_SIGNATURES),
            think: Lru::new(MAX_THINKING_SIGNATURES),
            text: Lru::new(MAX_TEXT_SIGNATURES),
            dirty: false,
            last_write: None,
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
struct DiskStore {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    tool: BTreeMap<String, String>,
    #[serde(default)]
    think: BTreeMap<String, SignatureFamily>,
    #[serde(default)]
    text: BTreeMap<String, String>,
}

pub struct SignatureStore {
    path: Option<PathBuf>,
    state: Mutex<State>,
}

impl SignatureStore {
    /// Loads the store if the file exists and reads cleanly. A missing,
    /// corrupt or foreign file starts an empty store; it never blocks a
    /// request.
    pub fn open(path: PathBuf) -> Self {
        let mut state = State::new();
        if let Ok(bytes) = std::fs::read(&path)
            && let Ok(disk) = serde_json::from_slice::<DiskStore>(&bytes)
            && disk.version == STORE_VERSION
        {
            for (key, value) in disk.tool {
                state.tool.set(key, value);
            }
            for (key, value) in disk.think {
                state.think.set(key, value);
            }
            for (key, value) in disk.text {
                state.text.set(key, value);
            }
        }
        Self {
            path: Some(path),
            state: Mutex::new(state),
        }
    }

    pub fn in_memory() -> Self {
        Self {
            path: None,
            state: Mutex::new(State::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn persist(&self, state: &mut State, force: bool) {
        let Some(path) = self.path.as_ref() else {
            state.dirty = false;
            return;
        };
        if !state.dirty {
            return;
        }
        if !force
            && state
                .last_write
                .is_some_and(|last| last.elapsed() < DISK_WRITE_INTERVAL)
        {
            return;
        }
        let disk = DiskStore {
            version: STORE_VERSION,
            tool: state
                .tool
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
            think: state
                .think
                .iter()
                .map(|(key, value)| (key.clone(), *value))
                .collect(),
            text: state
                .text
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        };
        let Ok(bytes) = serde_json::to_vec(&disk) else {
            return;
        };
        if crate::fsutil::write_atomic(path, &bytes).is_ok() {
            state.dirty = false;
            state.last_write = Some(Instant::now());
        }
    }

    /// Writes pending changes now. Tests and shutdown use this; requests rely
    /// on the throttled write.
    pub fn flush(&self) {
        let mut state = self.lock();
        self.persist(&mut state, true);
    }

    pub fn tool_signature(&self, tool_use_id: &str) -> Option<String> {
        if tool_use_id.is_empty() {
            return None;
        }
        self.lock().tool.get(tool_use_id)
    }

    pub fn cache_tool_signature(&self, tool_use_id: &str, signature: &str) {
        if tool_use_id.is_empty() || signature.is_empty() {
            return;
        }
        let mut state = self.lock();
        if state.tool.get(tool_use_id).as_deref() == Some(signature) {
            return;
        }
        state
            .tool
            .set(tool_use_id.to_string(), signature.to_string());
        state.dirty = true;
        self.persist(&mut state, false);
    }

    pub fn signature_family(&self, signature: &str) -> Option<SignatureFamily> {
        if signature.is_empty() {
            return None;
        }
        self.lock().think.get(signature)
    }

    pub fn cache_signature_family(&self, signature: &str, family: SignatureFamily) {
        if signature.len() < MIN_SIGNATURE_LENGTH {
            return;
        }
        let mut state = self.lock();
        if state.think.get(signature) == Some(family) {
            return;
        }
        state.think.set(signature.to_string(), family);
        state.dirty = true;
        self.persist(&mut state, false);
    }

    /// A signature that arrived on a reply's last text part, keyed to the
    /// conversation history that produced it.
    pub fn restore_trailing_text_signature(
        &self,
        model: &str,
        system: Option<&Value>,
        history_hash: &str,
        text: &str,
    ) -> Option<String> {
        if model.is_empty() || text.is_empty() {
            return None;
        }
        let key = text_signature_key(model, system, history_hash, text);
        self.lock().text.get(&key)
    }

    pub fn cache_trailing_text_signature(
        &self,
        model: &str,
        system: Option<&Value>,
        history_hash: &str,
        text: &str,
        signature: &str,
    ) {
        if model.is_empty() || text.is_empty() || signature.len() < MIN_SIGNATURE_LENGTH {
            return;
        }
        let key = text_signature_key(model, system, history_hash, text);
        let mut state = self.lock();
        if state.text.get(&key).as_deref() == Some(signature) {
            return;
        }
        state.text.set(key, signature.to_string());
        state.dirty = true;
        self.persist(&mut state, false);
    }
}

/// The values a reply's trailing text signature and its replay are keyed by.
#[derive(Clone)]
pub struct ReplySignatureContext {
    pub store: Arc<SignatureStore>,
    pub model: String,
    pub system: Option<Value>,
    pub history_hash: String,
}

impl ReplySignatureContext {
    pub fn from_messages(
        store: Arc<SignatureStore>,
        model: impl Into<String>,
        system: Option<Value>,
        messages: &[Message],
    ) -> Self {
        Self {
            store,
            model: model.into(),
            system,
            history_hash: history_hash(messages),
        }
    }
}

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn stable_serialize(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(stable_serialize).collect();
            format!("[{}]", inner.join(","))
        }
        Value::Object(map) => {
            let fields: Vec<String> = map
                .iter()
                .filter(|(key, _)| key.as_str() != "cache_control")
                .map(|(key, item)| {
                    let key = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string());
                    format!("{key}:{}", stable_serialize(item))
                })
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_string()),
    }
}

/// Clients replay the same turn as a text block array with cache markers or
/// as a plain string. Both shapes hash the same.
fn normalized_message(message: &Message) -> Value {
    let mut value = serde_json::to_value(message).unwrap_or(Value::Null);
    if let Some(object) = value.as_object_mut()
        && let Some(Value::String(text)) = object.get("content")
    {
        let text = text.clone();
        object.insert(
            "content".to_string(),
            Value::Array(vec![serde_json::json!({"type": "text", "text": text})]),
        );
    }
    value
}

/// Extends the running history hash with one message, so restoring every
/// turn of a long conversation costs one pass over it.
pub fn extend_history_hash(previous: &str, message: &Message) -> String {
    sha256_hex(&format!(
        "{previous}\n{}",
        stable_serialize(&normalized_message(message))
    ))
}

pub fn history_hash(messages: &[Message]) -> String {
    messages.iter().fold(String::new(), |hash, message| {
        extend_history_hash(&hash, message)
    })
}

fn text_signature_key(
    model: &str,
    system: Option<&Value>,
    history_hash: &str,
    text: &str,
) -> String {
    let key = serde_json::json!([model, system, history_hash, text]);
    sha256_hex(&stable_serialize(&key))
}

/// The text a reply carries for signature-key purposes: its text blocks,
/// without thinking.
pub fn reply_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect(),
        _ => String::new(),
    }
}

/// Puts a restored trailing signature on the turn's last text block.
pub fn with_text_signature(content: &Value, signature: &str) -> Value {
    match content {
        Value::String(text) => {
            serde_json::json!([{"type": "text", "text": text, "thoughtSignature": signature}])
        }
        Value::Array(blocks) => {
            let mut blocks = blocks.clone();
            if let Some(block) = blocks
                .iter_mut()
                .rev()
                .find(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            {
                block["thoughtSignature"] = Value::String(signature.to_string());
            }
            Value::Array(blocks)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn message(role: &str, content: Value) -> Message {
        Message::new(role, content)
    }

    #[test]
    fn tool_signatures_are_remembered_and_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("signatures.json");
        let signature = "s".repeat(60);
        {
            let store = SignatureStore::open(path.clone());
            store.cache_tool_signature("toolu_1", &signature);
            store.cache_signature_family(&signature, SignatureFamily::Gemini);
            store.flush();
        }
        let reopened = SignatureStore::open(path);
        assert_eq!(
            reopened.tool_signature("toolu_1").as_deref(),
            Some(signature.as_str())
        );
        assert_eq!(
            reopened.signature_family(&signature),
            Some(SignatureFamily::Gemini)
        );
    }

    #[test]
    fn trailing_text_signatures_match_the_same_turn_in_both_shapes() {
        let store = SignatureStore::in_memory();
        let system = json!("System prompt.");
        let signature = "x".repeat(60);
        let history = history_hash(&[message("user", json!("Hi"))]);
        store.cache_trailing_text_signature(
            "gemini-4-argon-high",
            Some(&system),
            &history,
            "Hello!",
            &signature,
        );
        assert_eq!(
            store.restore_trailing_text_signature(
                "gemini-4-argon-high",
                Some(&system),
                &history,
                "Hello!"
            ),
            Some(signature.clone())
        );
        assert_eq!(
            store.restore_trailing_text_signature(
                "gemini-4-argon-high",
                Some(&system),
                &history,
                "Other reply"
            ),
            None
        );
        // A plain string turn and the block form with cache markers hash alike.
        let plain = message("user", json!("Hi"));
        let marked = message(
            "user",
            json!([{"type": "text", "text": "Hi", "cache_control": {"type": "ephemeral"}}]),
        );
        assert_eq!(history_hash(&[plain]), history_hash(&[marked]));
        let restored = with_text_signature(&json!("Hello!"), &signature);
        assert_eq!(restored[0]["thoughtSignature"], json!(signature));
        assert_eq!(
            reply_text(&json!([
                {"type": "thinking", "thinking": "hmm"},
                {"type": "text", "text": "Hello!"}
            ])),
            "Hello!"
        );
    }

    #[test]
    fn the_lru_cap_drops_the_oldest_entry() {
        let store = SignatureStore::in_memory();
        let mut state = store.lock();
        state.tool = Lru::new(2);
        for key in ["a", "b", "c"] {
            state.tool.set(key.to_string(), key.to_string());
        }
        assert_eq!(state.tool.get("a"), None);
        assert_eq!(state.tool.get("b").as_deref(), Some("b"));
        assert_eq!(state.tool.get("c").as_deref(), Some("c"));
    }
}
