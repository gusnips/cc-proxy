//! Sending Claude Code through the proxy, and back.
//!
//! Routing has two halves that have to agree. `route` in config.json tells the
//! proxy where Claude's own model names go, and the proxy reads it on every
//! request, so a switch needs no restart. The `env` block in Claude Code's
//! settings (see `claude_settings`) is what makes a Claude Code window talk to
//! the proxy at all.
//!
//! Routing starts only when the user runs `cc-proxy start` or `cc-proxy use`.
//! It ends when they run `cc-proxy stop` or `cc-proxy use direct`, or when the
//! proxy turns out to be gone ([`heal`]). Nothing else turns it back on.

use std::time::Duration;

use anyhow::Result;

use crate::registry::Registry;
use crate::ui::{self, Mood};
use crate::{claude_settings, config, config_keys, daemon, pool, tiers};

/// The built-in providers `start` and `use` can send Claude Code to.
pub const PROVIDERS: [&str; 13] = [
    "codex",
    crate::providers::custom::OPENAI_API,
    "kimi",
    "cursor",
    "grok",
    "copilot",
    "glm",
    "claude",
    "anthropic",
    "gemini",
    "antigravity",
    "opencode",
    "opencode-zen",
];

/// Every provider `start` and `use` can send Claude Code to: the built-ins in
/// their canonical order, followed by any user-configured custom providers.
pub fn routable_providers(registry: &Registry) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = PROVIDERS
        .into_iter()
        .filter(|name| registry.provider(name).is_some())
        .collect();
    for name in registry.list_provider_names() {
        if name != DIRECT && !out.contains(&name.as_str()) {
            out.push(crate::provider::intern_provider_name(&name));
        }
    }
    out
}

/// What `cc-proxy use` takes to mean "no routing".
pub const DIRECT: &str = "direct";

/// Fails before anything starts when Claude Code's settings can't be edited,
/// so a refused `start` doesn't leave a proxy running that nothing points at.
pub fn preflight() -> Result<()> {
    claude_settings::inspect().map(drop).map_err(|error| {
        anyhow::anyhow!("{error:#}. cc-proxy changed nothing. Fix the file, then run it again.")
    })
}

/// What happens to the rest of the pool when a provider takes the lead.
pub enum Chain {
    /// The provider's rows move to the top and the rest keep their order and
    /// what is turned on, so the old first provider follows it.
    Keep,
    /// Exactly these providers, in this order. The rest of the pool turns off.
    /// An empty list leaves only the provider itself.
    Set(Vec<String>),
}

/// The providers that follow `provider` once it takes the lead: the old
/// first provider, then the others in their order.
pub fn promoted(route: &config::Route, provider: &str) -> Vec<String> {
    let mut fallback: Vec<String> = Vec::new();
    for name in route.provider.iter().chain(&route.fallback) {
        if name != provider && !fallback.contains(name) {
            fallback.push(name.clone());
        }
    }
    fallback
}

/// Send Claude Code through the proxy at `base_url`, to `provider`.
pub fn activate(provider: &str, base_url: &str, chain: Chain) -> Result<()> {
    // Worked out first, so a provider with no sign-in changes nothing.
    let rows = match chain {
        Chain::Keep => pool::promoted_rows(provider, false)?,
        Chain::Set(chain) if chain.is_empty() => pool::promoted_rows(provider, true)?,
        Chain::Set(mut chain) => {
            chain.retain(|name| name != provider);
            chain.insert(0, provider.to_string());
            pool::selected_rows(&chain)?
        }
    };
    // The settings file is the step that can refuse (a file we can't read as
    // JSON), so it goes before the pool is saved and nothing else changes when it does.
    claude_settings::claim(base_url)?;
    pool::save_and_turn_on(&rows)?;
    refresh_model_labels();
    Ok(())
}

/// Send Claude Code back through the proxy at `base_url`, with the pool as it
/// is. For routing that was turned off with the proxy still running.
pub fn resume(base_url: &str) -> Result<()> {
    // The settings file can refuse, so it goes first, as in `activate`.
    claude_settings::claim(base_url)?;
    config_keys::write_value("route.on", serde_json::Value::Bool(true))?;
    refresh_model_labels();
    Ok(())
}

/// Start with the saved pool, without choosing or promoting a provider.
/// Returns false when there is no saved provider account to use.
pub fn resume_saved(base_url: &str) -> Result<bool> {
    let route = config::route();
    if (route.provider.is_none() && route.fallback.is_empty())
        || pool::active(&route, &Registry::new()).is_empty()
    {
        deactivate()?;
        return Ok(false);
    }
    resume(base_url)?;
    Ok(true)
}

/// The provider that answers new chats now: the first enabled row that is not
/// waiting on a limit (when auto-rotate is on), else the first enabled row.
pub fn active_target(route: &config::Route) -> Option<&str> {
    if !route.on {
        return None;
    }
    if config::auth_auto_rotate()
        && let Some(pool) = &route.pool
    {
        let cooldowns = crate::rotation::Cooldowns::new();
        let now = crate::rotation::now_ms();
        if let Some(row) = pool.iter().find(|row| {
            row.enabled
                && cooldowns
                    .waits(
                        &row.provider,
                        row.account_id.as_deref().unwrap_or("default"),
                    )
                    .is_ok_and(|waits| {
                        !waits
                            .iter()
                            .any(|wait| wait.model.is_none() && wait.until_ms > now)
                    })
        }) {
            return Some(row.provider.as_str());
        }
    }
    route.target()
}

/// Update names only while both the route and the settings ownership are active.
/// Observed IDs keep an existing Claude session's native model capabilities intact.
pub fn sync_model_labels(
    registry: &Registry,
    route: &config::Route,
    observed: Option<&str>,
) -> Result<bool> {
    let Some(target) = active_target(route) else {
        return Ok(false);
    };
    sync_model_labels_for(registry, route, target, observed)
}

/// Like [`sync_model_labels`], for the provider that actually served a request.
pub fn sync_model_labels_for(
    registry: &Registry,
    route: &config::Route,
    target: &str,
    observed: Option<&str>,
) -> Result<bool> {
    if !route.on {
        return Ok(false);
    }
    let base = picker_models(registry, target);
    let base_refs: Vec<&str> = base.iter().map(String::as_str).collect();
    claude_settings::sync_model_labels(&base_refs, observed, |model| {
        tiers::model_label_for(registry, route, target, model)
    })
}

/// The most catalog models Claude Code's `/model` picker gets. OpenCode's
/// catalogs fit. OpenRouter lists thousands, which would bury the picker and
/// cost seconds per request to label, so a catalog that big gets only the
/// four Claude names.
const PICKER_CATALOG_LIMIT: usize = 100;

/// What Claude Code's picker lists for `target`: the four Claude names, then
/// the whole catalog of a provider whose models those names don't cover,
/// when it is small enough to read.
fn picker_models(registry: &Registry, target: &str) -> Vec<String> {
    let mut models: Vec<String> = tiers::TIERS
        .iter()
        .map(|tier| (*tier).to_string())
        .collect();
    let whole_catalog = matches!(
        target,
        "codex" | "antigravity" | "gemini" | crate::providers::custom::OPENAI_API
    ) || registry
        .provider(target)
        .is_some_and(|handler| handler.aggregator());
    let catalog = registry.catalog_for(target);
    if whole_catalog && catalog.len() <= PICKER_CATALOG_LIMIT {
        for model in catalog {
            if !models.contains(&model) {
                models.push(model);
            }
        }
    }
    models
}

/// Commands refresh labels after saving their changes. A display failure must
/// not undo a valid routing or model change.
pub fn refresh_model_labels() -> bool {
    match sync_model_labels(&Registry::new(), &config::route(), None) {
        Ok(changed) => changed,
        Err(error) => {
            ui::eprint_note(
                Mood::Unsure,
                &[format!(
                    "Routing still works, but Claude Code's model labels couldn't be updated: {error:#}"
                )],
            );
            false
        }
    }
}

/// Restore Claude Code's original settings and login, without selecting a
/// saved provider account. Reports a settings file it couldn't change, after
/// the proxy has stopped serving Claude's names either way.
pub fn deactivate() -> Result<()> {
    let config = if config::route().on {
        config_keys::write_value("route.on", serde_json::Value::Bool(false)).map(drop)
    } else {
        Ok(())
    };
    let settings = claude_settings::release().map(drop);
    settings.and(config)
}

/// Point Claude Code at the proxy's new address after a restart moved it.
/// Does nothing while routing is off. Returns whether it wrote the settings.
pub fn refresh(base_url: &str) -> Result<bool> {
    if config::route().target().is_none() {
        return Ok(false);
    }
    let connection_changed = claude_settings::claim(base_url)?;
    Ok(refresh_model_labels() || connection_changed)
}

/// Routing that outlived its proxy (a crash, a reboot, a kill) leaves every
/// Claude Code window pointed at nothing. Restore its original settings.
pub fn heal() {
    let Ok(found) = claude_settings::inspect() else {
        return;
    };
    let Some(url) = found.routed_to else {
        return;
    };
    if proxy_answers(&url) {
        return;
    }
    match deactivate() {
        Ok(()) => ui::eprint_note(
            Mood::Asleep,
            &[
                "cc-proxy wasn't running, so Claude Code uses its original settings and login again."
                    .into(),
                "Run `cc-proxy start` to route it again.".into(),
            ],
        ),
        Err(error) => ui::eprint_note(Mood::Unsure, &[error.to_string()]),
    }
}

/// Whether something serves `url`. Asks a few times: a `restart` in another
/// terminal is down for a moment, and that is not a reason to switch routing off.
fn proxy_answers(url: &str) -> bool {
    let claimed_port = url::Url::parse(url)
        .ok()
        .and_then(|url| url.port_or_known_default());
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(500));
        }
        let managed = !matches!(daemon::describe(), daemon::DaemonStatus::Stopped);
        if managed || claimed_port.is_some_and(daemon::probe_port_health) {
            return true;
        }
    }
    false
}

/// The lines `cc-proxy status` shows about routing.
pub fn status_lines() -> Vec<String> {
    let route = config::route();
    let found = match claude_settings::inspect() {
        Ok(found) => found,
        Err(error) => return vec![error.to_string()],
    };
    let mut lines = Vec::new();
    match (route.target(), found.routed_to) {
        (Some(provider), Some(_)) => lines.push(format!(
            "Claude Code goes to {} through the proxy. `cc-proxy use direct` restores its original settings and login.",
            ui::provider_name(provider)
        )),
        (Some(provider), None) => lines.push(format!(
            "Routing is on for {}, but Claude Code's settings don't point at the proxy. \
             `cc-proxy use {provider}` fixes that.",
            ui::provider_name(provider)
        )),
        (None, Some(url)) => lines.push(format!(
            "Claude Code's settings point at {url}, but routing is off. `cc-proxy use direct` \
             restores its original settings and login."
        )),
        (None, None) => lines.push(
            "Claude Code uses its original settings and login, without the proxy. \
             `cc-proxy use` lets you choose a provider."
                .into(),
        ),
    }
    lines.extend(found.warnings);
    if let Some(provider) = route.target()
        && !route.fallback.is_empty()
    {
        lines.push(format!(
            "Requests try {}, then {}. `cc-proxy pool` shows every account in order.",
            ui::provider_name(provider),
            route
                .fallback
                .iter()
                .map(|name| ui::provider_name(name))
                .collect::<Vec<_>>()
                .join(", then ")
        ));
    }
    lines
}

/// Set the providers that follow the first one, in this order, and turn every
/// other provider off. An empty list leaves only the first provider.
pub fn set_fallback(providers: &[String]) -> Result<()> {
    let names = clean_chain(providers)?;
    let route = config::route();
    let Some(first) = route.provider.as_deref() else {
        anyhow::bail!("No provider is turned on in the pool. Run `cc-proxy use <provider>` first.");
    };
    let mut order = vec![first.to_string()];
    order.extend(names.into_iter().filter(|name| name != first));
    pool::select_providers(&order)
}

/// A fallback list that is safe to save: known providers only, lowercase, no repeats.
pub fn clean_chain(providers: &[String]) -> Result<Vec<String>> {
    let routable = routable_providers(&Registry::new());
    let mut names: Vec<String> = Vec::new();
    for raw in providers {
        let name = raw.trim().to_ascii_lowercase();
        if name.is_empty() {
            continue;
        }
        if !routable.contains(&name.as_str()) {
            anyhow::bail!(
                "cc-proxy can't fall back to `{name}`. Use one of: {}.",
                routable.join(", ")
            );
        }
        if !names.contains(&name) {
            names.push(name);
        }
    }
    Ok(names)
}

/// A note for when the running proxy is not the version of this binary,
/// which happens after an upgrade until the proxy restarts.
pub fn version_note(port: u16) -> Option<String> {
    let ours = env!("CARGO_PKG_VERSION");
    match daemon::running_version(port) {
        Some(running) if running == ours => None,
        Some(running) => Some(format!(
            "The running proxy is {running}, and this is {ours}. `cc-proxy restart` updates it."
        )),
        // Answers, but doesn't say its version: it predates 0.2.0, so it also
        // ignores the provider picked here.
        None if daemon::probe_port_health(port) => Some(format!(
            "The running proxy is older than {ours} and ignores the provider you pick. \
             `cc-proxy restart` updates it."
        )),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::config::{CustomFormat, CustomProviderConfig};
    use crate::provider::Provider;
    use crate::providers::custom::CustomProvider;

    fn reseller(name: &str, models: usize) -> Arc<dyn Provider> {
        Arc::new(CustomProvider::from_config(
            name,
            CustomProviderConfig {
                base_url: "http://127.0.0.1:9/v1".into(),
                format: CustomFormat::OpenAi,
                api_key: None,
                api_key_env: None,
                models: (0..models).map(|i| format!("vendor/model-{i}")).collect(),
            },
        ))
    }

    #[test]
    fn a_new_primary_takes_the_lead_and_the_pool_keeps_its_order() {
        let route = config::Route {
            on: true,
            provider: Some("codex".into()),
            fallback: vec!["kimi".into(), "glm".into()],
            ..Default::default()
        };
        // The old primary becomes the first fallback.
        assert_eq!(promoted(&route, "glm"), ["codex", "kimi"]);
        // Choosing the primary again changes nothing.
        assert_eq!(promoted(&route, "codex"), ["kimi", "glm"]);
        // A provider outside the pool joins at the front and keeps the whole pool.
        assert_eq!(promoted(&route, "grok"), ["codex", "kimi", "glm"]);
        // A first choice has no old primary.
        assert!(promoted(&config::Route::default(), "codex").is_empty());
    }

    #[test]
    fn claude_is_a_provider_and_direct_is_never_routable() {
        let registry = Registry::from_providers([
            reseller("claude", 1),
            reseller("direct", 1),
            reseller("codex", 1),
            reseller("reseller", 1),
        ]);
        assert_eq!(
            routable_providers(&registry),
            ["codex", "claude", "reseller"]
        );
    }

    #[test]
    fn gemini_picker_offers_the_preview_without_making_it_a_default() {
        let registry =
            Registry::from_providers([
                Arc::new(crate::providers::gemini::GeminiProvider::new()) as Arc<dyn Provider>
            ]);
        assert_eq!(
            picker_models(&registry, "gemini"),
            [
                "fable",
                "opus",
                "sonnet",
                "haiku",
                "gemini-3.1-pro-preview",
                "gemini-3.8-flash",
                "gemini-4-argon",
            ]
        );
    }

    #[test]
    fn a_catalog_too_big_to_read_leaves_the_picker_to_the_claude_names() {
        let registry = Registry::from_providers([reseller("thousands", 150), reseller("few", 3)]);
        assert_eq!(picker_models(&registry, "thousands"), tiers::TIERS);
        let few = picker_models(&registry, "few");
        assert_eq!(few.len(), tiers::TIERS.len() + 3);
        assert!(few.contains(&"few/vendor/model-2".to_string()), "{few:?}");
    }
}
