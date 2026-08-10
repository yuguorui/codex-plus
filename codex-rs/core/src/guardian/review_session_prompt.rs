//! Captures synchronous evidence once for the common preparation pass.
//! Reviewer-history token measurement is needed only for captured images.

use codex_guardian_context::ElasticBudgetConfig;
use codex_guardian_context::TranscriptSelection;
use codex_guardian_reviewer::GuardianPromptItems;
use codex_protocol::models::ImageDetail;
use codex_protocol::models::ImageReference;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::CatalogModel;
use codex_protocol::openai_models::InputModality;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelOrigin;
use codex_tools::normalize_output_image_detail;
use std::borrow::Cow;
use std::sync::Arc;
use tracing::warn;

use super::super::ApprovalRequestReasons;
use super::super::GuardianApprovalRequest;
use super::super::GuardianReviewContext;
use super::super::prompt::CollectedGuardianPrompt;
use super::super::prompt::GuardianPromptMode;
use super::super::prompt::GuardianTranscriptHistory;
use super::super::prompt::collect_guardian_prompt_items_with_parent_turn;
use super::GuardianReviewSession;
use super::GuardianReviewSessionParams;
use crate::config::Config;
use crate::context::ContextualUserFragment;
use crate::context::GuardianExtensionApproval;
use crate::context_manager::ContextManager;
use crate::image_preparation::ImagePreparationMode;
use crate::image_preparation::resize_image;
use crate::session::session::Session;

const GUARDIAN_MAX_APPROVAL_REASON_TOKENS: usize = 512;

pub(super) async fn build_guardian_prompt_items(
    params: &GuardianReviewSessionParams,
    reviewer: &GuardianReviewSession,
    model_info: &CatalogModel,
    reviewer_history: &ContextManager,
    history: GuardianTranscriptHistory<'_>,
    mode: GuardianPromptMode,
    reviewed_node_repl_evidence_sequence: u64,
) -> anyhow::Result<GuardianPromptItems> {
    let collected = collect_prompt(
        &params.parent_session,
        &params.parent_context,
        &params.reasons,
        &params.request,
        &params.spawn_config,
        history,
        reviewed_node_repl_evidence_sequence,
    )
    .await?;
    compose_prompt(
        &params.spawn_config,
        &reviewer.session,
        model_info,
        reviewer_history,
        Cow::Owned(collected),
        mode,
    )
    .await
}

pub(in crate::guardian) async fn collect_prompt(
    parent: &Session,
    context: &GuardianReviewContext,
    reasons: &ApprovalRequestReasons,
    request: &GuardianApprovalRequest,
    config: &Config,
    history: GuardianTranscriptHistory<'_>,
    reviewed_sequence: u64,
) -> anyhow::Result<CollectedGuardianPrompt> {
    let selected_tool_names = config
        .guardian_sync_elastic_budget
        .as_ref()
        .map_or(&[][..], ElasticBudgetConfig::selected_exec_tools);
    let select_exec_output = |output: &ResponseItem| {
        parent
            .services
            .executed_tool_calls
            .exec_output_matches(output, selected_tool_names)
    };
    let mut collected = collect_guardian_prompt_items_with_parent_turn(
        parent,
        history,
        Some(context),
        reasons.clone(),
        request.clone(),
        (!selected_tool_names.is_empty()).then_some(&select_exec_output),
        reviewed_sequence,
    )
    .await?;
    collected.profile.transcript_format = config.guardian_transcript_mode;
    Ok(collected)
}

pub(in crate::guardian) async fn compose_prompt(
    config: &Config,
    reviewer: &Session,
    model_info: &CatalogModel,
    reviewer_history: &ContextManager,
    collected: Cow<'_, CollectedGuardianPrompt>,
    mode: GuardianPromptMode,
) -> anyhow::Result<GuardianPromptItems> {
    let context_window = model_info.resolved_context_window().map(|supported| {
        config
            .model_context_window
            .unwrap_or(supported)
            .min(supported)
            .saturating_mul(model_info.effective_context_window_percent.clamp(0, 100))
            / 100
    });
    let context_window =
        context_window.filter(|limit| *limit > 0 && model_info.origin != ModelOrigin::Synthetic);
    let image_mode = ImagePreparationMode::for_model(&config.features, model_info);
    let history_tokens = if context_window.is_some() && collected.sections.has_images() {
        let base_instructions = reviewer.get_base_instructions().await;
        reviewer_history
            .estimate_token_count_with_base_instructions(&base_instructions)
            .unwrap_or(i64::MAX)
            .max(reviewer.get_total_token_usage().await)
    } else {
        i64::MAX
    };
    let image_preparer = ReviewImagePreparer {
        model_info,
        mode: image_mode,
    };
    let extension_approval = collected.extension_approval.clone();
    let extension_action_intro = extension_approval.as_ref().map(|_| {
        let (selection, _) = mode.select(
            collected.sections.transcript_entries(),
            collected.history_version,
        );
        match selection {
            TranscriptSelection::Full(_) => "The Codex agent has requested the following action:\n",
            TranscriptSelection::Delta { .. } => {
                "The Codex agent has requested the following next action:\n"
            }
        }
    });
    let history_version = collected.history_version;
    let sequence = collected.node_repl_evidence_sequence;
    let (sections, profile, session_id) = match collected {
        Cow::Owned(CollectedGuardianPrompt {
            sections,
            ref profile,
            ref session_id,
            ..
        }) => (Cow::Owned(sections), profile, session_id),
        Cow::Borrowed(prompt) => (
            Cow::Borrowed(&prompt.sections),
            &prompt.profile,
            &prompt.session_id,
        ),
    };
    let mut prompt_items = codex_guardian_reviewer::compose_guardian_prompt_with_preparation(
        sections,
        profile,
        mode,
        history_version,
        session_id,
        sequence,
        codex_guardian_context::SyncPreparation {
            elastic: config.guardian_sync_elastic_budget.as_ref(),
            reviewer_history: reviewer_history.annotated_items(),
            context_window,
            history_tokens,
            supports_images: model_info.input_modalities.contains(&InputModality::Image),
            image_preparer: &image_preparer,
            estimate_tokens: crate::context_manager::estimate_item_token_count,
        },
    )
    .await?;
    if let Some(extension_action_intro) = extension_action_intro
        && let Some(extension_approval) = extension_approval
    {
        prompt_items
            .context
            .push_user_text(extension_action_intro.to_string());
        prompt_items
            .context
            .push_user_text(">>> APPROVAL REQUEST START\n".to_string());
        if let Some(reason) = extension_approval.reason {
            let reason =
                codex_guardian_context::truncate_text(&reason, GUARDIAN_MAX_APPROVAL_REASON_TOKENS);
            prompt_items
                .context
                .push_user_text("Retry reason:\n".to_string());
            prompt_items.context.push_user_text(format!("{reason}\n\n"));
        }
        prompt_items.context.push_user_text(
            "Review the complete content-addressed extension action with `read_guardian_approval_artifact`. Continue reading from each returned offset until the artifact is complete, then assess that exact action.\n"
                .to_string(),
        );
        prompt_items.context.push_user_text(
            GuardianExtensionApproval::new(
                &extension_approval.tool_name,
                &extension_approval.sha256,
                extension_approval.byte_len,
            )
            .render()
            .into_text()
            .unwrap_or_default(),
        );
        prompt_items
            .context
            .push_user_text(">>> APPROVAL REQUEST END\n".to_string());
    }
    Ok(prompt_items)
}

struct ReviewImagePreparer<'a> {
    model_info: &'a ModelInfo,
    mode: ImagePreparationMode,
}

impl codex_guardian_context::SyncImagePreparer for ReviewImagePreparer<'_> {
    fn prepare<'image>(
        &self,
        image: &'image ImageReference,
        detail: &mut Option<ImageDetail>,
    ) -> Option<Cow<'image, ImageReference>> {
        *detail = match normalize_output_image_detail(self.model_info, *detail) {
            _ if self.mode.unified_budget => Some(ImageDetail::Original),
            Some(ImageDetail::Low) => Some(ImageDetail::High),
            detail => detail,
        };
        match image {
            ImageReference::Inline { image_url } => {
                match resize_image(image_url, detail, self.mode) {
                    Ok(Some(prepared)) => Some(Cow::Owned(ImageReference::Inline {
                        image_url: Arc::from(prepared.into_data_url()),
                    })),
                    Ok(None) => Some(Cow::Borrowed(image)),
                    Err(error) => {
                        warn!(%error, "failed to prepare guardian review image");
                        None
                    }
                }
            }
            ImageReference::File { .. } => Some(Cow::Borrowed(image)),
        }
    }
}
