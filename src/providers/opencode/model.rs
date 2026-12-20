use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MODEL_PREFIX: &str = "opencode-go/";
pub const ZEN_MODEL_PREFIX: &str = "opencode-zen/";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointKind {
    ChatCompletions,
    Messages,
    Responses,
    Google,
}

/// One chat model the live catalog offers, with the wire protocol its
/// `recommended_api` metadata names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    pub endpoint: EndpointKind,
}

/// The model ID resolved to the wire protocol used for the upstream request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModel {
    pub id: String,
    pub endpoint: EndpointKind,
}

fn entries_path(provider: &str) -> PathBuf {
    super::super::model_catalog::cache_file(provider).with_file_name("endpoints.json")
}

fn load_entries(provider: &str) -> BTreeMap<String, EndpointKind> {
    let Ok(bytes) = std::fs::read(entries_path(provider)) else {
        return BTreeMap::new();
    };
    let Ok(entries) = serde_json::from_slice::<Vec<CatalogEntry>>(&bytes) else {
        return BTreeMap::new();
    };
    entries
        .into_iter()
        .map(|entry| (entry.id, entry.endpoint))
        .collect()
}

fn save_entries(provider: &str, entries: &[CatalogEntry]) -> Result<()> {
    crate::fsutil::write_atomic(&entries_path(provider), &serde_json::to_vec(entries)?)?;
    Ok(())
}

pub fn resolve(raw: &str) -> Option<ResolvedModel> {
    let prefixed = raw.strip_prefix(MODEL_PREFIX);
    let id = prefixed.unwrap_or(raw);
    if id.is_empty() {
        return None;
    }
    let saved = super::super::model_catalog::load("opencode");
    resolve_with(raw, &load_entries("opencode"), saved.as_deref())
}

fn resolve_with(
    raw: &str,
    catalog: &BTreeMap<String, EndpointKind>,
    saved: Option<&[String]>,
) -> Option<ResolvedModel> {
    let prefixed = raw.strip_prefix(MODEL_PREFIX);
    let id = prefixed.unwrap_or(raw);
    if id.is_empty() {
        return None;
    }
    if let Some(endpoint) = catalog.get(id) {
        return Some(ResolvedModel {
            id: id.to_string(),
            endpoint: *endpoint,
        });
    }
    if prefixed.is_some() || saved.is_some_and(|saved| saved.iter().any(|m| m == id)) {
        return Some(ResolvedModel {
            id: id.to_string(),
            endpoint: infer_endpoint(id),
        });
    }
    None
}

/// Wire-protocol fallback for model IDs the live catalog has not saved yet.
/// The catalog's `recommended_api` metadata is authoritative; this mirrors the
/// endpoint families it advertises so a new ID still routes sensibly before a
/// refresh.
pub fn infer_endpoint(id: &str) -> EndpointKind {
    if id.starts_with("gemini-") {
        EndpointKind::Google
    } else if id.starts_with("minimax-") || id.starts_with("qwen") || id.starts_with("claude-") {
        EndpointKind::Messages
    } else if id.starts_with("grok-")
        || id.starts_with("gpt-")
        || id.starts_with("muse-spark-")
        || id.starts_with("muse-ember-")
        || id.starts_with("subq-")
    {
        EndpointKind::Responses
    } else {
        EndpointKind::ChatCompletions
    }
}

pub fn is_zen_free_model(id: &str) -> bool {
    id == "big-pickle" || id.ends_with("-free")
}

pub fn resolve_zen(raw: &str) -> Option<ResolvedModel> {
    let id = raw.strip_prefix(ZEN_MODEL_PREFIX)?;
    if id.is_empty() {
        return None;
    }
    let catalog = load_entries("opencode-zen");
    Some(ResolvedModel {
        id: id.to_string(),
        endpoint: catalog
            .get(id)
            .copied()
            .unwrap_or_else(|| infer_endpoint(id)),
    })
}

pub fn advertised_zen_models() -> Vec<String> {
    super::super::model_catalog::load("opencode-zen")
        .unwrap_or_default()
        .into_iter()
        .map(|id| format!("{ZEN_MODEL_PREFIX}{id}"))
        .collect()
}

pub fn advertised_models() -> Vec<String> {
    // The registry keeps conflicting bare IDs with their native provider.
    super::super::model_catalog::load("opencode")
        .unwrap_or_default()
        .into_iter()
        .flat_map(|id| [format!("{MODEL_PREFIX}{id}"), id])
        .collect()
}

/// Maps one catalog model object to an entry. Only chat models are kept:
/// embeddings, images, speech, video and decision models are not selectable
/// through the messages API this proxy serves.
fn parse_entry(model: &Value) -> Option<CatalogEntry> {
    let id = model["id"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())?;
    let kind = model["type"].as_str();
    if kind.is_some_and(|kind| kind != "chat") {
        return None;
    }
    let recommended = model["recommended_api"].as_str();
    let api_keys = model["api"]
        .as_object()
        .map(|api| api.keys().map(String::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    let endpoint = match recommended {
        Some("chat-completions") => Some(EndpointKind::ChatCompletions),
        Some("responses") => Some(EndpointKind::Responses),
        Some("messages") => Some(EndpointKind::Messages),
        Some("generate-content") | Some("interactions") => Some(EndpointKind::Google),
        Some(_) => None,
        None => {
            if api_keys.contains(&"chat-completions") {
                Some(EndpointKind::ChatCompletions)
            } else if api_keys.contains(&"responses") {
                Some(EndpointKind::Responses)
            } else if api_keys.contains(&"messages") {
                Some(EndpointKind::Messages)
            } else if api_keys
                .iter()
                .any(|key| matches!(*key, "generate-content" | "interactions"))
            {
                Some(EndpointKind::Google)
            } else {
                None
            }
        }
    };
    let endpoint = match endpoint {
        Some(endpoint) => endpoint,
        // A minimal catalog (tests, older upstream responses) lists only IDs.
        None if kind.is_none() && recommended.is_none() => infer_endpoint(id),
        None => return None,
    };
    Some(CatalogEntry {
        id: id.to_string(),
        endpoint,
    })
}

fn parse_catalog(body: &Value) -> Vec<CatalogEntry> {
    let mut entries: Vec<CatalogEntry> = body["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(parse_entry)
        .collect();
    entries.sort_by(|a, b| a.id.cmp(&b.id));
    entries.dedup_by(|a, b| a.id == b.id);
    entries
}

fn fetch_catalog(
    zen: bool,
    base_url: &str,
    api_key: Option<&str>,
) -> Result<(Vec<String>, Vec<CatalogEntry>)> {
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()?;
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut request = client.get(&url).header("Accept", "application/json");
    if zen {
        request = request.header("User-Agent", super::identity::user_agent_blocking());
    }
    if let Some(key) = api_key.filter(|key| !key.trim().is_empty()) {
        request = request
            .header("Authorization", format!("Bearer {key}"))
            .header("x-api-key", key);
    }
    let body: Value = request
        .send()
        .context(
            "Could not reach OpenCode for its model list. Check your connection and try again.",
        )?
        .error_for_status()
        .context("OpenCode refused the model list request. Check its key or sign-in.")?
        .json()
        .context("OpenCode's model list was not JSON.")?;
    let entries = parse_catalog(&body);
    let ids: Vec<String> = entries.iter().map(|entry| entry.id.clone()).collect();
    if ids.is_empty() {
        bail!("OpenCode returned no chat models. The saved list has not changed.");
    }
    Ok((ids, entries))
}

pub fn refresh_models(zen: bool) -> Result<Vec<String>> {
    let (provider, base_url, api_key) = if zen {
        (
            "opencode-zen",
            crate::config::opencode_zen_base_url(),
            crate::config::opencode_zen_api_key(),
        )
    } else {
        (
            "opencode",
            crate::config::opencode_base_url(),
            crate::accounts::saved_api_key("opencode", None)
                .or_else(crate::config::opencode_api_key),
        )
    };
    let (ids, entries) = fetch_catalog(zen, &base_url, api_key.as_deref())?;
    super::super::model_catalog::save(provider, &ids)?;
    save_entries(provider, &entries)?;
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn infer_endpoint_follows_the_catalog_families() {
        for (id, endpoint) in [
            ("gemini-4-argon", EndpointKind::Google),
            ("minimax-next", EndpointKind::Messages),
            ("qwen-next-plus", EndpointKind::Messages),
            ("claude-opus-5-5", EndpointKind::Messages),
            ("grok-next", EndpointKind::Responses),
            ("grok-4.5", EndpointKind::Responses),
            ("gpt-next-luna", EndpointKind::Responses),
            ("muse-spark-next", EndpointKind::Responses),
            ("muse-ember-next", EndpointKind::Responses),
            ("subq-next", EndpointKind::Responses),
            ("mimo-next-pro", EndpointKind::ChatCompletions),
            ("deepseek-next-flash", EndpointKind::ChatCompletions),
            ("big-pickle", EndpointKind::ChatCompletions),
        ] {
            assert_eq!(infer_endpoint(id), endpoint, "{id}");
        }
    }

    #[test]
    fn parses_live_catalog_metadata_and_skips_non_chat_models() {
        let body = json!({"data": [
            {"id": "chat-model", "type": "chat", "recommended_api": "chat-completions"},
            {"id": "responses-model", "type": "chat", "recommended_api": "responses"},
            {"id": "messages-model", "type": "chat", "recommended_api": "messages"},
            {"id": "google-model", "type": "chat", "recommended_api": "interactions"},
            {"id": "api-only", "api": {"messages": {"base_url": "x"}}},
            {"id": "plain-free"},
            {"id": "embed", "type": "embedding", "recommended_api": "embeddings"},
            {"id": "decision", "type": "decision", "recommended_api": "systemone"},
            {"id": "  "},
            {"id": 7}
        ]});
        let entries = parse_catalog(&body);
        let endpoints: BTreeMap<&str, EndpointKind> = entries
            .iter()
            .map(|entry| (entry.id.as_str(), entry.endpoint))
            .collect();
        assert_eq!(
            endpoints,
            BTreeMap::from([
                ("api-only", EndpointKind::Messages),
                ("chat-model", EndpointKind::ChatCompletions),
                ("google-model", EndpointKind::Google),
                ("messages-model", EndpointKind::Messages),
                ("plain-free", EndpointKind::ChatCompletions),
                ("responses-model", EndpointKind::Responses),
            ])
        );
    }

    #[test]
    fn resolution_uses_catalog_metadata_then_inferred_families() {
        let catalog = BTreeMap::from([("responses-model".to_string(), EndpointKind::Responses)]);
        let saved = vec!["responses-model".to_string(), "saved-chat".to_string()];
        assert_eq!(
            resolve_with("responses-model", &catalog, Some(&saved))
                .unwrap()
                .endpoint,
            EndpointKind::Responses
        );
        assert_eq!(
            resolve_with("saved-chat", &catalog, Some(&saved))
                .unwrap()
                .endpoint,
            EndpointKind::ChatCompletions
        );
        assert!(resolve_with("unknown", &catalog, Some(&saved)).is_none());
        assert_eq!(
            resolve_with("opencode-go/unknown", &catalog, Some(&saved))
                .unwrap()
                .endpoint,
            EndpointKind::ChatCompletions
        );
        assert!(resolve_with("opencode-go/", &catalog, Some(&saved)).is_none());
    }

    #[test]
    fn free_models_are_big_pickle_and_free_suffixed() {
        assert!(is_zen_free_model("big-pickle"));
        assert!(is_zen_free_model("deepseek-v4.1-flash-free"));
        assert!(!is_zen_free_model("glm-5.3"));
    }
}
