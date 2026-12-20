//! thClaws Gateway overlay — distinct from the EE-policy gateway in
//! `crate::providers::gateway`.
//!
//! When the user has the "Use thClaws Gateway" toggle enabled for the
//! active provider AND has pasted an access key, the provider's HTTP
//! client points at the gateway instead of the upstream. The gateway
//! preserves each provider's native wire shape (per-prefix passthrough),
//! so the only knobs that change at the provider layer are:
//!
//! 1. Base URL → `<gateway>/<provider-segment>/<original-path>`
//! 2. Auth header value → the gateway access key
//!
//! The header **scheme** stays unchanged: OpenAI/OpenRouter clients
//! still send `Authorization: Bearer …`, Anthropic still sends
//! `x-api-key`, Gemini still sends `x-goog-api-key`. The gateway
//! accepts all three (see `gateway::auth::require_bearer`).
//!
//! ## Base URL
//!
//! The gateway base URL is **fixed** at the canonical
//! [`GATEWAY_BASE_URL`] (`https://gateway.thclaws.cloud`). End users
//! can't change it from the Settings UI — there's nothing to
//! misconfigure. For development against a staging gateway, set the
//! `THCLAWS_GATEWAY_BASE_URL` env var; it overrides at lookup time.
//!
//! ## Access key
//!
//! Resolution order:
//! 1. `THCLAWS_GATEWAY_API_KEY` env var
//! 2. OS keychain bundle, account `gateway` (a dedicated `gw_v1_` key)
//! 3. The thClaws.cloud CLI token ([`crate::cloud::token`]) — the gateway
//!    accepts it directly, so a cloud-logged-in user needs no separate
//!    gateway key.
//! 4. None → overlay disabled (falls back to the provider's native upstream)

use crate::config::AppConfig;
use crate::providers::ProviderKind;

/// Fixed gateway base URL. Points at the consolidated thclaws.cloud
/// gateway via the dedicated subdomain `gateway.thclaws.cloud` (Traefik
/// IngressRoute `thclaws-cloud-gateway-host`, no /gateway strip-prefix —
/// the gateway is served at the host root), TLS by the *.thclaws.cloud
/// wildcard cert. Replaces the retired standalone `gateway.thclaws.ai`.
/// Override at lookup time with `THCLAWS_GATEWAY_BASE_URL` for staging /
/// local dev only.
pub const GATEWAY_BASE_URL: &str = "https://gateway.thclaws.cloud";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayOverlay {
    /// Final base URL: `<gateway>/<segment>` with no trailing slash.
    /// Provider impls append their own per-request path.
    pub base_url: String,
    /// The gateway access key. Each provider plugs this into its
    /// existing auth header (Authorization / x-api-key / x-goog-api-key).
    pub access_key: String,
}

/// The path segment under the gateway base URL for each provider.
/// Matches the routes wired in `crates/gateway/src/routes/mod.rs`.
pub fn provider_segment(kind: ProviderKind) -> Option<&'static str> {
    match kind {
        ProviderKind::OpenAI | ProviderKind::OpenAIResponses => Some("openai"),
        ProviderKind::Anthropic => Some("anthropic"),
        ProviderKind::Gemini => Some("google"),
        ProviderKind::OpenRouter => Some("openrouter"),
        // Cloud-routable OpenAI-compatible / hosted providers — the
        // gateway holds their keys and proxies them so hosted runners
        // carry none. Local providers (ollama@localhost, lmstudio) and
        // subprocess ones (anthropic-agent, chatgpt-codex) are not
        // here; neither are nvidia / opencode-go / ollama-cloud
        // (removed 2026-06-10 — no per-token upstream price to meter,
        // so the gateway dropped their routes; desktop users reach
        // them directly with their own keys).
        //
        // qwen-cloud / thaillm / groq left the same way on 2026-08-10:
        // the gateway sells the ten Featured providers and nothing else.
        // thaillm is free upstream but rate-limited far below what a
        // paid tier can promise, and the regional siblings duplicate
        // dashscope. All three stay fully usable with the user's own
        // key — this drops the proxy, not the provider. Groq keeps its
        // `/groq/audio` media route on the gateway; only the LLM
        // segment is gone.
        ProviderKind::DashScope => Some("dashscope"),
        ProviderKind::ZAi => Some("zai"),
        ProviderKind::DeepSeek => Some("deepseek"),
        ProviderKind::Sis => Some("sis"),
        // EE Pack on a DGX Station (dev-plan/73): the Suite's LiteLLM behind
        // the box's own gateway. Deliberately absent from
        // `segment_for_provider_name`: its prices live in the pack's
        // model_pricing (seeded per box from what LiteLLM serves), not in
        // the catalogue, so hiding "unpriced" catalogue rows would hide all.
        ProviderKind::LiteLlm => Some("litellm"),
        ProviderKind::Minimax => Some("minimax"),
        ProviderKind::XAi => Some("xai"),
        ProviderKind::Moonshot => Some("moonshot"),
        _ => None,
    }
}

/// Lowercase name used in `AppConfig::gateway_use_for`. Matches the
/// path segment so the per-provider toggle UI and the routing share
/// vocabulary.
pub fn provider_name_for_config(kind: ProviderKind) -> Option<&'static str> {
    provider_segment(kind)
}

/// True when this session routes through the thClaws gateway: at least
/// one provider is toggled into `gateway_use_for` AND the access key is
/// present (hosted cloud pods force both; desktop BYOK has neither).
/// The model picker uses this to show only Featured (gateway-routable)
/// providers in gateway mode, and the full catalogue for BYOK sessions.
pub fn is_active(config: &AppConfig) -> bool {
    !config.gateway_use_for.is_empty() && resolve_access_key().is_some()
}

/// True when a gateway access key is available (a gateway key OR the cloud CLI
/// token). The GUI enables the proxy checkbox only when this holds — no token,
/// no proxy.
pub fn has_access_key() -> bool {
    resolve_access_key().is_some()
}

/// Map a catalogue/picker provider NAME (not kind) to its gateway
/// segment. Only the catalogue's `gemini` diverges from its segment
/// (`google`); the other gateway-routable providers match 1:1.
pub fn segment_for_provider_name(name: &str) -> Option<&'static str> {
    match name {
        "openai" => Some("openai"),
        "anthropic" => Some("anthropic"),
        "gemini" | "google" => Some("google"),
        "openrouter" => Some("openrouter"),
        "dashscope" => Some("dashscope"),
        "zai" => Some("zai"),
        "deepseek" => Some("deepseek"),
        "sis" => Some("sis"),
        "minimax" => Some("minimax"),
        "xai" => Some("xai"),
        "moonshot" => Some("moonshot"),
        _ => None,
    }
}

/// True when model lists for `provider_name` should hide unpriced
/// catalogue rows: the gateway overlay is active for the provider
/// (toggle on + access key present), so every call is strictly
/// metered and a model without catalogue pricing is rejected with
/// 400 — offering it in the picker only advertises an error. With
/// the overlay off (desktop, own keys) nothing is hidden.
pub fn hides_unpriced_models(config: &AppConfig, provider_name: &str) -> bool {
    let Some(segment) = segment_for_provider_name(provider_name) else {
        return false;
    };
    config
        .gateway_use_for
        .iter()
        .any(|p| p.eq_ignore_ascii_case(segment))
        && resolve_access_key().is_some()
        && !(!gateway_forced() && native_key_present_by_segment(segment))
}

/// Segment-name flavour of [`native_key_present`] for picker-side
/// checks that carry a provider NAME instead of a kind.
fn native_key_present_by_segment(segment: &str) -> bool {
    let var = match segment {
        "openai" => "OPENAI_API_KEY",
        "anthropic" => "ANTHROPIC_API_KEY",
        "google" => "GEMINI_API_KEY",
        "openrouter" => "OPENROUTER_API_KEY",
        "dashscope" => "DASHSCOPE_API_KEY",
        "zai" => "ZAI_API_KEY",
        "deepseek" => "DEEPSEEK_API_KEY",
        "sis" => "SIS_API_KEY",
        "minimax" => "MINIMAX_API_KEY",
        "xai" => "XAI_API_KEY",
        "moonshot" => "MOONSHOT_API_KEY",
        _ => return false,
    };
    match std::env::var(var) {
        Ok(v) => {
            let t = v.trim().trim_matches('"').trim_matches('\'');
            !t.is_empty() && t != "gateway-placeholder"
        }
        Err(_) => false,
    }
}

/// Compute the overlay for this provider kind. Returns `None` when
/// the toggle is off for this provider OR the access key isn't
/// available. The base URL is fixed (see [`GATEWAY_BASE_URL`] and the
/// `THCLAWS_GATEWAY_BASE_URL` override).
pub fn for_kind(config: &AppConfig, kind: ProviderKind) -> Option<GatewayOverlay> {
    let name = provider_name_for_config(kind)?;
    if !config
        .gateway_use_for
        .iter()
        .any(|p| p.eq_ignore_ascii_case(name))
    {
        return None;
    }
    // BYOK wins over the proxy: a user who supplies their own provider
    // key pays that provider directly — the gateway must never meter
    // (and mark up) a key the user owns. This mirrors the media path
    // (`media/provider.rs::resolve_endpoint`, native-key-first).
    // Exception: shared-agent and multiuser pods, where metering is the
    // governance contract (dev-plan/41/42/45) and member BYOK would
    // bypass the owner's billing caps.
    if !gateway_forced() && native_key_present(kind) {
        return None;
    }
    let access_key = resolve_access_key()?;
    let segment = provider_segment(kind)?;
    let base_url = format!("{}/{}", resolve_base_url().trim_end_matches('/'), segment);
    Some(GatewayOverlay {
        base_url,
        access_key,
    })
}

/// Metering is non-negotiable in these environments — BYOK never
/// bypasses it (dev-plan/41/42/45). An org-locked desktop too: a key left
/// in the shared env/keychain by a regular thClaws install (e.g. its own
/// `SIS_API_KEY`) must not take the org's traffic off the gateway.
fn gateway_forced() -> bool {
    crate::workdir::is_multiuser()
        || crate::shared::is_active()
        || crate::shared::gateway_providers_locked()
}

/// A real BYOK key for `kind`: non-empty and not the hosted pods'
/// `gateway-placeholder` sentinel. Keychain keys are snapshotted into
/// the process env at startup, so one env read covers every source.
fn native_key_present(kind: ProviderKind) -> bool {
    let Some(var) = kind.api_key_env() else {
        return false;
    };
    match std::env::var(var) {
        Ok(v) => {
            let t = v.trim().trim_matches('"').trim_matches('\'');
            !t.is_empty() && t != "gateway-placeholder"
        }
        Err(_) => false,
    }
}

/// The gateway overlay for ROUTING the active model — `for_kind` plus a
/// per-model eligibility gate. The gateway only serves **featured** models
/// (a Featured-tier provider with a priced catalogue entry); a non-featured
/// model returns `None` so `build_provider` falls back to BYOK rather than
/// sending a request the gateway would reject with 400. Unlike `for_kind`
/// (which answers the model-agnostic "does this provider have a route?",
/// used by `preferred_default_model`), this is the call routing sites use.
///
/// The catalogue is only consulted AFTER `for_kind` confirms the proxy is on
/// for this provider + an access key exists, so BYOK sessions never pay the
/// lookup cost.
pub fn gateway_overlay_for_model(config: &AppConfig, kind: ProviderKind) -> Option<GatewayOverlay> {
    let overlay = for_kind(config, kind)?;
    // An EE Pack box prices its own LiteLLM models in its gateway; the
    // catalogue never lists them (dev-plan/73).
    if kind == ProviderKind::LiteLlm {
        return Some(overlay);
    }
    if !model_is_gateway_servable(&config.model) {
        return None;
    }
    Some(overlay)
}

/// True when `model` is gateway-servable: it has a priced catalogue entry
/// (both input + output per-mtok), which is what makes the gateway able to
/// meter it. Provider-level routability is already established by `for_kind`'s
/// caller, so this only checks pricing.
pub fn model_is_gateway_servable(model: &str) -> bool {
    crate::model_catalogue::EffectiveCatalogue::load().is_priced(model)
}

/// Resolve the gateway base URL. Honors `THCLAWS_GATEWAY_BASE_URL`
/// for dev/staging overrides; otherwise returns the canonical
/// [`GATEWAY_BASE_URL`]. `pub(crate)` so the media-generation tools
/// route through the exact same base as the LLM path.
pub(crate) fn resolve_base_url() -> String {
    base_url_for(
        crate::policy::thclaws_gateway_url(),
        std::env::var("THCLAWS_GATEWAY_BASE_URL").ok(),
    )
}

/// A thClaws-gateway policy's URL outranks the env override.
fn base_url_for(policy_url: Option<String>, env: Option<String>) -> String {
    policy_url
        .or_else(|| env.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
        .unwrap_or_else(|| GATEWAY_BASE_URL.to_string())
}

/// Look up the gateway access key. Env var wins (handy for CI /
/// scripted runs); otherwise keychain bundle; otherwise the cloud CLI
/// token. `pub(crate)` so media-generation tools detect gateway access
/// from the SAME three sources as the LLM path (an env-only check made
/// `TextToImage` blind to cloud-login / keychain gateway users).
pub(crate) fn resolve_access_key() -> Option<String> {
    // Under a thClaws-gateway policy the only credential is the user's
    // own sign-in to the policy's cloud (per-user, revocable, subject to
    // its domain/test-user rules). A `gateway` key left in the keychain —
    // e.g. one minted against thclaws.cloud — belongs to another gateway
    // and would only 401 there, or bill someone else.
    if crate::shared::policy_gateway_mode() {
        return crate::cloud::token();
    }
    // An AI Server box is sold as "data stays on the box": every gateway
    // consumer (WebSearch, HAL, media/TTS, slide-render, Bash subprocesses)
    // resolves its credential here, so a cloud login lying around must not
    // quietly turn into egress (dev-plan/71 egress test). Opt back in with
    // THCLAWS_ALLOW_CLOUD=1.
    if crate::aiserver::cached().is_some() && !cloud_allowed_on_aiserver() {
        return None;
    }
    raw_access_key()
}

fn raw_access_key() -> Option<String> {
    if let Ok(v) = std::env::var("THCLAWS_GATEWAY_API_KEY") {
        let trimmed = v.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    if let Some(k) = crate::secrets::get("gateway") {
        let trimmed = k.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    // Fall back to the thClaws.cloud CLI token. The gateway accepts it
    // directly (looked up in `cli_tokens`, billed to the same user), so a
    // cloud-logged-in user gets gateway access with no separate key.
    crate::cloud::token()
}

/// Whether an AI Server box may use the thClaws cloud (gateway models,
/// search, media, cloud rendering/ASR). Default: no.
///
/// - `THCLAWS_ALLOW_CLOUD=1` / `=0` in the environment wins (operator pin).
/// - Otherwise `allowCloud` in `~/.config/thclaws/aiserver.json`, the
///   box-level switch the AI Server hub writes. It is read on every check,
///   so flipping it takes effect on the next tool call with no restart.
pub(crate) fn cloud_allowed_on_aiserver() -> bool {
    cloud_mode().0
}

/// `(allowed, source)`, source one of `env`, `file`, `default`.
pub(crate) fn cloud_mode() -> (bool, &'static str) {
    mode_from(
        std::env::var("THCLAWS_ALLOW_CLOUD").ok(),
        crate::profile::config_dir()
            .and_then(|d| std::fs::read_to_string(d.join("aiserver.json")).ok()),
    )
}

fn mode_from(env: Option<String>, file: Option<String>) -> (bool, &'static str) {
    match env.as_deref().map(str::trim) {
        Some("1") => return (true, "env"),
        Some("0") => return (false, "env"),
        _ => {}
    }
    if let Some(v) = file
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|j| j.get("allowCloud").and_then(|b| b.as_bool()))
    {
        return (v, "file");
    }
    (false, "default")
}

/// A gateway credential exists, ignoring the AI Server gate. For status
/// display only — never returns the key.
pub(crate) fn has_cloud_credential() -> bool {
    raw_access_key().is_some()
}

/// The organisation RAG (dev-plan/72) as an engine-managed MCP server: the
/// gateway's `/rag/mcp`, authed with this runner's own gateway key so the
/// gateway names the caller and each user sees only their namespaces. The
/// api turns it on per runner with `THCLAWS_ORG_RAG=1`.
pub fn org_rag_mcp_config() -> Option<crate::mcp::McpServerConfig> {
    org_rag_mcp_config_for(
        std::env::var("THCLAWS_ORG_RAG").ok(),
        resolve_base_url(),
        resolve_access_key(),
    )
}

/// A tool of the `org-rag` server. Its calls carry who is asking
/// ([`org_rag_asker_headers`]); without [`org_rag_on_behalf_enabled`],
/// chat-app turns may not call it at all (dev-plan/77 stopgap).
pub fn is_org_rag_tool(name: &str) -> bool {
    name.strip_prefix("org-rag")
        .is_some_and(|rest| rest.starts_with(crate::mcp::MCP_NAME_SEPARATOR))
}

/// dev-plan/77: this stack's gateway checks `/rag` on-behalf-of claims
/// (`THCLAWS_ORG_RAG_ON_BEHALF=1`, set by the provisioner once it does). An
/// older gateway ignores the header and would run the call as the key's
/// owner, so without this chat-app turns stay refused and a shared worker
/// loads no `org-rag`.
pub fn org_rag_on_behalf_enabled() -> bool {
    std::env::var("THCLAWS_ORG_RAG_ON_BEHALF").is_ok_and(|v| v.trim() == "1")
}

/// dev-plan/77 B1: who an `org-rag` call is for, as headers the gateway
/// checks. A chat-app turn asks as the owner's bot (fewer rights than the
/// owner). A shared worker's turn names its member with the API's signed
/// claim; without one the sidecar and the gateway refuse it, never running
/// it as the owner. Anything else is the owner's own turn: no header.
pub fn org_rag_asker_headers() -> Vec<(String, String)> {
    if crate::tools::ask::is_line_driven_turn() {
        return vec![("x-thclaws-on-behalf-of".into(), "bot".into())];
    }
    if !crate::workdir::is_multiuser() {
        return Vec::new();
    }
    let Some(member) = crate::multi_tenant::member::current_member_id() else {
        return vec![("x-thclaws-on-behalf-of".into(), "unknown".into())];
    };
    let mut h = vec![("x-thclaws-on-behalf-of".into(), format!("u_{member}"))];
    if let Some((ts, sig)) = crate::multi_tenant::member::claim_for(&member) {
        h.push(("x-thclaws-user-ts".into(), ts.to_string()));
        h.push(("x-thclaws-user-sig".into(), sig));
    }
    h
}

fn org_rag_mcp_config_for(
    flag: Option<String>,
    base: String,
    key: Option<String>,
) -> Option<crate::mcp::McpServerConfig> {
    if flag.as_deref().map(str::trim) != Some("1") {
        return None;
    }
    let key = key
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())?;
    let mut headers = std::collections::HashMap::new();
    headers.insert("Authorization".to_string(), format!("Bearer {key}"));
    // A shared worker opens the connection and lists tools outside any
    // member's turn; the sidecar refuses a /rag call that names no asker. The
    // bot principal reads nothing a member wouldn't, and each tool call
    // replaces it with its own asker (`org_rag_asker_headers`).
    if crate::workdir::is_multiuser() {
        headers.insert("x-thclaws-on-behalf-of".to_string(), "bot".to_string());
    }
    Some(crate::mcp::McpServerConfig {
        name: "org-rag".into(),
        transport: "http".into(),
        command: String::new(),
        args: Vec::new(),
        env: std::collections::HashMap::new(),
        url: format!("{}/rag/mcp", base.trim_end_matches('/')),
        headers,
        trusted: false,
        engine_managed: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn org_rag_tools_are_recognised_by_their_server_prefix() {
        assert!(is_org_rag_tool("org-rag__search_knowledge"));
        assert!(is_org_rag_tool("org-rag__list_namespaces"));
        assert!(!is_org_rag_tool("org-rag"));
        assert!(!is_org_rag_tool("org-rag-copy__search_knowledge"));
        assert!(!is_org_rag_tool("aiserver-rag__search_knowledge"));
        assert!(!is_org_rag_tool("Read"));
    }

    #[test]
    fn org_rag_needs_the_flag_and_a_key() {
        let base = "https://gateway.example/".to_string();
        assert!(org_rag_mcp_config_for(None, base.clone(), Some("gw_v1_x".into())).is_none());
        assert!(
            org_rag_mcp_config_for(Some("0".into()), base.clone(), Some("gw_v1_x".into()))
                .is_none()
        );
        assert!(org_rag_mcp_config_for(Some("1".into()), base.clone(), None).is_none());
        assert!(
            org_rag_mcp_config_for(Some("1".into()), base.clone(), Some("  ".into())).is_none()
        );
        let s = org_rag_mcp_config_for(Some("1".into()), base, Some("gw_v1_x".into())).unwrap();
        assert_eq!(s.name, "org-rag");
        assert_eq!(s.transport, "http");
        assert_eq!(s.url, "https://gateway.example/rag/mcp");
        assert_eq!(
            s.headers.get("Authorization").map(String::as_str),
            Some("Bearer gw_v1_x")
        );
        assert!(s.engine_managed && !s.trusted);
    }

    #[test]
    fn the_env_pin_beats_the_hub_file_which_beats_the_default() {
        let on = Some(r#"{"allowCloud": true}"#.to_string());
        let off = Some(r#"{"allowCloud": false}"#.to_string());
        assert_eq!(mode_from(None, None), (false, "default"));
        assert_eq!(mode_from(None, on.clone()), (true, "file"));
        assert_eq!(mode_from(None, off.clone()), (false, "file"));
        assert_eq!(mode_from(Some("0".into()), on.clone()), (false, "env"));
        assert_eq!(mode_from(Some("1".into()), off), (true, "env"));
        assert_eq!(mode_from(Some("".into()), on), (true, "file"));
        assert_eq!(mode_from(None, Some("not json".into())), (false, "default"));
    }

    #[test]
    fn a_policy_gateway_url_outranks_the_env_override() {
        assert_eq!(
            base_url_for(
                Some("https://gateway.sis.example".into()),
                Some("https://staging.example".into())
            ),
            "https://gateway.sis.example"
        );
        assert_eq!(
            base_url_for(None, Some(" https://staging.example ".into())),
            "https://staging.example"
        );
        assert_eq!(base_url_for(None, Some("  ".into())), GATEWAY_BASE_URL);
        assert_eq!(base_url_for(None, None), GATEWAY_BASE_URL);
    }

    // Tests below mutate the process-global `THCLAWS_GATEWAY_*` env vars;
    // they share the crate-wide env lock with every other test that does
    // (repl's build_provider tests set THCLAWS_GATEWAY_PROVIDERS).

    /// SIS asked for the same usage reporting they saw on our side, which
    /// means their Qwen server has to ride the METERED path. Three of the
    /// four layers are mechanical; the fourth is the trap. `repl.rs`'s `Sis`
    /// arm does not go through `compat_endpoint` — it reads `SIS_BASE_URL`
    /// directly, because a SIS endpoint embeds a workspace id and there is
    /// no safe default to fall back to. So the overlay can be computed
    /// correctly and then simply ignored: the request goes to the upstream,
    /// every answer is right, and NOT ONE usage_events row is written.
    /// This pins the segment; the arm that consumes it is exercised live.
    #[test]
    fn litellm_routes_through_the_pack_gateway_without_catalogue_prices() {
        assert_eq!(provider_segment(ProviderKind::LiteLlm), Some("litellm"));
        // Not in the name map: the pack prices the box's models itself, so
        // the picker must not hide them as "unpriced".
        assert_eq!(segment_for_provider_name("litellm"), None);
        // A gateway-locked pack must accept the box's models although the
        // catalogue prices none of them.
        let _guard = crate::kms::test_env_lock();
        std::env::set_var("THCLAWS_GATEWAY_API_KEY", "gw_v1_test");
        let mut c = cfg(&["litellm"]);
        c.model = "litellm/qwen38-27b".into();
        let o = gateway_overlay_for_model(&c, ProviderKind::LiteLlm);
        std::env::remove_var("THCLAWS_GATEWAY_API_KEY");
        assert!(o.is_some_and(|o| o.base_url.ends_with("/litellm")));
    }

    #[test]
    fn sis_is_routable_through_the_gateway() {
        let _g = crate::kms::test_env_lock();
        assert_eq!(provider_segment(ProviderKind::Sis), Some("sis"));
        // The segment name is the gateway's route path, so a rename on
        // either side silently stops metering.
        assert_eq!(segment_for_provider_name("sis"), Some("sis"));
        // `hides_unpriced_models` reaches the segment through the NAME map,
        // and only 2 of SIS's 115 catalogue models carry a price. Without
        // the mapping the picker offers all 115 and the gateway 400s the
        // 113 — an error the user has no way to explain.
        let mut c = cfg(&["sis"]);
        c.gateway_use_for = vec!["sis".into()];
        std::env::set_var("THCLAWS_GATEWAY_API_KEY", "gw-test-key");
        std::env::remove_var("SIS_API_KEY");
        assert!(
            hides_unpriced_models(&c, "sis"),
            "an unpriced SIS model must not be offered while the overlay meters every call"
        );
        std::env::remove_var("THCLAWS_GATEWAY_API_KEY");
    }

    fn cfg(providers: &[&str]) -> AppConfig {
        let mut c = AppConfig::default();
        c.gateway_use_for = providers.iter().map(|s| s.to_string()).collect();
        c
    }

    #[test]
    fn byok_beats_gateway_overlay() {
        let _g = crate::kms::test_env_lock();
        std::env::set_var("THCLAWS_GATEWAY_API_KEY", "gw-test-key");
        std::env::set_var("DEEPSEEK_API_KEY", "sk-own-key");
        let c = cfg(&["deepseek"]);
        assert!(
            for_kind(&c, ProviderKind::DeepSeek).is_none(),
            "a real BYOK key must suppress the gateway overlay"
        );
        // placeholder sentinel is NOT a real key -> overlay stays
        std::env::set_var("DEEPSEEK_API_KEY", "gateway-placeholder");
        assert!(for_kind(&c, ProviderKind::DeepSeek).is_some());
        std::env::remove_var("DEEPSEEK_API_KEY");
        assert!(for_kind(&c, ProviderKind::DeepSeek).is_some());
        std::env::remove_var("THCLAWS_GATEWAY_API_KEY");
    }

    #[test]
    fn shared_agent_mode_keeps_gateway_forced() {
        let _g = crate::kms::test_env_lock();
        std::env::set_var("THCLAWS_GATEWAY_API_KEY", "gw-test-key");
        std::env::set_var("ZAI_API_KEY", "sk-own-key");
        std::env::set_var("THCLAWS_SHARED_AGENT_DIR", "/tmp/shared-agent-test");
        let c = cfg(&["zai"]);
        assert!(
            for_kind(&c, ProviderKind::ZAi).is_some(),
            "governance environments meter even with BYOK present"
        );
        std::env::remove_var("THCLAWS_SHARED_AGENT_DIR");
        std::env::remove_var("ZAI_API_KEY");
        std::env::remove_var("THCLAWS_GATEWAY_API_KEY");
    }

    #[test]
    fn provider_segment_covers_supported_kinds() {
        assert_eq!(provider_segment(ProviderKind::OpenAI), Some("openai"));
        assert_eq!(provider_segment(ProviderKind::Anthropic), Some("anthropic"));
        assert_eq!(provider_segment(ProviderKind::Gemini), Some("google"));
        assert_eq!(
            provider_segment(ProviderKind::OpenRouter),
            Some("openrouter")
        );
        assert_eq!(provider_segment(ProviderKind::Ollama), None);
        assert_eq!(provider_segment(ProviderKind::LMStudio), None);
        // Featured providers added to the gateway in part 3.
        assert_eq!(provider_segment(ProviderKind::XAi), Some("xai"));
        assert_eq!(provider_segment(ProviderKind::Moonshot), Some("moonshot"));
        assert_eq!(segment_for_provider_name("xai"), Some("xai"));
        assert_eq!(segment_for_provider_name("moonshot"), Some("moonshot"));
        // Sold with the user's own key only (2026-08-10). Groq keeps its
        // `/groq/audio` media route; what goes is the LLM segment.
        for kind in [
            ProviderKind::QwenCloud,
            ProviderKind::ThaiLLM,
            ProviderKind::Groq,
        ] {
            assert_eq!(provider_segment(kind), None, "{kind:?} is BYOK-only");
        }
        for name in ["qwen-cloud", "thaillm", "groq"] {
            assert_eq!(segment_for_provider_name(name), None, "{name} is BYOK-only");
        }
    }

    /// What the gateway sells and what it proxies must be the same list.
    ///
    /// They drifted once: `GATEWAY_ALL_PROVIDERS` carried thirteen entries
    /// while `ProviderTier::Featured` named ten, so "is this provider
    /// Featured?" had two answers depending on which file you opened. The
    /// billing consequence is real — a provider in the routing set but
    /// outside the sold tier is proxied, metered, and marked up without
    /// ever having been offered.
    #[test]
    fn gateway_routing_set_matches_the_featured_tier() {
        use crate::providers::ProviderTier;

        let featured: Vec<&str> = ProviderKind::ALL
            .iter()
            .filter(|k| k.tier() == ProviderTier::Featured)
            .filter_map(|k| provider_segment(*k))
            .collect();
        for seg in &featured {
            assert!(
                crate::shared::GATEWAY_ALL_PROVIDERS.contains(seg),
                "Featured provider {seg} has no gateway route"
            );
        }
        for seg in crate::shared::GATEWAY_ALL_PROVIDERS {
            assert!(
                featured.contains(seg),
                "{seg} is gateway-routed but not a Featured provider"
            );
        }
    }

    #[test]
    fn is_active_requires_toggle_and_key() {
        let _guard = crate::kms::test_env_lock();
        std::env::set_var("THCLAWS_GATEWAY_API_KEY", "gw_v1_test");
        assert!(is_active(&cfg(&["openai"])), "toggle + key → active");
        assert!(!is_active(&cfg(&[])), "no provider toggled → inactive");
        std::env::remove_var("THCLAWS_GATEWAY_API_KEY");
        // No key (unless the test host has a keychain 'gateway' entry or
        // a thClaws.cloud login — both are valid access-key sources).
        if resolve_access_key().is_none() {
            assert!(!is_active(&cfg(&["openai"])), "no key → inactive");
        }
    }

    #[test]
    fn hides_unpriced_models_requires_toggle_and_key() {
        let _guard = crate::kms::test_env_lock();
        std::env::set_var("THCLAWS_GATEWAY_API_KEY", "gw_v1_test");
        let cfg_on = cfg(&["dashscope", "google"]);
        assert!(hides_unpriced_models(&cfg_on, "dashscope"));
        // Catalogue name "gemini" maps to segment "google".
        assert!(hides_unpriced_models(&cfg_on, "gemini"));
        // Provider not toggled on → desktop path, nothing hidden.
        assert!(!hides_unpriced_models(&cfg_on, "zai"));
        // Non-gateway provider names never hide.
        assert!(!hides_unpriced_models(&cfg_on, "ollama"));
        assert!(!hides_unpriced_models(&cfg_on, "nvidia"));
        std::env::remove_var("THCLAWS_GATEWAY_API_KEY");
        // No access key → overlay inert → nothing hidden (unless the test
        // host has a keychain 'gateway' entry or a thClaws.cloud login —
        // both are valid access-key sources).
        if resolve_access_key().is_none() {
            assert!(!hides_unpriced_models(&cfg_on, "dashscope"));
        }
    }

    #[test]
    fn for_kind_returns_none_when_provider_not_enabled() {
        let _guard = crate::kms::test_env_lock();
        let config = cfg(&["openai"]);
        std::env::set_var("THCLAWS_GATEWAY_API_KEY", "gw_v1_test");
        let out = for_kind(&config, ProviderKind::Gemini);
        std::env::remove_var("THCLAWS_GATEWAY_API_KEY");
        assert!(out.is_none());
    }

    #[test]
    fn for_kind_returns_none_when_access_key_missing() {
        let _guard = crate::kms::test_env_lock();
        let config = cfg(&["openai"]);
        std::env::remove_var("THCLAWS_GATEWAY_API_KEY");
        let out = for_kind(&config, ProviderKind::OpenAI);
        // Will be None unless the keychain happens to have a 'gateway'
        // entry on the test machine. Most CI hosts won't.
        if out.is_some() {
            // Local dev with a real key in the keychain — accept it.
            return;
        }
        assert!(out.is_none());
    }

    #[test]
    fn for_kind_uses_fixed_base_url_by_default() {
        let _guard = crate::kms::test_env_lock();
        let config = cfg(&["openai", "anthropic"]);
        std::env::set_var("THCLAWS_GATEWAY_API_KEY", "gw_v1_test");
        std::env::remove_var("THCLAWS_GATEWAY_BASE_URL");
        let openai = for_kind(&config, ProviderKind::OpenAI).expect("openai overlay");
        let anthropic = for_kind(&config, ProviderKind::Anthropic).expect("anthropic overlay");
        std::env::remove_var("THCLAWS_GATEWAY_API_KEY");

        assert_eq!(openai.base_url, format!("{GATEWAY_BASE_URL}/openai"));
        assert_eq!(openai.access_key, "gw_v1_test");
        assert_eq!(anthropic.base_url, format!("{GATEWAY_BASE_URL}/anthropic"));
    }

    #[test]
    fn for_kind_honors_base_url_env_override() {
        let _guard = crate::kms::test_env_lock();
        let config = cfg(&["openrouter"]);
        std::env::set_var("THCLAWS_GATEWAY_API_KEY", "k");
        std::env::set_var(
            "THCLAWS_GATEWAY_BASE_URL",
            "https://staging.gateway.thclaws.ai/",
        );
        let out = for_kind(&config, ProviderKind::OpenRouter).expect("overlay");
        std::env::remove_var("THCLAWS_GATEWAY_API_KEY");
        std::env::remove_var("THCLAWS_GATEWAY_BASE_URL");
        assert_eq!(
            out.base_url,
            "https://staging.gateway.thclaws.ai/openrouter"
        );
    }
}
