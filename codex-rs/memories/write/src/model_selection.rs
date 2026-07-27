use codex_core::config::Config;
use codex_model_provider::ModelProvider;
use codex_model_provider::provider_uses_first_party_auth_path;

const OPENAI_PROVIDER_ID: &str = "openai";

#[derive(Clone, Copy)]
pub(crate) enum MemoryPhase {
    Extraction,
    Consolidation,
}

fn uses_provider_preferred_memory_model(config: &Config, provider: &dyn ModelProvider) -> bool {
    let info = provider.info();
    if info.is_amazon_bedrock() || info.is_gcp() {
        return true;
    }

    info.is_openai()
        && config.model_provider_id == OPENAI_PROVIDER_ID
        && provider_uses_first_party_auth_path(info)
        && info.include_internal_metadata
        && info.env_base_url.is_none()
}

pub(crate) fn resolve_memory_model(
    config: &Config,
    provider: &dyn ModelProvider,
    current_model: &str,
    phase: MemoryPhase,
) -> String {
    let configured_model = match phase {
        MemoryPhase::Extraction => config.memories.extract_model.as_ref(),
        MemoryPhase::Consolidation => config.memories.consolidation_model.as_ref(),
    };
    if let Some(configured_model) = configured_model {
        return configured_model.clone();
    }

    if !uses_provider_preferred_memory_model(config, provider) {
        return current_model.to_string();
    }

    match phase {
        MemoryPhase::Extraction => provider.memory_extraction_preferred_model(),
        MemoryPhase::Consolidation => provider.memory_consolidation_preferred_model(),
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_model_provider::create_model_provider;
    use codex_model_provider_info::AMAZON_BEDROCK_GPT_5_6_LUNA_MODEL_ID;
    use codex_model_provider_info::AMAZON_BEDROCK_GPT_5_6_TERRA_MODEL_ID;
    use codex_model_provider_info::AMAZON_BEDROCK_PROVIDER_ID;
    use codex_model_provider_info::AMAZON_BEDROCK_RUNTIME_GLOBAL_GPT_5_6_LUNA_MODEL_ID;
    use codex_model_provider_info::AMAZON_BEDROCK_RUNTIME_GLOBAL_GPT_5_6_TERRA_MODEL_ID;
    use codex_model_provider_info::AMAZON_BEDROCK_RUNTIME_PROVIDER_ID;
    use codex_model_provider_info::GCP_PROVIDER_ID;
    use codex_model_provider_info::ModelProviderInfo;
    use codex_model_provider_info::OPENAI_PROVIDER_NAME;
    use core_test_support::load_default_config_for_test;
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;

    #[tokio::test]
    async fn resolve_memory_model_uses_first_party_provider_defaults() {
        let home = TempDir::new().expect("tempdir");
        let mut config = load_default_config_for_test(&home).await;
        let current_model = "current-session-model";

        let openai_provider = create_model_provider(
            ModelProviderInfo::create_openai_provider(/*base_url*/ None),
            /*auth_manager*/ None,
        );
        assert_eq!(
            resolve_memory_model(
                &config,
                openai_provider.as_ref(),
                current_model,
                MemoryPhase::Extraction,
            ),
            openai_provider.memory_extraction_preferred_model()
        );
        assert_eq!(
            resolve_memory_model(
                &config,
                openai_provider.as_ref(),
                current_model,
                MemoryPhase::Consolidation,
            ),
            openai_provider.memory_consolidation_preferred_model()
        );

        config.model_provider_id = AMAZON_BEDROCK_PROVIDER_ID.to_string();
        let bedrock_provider = create_model_provider(
            ModelProviderInfo::create_amazon_bedrock_provider(/*aws*/ None),
            /*auth_manager*/ None,
        );
        assert_eq!(
            resolve_memory_model(
                &config,
                bedrock_provider.as_ref(),
                current_model,
                MemoryPhase::Extraction,
            ),
            AMAZON_BEDROCK_GPT_5_6_LUNA_MODEL_ID
        );
        assert_eq!(
            resolve_memory_model(
                &config,
                bedrock_provider.as_ref(),
                current_model,
                MemoryPhase::Consolidation,
            ),
            AMAZON_BEDROCK_GPT_5_6_TERRA_MODEL_ID
        );

        config.model_provider_id = AMAZON_BEDROCK_RUNTIME_PROVIDER_ID.to_string();
        let bedrock_runtime_provider = create_model_provider(
            ModelProviderInfo::create_amazon_bedrock_runtime_provider(/*aws*/ None),
            /*auth_manager*/ None,
        );
        assert_eq!(
            resolve_memory_model(
                &config,
                bedrock_runtime_provider.as_ref(),
                current_model,
                MemoryPhase::Extraction,
            ),
            AMAZON_BEDROCK_RUNTIME_GLOBAL_GPT_5_6_LUNA_MODEL_ID
        );
        assert_eq!(
            resolve_memory_model(
                &config,
                bedrock_runtime_provider.as_ref(),
                current_model,
                MemoryPhase::Consolidation,
            ),
            AMAZON_BEDROCK_RUNTIME_GLOBAL_GPT_5_6_TERRA_MODEL_ID
        );

        config.model_provider_id = GCP_PROVIDER_ID.to_string();
        let gcp_provider = create_model_provider(
            ModelProviderInfo::create_gcp_provider(),
            /*auth_manager*/ None,
        );
        assert_eq!(
            resolve_memory_model(
                &config,
                gcp_provider.as_ref(),
                current_model,
                MemoryPhase::Extraction,
            ),
            gcp_provider.memory_extraction_preferred_model()
        );
        assert_eq!(
            resolve_memory_model(
                &config,
                gcp_provider.as_ref(),
                current_model,
                MemoryPhase::Consolidation,
            ),
            gcp_provider.memory_consolidation_preferred_model()
        );
    }

    #[tokio::test]
    async fn resolve_memory_model_uses_current_model_for_custom_and_spoofed_openai_providers() {
        let home = TempDir::new().expect("tempdir");
        let mut config = load_default_config_for_test(&home).await;
        let current_model = "custom-model";

        config.model_provider_id = "third-party".to_string();
        let custom_provider = create_model_provider(
            ModelProviderInfo {
                name: "Third Party".to_string(),
                base_url: Some("https://third-party.example.com/v1".to_string()),
                env_key: Some("THIRD_PARTY_API_KEY".to_string()),
                ..ModelProviderInfo::default()
            },
            /*auth_manager*/ None,
        );
        assert_eq!(
            resolve_memory_model(
                &config,
                custom_provider.as_ref(),
                current_model,
                MemoryPhase::Extraction,
            ),
            current_model
        );
        assert_eq!(
            resolve_memory_model(
                &config,
                custom_provider.as_ref(),
                current_model,
                MemoryPhase::Consolidation,
            ),
            current_model
        );

        // A third-party gateway named "OpenAI" must not receive built-in OpenAI defaults.
        config.model_provider_id = "openai-gateway".to_string();
        let spoofed_openai = create_model_provider(
            ModelProviderInfo {
                name: OPENAI_PROVIDER_NAME.to_string(),
                base_url: Some("https://gateway.example.com/v1".to_string()),
                requires_openai_auth: true,
                ..ModelProviderInfo::default()
            },
            /*auth_manager*/ None,
        );
        assert_eq!(
            resolve_memory_model(
                &config,
                spoofed_openai.as_ref(),
                current_model,
                MemoryPhase::Extraction,
            ),
            current_model
        );
        assert_eq!(
            resolve_memory_model(
                &config,
                spoofed_openai.as_ref(),
                current_model,
                MemoryPhase::Consolidation,
            ),
            current_model
        );

        // Explicit phase overrides always take precedence.
        config.memories.extract_model = Some("explicit-extract".to_string());
        config.memories.consolidation_model = Some("explicit-consolidate".to_string());
        assert_eq!(
            resolve_memory_model(
                &config,
                spoofed_openai.as_ref(),
                current_model,
                MemoryPhase::Extraction,
            ),
            "explicit-extract"
        );
        assert_eq!(
            resolve_memory_model(
                &config,
                spoofed_openai.as_ref(),
                current_model,
                MemoryPhase::Consolidation,
            ),
            "explicit-consolidate"
        );
    }
}
