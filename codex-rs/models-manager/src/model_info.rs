use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::openai_models::ApplyPatchToolType;
use codex_protocol::openai_models::ConfigShellToolType;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelMessages;
use codex_protocol::openai_models::ModelVisibility;
use codex_protocol::openai_models::ModelsResponse;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::openai_models::ReasoningEffortPreset;
use codex_protocol::openai_models::ToolMode;
use codex_protocol::openai_models::TruncationMode;
use codex_protocol::openai_models::TruncationPolicyConfig;
use codex_protocol::openai_models::WebSearchToolType;
use codex_protocol::openai_models::default_input_modalities;
use codex_utils_cached_str::CodexCachedStr;
use serde::Deserialize;

use crate::config::ModelsManagerConfig;
use codex_utils_output_truncation::approx_bytes_for_tokens;
use std::path::PathBuf;
use tracing::warn;

pub const BASE_INSTRUCTIONS: &str = include_str!("../prompt.md");
/// The DeepSeek Harness system prompt, ported to MultiDex's tool surface
/// (exec_command/write_stdin/apply_patch/update_plan/web_search). DS v4.1
/// Flash is served with this prompt instead of the Codex one.
pub const DEEPSEEK_INSTRUCTIONS: &str = include_str!("../deepseek_prompt.md");
const PERSONALITY_SECTION_HEADER: &str = "# Personality";
use codex_protocol::openai_models::LOCAL_DEEPSEEK_FLASH_MODEL_ID as MULTIDEX_DSV41_FLASH;
use codex_protocol::openai_models::PREVIOUS_LOCAL_DEEPSEEK_FLASH_MODEL_ID;
/// The same DS v4.1 Flash model routed through OpenRouter's aggregate API.
const OPENROUTER_DSV41_FLASH: &str = "deepseek/deepseek-v4.1-flash-1214";
const WAFER_DSV41_FLASH: &str = "DeepSeek-V4.1-Flash-1214";
use codex_protocol::openai_models::SAIL_DSV41_FLASH_BALANCED_MODEL_ID;
use codex_protocol::openai_models::SAIL_DSV41_FLASH_FLEX_MODEL_ID;
use codex_protocol::openai_models::SAIL_DSV41_FLASH_MODEL_ID;

const SAIL_DSV41_FLASH: [&str; 3] = [
    SAIL_DSV41_FLASH_MODEL_ID,
    SAIL_DSV41_FLASH_BALANCED_MODEL_ID,
    SAIL_DSV41_FLASH_FLEX_MODEL_ID,
];
const DEEPINFRA_DSV41_FLASH: [&str; 3] = [
    "deepinfra/deepseek-v4.1-flash-1214-flex",
    "deepinfra/deepseek-v4.1-flash-1214-priority",
    "deepinfra/deepseek-v4.1-flash-1214-auto",
];
const LITHOS_DSV41_FLASH: [&str; 3] = [
    "deepseek-ai/DeepSeek-V4.1-Flash",
    "deepseek-ai/DeepSeek-V4.1-Flash-fast",
    "deepseek-ai/DeepSeek-V4.1-Flash-ultra",
];
const MULTIDEX_DSV41_FLASH_CONTEXT_WINDOW: i64 = 524_288;
// Lite reserves part of its context window for generation. Use its deployed
// prompt ceiling when capability discovery is unavailable.
const MULTIDEX_DSV41_FLASH_MAX_PROMPT_TOKENS: i64 = 491_520;
const MULTIDEX_DSV41_FLASH_COMPACTION_HEADROOM: i64 = 4_196;
const MULTIDEX_DSV41_FLASH_AUTO_COMPACT_TOKEN_LIMIT: i64 =
    MULTIDEX_DSV41_FLASH_MAX_PROMPT_TOKENS - MULTIDEX_DSV41_FLASH_COMPACTION_HEADROOM;
const MULTIDEX_RUNTIME_CAPABILITIES_FILE: &str = "multidex-runtime-capabilities.json";

#[derive(Deserialize)]
struct MultiDexRuntimeCapabilities {
    model: String,
    context_window: i64,
    #[serde(default)]
    max_prompt_tokens: Option<i64>,
}

pub fn with_config_overrides(mut model: ModelInfo, config: &ModelsManagerConfig) -> ModelInfo {
    if let Some(context_window) = config.model_context_window {
        model.context_window = Some(
            model
                .max_context_window
                .map_or(context_window, |max_context_window| {
                    context_window.min(max_context_window)
                }),
        );
    }
    if let Some(auto_compact_token_limit) = config.model_auto_compact_token_limit {
        model.auto_compact_token_limit = Some(auto_compact_token_limit);
    }
    if let Some(token_limit) = config.tool_output_token_limit {
        model.truncation_policy = match model.truncation_policy.mode {
            TruncationMode::Bytes => {
                let byte_limit =
                    i64::try_from(approx_bytes_for_tokens(token_limit)).unwrap_or(i64::MAX);
                TruncationPolicyConfig::bytes(byte_limit)
            }
            TruncationMode::Tokens => {
                let limit = i64::try_from(token_limit).unwrap_or(i64::MAX);
                TruncationPolicyConfig::tokens(limit)
            }
        };
    }

    if let Some(base_instructions) = &config.base_instructions {
        let model_messages = model.model_messages.get_or_insert_default();
        model_messages.instructions_template = Some(base_instructions.as_str().into());
    } else if config.personality == Some(Personality::None)
        && let Some(instructions_template) = model
            .model_messages
            .as_mut()
            .and_then(|messages| messages.instructions_template.as_mut())
    {
        strip_personality_section(instructions_template);
    }

    apply_multidex_runtime_capabilities(model)
}

/// Prefer High for models returned by the native OpenAI catalog, when supported.
/// An explicit per-session effort still takes precedence over this metadata.
pub fn prefer_high_reasoning_default(mut model: ModelInfo) -> ModelInfo {
    if model
        .supported_reasoning_levels
        .iter()
        .any(|preset| preset.effort == ReasoningEffort::High)
    {
        model.default_reasoning_level = Some(ReasoningEffort::High);
    }
    model
}

/// Local capability data applies only to the model served by that endpoint.
fn apply_multidex_runtime_capabilities(model: ModelInfo) -> ModelInfo {
    if model.slug != MULTIDEX_DSV41_FLASH {
        return model;
    }
    let Some(codex_home) = std::env::var_os("CODEX_HOME") else {
        return model;
    };
    let path = PathBuf::from(codex_home).join(MULTIDEX_RUNTIME_CAPABILITIES_FILE);
    let Ok(contents) = std::fs::read_to_string(path) else {
        return model;
    };
    with_local_runtime_snapshot(model, &contents)
}

fn with_local_runtime_snapshot(model: ModelInfo, contents: &str) -> ModelInfo {
    if model.slug != MULTIDEX_DSV41_FLASH {
        return model;
    }
    let Some((context_window, max_prompt_tokens)) = multidex_runtime_context_budget(contents)
    else {
        return model;
    };
    apply_local_context_budget(model, context_window, max_prompt_tokens)
}

fn apply_local_context_budget(
    mut model: ModelInfo,
    context_window: i64,
    max_prompt_tokens: i64,
) -> ModelInfo {
    model.context_window = Some(context_window);
    model.max_context_window = None;
    model.auto_compact_token_limit =
        Some(max_prompt_tokens.saturating_sub(MULTIDEX_DSV41_FLASH_COMPACTION_HEADROOM));
    model
}

fn multidex_runtime_context_budget(contents: &str) -> Option<(i64, i64)> {
    let capabilities = serde_json::from_str::<MultiDexRuntimeCapabilities>(contents).ok()?;
    if capabilities.model != MULTIDEX_DSV41_FLASH || capabilities.context_window <= 0 {
        return None;
    }
    let context_window = capabilities
        .context_window
        .min(MULTIDEX_DSV41_FLASH_CONTEXT_WINDOW);
    let max_prompt_tokens = capabilities
        .max_prompt_tokens
        .filter(|tokens| *tokens > 0)
        .unwrap_or(context_window)
        .min(context_window);
    Some((context_window, max_prompt_tokens))
}

fn strip_personality_section(instructions: &mut CodexCachedStr) {
    let mut section_start = None;
    let mut section_end = None;
    let mut offset = 0;

    for line_with_ending in instructions.split_inclusive('\n') {
        let line = match line_with_ending.strip_suffix('\n') {
            Some(line) => line.strip_suffix('\r').unwrap_or(line),
            None => line_with_ending,
        };
        if section_start.is_some() {
            if is_h1_heading(line) {
                section_end = Some(offset);
                break;
            }
        } else if line == PERSONALITY_SECTION_HEADER {
            section_start = Some(offset);
        }
        offset += line_with_ending.len();
    }

    if let Some(section_start) = section_start {
        let section_end = section_end.unwrap_or(instructions.len());
        let mut text = String::with_capacity(instructions.len() - (section_end - section_start));
        text.push_str(&instructions[..section_start]);
        text.push_str(&instructions[section_end..]);
        *instructions = text.into();
    }
}

fn is_h1_heading(line: &str) -> bool {
    let Some(rest) = line.strip_prefix('#') else {
        return false;
    };
    rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t')
}

/// Build a minimal fallback model descriptor for missing/unknown slugs.
pub fn model_info_from_slug(slug: &str) -> ModelInfo {
    if matches!(
        slug,
        MULTIDEX_DSV41_FLASH | PREVIOUS_LOCAL_DEEPSEEK_FLASH_MODEL_ID
    ) {
        return apply_multidex_runtime_capabilities(multidex_dsv41_flash_model_info());
    }
    if slug == OPENROUTER_DSV41_FLASH {
        return openrouter_dsv41_flash_model_info();
    }
    if slug == WAFER_DSV41_FLASH {
        return wafer_dsv41_flash_model_info();
    }
    if SAIL_DSV41_FLASH.contains(&slug) {
        return sail_dsv41_flash_model_info(slug);
    }
    if DEEPINFRA_DSV41_FLASH.contains(&slug) {
        return deepinfra_dsv41_flash_model_info(slug);
    }
    if LITHOS_DSV41_FLASH.contains(&slug) {
        return lithos_dsv41_flash_model_info(slug);
    }
    warn!("Unknown model {slug} is used. This will use fallback model metadata.");
    ModelInfo {
        slug: slug.to_string(),
        display_name: slug.to_string(),
        description: None,
        default_reasoning_level: None,
        supported_reasoning_levels: Vec::new(),
        shell_type: ConfigShellToolType::UnifiedExec,
        visibility: ModelVisibility::None,
        supported_in_api: true,
        priority: 99,
        additional_speed_tiers: Vec::new(),
        service_tiers: Vec::new(),
        default_service_tier: None,
        available_access_programs: None,
        availability_nux: None,
        upgrade: None,
        model_messages: Some(local_model_messages()),
        skill_catalog_layout: None,
        include_skills_usage_instructions: false,
        include_plugin_usage_instructions: false,
        include_apps_usage_instructions: false,
        supports_reasoning_summary_parameter: true,
        default_reasoning_summary: ReasoningSummary::Auto,
        support_verbosity: false,
        default_verbosity: None,
        apply_patch_tool_type: None,
        web_search_tool_type: WebSearchToolType::Text,
        truncation_policy: TruncationPolicyConfig::bytes(/*limit*/ 10_000),
        supports_image_detail_original: false,
        context_window: Some(272_000),
        max_context_window: Some(272_000),
        auto_compact_token_limit: None,
        comp_hash: None,
        effective_context_window_percent: 95,
        experimental_supported_tools: Vec::new(),
        input_modalities: default_input_modalities(),
        supports_search_tool: false,
        deferred_message_user_tools: false,
        supports_experimental_context: false,
        use_responses_lite: false,
        supports_reasoning_effort_updates: false,
        guardian: None,
        node_repl_auto_review_required: false,
        node_repl_disabled: false,
        auto_review_model_override: None,
        model_specialty: None,
        tool_mode: None,
        multi_agent_version: None,
        multi_agent_reasoning_effort: None,
        multi_agent_tools_in_code_mode: None,
        code_mode_all_tools_schema: None,
        compress_skill_paths: None,
        pathless_host_skills: None,
    }
}

/// Return the upstream catalog plus the bundled MultiDex model.
///
/// A MultiDex provider must expose both its configured local model and the
/// ordinary Codex catalog from one `/model` picker. `model_catalog_json` is an
/// authoritative replacement, so callers use this only when the user has not
/// configured one explicitly.
pub fn multidex_model_catalog() -> ModelsResponse {
    let mut catalog = crate::bundled_models_response().unwrap_or_default();
    catalog.models.retain(|model| {
        model.slug != MULTIDEX_DSV41_FLASH
            && model.slug != OPENROUTER_DSV41_FLASH
            && model.slug != WAFER_DSV41_FLASH
            && !SAIL_DSV41_FLASH.contains(&model.slug.as_str())
            && !DEEPINFRA_DSV41_FLASH.contains(&model.slug.as_str())
            && !LITHOS_DSV41_FLASH.contains(&model.slug.as_str())
    });
    catalog.models.push(apply_multidex_runtime_capabilities(
        multidex_dsv41_flash_model_info(),
    ));
    catalog.models.push(wafer_dsv41_flash_model_info());
    catalog
        .models
        .extend(SAIL_DSV41_FLASH.map(sail_dsv41_flash_model_info));
    catalog
        .models
        .extend(DEEPINFRA_DSV41_FLASH.map(deepinfra_dsv41_flash_model_info));
    catalog.models.push(openrouter_dsv41_flash_model_info());
    catalog
        .models
        .extend(LITHOS_DSV41_FLASH.map(lithos_dsv41_flash_model_info));
    catalog
}

pub fn is_bundled_openai_model(model: &str) -> bool {
    crate::bundled_models_response()
        .is_ok_and(|catalog| catalog.models.iter().any(|info| info.slug == model))
}

/// Bundled OpenAI rows whose access is decided per ChatGPT account.
///
/// The bundled catalog ships these so an entitled account can select them
/// before discovery finishes, but the fallback must never advertise them: the
/// official endpoint rejects an unentitled account with
/// `The '<model>' model is not supported when using Codex with a ChatGPT
/// account.` Only the account's live catalog proves access, so these rows are
/// listed from a provider snapshot and hidden from the bundled fallback.
///
/// Keep this list to account-gated trials. A generally available model belongs
/// in the bundled catalog for every account.
pub const ACCOUNT_GATED_OPENAI_MODELS: &[&str] = &["gpt-6.3-astra"];

/// Whether a bundled OpenAI row requires a live catalog to prove access.
pub fn is_account_gated_openai_model(slug: &str) -> bool {
    ACCOUNT_GATED_OPENAI_MODELS.contains(&slug)
}

/// Metadata for the MultiDex provider's bundled DeepSeek endpoint.
///
/// This is intentionally part of MultiDex rather than a `model_catalog_json`
/// overlay: Codex treats that setting as a replacement for its full catalog,
/// which conflicts with the upstream ChatGPT model catalog and configured
/// provider routing. The inference server advertises matching capabilities
/// through its OpenAI-compatible model-discovery endpoint.
fn multidex_dsv41_flash_model_info() -> ModelInfo {
    dsv41_flash_model_info(
        MULTIDEX_DSV41_FLASH,
        "DeepSeek v4.1 Flash (Local)",
        "DeepSeek v4.1 Flash 1214 served by the local endpoint.",
        /*default_reasoning_level*/
        ReasoningEffort::High,
        /*supports_reasoning_summary_parameter*/ false,
        /*default_reasoning_summary*/ ReasoningSummary::None,
        /*priority*/ 0,
    )
}

/// The same model routed through the built-in OpenRouter provider.
fn openrouter_dsv41_flash_model_info() -> ModelInfo {
    dsv41_flash_model_info(
        OPENROUTER_DSV41_FLASH,
        "DeepSeek v4.1 Flash (OpenRouter)",
        "DeepSeek v4.1 Flash 1214 coding model served through OpenRouter.",
        /*default_reasoning_level*/ ReasoningEffort::High,
        // OpenRouter normalizes reasoning into a distinct stream rather than
        // mirroring raw thinking text, so the summary parameter is safe.
        /*supports_reasoning_summary_parameter*/
        true,
        /*default_reasoning_summary*/ ReasoningSummary::Auto,
        /*priority*/ 2,
    )
}

fn wafer_dsv41_flash_model_info() -> ModelInfo {
    dsv41_flash_model_info(
        WAFER_DSV41_FLASH,
        "DeepSeek v4.1 Flash (Wafer)",
        "DeepSeek v4.1 Flash 1214 standard model served by Wafer US.",
        ReasoningEffort::High,
        false,
        ReasoningSummary::None,
        1,
    )
}

fn sail_dsv41_flash_model_info(slug: &str) -> ModelInfo {
    let display_name = match slug {
        SAIL_DSV41_FLASH_BALANCED_MODEL_ID => "DeepSeek v4.1 Flash (Sail Balanced)",
        SAIL_DSV41_FLASH_FLEX_MODEL_ID => "DeepSeek v4.1 Flash (Sail Flex)",
        _ => "DeepSeek v4.1 Flash (Sail)",
    };
    let mut model = dsv41_flash_model_info(
        slug,
        display_name,
        "DeepSeek v4.1 Flash 1214 served through Sail Responses.",
        ReasoningEffort::High,
        true,
        ReasoningSummary::Auto,
        2,
    );
    model.supported_reasoning_levels = [
        (
            ReasoningEffort::None,
            "Disable thinking for the fastest responses",
        ),
        (
            ReasoningEffort::Low,
            "Fast responses with lighter reasoning",
        ),
        (
            ReasoningEffort::High,
            "Greater reasoning depth for complex work",
        ),
        (
            ReasoningEffort::Max,
            "Maximum reasoning depth for difficult work",
        ),
    ]
    .into_iter()
    .map(|(effort, description)| ReasoningEffortPreset {
        effort,
        description: description.to_string(),
    })
    .collect();
    // Sail's default ASAP tier rejects Responses custom/freeform tools.
    model.apply_patch_tool_type = None;
    model
}

fn deepinfra_dsv41_flash_model_info(slug: &str) -> ModelInfo {
    let variant = match slug {
        slug if slug == DEEPINFRA_DSV41_FLASH[0] => "Flex",
        slug if slug == DEEPINFRA_DSV41_FLASH[1] => "Priority",
        _ => "Auto",
    };
    let description = if variant == "Auto" {
        "Starts on Flex. On transient errors, switches to Priority immediately before streaming, or after Flex retries if streaming already started."
    } else {
        "DeepSeek v4.1 Flash 1214 served through DeepInfra Responses."
    };
    let mut model = dsv41_flash_model_info(
        slug,
        &format!("DeepSeek v4.1 Flash (DeepInfra {variant})"),
        description,
        ReasoningEffort::High,
        false,
        ReasoningSummary::None,
        2,
    );
    model.supported_reasoning_levels = [
        (
            ReasoningEffort::None,
            "Disable thinking for the fastest responses",
        ),
        (
            ReasoningEffort::Low,
            "Fast responses with lighter reasoning",
        ),
        (ReasoningEffort::Medium, "Balanced reasoning depth"),
        (
            ReasoningEffort::High,
            "Greater reasoning depth for complex work",
        ),
        (
            ReasoningEffort::Max,
            "Maximum reasoning depth for difficult work",
        ),
    ]
    .into_iter()
    .map(|(effort, description)| ReasoningEffortPreset {
        effort,
        description: description.to_string(),
    })
    .collect();
    // DeepInfra Responses accepts function tools but not freeform tool schemas.
    model.apply_patch_tool_type = None;
    model
}

fn lithos_dsv41_flash_model_info(slug: &str) -> ModelInfo {
    let variant = match slug {
        "deepseek-ai/DeepSeek-V4.1-Flash-fast" => "Fast",
        "deepseek-ai/DeepSeek-V4.1-Flash-ultra" => "Ultra",
        _ => "Regular",
    };
    dsv41_flash_model_info(
        slug,
        &format!("DeepSeek v4.1 Flash (Lithos {variant})"),
        "DeepSeek v4.1 Flash 1017 served by Lithos.",
        ReasoningEffort::High,
        false,
        ReasoningSummary::None,
        3,
    )
}

#[allow(clippy::too_many_arguments)]
fn dsv41_flash_model_info(
    slug: &str,
    display_name: &str,
    description: &str,
    default_reasoning_level: ReasoningEffort,
    supports_reasoning_summary_parameter: bool,
    default_reasoning_summary: ReasoningSummary,
    priority: i32,
) -> ModelInfo {
    ModelInfo {
        slug: slug.to_string(),
        display_name: display_name.to_string(),
        description: Some(description.to_string()),
        // DSV4.1 accepts `off`, `low`, `high`, `max`, or a numeric budget. Its
        // OpenAI-compatible endpoint explicitly rejects Codex's generic
        // `medium` default; the local model defaults to high reasoning.
        default_reasoning_level: Some(default_reasoning_level),
        supported_reasoning_levels: vec![
            ReasoningEffortPreset {
                effort: ReasoningEffort::Custom("off".to_string()),
                description: "Disable thinking for the fastest responses".to_string(),
            },
            ReasoningEffortPreset {
                effort: ReasoningEffort::Low,
                description: "Fast responses with lighter reasoning".to_string(),
            },
            ReasoningEffortPreset {
                effort: ReasoningEffort::High,
                description: "Greater reasoning depth for complex work".to_string(),
            },
            ReasoningEffortPreset {
                effort: ReasoningEffort::Max,
                description: "Maximum reasoning depth for difficult work".to_string(),
            },
        ],
        shell_type: ConfigShellToolType::UnifiedExec,
        // These are configured provider models, not hidden fallbacks. The
        // local model leads the picker: the lowest priority sorts first,
        // which also makes it the default when this catalog is in use.
        visibility: ModelVisibility::List,
        supported_in_api: true,
        priority,
        additional_speed_tiers: Vec::new(),
        service_tiers: Vec::new(),
        default_service_tier: None,
        available_access_programs: None,
        availability_nux: None,
        upgrade: None,
        model_messages: Some(dsv41_model_messages()),
        // MultiDex uses the same skill catalog and bridge as Codex. Include
        // the usage protocol so a local model knows to inspect a selected
        // SKILL.md before it acts on that skill.
        include_skills_usage_instructions: true,
        include_plugin_usage_instructions: false,
        include_apps_usage_instructions: false,
        // The local endpoint streams raw reasoning text. It does not expose a
        // distinct reasoning-summary stream, so never ask it for one there: some
        // OpenAI-compatible servers mirror a requested summary alongside the
        // raw stream, which duplicates/interleaves visible thinking.
        supports_reasoning_summary_parameter,
        default_reasoning_summary,
        support_verbosity: false,
        default_verbosity: None,
        apply_patch_tool_type: Some(ApplyPatchToolType::Freeform),
        web_search_tool_type: WebSearchToolType::Text,
        truncation_policy: TruncationPolicyConfig::tokens(/*limit*/ 10_000),
        supports_image_detail_original: false,
        // All routes default to 512K. Only the Local route uses Lite's
        // separately advertised context and prompt budgets.
        context_window: Some(MULTIDEX_DSV41_FLASH_CONTEXT_WINDOW),
        // Cap user overrides to the shared fallback when discovery is absent.
        // A live local endpoint snapshot removes this cap and replaces it.
        max_context_window: Some(MULTIDEX_DSV41_FLASH_CONTEXT_WINDOW),
        auto_compact_token_limit: Some(if slug == MULTIDEX_DSV41_FLASH {
            MULTIDEX_DSV41_FLASH_AUTO_COMPACT_TOKEN_LIMIT
        } else {
            MULTIDEX_DSV41_FLASH_CONTEXT_WINDOW - MULTIDEX_DSV41_FLASH_COMPACTION_HEADROOM
        }),
        comp_hash: None,
        effective_context_window_percent: 100,
        experimental_supported_tools: Vec::new(),
        input_modalities: vec![InputModality::Text],
        supports_search_tool: false,
        supports_experimental_context: false,
        use_responses_lite: false,
        // The configured OpenAI-compatible endpoint does not support changing
        // reasoning effort after a turn has started.
        supports_reasoning_effort_updates: false,
        guardian: None,
        node_repl_auto_review_required: false,
        node_repl_disabled: false,
        auto_review_model_override: None,
        model_specialty: None,
        tool_mode: Some(ToolMode::Direct),
        multi_agent_version: None,
        multi_agent_reasoning_effort: None,
        multi_agent_tools_in_code_mode: None,
        skill_catalog_layout: None,
        deferred_message_user_tools: false,
        code_mode_all_tools_schema: None,
        compress_skill_paths: None,
        pathless_host_skills: None,
    }
}

fn local_model_messages() -> ModelMessages {
    ModelMessages {
        instructions_template: Some(BASE_INSTRUCTIONS.into()),
        ..Default::default()
    }
}

/// DS v4.1 Flash runs with the DeepSeek Harness system prompt: the model's
/// own prompt is shorter and better tuned than the generic Codex one.
fn dsv41_model_messages() -> ModelMessages {
    ModelMessages {
        instructions_template: Some(DEEPSEEK_INSTRUCTIONS.into()),
        ..Default::default()
    }
}

#[cfg(test)]
#[path = "model_info_tests.rs"]
mod tests;
