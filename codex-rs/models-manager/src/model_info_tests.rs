use super::*;
use crate::ModelsManagerConfig;
use codex_prompts::render_model_instructions;
use codex_protocol::config_types::Personality;
use codex_protocol::openai_models::ApplyPatchToolType;
use codex_protocol::openai_models::ApprovalMessages;
use codex_protocol::openai_models::AppsMessages;
use codex_protocol::openai_models::AutoReviewMessages;
use codex_protocol::openai_models::CollaborationModeMessages;
use codex_protocol::openai_models::ConfirmationPolicies;
use codex_protocol::openai_models::GranularApprovalMessages;
use codex_protocol::openai_models::GuardianV2ModelConfig;
use codex_protocol::openai_models::ModelTokenBudgetConfig;
use codex_protocol::openai_models::MultiAgentMessages;
use codex_protocol::openai_models::MultiAgentModeMessages;
use codex_protocol::openai_models::MultiAgentRoleMessages;
use codex_protocol::openai_models::MultiAgentToolMessages;
use codex_protocol::openai_models::PermissionMessages;
use codex_protocol::openai_models::ToolMessage;
use codex_protocol::openai_models::ToolMessages;
use codex_protocol::openai_models::ToolMode;
use pretty_assertions::assert_eq;

fn config_with_personality(personality: Option<Personality>) -> ModelsManagerConfig {
    ModelsManagerConfig {
        personality,
        ..Default::default()
    }
}

#[test]
fn base_instruction_override_is_literal_and_preserves_catalog_messages() {
    let override_instructions = "override {{ personality }}\n# Personality\nKeep me";
    let persistent_instructions = "Follow up on the active task.";
    let async_message_description = "Catalog async message description.";
    let mut model = model_info_from_slug("unknown-model");
    let approvals = ApprovalMessages {
        on_request: Some("user approvals".into()),
        on_request_auto_review: Some("auto approvals".into()),
        never: Some("never approvals".into()),
        unless_trusted: Some("unless-trusted approvals".into()),
        granular: Some(GranularApprovalMessages {
            intro: Some("Catalog: {{ policy }}".into()),
            prompted_categories: Some("Allowed: {{ categories }}".into()),
            rejected_categories: Some("Denied: {{ categories }}".into()),
        }),
        ..Default::default()
    };
    let collaboration_modes = CollaborationModeMessages {
        initial: Some("initial instructions".into()),
        default: Some("default instructions".into()),
        plan: Some("plan instructions".into()),
    };
    let auto_review = AutoReviewMessages {
        deny_threshold_basis_points: None,
        policy: Some("review policy".into()),
        policy_template: Some("review policy template".into()),
        node_repl_policy: None,
        rejection_instructions: Some("rejection instructions".into()),
        timeout_instructions: Some("".into()),
    };
    let permissions = PermissionMessages {
        danger_full_access: Some("danger".into()),
        workspace_write: Some("".into()),
        read_only: None,
        approved_prefixes: None,
        ..PermissionMessages::default()
    };
    let multi_agent = MultiAgentMessages {
        role: Some(MultiAgentRoleMessages {
            root: Some("root base".into()),
            subagent: Some("subagent base".into()),
        }),
        mode: Some(MultiAgentModeMessages {
            explicit: Some("explicit mode".into()),
            proactive: Some("proactive mode".into()),
            hint_text: Some("mode hint".into()),
        }),
    };
    let token_budget = ModelTokenBudgetConfig {
        enabled: false,
        use_history_notes_extension: false,
        reminder_threshold_tokens: 128,
        reminder_message_template: "budget reminder".into(),
        guidance_message: "budget guidance".into(),
        auto_compact_fallback_prompt: "compact prompt".into(),
        auto_compact_fallback_buffer_tokens: 64,
    };
    let guardian_v2 = GuardianV2ModelConfig {
        classifier_instructions: Some("Guardian experiment".into()),
        ..Default::default()
    };
    let confirmation_policies = ConfirmationPolicies {
        browser_use: Some("# Browser policy\n\n{{literal_markdown}}\n".into()),
        computer_use: Some("  # Native policy\r\n\n${native_markdown}\n".into()),
    };
    let mut messages = ModelMessages {
        apps: Some(AppsMessages {
            usage_instructions: Some("Catalog Apps instructions.".into()),
        }),
        plugins: None,
        content_filter_guidance: None,
        persistent_instructions: Some(persistent_instructions.into()),
        persistent_turn_budget: None,
        tools: Some(ToolMessages {
            send_user_message_async: Some(ToolMessage {
                description: Some(async_message_description.into()),
                ..Default::default()
            }),
            multi_agent: Some(MultiAgentToolMessages {
                spawn_agent: Some(ToolMessage {
                    description: Some("Catalog spawn description.".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        instructions_template: Some("template".into()),
        approvals: Some(approvals),
        collaboration_modes: Some(collaboration_modes),
        auto_review: Some(auto_review),
        permissions: Some(permissions),
        multi_agent: Some(multi_agent),
        token_budget: Some(token_budget),
        confirmation_policies: Some(confirmation_policies),
        guardian_v2: Some(guardian_v2),
    };
    model.model_messages = Some(messages.clone());
    let config = ModelsManagerConfig {
        base_instructions: Some(override_instructions.to_string()),
        personality: Some(Personality::None),
        ..Default::default()
    };

    let updated = with_config_overrides(model, &config);

    messages.instructions_template = Some(override_instructions.into());
    assert_eq!(updated.model_messages, Some(messages));
    assert_eq!(render_model_instructions(&updated), override_instructions);
}

#[test]
fn personality_none_strips_catalog_instruction_sources_through_the_next_h1() {
    let config = config_with_personality(Some(Personality::None));
    for (instructions, expected) in [
        (
            "Intro\n\n# Personality\n\nRemove me\n\n## Writing Style\n\nRemove me too\n\n# Safety\n\nKeep me",
            "Intro\n\n# Safety\n\nKeep me",
        ),
        ("Intro\n\n# Personality\n\nRemove me", "Intro\n\n"),
        (
            "Intro\n\n## Personality\n\nKeep me",
            "Intro\n\n## Personality\n\nKeep me",
        ),
        (
            "Intro\n\n# Personality \n\nKeep me",
            "Intro\n\n# Personality \n\nKeep me",
        ),
        (
            "Intro\r\n\r\n# Personality\r\n\r\nRemove me\r\n\r\n## Writing Style\r\n\r\nRemove me too\r\n\r\n# General\r\n\r\nKeep me",
            "Intro\r\n\r\n# General\r\n\r\nKeep me",
        ),
    ] {
        let mut messages = ModelMessages {
            instructions_template: Some(instructions.into()),
            persistent_instructions: Some("".into()),
            tools: Some(ToolMessages {
                send_user_message_async: Some(ToolMessage {
                    description: Some("".into()),
                    ..Default::default()
                }),
                multi_agent: Some(MultiAgentToolMessages {
                    spawn_agent: Some(ToolMessage {
                        description: Some("".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            approvals: Some(ApprovalMessages {
                on_request: Some("user approvals".into()),
                on_request_auto_review: None,
                never: None,
                unless_trusted: None,
                granular: None,
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut model = model_info_from_slug("unknown-model");
        model.model_messages = Some(messages.clone());

        let updated = with_config_overrides(model, &config);

        messages.instructions_template = Some(expected.into());
        assert_eq!(updated.model_messages, Some(messages));
    }
}

#[test]
fn baked_personality_section_is_preserved_without_explicit_none() {
    let instructions = "Intro\n# Personality\nKeep me\n# General\nKeep me too";
    let configs = [
        config_with_personality(/*personality*/ None),
        config_with_personality(Some(Personality::Friendly)),
        config_with_personality(Some(Personality::Pragmatic)),
    ];

    for config in configs {
        let mut model = model_info_from_slug("unknown-model");
        model
            .model_messages
            .as_mut()
            .expect("fallback model messages")
            .instructions_template = Some(instructions.into());

        assert_eq!(
            render_model_instructions(&with_config_overrides(model, &config)),
            instructions
        );
    }
}

#[test]
fn explicit_empty_base_instructions_stay_empty_with_personality_none() {
    let mut model = model_info_from_slug("unknown-model");
    model
        .model_messages
        .as_mut()
        .expect("fallback model messages")
        .instructions_template = Some("Intro\n# Personality\nRemove me".into());
    let config = ModelsManagerConfig {
        base_instructions: Some(String::new()),
        personality: Some(Personality::None),
        ..Default::default()
    };

    let updated = with_config_overrides(model, &config);

    assert_eq!(
        updated
            .model_messages
            .as_ref()
            .and_then(|messages| messages.instructions_template.as_deref()),
        Some("")
    );
    assert_eq!(render_model_instructions(&updated), "");
}

#[test]
fn unknown_model_uses_builtin_instruction_template() {
    let model = model_info_from_slug("unknown-model");

    assert_eq!(render_model_instructions(&model), BASE_INSTRUCTIONS);
}

#[test]
fn multidex_dsv41_flash_uses_native_metadata() {
    let model = model_info_from_slug("DS v4.1 Flash 1214");

    assert_eq!(model.display_name, "DeepSeek v4.1 Flash (Local)");
    assert_eq!(model.context_window, Some(524_288));
    assert_eq!(model.max_context_window, Some(524_288));
    assert_eq!(model.auto_compact_token_limit(), Some(487_324));
    assert_eq!(model.usable_context_window(), Some(524_288));
    // Every 1214 route defaults to High.
    assert_eq!(model.default_reasoning_level, Some(ReasoningEffort::High));
    assert_eq!(
        model
            .supported_reasoning_levels
            .iter()
            .map(|preset| preset.effort.clone())
            .collect::<Vec<_>>(),
        vec![
            ReasoningEffort::Custom("off".to_string()),
            ReasoningEffort::Low,
            ReasoningEffort::High,
            ReasoningEffort::Max,
        ]
    );
    assert!(!model.supports_reasoning_summary_parameter);
    assert_eq!(model.default_reasoning_summary, ReasoningSummary::None);
    assert_eq!(model.tool_mode, Some(ToolMode::Direct));
    assert_eq!(
        model.apply_patch_tool_type,
        Some(ApplyPatchToolType::Freeform)
    );
    assert_eq!(model.input_modalities, vec![InputModality::Text]);
    assert!(model.include_skills_usage_instructions);
    assert!(!model.supports_search_tool);
}

#[test]
fn wafer_catalog_registers_only_standard_1017_checkpoint() {
    let models = multidex_model_catalog().models;
    let wafer: Vec<_> = models
        .iter()
        .filter(|m| m.display_name.contains("(Wafer)"))
        .collect();
    assert_eq!(wafer.len(), 1);
    assert_eq!(wafer[0].slug, "DeepSeek-V4.1-Flash-1214");
    assert_eq!(wafer[0].context_window, Some(524_288));
    assert_eq!(wafer[0].auto_compact_token_limit(), Some(520_092));
    assert_eq!(
        wafer[0].default_reasoning_level,
        Some(ReasoningEffort::High)
    );
    assert_eq!(
        model_info_from_slug("DeepSeek-V4.1-Flash-1214").display_name,
        "DeepSeek v4.1 Flash (Wafer)"
    );
}

#[test]
fn sail_catalog_registers_all_1214_tiers_with_asap_first() {
    let models = multidex_model_catalog().models;
    let sail: Vec<_> = models
        .iter()
        .filter(|model| SAIL_DSV41_FLASH.contains(&model.slug.as_str()))
        .collect();
    assert_eq!(
        sail.iter()
            .map(|model| model.slug.as_str())
            .collect::<Vec<_>>(),
        SAIL_DSV41_FLASH
    );
    for model in sail {
        assert_eq!(model.context_window, Some(524_288));
        assert_eq!(model.auto_compact_token_limit(), Some(520_092));
        assert_eq!(model.default_reasoning_level, Some(ReasoningEffort::High));
        assert_eq!(model.apply_patch_tool_type, None);
        assert_eq!(
            model_info_from_slug(&model.slug).display_name,
            model.display_name
        );
    }
}

#[test]
fn deepinfra_variants_share_the_512k_hosted_context_budget() {
    let models = multidex_model_catalog().models;
    let local = models
        .iter()
        .find(|model| model.slug == MULTIDEX_DSV41_FLASH)
        .unwrap();
    let deepinfra: Vec<_> = models
        .iter()
        .filter(|model| DEEPINFRA_DSV41_FLASH.contains(&model.slug.as_str()))
        .collect();
    assert_eq!(deepinfra.len(), 3);
    for model in deepinfra {
        assert_eq!(model.context_window, local.context_window);
        assert_eq!(model.auto_compact_token_limit(), Some(520_092));
        assert_eq!(model.default_reasoning_level, Some(ReasoningEffort::High));
        assert_eq!(model.apply_patch_tool_type, None);
        assert_eq!(
            model
                .supported_reasoning_levels
                .iter()
                .map(|level| level.effort.clone())
                .collect::<Vec<_>>(),
            vec![
                ReasoningEffort::None,
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::Max,
            ]
        );
    }
}

#[test]
fn multidex_catalog_makes_the_local_model_selectable_without_replacing_codex_models() {
    let catalog = multidex_model_catalog();
    let model = catalog
        .models
        .iter()
        .find(|model| model.slug == MULTIDEX_DSV41_FLASH)
        .expect("MultiDex model is included in the picker catalog");

    assert_eq!(model.visibility, ModelVisibility::List);
    assert!(model.service_tiers.is_empty());
    assert!(
        catalog
            .models
            .iter()
            .any(|model| model.slug != MULTIDEX_DSV41_FLASH)
    );
}

#[test]
fn dsv41_flash_uses_deepseek_harness_prompt() {
    let local = model_info_from_slug(MULTIDEX_DSV41_FLASH);
    let openrouter = model_info_from_slug(OPENROUTER_DSV41_FLASH);

    for model in [&local, &openrouter] {
        assert_eq!(
            render_model_instructions(model),
            DEEPSEEK_INSTRUCTIONS,
            "{} must use the DeepSeek Harness prompt",
            model.slug
        );
    }
    assert_eq!(openrouter.slug, "deepseek/deepseek-v4.1-flash-1214");
    assert_eq!(openrouter.context_window, Some(524_288));
    assert_eq!(
        openrouter.default_reasoning_level,
        Some(ReasoningEffort::High)
    );
    assert!(openrouter.supports_reasoning_summary_parameter);
    assert_eq!(openrouter.visibility, ModelVisibility::List);
    assert!(
        multidex_model_catalog()
            .models
            .iter()
            .any(|model| model.slug == OPENROUTER_DSV41_FLASH)
    );
}

#[test]
fn bundled_openai_models_exclude_endpoint_specific_models() {
    assert!(is_bundled_openai_model("gpt-5.6-sol"));
    assert!(!is_bundled_openai_model(MULTIDEX_DSV41_FLASH));
    assert!(!is_bundled_openai_model(OPENROUTER_DSV41_FLASH));
    assert!(!is_bundled_openai_model("openai/gpt-5.6-sol"));
}

#[test]
fn lithos_variants_use_1017_instructions_without_fallback_metadata() {
    for slug in LITHOS_DSV41_FLASH {
        let model = model_info_from_slug(slug);
        assert_eq!(model.slug, slug);
        assert!(model.display_name.starts_with("DeepSeek v4.1 Flash"));
        assert_eq!(render_model_instructions(&model), DEEPSEEK_INSTRUCTIONS);
        assert_eq!(model.default_reasoning_level, Some(ReasoningEffort::High));
        assert_eq!(model.context_window, Some(524_288));
        assert_eq!(model.auto_compact_token_limit(), Some(520_092));
        assert!(!model.supports_reasoning_summary_parameter);
        assert!(model.service_tiers.is_empty());
    }
}

#[test]
fn multidex_runtime_capability_uses_only_matching_positive_local_budget() {
    assert_eq!(
        super::multidex_runtime_context_budget(
            r#"{"model":"DS v4.1 Flash 1214","context_window":1048576,"max_prompt_tokens":999999}"#,
        ),
        Some((524_288, 524_288))
    );
    assert_eq!(
        super::multidex_runtime_context_budget(
            r#"{"model":"DS v4.1 Flash 1214","context_window":294912,"max_prompt_tokens":262144}"#,
        ),
        Some((294_912, 262_144))
    );
    assert_eq!(
        super::multidex_runtime_context_budget(r#"{"model":"other","context_window":262144}"#,),
        None
    );
    assert_eq!(
        super::multidex_runtime_context_budget(
            r#"{"model":"DS v4.1 Flash 1214","context_window":0}"#,
        ),
        None
    );
    assert_eq!(
        super::multidex_runtime_context_budget(
            r#"{"model":"DS v4.1 Flash 1214","context_window":262144,"max_prompt_tokens":999999}"#,
        ),
        Some((262_144, 262_144))
    );
}

#[test]
fn hosted_deepseek_keeps_512k_with_a_smaller_local_snapshot() {
    let local_snapshot =
        r#"{"model":"DS v4.1 Flash 1214","context_window":294912,"max_prompt_tokens":262144}"#;
    let local = super::with_local_runtime_snapshot(
        super::multidex_dsv41_flash_model_info(),
        local_snapshot,
    );
    assert_eq!(local.context_window, Some(294_912));
    assert_eq!(local.auto_compact_token_limit(), Some(257_948));

    for slug in [
        OPENROUTER_DSV41_FLASH,
        WAFER_DSV41_FLASH,
        SAIL_DSV41_FLASH_MODEL_ID,
        SAIL_DSV41_FLASH_BALANCED_MODEL_ID,
        SAIL_DSV41_FLASH_FLEX_MODEL_ID,
        DEEPINFRA_DSV41_FLASH[0],
        DEEPINFRA_DSV41_FLASH[1],
        DEEPINFRA_DSV41_FLASH[2],
        LITHOS_DSV41_FLASH[0],
        LITHOS_DSV41_FLASH[1],
        LITHOS_DSV41_FLASH[2],
    ] {
        let model = super::with_local_runtime_snapshot(model_info_from_slug(slug), local_snapshot);
        assert_eq!(model.context_window, Some(524_288), "{slug}");
        assert_eq!(model.max_context_window, Some(524_288), "{slug}");
        assert_eq!(model.auto_compact_token_limit(), Some(520_092), "{slug}");
    }
}

#[test]
fn flash_512k_and_openai_budgets_are_model_specific() {
    let mut openai = model_info_from_slug("gpt-6.2-sol");
    openai.context_window = Some(262_144);
    let config = ModelsManagerConfig::default();
    let openai_window = with_config_overrides(openai.clone(), &config).usable_context_window();
    for slug in DEEPINFRA_DSV41_FLASH {
        let flash = with_config_overrides(model_info_from_slug(slug), &config);
        assert_eq!(flash.usable_context_window(), Some(524_288));
        assert!(flash.auto_compact_token_limit().unwrap() > 400_000);
        let switched_back = with_config_overrides(openai.clone(), &config);
        assert_eq!(switched_back.usable_context_window(), openai_window);
        assert!(switched_back.auto_compact_token_limit().unwrap() < 400_000);
    }
}

#[test]
fn deepseek_without_local_snapshot_clamps_oversized_config_override() {
    let config = ModelsManagerConfig {
        model_context_window: Some(1_000_000),
        ..Default::default()
    };
    for slug in [
        MULTIDEX_DSV41_FLASH,
        WAFER_DSV41_FLASH,
        DEEPINFRA_DSV41_FLASH[0],
        DEEPINFRA_DSV41_FLASH[1],
        DEEPINFRA_DSV41_FLASH[2],
        OPENROUTER_DSV41_FLASH,
    ] {
        let model = with_config_overrides(model_info_from_slug(slug), &config);
        assert_eq!(model.context_window, Some(524_288), "{slug}");
    }
}

#[test]
fn model_context_window_override_clamps_to_max_context_window() {
    let mut model = model_info_from_slug("unknown-model");
    model.context_window = Some(273_000);
    model.max_context_window = Some(400_000);
    let config = ModelsManagerConfig {
        model_context_window: Some(500_000),
        ..Default::default()
    };

    let updated = with_config_overrides(model.clone(), &config);
    let mut expected = model;
    expected.context_window = Some(400_000);

    assert_eq!(updated, expected);
}

#[test]
fn model_context_window_uses_model_value_without_override() {
    let mut model = model_info_from_slug("unknown-model");
    model.context_window = Some(273_000);
    model.max_context_window = Some(400_000);
    let config = ModelsManagerConfig::default();

    let updated = with_config_overrides(model.clone(), &config);

    assert_eq!(updated, model);
}
