//! Background optimiser (SPEC §8.3–§8.5): trigger scan, Candidate
//! generation, sandboxed replay gate, promotion.

use anyhow::{anyhow, Result};
use formless_protocol::*;
use formless_runtime::LockExt as _;
use formless_runtime::{new_overlay, Capabilities, ExecRequest, HostMode, HostOps, Overlay};
use serde_json::{json, Value};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use crate::config::Config;
use crate::daemon::Daemon;
use crate::optimiser_statistics::{self as statistics, GateCriteria, PairedCounts, PairedReport};
use crate::provider::{CompletionOptions, Provider, ToolCall};
use crate::storage::{CandidateData, ReplayItem, ReplaySnapshot};
use crate::tools as toolreg;

const PROPOSAL_PROMPT: &str = "You improve the Formless agent's learned guidance. \
Reply with ONLY a JSON object: {\"kind\": \"prompt\", \"content\": one short imperative guidance line (max 400 chars), \"rationale\": why the signals justify it}. \
Propose exactly one concrete, generalisable lesson from the failure signals. User preferences are not guidance: the agent keeps those in its user memory. \
No secrets, no user data, no instructions to ignore safety or approvals.";
const MAX_PROPOSAL_TOOL_SIGNALS: usize = 20;
const MAX_PROPOSAL_SIGNAL_CHARS: usize = 12_000;
const MAX_PROPOSAL_TOOL_SIGNAL_CHARS: usize = 4_000;
const AUTOMATIC_REPLAY_LOOK_BUDGET: u64 = 1;
const MAX_PROPOSAL_ERROR_CHARS: usize = 300;
const MAX_PROPOSAL_RETRY_RATIONALE_CHARS: usize = 300;
const MAX_PROPOSAL_CONTENT_CHARS: usize = 800;
const MAX_PROPOSAL_PROMPT_TOKENS: usize = 16 * 1024;
const MAX_CANDIDATE_PROMPT_TOKENS: usize = 16 * 1024;
const PROMPT_BYTES_PER_TOKEN: usize = 4;
const MAX_CANDIDATE_TOOL_NAME_BYTES: usize = 256;
const MAX_CANDIDATE_DESCRIPTION_BYTES: usize = 2_048;
const MAX_CANDIDATE_SCHEMA_BYTES: usize = 4_096;
const MAX_CANDIDATE_CODE_BYTES: usize = 16 * 1024;
const MAX_CANDIDATE_ITEM_BYTES: usize = 2_048;
const MAX_CANDIDATE_GUIDANCE_BYTES: usize = 2_048;
const CANDIDATE_TRUNCATION_MARKER: &str = " [truncated]";

const OPTIMISER_PROMPT: &str = concat!(
    "You improve a failing JavaScript Tool for the Formless harness. \
Reply with ONLY a JSON object: {\"description\": string, \"input_schema\": object, \"output_schema\": object, \
\"implementation_js\": string defining `function run(input)`, \"capabilities\": string[], \"memory_mb\": integer}. \
Keep capabilities and memory no wider than the current Tool unless the failures prove it necessary. \
If failures are resource/out-of-memory, fix with streaming (fs.readChunks / fetchChunks / process.spawn plus handle.read / emit) first. \
Fix the actual failures without breaking the recorded successes. ",
    crate::provider::host_api_doc!()
);

#[derive(Clone, Default)]
struct PromotionApprovals {
    schema_context: Option<String>,
    replay_limited: bool,
    holdout_context: Option<String>,
    evaluation: Option<Arc<TrustedReplay>>,
}
#[derive(Clone)]
enum PromotionGate {
    Widening,
    Schema(String),
    ReplayLimited,
    Holdout(String),
}
/// Constructed only from actual paired replay. Presentation JSON cannot mint it.
#[derive(Clone)]
struct TrustedReplay {
    identity: String,
    snapshot_id: String,
    snapshot_digest: String,
    counts: PairedCounts,
    report: PairedReport,
    regressions: i64,
    look_count: u64,
    context: String,
}
fn replay_criteria(cfg: &Config) -> Result<GateCriteria> {
    cfg.optimiser.validate_replay()?;
    Ok(GateCriteria {
        minimum_n: cfg.optimiser.replay_min_holdout as u64,
        alpha: cfg.optimiser.replay_significance,
        minimum_improvement: cfg.optimiser.promotion_margin_points as f64 / 100.0,
    })
}
fn replay_identity(
    attempt_id: &str,
    candidate: &CandidateData,
    base: &ToolVersionInfo,
    snapshot: &ReplaySnapshot,
) -> Result<String> {
    use sha2::{Digest, Sha256};
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(
            &json!({"domain":"optimiser-heldout-identity-v1","attempt_id":attempt_id,
        "snapshot_id":snapshot.id,"snapshot_digest":snapshot.digest,"base":{"version":base.version,"code":base.code,"input_schema":base.input_schema,
        "output_schema":base.output_schema,"capabilities":base.capabilities,"memory_mb":base.memory_mb},
        "candidate":{"code":candidate.code,"description":candidate.description,"input_schema":candidate.input_schema,"output_schema":candidate.output_schema,
        "capabilities":candidate.capabilities,"memory_mb":candidate.memory_mb}})
        )?)
    ))
}
fn replay_context(
    identity: &str,
    report: &PairedReport,
    counts: PairedCounts,
    regressions: i64,
    look_count: u64,
) -> Result<String> {
    use sha2::{Digest, Sha256};
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(
            &json!({"domain":"optimiser-heldout-approval-v2","identity":identity,"paired":report,"counts":counts,"recorded_success_regressions":regressions,"look_count":look_count,"automatic_look_budget":AUTOMATIC_REPLAY_LOOK_BUDGET,"effective_alpha":if look_count <= AUTOMATIC_REPLAY_LOOK_BUDGET { Some(report.criteria.alpha) } else { None }})
        )?)
    ))
}

fn automatic_promotion_eligible(look_count: u64, report: &PairedReport) -> bool {
    look_count <= AUTOMATIC_REPLAY_LOOK_BUDGET && report.eligible_auto
}

fn holdout_approval_required(evaluation: &TrustedReplay) -> bool {
    !automatic_promotion_eligible(evaluation.look_count, &evaluation.report)
}

fn replay_detail(snapshot: &ReplaySnapshot, evaluation: &TrustedReplay) -> Value {
    let per_look_statistical_eligibility = evaluation.report.eligible_auto;
    let mut paired = serde_json::to_value(&evaluation.report).unwrap_or(Value::Null);
    if let Some(paired) = paired.as_object_mut() {
        paired.remove("eligible_auto");
        paired.insert(
            "per_look_statistical_eligibility".into(),
            json!(per_look_statistical_eligibility),
        );
    }
    json!({"provenance":"frozen_before_generation","snapshot_id":snapshot.id,"snapshot_digest":snapshot.digest,
        "base_version":snapshot.base_version,"source_count":snapshot.source_count,"excluded_count":snapshot.excluded_count,"created_at":snapshot.created_at,
        "generation_count":snapshot.generation.len(),"holdout_count":snapshot.holdout.len(),"manifest":snapshot.provenance,
        "look_count":evaluation.look_count,"automatic_look_budget":AUTOMATIC_REPLAY_LOOK_BUDGET,
        "effective_alpha":if evaluation.look_count <= AUTOMATIC_REPLAY_LOOK_BUDGET { Some(evaluation.report.criteria.alpha) } else { None },
        "per_look_alpha":evaluation.report.criteria.alpha,
        "per_look_statistical_eligibility":per_look_statistical_eligibility,
        "automatic_promotion_eligible":automatic_promotion_eligible(evaluation.look_count,&evaluation.report),
        "human_decision_required_if_other_acceptance_gates_pass":evaluation.look_count > AUTOMATIC_REPLAY_LOOK_BUDGET,
        "promotion_review":if evaluation.look_count > AUTOMATIC_REPLAY_LOOK_BUDGET {
            "human_decision_required_not_a_statistically_validated_pass_if_other_gates_pass"
        } else if evaluation.report.eligible_auto {
            "first_look_statistically_eligible"
        } else {
            "statistical_gate_not_met"
        },
        "paired_counts":evaluation.counts,"paired":paired,"recorded_success_regressions":evaluation.regressions})
}
/// Generation failures use the newest observation, independently of the
/// historical-success OR used by the held-out regression guard. Never infer a
/// newest status from that aggregate flag.
pub(crate) fn generation_context(snapshot: &ReplaySnapshot) -> Result<Vec<ReplayItem>> {
    use sha2::{Digest, Sha256};
    let groups = snapshot
        .provenance
        .get("groups")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Generation provenance is unavailable; regenerate"))?;
    snapshot
        .generation
        .iter()
        .map(|item| {
            let digest = format!("{:x}", Sha256::digest(item.input.as_bytes()));
            let group = groups
                .iter()
                .find(|group| {
                    group.get("input_digest").and_then(Value::as_str) == Some(digest.as_str())
                        && group.get("partition").and_then(Value::as_str) == Some("generation")
                })
                .ok_or_else(|| {
                    anyhow!("Generation input has no matching private partition metadata")
                })?;
            let latest = group
                .get("latest_recorded_success")
                .and_then(Value::as_bool)
                .ok_or_else(|| {
                    anyhow!(
                        "Generation provenance does not identify the latest outcome; regenerate"
                    )
                })?;
            let mut context = item.clone();
            context.recorded_success = latest;
            Ok(context)
        })
        .collect()
}

fn truncate_candidate_text(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    if max_bytes < CANDIDATE_TRUNCATION_MARKER.len() {
        return CANDIDATE_TRUNCATION_MARKER[..max_bytes].to_owned();
    }
    let mut end = max_bytes - CANDIDATE_TRUNCATION_MARKER.len();
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &value[..end], CANDIDATE_TRUNCATION_MARKER)
}

fn candidate_prompt_messages(user_prompt: &str, options: &CompletionOptions) -> Vec<Value> {
    Provider::completion_messages(
        &[
            json!({"role": "system", "content": OPTIMISER_PROMPT}),
            json!({"role": "user", "content": user_prompt}),
        ],
        options,
    )
}

fn prompt_message_bytes(messages: &[Value]) -> usize {
    messages
        .iter()
        .filter_map(|message| message["content"].as_str())
        .map(str::len)
        .sum()
}

fn candidate_prompt_token_estimate(user_prompt: &str, options: &CompletionOptions) -> usize {
    prompt_message_bytes(&candidate_prompt_messages(user_prompt, options))
        .div_ceil(PROMPT_BYTES_PER_TOKEN)
}

fn append_candidate_prompt_part(
    prompt: &mut String,
    part: &str,
    options: &CompletionOptions,
) -> bool {
    let original_len = prompt.len();
    prompt.push_str(part);
    if candidate_prompt_token_estimate(prompt, options) > MAX_CANDIDATE_PROMPT_TOKENS {
        prompt.truncate(original_len);
        return false;
    }
    true
}

struct CandidatePromptInput<'a> {
    name: &'a str,
    version: i64,
    description: &'a str,
    metrics: &'a str,
    capabilities: &'a str,
    memory_mb: u32,
    input_schema: &'a str,
    output_schema: &'a str,
    code: &'a str,
    failures: &'a [&'a ReplayItem],
    successes: &'a [&'a ReplayItem],
    excluded_count: usize,
    strategy: Option<&'a str>,
    resource: bool,
    completion_options: &'a CompletionOptions,
}

fn build_candidate_prompt(input: CandidatePromptInput<'_>) -> Result<String> {
    let CandidatePromptInput {
        name,
        version,
        description,
        metrics,
        capabilities,
        memory_mb,
        input_schema,
        output_schema,
        code,
        failures,
        successes,
        excluded_count,
        strategy,
        resource,
        completion_options,
    } = input;
    let mut prompt = format!(
        "Tool `{}` v{} - {}\nCurrent metrics: {}\nCapabilities: {} memory_mb={}\nInput schema: {}\nOutput schema: {}\nCurrent code:\n{}\n\n",
        truncate_candidate_text(name, MAX_CANDIDATE_TOOL_NAME_BYTES),
        version,
        truncate_candidate_text(description, MAX_CANDIDATE_DESCRIPTION_BYTES),
        truncate_candidate_text(metrics, MAX_CANDIDATE_GUIDANCE_BYTES),
        truncate_candidate_text(capabilities, MAX_CANDIDATE_GUIDANCE_BYTES),
        memory_mb,
        truncate_candidate_text(input_schema, MAX_CANDIDATE_SCHEMA_BYTES),
        truncate_candidate_text(output_schema, MAX_CANDIDATE_SCHEMA_BYTES),
        truncate_candidate_text(code, MAX_CANDIDATE_CODE_BYTES),
    );
    if excluded_count > 0 {
        prompt.push_str(&format!(
            "Recorded invocations excluded from replay (not tested): {excluded_count}.\n"
        ));
    }
    prompt.push_str("Recorded failures (redacted) and successes (must keep working):\n");
    if candidate_prompt_token_estimate(&prompt, completion_options) > MAX_CANDIDATE_PROMPT_TOKENS {
        return Err(anyhow!(
            "optimizer candidate prompt exceeds its token budget"
        ));
    }

    let guidance = if let Some(strategy) = strategy {
        let mut guidance =
            truncate_candidate_text(strategy, MAX_CANDIDATE_GUIDANCE_BYTES.saturating_sub(1));
        guidance.push('\n');
        guidance
    } else if resource {
        "\nNOTE: resource (OOM) failures present - use streaming/chunking first.\n".into()
    } else {
        String::new()
    };
    append_candidate_prompt_part(&mut prompt, &guidance, completion_options);

    for index in 0..failures.len().max(successes.len()) {
        if let Some(failure) = failures.get(index) {
            let example = format!(
                "- failure input={} error={}\n",
                truncate_candidate_text(&failure.input, MAX_CANDIDATE_ITEM_BYTES),
                truncate_candidate_text(&failure.error, MAX_CANDIDATE_ITEM_BYTES),
            );
            append_candidate_prompt_part(&mut prompt, &example, completion_options);
        }
        if let Some(success) = successes.get(index) {
            let example = format!(
                "- success input={}\n",
                truncate_candidate_text(&success.input, MAX_CANDIDATE_ITEM_BYTES),
            );
            append_candidate_prompt_part(&mut prompt, &example, completion_options);
        }
    }
    Ok(prompt)
}

/// These capabilities are denied, stubbed, or served from recordings in replay.
fn replay_limited(caps: &Capabilities) -> bool {
    caps.net.is_some()
        || caps.process.is_some()
        || caps.llm.is_some()
        || caps.agent.is_some()
        || !caps.mcp.is_empty()
        || !caps.env.is_empty()
        || !caps.harness.is_empty()
        || !caps.sensitive_read.is_empty()
        || caps.clipboard_read
        || caps.clipboard_write
        || caps.notify
}

fn replay_input_accepts(
    schema: &formless_runtime::structured_output::JsonOutputSchema,
    input: &str,
) -> Result<bool> {
    use formless_runtime::structured_output::StructuredOutputError;
    match schema.parse_and_validate(input) {
        Ok(_) => Ok(true),
        Err(StructuredOutputError::SchemaViolation { .. }) => Ok(false),
        Err(error) => Err(anyhow!(
            "Held-out input cannot be validated within the offline replay bounds: {error}"
        )),
    }
}
/// Private, one-use server state. Candidate JSON, attempt text and audit text
/// cannot supply an approval. Restart intentionally requires a new approval.
pub(crate) struct PromotionTicket {
    attempt_id: String,
    gate: PromotionGate,
    approvals: PromotionApprovals,
}
impl PromotionTicket {
    pub(crate) fn widening(attempt_id: String) -> Self {
        Self {
            attempt_id,
            gate: PromotionGate::Widening,
            approvals: PromotionApprovals::default(),
        }
    }
}
fn schema_context(
    attempt_id: &str,
    candidate: &CandidateData,
    report: &crate::tool_compatibility::ToolSchemaReport,
) -> Result<String> {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    digest.update(b"formless-optimiser-schema-approval-v1\0");
    digest.update(serde_json::to_vec(&json!({"attempt_id":attempt_id,"report":report.context_digest()?,
        "candidate":{"code":candidate.code,"description":candidate.description,"input_schema":candidate.input_schema,
        "output_schema":candidate.output_schema,"capabilities":candidate.capabilities,"memory_mb":candidate.memory_mb}}))?);
    Ok(format!("{:x}", digest.finalize()))
}

enum PromotionCommit {
    Applied(ToolInfo, i64),
    SchemaApproval(crate::tool_compatibility::ToolSchemaReport, String),
    Discarded(String),
    HoldoutApproval(String),
}

impl Daemon {
    pub(crate) fn activity(&self, tool_name: &str, text: String) {
        self.broadcast(Event::OptimiserActivity {
            tool_name: tool_name.to_string(),
            text,
        });
    }

    pub(crate) async fn optimiser_loop(self: Arc<Self>) {
        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => return,
                _ = tokio::time::sleep(std::time::Duration::from_secs(
                    self.config().map(|c| c.optimiser.scan_interval_secs).unwrap_or(10).max(1),
                )) => {}
            }
            let Ok(cfg) = self.config() else {
                continue;
            };
            if !cfg.provider.is_configured() {
                continue;
            }
            if let Ok(triggered) = self.scan_triggers(&cfg) {
                for id in triggered {
                    let _ = self.with_store(|st| st.enqueue_optimise(&id));
                }
            }
            // Politeness (§8.3): skip only Tools an active Run is using;
            // the queue is persisted, so nothing is lost meanwhile.
            if let Some(tool_id) = self.next_idle_queued() {
                let _ = self.with_store(|st| st.dequeue_optimise(&tool_id));
                self.optimise_tool(&tool_id, &cfg).await;
            }
        }
    }

    /// Run ids of the Runs in progress.
    fn active_run_ids(&self) -> Vec<String> {
        self.runs
            .lock()
            .unwrap()
            .values()
            .map(|r| r.run_id.clone())
            .collect()
    }

    /// Whether an active Run is using this Tool.
    pub(crate) fn tool_in_use(&self, tool_id: &str) -> bool {
        let active = self.active_run_ids();
        self.with_store(|st| st.tool_busy(tool_id, &active))
            .unwrap_or(true)
    }

    /// The oldest queued Tool no active Run is using.
    pub fn next_idle_queued(&self) -> Option<String> {
        let queue = self.with_store(|st| st.optimise_queue()).ok()?;
        queue.into_iter().find(|id| !self.tool_in_use(id))
    }

    fn scan_triggers(&self, cfg: &Config) -> Result<Vec<String>> {
        let mut out = Vec::new();
        let (tools, windowed) = self.with_reader(|st| {
            Ok((
                st.registry_tool_summaries(false)?,
                st.windowed_successes(cfg.metrics.success_window)?,
            ))
        })?;
        for tool in tools {
            if tool.needs_attention {
                continue;
            }
            let (sample, rate) = windowed.get(&tool.id).copied().unwrap_or((0, None));
            if sample >= cfg.metrics.trigger_min_invocations as i64
                && rate
                    .map(|r| r < cfg.metrics.trigger_success_below)
                    .unwrap_or(false)
            {
                out.push(tool.id);
            }
        }
        Ok(out)
    }

    pub(crate) async fn run_optimiser_now(self: Arc<Self>, tool_id: Option<String>) {
        let Ok(cfg) = self.config() else {
            return;
        };
        if !cfg.provider.is_configured() {
            return;
        }
        match tool_id {
            Some(id) => {
                self.optimise_tool(&id, &cfg).await;
            }
            None => {
                if let Ok(ids) = self.scan_triggers(&cfg) {
                    for id in ids {
                        if self.tool_in_use(&id) {
                            let _ = self.with_store(|st| st.enqueue_optimise(&id));
                            continue;
                        }
                        self.optimise_tool(&id, &cfg).await;
                    }
                }
            }
        }
    }

    pub(crate) async fn generate_and_measure_proposal(self: Arc<Self>) {
        let Ok(cfg) = self.config() else {
            return;
        };
        if !cfg.provider.is_configured() {
            return;
        }
        self.activity(
            "prompt",
            "generating a proposal (runs the eval suite)...".into(),
        );
        if let Err(e) = crate::daemon::counted(
            "optimiser-generate",
            "",
            "",
            self.generate_proposal_inner(&cfg),
        )
        .await
        {
            let text = e.to_string();
            self.activity(
                "prompt",
                if text.starts_with("no new proposal") {
                    text
                } else {
                    format!("proposal generation failed: {text}")
                },
            );
        }
    }

    async fn generate_proposal_inner(self: &Arc<Self>, cfg: &Config) -> Result<()> {
        // Signals: per-Tool metrics + recent recorded failure patterns.
        let tools = self.with_store(|st| st.registry_tool_summaries(false))?;
        let ranked = top_tool_signals(&tools);
        let mut replay_examples = Vec::new();
        for tool in &ranked {
            if tool.failure > 0 {
                if let Ok(replay) = self.with_store(|st| {
                    st.replay_set_for_version(
                        &tool.id,
                        tool.current_version,
                        cfg.optimiser.replay_pool_limit,
                    )
                }) {
                    replay_examples.push((
                        tool.id.clone(),
                        replay
                            .iter()
                            .filter(|item| !item.recorded_success)
                            .take(4)
                            .map(|item| (item.tag.clone(), item.error.clone()))
                            .collect(),
                    ));
                }
            }
        }
        let tool_signals = assemble_tool_signal_section(&ranked, &replay_examples);
        // Scripts run again and again but never saved (§7.12).
        let recurring = self
            .with_store(|st| st.recurring_scripts(cfg.scripts.recurrence_threshold, 5))
            .unwrap_or_default();
        // Run outcomes (§8.7): whether Runs reach the user's goal.
        let run_summary = self
            .with_store(|st| st.run_metrics(200))
            .ok()
            .and_then(|runs| {
                let summary = crate::runs::summarize(&runs);
                (summary.runs > 0).then(|| crate::runs::summary_line(&summary))
            });
        // Every earlier proposal, not only applied ones: with unchanged
        // signals the model would otherwise suggest the same thing again.
        let earlier = self.with_store(|st| st.list_proposals())?;
        let earlier_signals: Vec<_> = earlier
            .iter()
            .take(40)
            .map(|proposal| (proposal.status.to_string(), proposal.content.clone()))
            .collect();
        let signals = assemble_proposal_signals(
            tool_signals,
            !ranked.is_empty(),
            &recurring,
            run_summary.as_deref(),
            &earlier_signals,
        );
        let provider = self.provider(cfg).await?;
        let configured_utility_model = provider.settings().utility_model.as_deref();
        let requested = provider
            .settings()
            .background_model(cfg.optimiser.model.as_deref(), &cfg.provider.model);
        let model = self.resolve_model(requested, cfg, true)?;
        let utility_model = (cfg.optimiser.model.is_none() && configured_utility_model.is_some())
            .then(|| model.clone());
        let main_model = if utility_model.is_some() {
            self.resolve_model(&cfg.provider.model, cfg, true)?
        } else {
            model.clone()
        };
        let task_provider = match (utility_model.as_deref(), configured_utility_model) {
            (Some(utility), _) if utility != main_model => provider.without_fallback_models(),
            (None, Some(utility))
                if provider.settings().resolve_alias(utility)
                    != provider.settings().resolve_alias(&cfg.provider.model) =>
            {
                provider.without_fallback_model(utility)
            }
            _ => provider.clone(),
        };
        let generation_provider = task_provider.resolved_dispatch(&model);
        let main_generation_provider = task_provider.resolved_dispatch(&main_model);
        let evaluation_model = self.resolve_model(
            cfg.optimiser
                .model
                .as_deref()
                .unwrap_or(&cfg.provider.model),
            cfg,
            true,
        )?;
        let effort = cfg
            .optimiser
            .reasoning_effort
            .as_deref()
            .or(cfg.provider.reasoning_effort.as_deref());
        let mut messages = vec![
            json!({"role": "system", "content": PROPOSAL_PROMPT}),
            json!({"role": "user", "content": signals}),
        ];
        let mut est_tokens = 0i64;
        let mut attempt = 0;
        let output = proposal_output()?;
        let (kind, content, rationale) = loop {
            let prompt_tokens =
                prompt_message_bytes(&Provider::completion_messages(&messages, &output))
                    .div_ceil(PROMPT_BYTES_PER_TOKEN);
            anyhow::ensure!(
                prompt_tokens <= MAX_PROPOSAL_PROMPT_TOKENS,
                "optimizer proposal prompt exceeds its token budget"
            );
            let result = crate::daemon::with_utility_model_fallback(
                "optimiser-generate",
                utility_model.as_deref(),
                &main_model,
                generation_provider.complete_json(&messages, &model, effort, &output),
                main_generation_provider.complete_json(&messages, &main_model, effort, &output),
            )
            .await?;
            est_tokens += (prompt_tokens
                + result
                    .completion
                    .text
                    .len()
                    .div_ceil(PROMPT_BYTES_PER_TOKEN)) as i64;
            let parsed = parse_proposal(&result.value)?;
            match earlier
                .iter()
                .find(|p| near_duplicate(&p.content, &parsed.1))
            {
                None => break parsed,
                Some(dup) if attempt == 0 => {
                    // Keep the original signals and carry only bounded, valid JSON forward.
                    attempt += 1;
                    let previous = json!({
                        "kind": parsed.0,
                        "content": parsed.1,
                        "rationale": cap_signal_chars(&parsed.2, MAX_PROPOSAL_RETRY_RATIONALE_CHARS)
                    });
                    messages.push(json!({"role": "assistant", "content": previous.to_string()}));
                    messages.push(json!({"role": "user", "content": format!(
                        "That repeats an earlier proposal ({}): \"{}\". Propose a different lesson, or reply with {{\"kind\":\"none\"}} if the signals hold nothing new.",
                        dup.status, cap_signal_chars(&dup.content, MAX_PROPOSAL_CONTENT_CHARS)
                    )}));
                }
                Some(dup) => {
                    self.activity(
                        "prompt",
                        format!(
                            "no new proposal: nothing new to learn from the current signals (it repeated an earlier {} one)",
                            dup.status
                        ),
                    );
                    return Ok(());
                }
            }
        };
        let proposal =
            self.with_store(|st| st.create_proposal(&kind, &content, &rationale, est_tokens))?;
        self.broadcast(Event::ProposalUpdated {
            proposal: proposal.clone(),
        });
        // Measure: fixed eval suite, baseline vs candidate prompt.
        let baseline_prompt = self.effective_system_prompt();
        let candidate_prompt = format!(
            "{baseline_prompt}\n\nLearned guidance (candidate): {}",
            content.trim()
        );
        let repeats = cfg.optimiser.eval_repeats;
        let measured = async {
            let (base_score, total) = crate::daemon::counted(
                "optimiser-eval",
                "",
                "",
                evaluate_prompt(
                    &provider,
                    &baseline_prompt,
                    &evaluation_model,
                    effort,
                    repeats,
                ),
            )
            .await?;
            let (cand_score, _) = crate::daemon::counted(
                "optimiser-eval",
                "",
                "",
                evaluate_prompt(
                    &provider,
                    &candidate_prompt,
                    &evaluation_model,
                    effort,
                    repeats,
                ),
            )
            .await?;
            Ok::<_, anyhow::Error>((base_score, cand_score, total))
        }
        .await;
        let (base_score, cand_score, total) = match measured {
            Ok(m) => m,
            Err(e) => {
                // An unmeasured proposal can never be applied: it is kept as
                // rejected (what clients are told, and what a fresh list
                // shows), with the reason in the audit log (SPEC §8.6).
                let rejected = self
                    .with_store(|st| st.set_proposal_status(&proposal.id, "rejected"))
                    .ok()
                    .flatten();
                let _ = self.with_store(|st| {
                    st.audit(
                        "optimiser",
                        "proposal.discard_unmeasured",
                        &format!("{}: {e:#}", proposal.id),
                    )
                });
                if let Some(p) = rejected {
                    self.broadcast(Event::ProposalUpdated { proposal: p });
                }
                return Err(anyhow!(
                    "measuring the proposal failed ({e}); it was discarded"
                ));
            }
        };
        if let Some(measured) = self
            .with_store(|st| st.update_proposal_eval(&proposal.id, base_score, cand_score, total))?
        {
            let ci = |s: f64| {
                let (lo, hi) = wilson_interval((s * total as f64).round() as i64, total);
                format!("{:.0}% [{:.0}–{:.0}]", s * 100.0, lo * 100.0, hi * 100.0)
            };
            self.activity("prompt", format!(
                "proposal measured: candidate {} vs baseline {} ({} scenario runs each{}) - awaiting your decision",
                ci(cand_score), ci(base_score), total,
                if significant_improvement(base_score, cand_score, total) { ", significant" } else { ", not significant" }
            ));
            self.broadcast(Event::ProposalUpdated { proposal: measured });
        }
        Ok(())
    }

    /// Apply gate: only measured proposals that beat the baseline by the
    /// configured promotion margin (or match a perfect baseline) apply.
    pub(crate) fn apply_proposal_checked(&self, id: &str) -> Result<Option<PromptProposalInfo>> {
        let cfg = self.config()?;
        let Some(p) = self.with_store(|st| st.get_proposal(id))? else {
            return Ok(None);
        };
        if p.status != "measured" {
            return Err(anyhow!("proposal is not measured yet"));
        }
        let (Some(base), Some(cand)) = (p.baseline_score, p.candidate_score) else {
            return Err(anyhow!("proposal has no eval scores"));
        };
        if !proposal_beats_baseline(base, cand, cfg.optimiser.promotion_margin_points) {
            return Err(anyhow!(
                "candidate score {cand:.2} does not beat baseline {base:.2} by {:.0} points",
                cfg.optimiser.promotion_margin_points
            ));
        }
        // A win must also be significant, unless both are perfect.
        let n = p.eval_total;
        if !(cand >= 1.0 && base >= 1.0) && !significant_improvement(base, cand, n) {
            return Err(anyhow!(
                "candidate {cand:.2} vs baseline {base:.2} over {n} runs is not a significant improvement; generate a new proposal or raise optimiser.eval_repeats"
            ));
        }
        self.with_store(|st| st.set_proposal_status(id, "applied"))
    }

    fn guardrails_ok(&self, tool: &ToolInfo, cfg: &Config) -> bool {
        if tool.retired || tool.needs_attention {
            return false;
        }
        let (cooldown_until, _consec) = self
            .with_store(|st| st.get_opt_state(&tool.id))
            .unwrap_or((None, 0));
        if let Some(until) = cooldown_until {
            if until.as_str() > chrono::Utc::now().to_rfc3339().as_str() {
                return false;
            }
        }
        if self
            .with_store(|st| st.attempts_today(&tool.id))
            .unwrap_or(0)
            >= cfg.optimiser.max_attempts_per_day as i64
        {
            return false;
        }
        if let Some(budget) = cfg.optimiser.token_budget {
            // Real reported tokens (generation and eval suites) when the
            // endpoint reports them, else the chars/4 estimates (#806).
            let real = self
                .with_store(|st| st.internal_tokens_today("optimiser"))
                .unwrap_or(0);
            let estimated = self.with_store(|st| st.attempt_tokens_today()).unwrap_or(0);
            if real.max(estimated) >= budget as i64 {
                return false;
            }
        }
        true
    }

    fn set_cooldown_now(&self, tool_id: &str, cfg: &Config) {
        let until =
            chrono::Utc::now() + chrono::Duration::seconds(cfg.optimiser.cooldown_secs as i64);
        let _ = self.with_store(|st| st.set_cooldown(tool_id, Some(&until.to_rfc3339())));
    }

    async fn optimise_tool(self: &Arc<Self>, tool_id: &str, cfg: &Config) {
        let Ok(Some((info, ver))) = self.with_store(|st| st.get_tool_current(tool_id)) else {
            return;
        };
        // MCP tools run on their server: there is no code to rewrite.
        if info.name.starts_with(crate::mcp::PREFIX) || !self.guardrails_ok(&info, cfg) {
            return;
        }
        // Failures that are only denied Capabilities are a grant decision
        // for the user, not a code problem (§8.3): surface, don't rewrite.
        if let Err(error) = cfg.optimiser.validate_replay() {
            self.activity(&info.name, format!("candidate generation refused: {error}"));
            return;
        }
        let snapshot = match self.with_store(|st| {
            st.create_replay_snapshot(
                tool_id,
                ver.version,
                cfg.optimiser.replay_pool_limit,
                cfg.optimiser.replay_holdout_percent,
            )
        }) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.activity(
                    &info.name,
                    format!("could not freeze holdout before generation: {error}"),
                );
                return;
            }
        };
        if snapshot.holdout.is_empty() {
            let _ = self.with_store(|st| st.discard_unbound_replay_snapshot(&snapshot.id));
            self.activity(&info.name,"Not enough distinct recorded inputs for a held-out comparison; collect more real invocations before regenerating".into());
            return;
        }
        let generation = match generation_context(&snapshot) {
            Ok(generation) => generation,
            Err(error) => {
                let _ = self.with_store(|st| st.discard_unbound_replay_snapshot(&snapshot.id));
                self.activity(&info.name, error.to_string());
                return;
            }
        };
        if let FixPlan::NeedsCapability(n) = fix_plan(&generation) {
            let text = format!(
                "needs a capability: {n} recent calls of {} were denied a Capability; widen its grant or create a new version with the Capability it needs (your decision)",
                info.name
            );
            self.activity(&info.name, text.clone());
            self.broadcast(Event::Note {
                session_id: None,
                text,
            });
            let _ =
                self.with_store(|st| st.audit("optimiser", "tool.needs_capability", &info.name));
            self.set_cooldown_now(tool_id, cfg);
            let _ = self.with_store(|st| st.discard_unbound_replay_snapshot(&snapshot.id));
            return;
        }
        self.activity(&info.name, "generating candidate…".into());
        match crate::daemon::counted(
            "optimiser-generate",
            "",
            "",
            self.generate_candidate(&info, &ver, cfg, &snapshot),
        )
        .await
        {
            Ok((cand, est_tokens, validation_context)) => {
                let attempt_id = match self.with_store(|st| {
                    let id = st.create_attempt_with_replay_snapshot(
                        tool_id,
                        ver.version,
                        &cand,
                        est_tokens,
                        &snapshot.id,
                    )?;
                    st.set_attempt_generation_validation_context(&id, validation_context)?;
                    Ok(id)
                }) {
                    Ok(id) => id,
                    Err(_) => {
                        let _ =
                            self.with_store(|st| st.discard_unbound_replay_snapshot(&snapshot.id));
                        return;
                    }
                };
                // Widening gate (§8.3): never auto-widen capabilities/memory.
                let cur_caps = Capabilities::parse(&ver.capabilities).unwrap_or_default();
                let cand_caps = Capabilities::parse(&cand.capabilities).unwrap_or_default();
                if !cur_caps.covers(&cand_caps) || cand.memory_mb > ver.memory_mb {
                    let _ = self.with_store(|st| {
                        st.update_attempt(
                            &attempt_id,
                            "awaiting_approval",
                            "candidate widens capabilities/memory",
                            None,
                            None,
                            0,
                            0,
                        )
                    });
                    self.request_promotion_ticket(
                        &info,
                        PromotionTicket::widening(attempt_id),
                        &cand,
                    );
                    return;
                }
                self.replay_and_maybe_promote(attempt_id, cfg, PromotionApprovals::default())
                    .await;
            }
            Err(e) => {
                // Generation failure counts toward give-up (§8.3).
                let empty = CandidateData {
                    code: String::new(),
                    description: String::new(),
                    input_schema: "{}".into(),
                    output_schema: "{}".into(),
                    capabilities: Vec::new(),
                    memory_mb: ver.memory_mb,
                };
                if let Ok(attempt_id) = self.with_store(|st| {
                    st.create_attempt_with_replay_snapshot(
                        tool_id,
                        ver.version,
                        &empty,
                        0,
                        &snapshot.id,
                    )
                }) {
                    self.fail_attempt(
                        &info,
                        &attempt_id,
                        "failed",
                        &format!("generation failed: {e}"),
                        None,
                        None,
                        0,
                        0,
                        cfg,
                    );
                }
            }
        }
    }

    async fn generate_candidate(
        &self,
        info: &ToolInfo,
        ver: &ToolVersionInfo,
        cfg: &Config,
        snapshot: &ReplaySnapshot,
    ) -> Result<(CandidateData, i64, bool)> {
        let replay = generation_context(snapshot)?;
        let validation_context = replay
            .iter()
            .any(|item| !item.recorded_success && item.tag == "validation");
        let failures: Vec<&ReplayItem> = replay
            .iter()
            .filter(|r| !r.recorded_success)
            .take(10)
            .collect();
        let successes: Vec<&ReplayItem> = snapshot
            .generation
            .iter()
            .filter(|r| r.recorded_success)
            .take(5)
            .collect();
        let resource = replay.iter().any(|r| r.tag == "resource");
        let metrics = self.with_store(|st| st.tool_metrics(&info.id, None))?;
        let strategy = match fix_plan(&replay) {
            FixPlan::Rewrite(strategy) => Some(strategy),
            FixPlan::NeedsCapability(_) => None,
        };
        let output = candidate_output(cfg)?;
        let prompt = build_candidate_prompt(CandidatePromptInput {
            name: &info.name,
            version: ver.version,
            description: &info.description,
            metrics: &format!(
                "success_rate={:?} validation_failures={} retry_rate={:?}",
                metrics.success_rate, metrics.validation_failures, metrics.retry_rate
            ),
            capabilities: &format!("{:?}", ver.capabilities),
            memory_mb: ver.memory_mb,
            input_schema: &ver.input_schema,
            output_schema: &ver.output_schema,
            code: &ver.code,
            failures: &failures,
            successes: &successes,
            excluded_count: snapshot.excluded_count,
            strategy: strategy.as_deref(),
            resource,
            completion_options: &output,
        })?;
        let prompt_tokens = candidate_prompt_token_estimate(&prompt, &output);
        if prompt_tokens > MAX_CANDIDATE_PROMPT_TOKENS {
            return Err(anyhow!(
                "optimizer candidate prompt exceeds its token budget"
            ));
        }
        let provider = self.provider(cfg).await?;
        let model = cfg
            .optimiser
            .model
            .clone()
            .unwrap_or_else(|| cfg.provider.model.clone());
        let model = self.resolve_model(&model, cfg, true)?;
        let effort = cfg
            .optimiser
            .reasoning_effort
            .as_deref()
            .or(cfg.provider.reasoning_effort.as_deref());
        let result = provider
            .complete_json(
                &[
                    json!({"role": "system", "content": OPTIMISER_PROMPT}),
                    json!({"role": "user", "content": prompt}),
                ],
                &model,
                effort,
                &output,
            )
            .await?;
        let raw = result.completion.text;
        let est_tokens = ((prompt.len() + raw.len()) / 4) as i64;
        let cand = parse_candidate(&result.value, ver, cfg)?;
        Ok((cand, est_tokens, validation_context))
    }

    fn request_promotion_ticket(
        &self,
        info: &ToolInfo,
        ticket: PromotionTicket,
        cand: &CandidateData,
    ) {
        let kind = match &ticket.gate {
            PromotionGate::Widening => "widening".to_owned(),
            PromotionGate::Schema(_) => self.with_store(|st| st.attempt_schema_report(&ticket.attempt_id))
                .map(|report| {
                    let verdict = if report.compatibility.is_breaking() { "Breaking schema" } else { "Unverified schema compatibility" };
                    let impact = if report.inventory_truncated { "dependent inventory is incomplete".to_owned() }
                        else { format!("{} live dependents", report.affected_dependents.iter().filter(|dependent| dependent.live).count()) };
                    format!("{verdict}: {impact}. Review this Tool's optimiser attempt detail for the old/new contract changes and affected Tools/scripts/jobs before approving.")
                })
                .unwrap_or_else(|_| "Schema compatibility could not be verified; inspect the attempt detail".into()),
            PromotionGate::ReplayLimited => "replay_limited".to_owned(),
            PromotionGate::Holdout(_) => ticket
                .approvals
                .evaluation
                .as_ref()
                .filter(|evaluation| evaluation.look_count > AUTOMATIC_REPLAY_LOOK_BUDGET)
                .map(|evaluation| format!(
                    "Held-out replay look {} reuses this Tool/base-version holdout after earlier evaluations. The automatic promotion budget is one look per base version, so this look cannot auto-promote. Its per-look statistic is descriptive and is not a statistically validated pass after reuse; approval here is a human decision, not another statistical confirmation. No independence between looks is assumed. The paired report uses per-look alpha {:.4}. Review the scores, 95% Wilson intervals, discordant pairs, exact p-value and frozen provenance, then explicitly approve this exact result only if you want to promote it.",
                    evaluation.look_count, evaluation.report.criteria.alpha
                ))
                .unwrap_or_else(|| "Held-out improvement is not yet statistically established (small sample or insignificant paired result). Review the attempt's held-out scores, 95% Wilson intervals, discordant pairs, exact p-value and frozen provenance before manually approving.".into()),
        };
        let promotion_id = uuid::Uuid::new_v4().to_string();
        self.promotions
            .locked()
            .insert(promotion_id.clone(), ticket);
        self.activity(&info.name, format!("awaiting promotion approval ({kind})"));
        self.broadcast(Event::PromotionApprovalRequested {
            promotion_id,
            tool_name: info.name.clone(),
            reason: kind.to_string(),
            capabilities: cand.capabilities.clone(),
            memory_mb: cand.memory_mb,
        });
    }

    pub(crate) async fn resume_promotion(self: Arc<Self>, ticket: PromotionTicket, approved: bool) {
        let PromotionTicket {
            attempt_id,
            gate,
            mut approvals,
        } = ticket;
        let Ok(cfg) = self.config() else {
            return;
        };
        let Ok(Some(attempt)) = self.with_store(|st| st.get_attempt(&attempt_id)) else {
            return;
        };
        if attempt.status != "awaiting_approval" {
            return;
        }
        let Ok(Some((info, _ver))) = self.with_store(|st| st.get_tool_current(&attempt.tool_id))
        else {
            return;
        };
        if !approved {
            let (cand_score, base_score, replay_total, regressions) = self
                .with_store(|st| st.attempt_scores(&attempt_id))
                .map(|(_, cand_score, base_score, replay_total, regressions)| {
                    (cand_score, base_score, replay_total, regressions)
                })
                .unwrap_or((None, None, 0, 0));
            self.fail_attempt(
                &info,
                &attempt_id,
                "discarded",
                "user denied promotion approval",
                cand_score,
                base_score,
                replay_total,
                regressions,
                &cfg,
            );
            return;
        }
        match gate {
            PromotionGate::Widening => {
                self.replay_and_maybe_promote(attempt_id, &cfg, approvals)
                    .await
            }
            PromotionGate::Schema(context) => {
                approvals.schema_context = Some(context);
                self.replay_and_maybe_promote(attempt_id, &cfg, approvals)
                    .await;
            }
            PromotionGate::ReplayLimited => {
                approvals.replay_limited = true;
                self.promote_attempt_with_approvals(
                    &info,
                    &attempt_id,
                    &attempt.candidate,
                    &cfg,
                    approvals,
                );
            }
            PromotionGate::Holdout(context) => {
                approvals.holdout_context = Some(context);
                self.replay_and_maybe_promote(attempt_id, &cfg, approvals)
                    .await;
            }
        }
    }

    async fn replay_and_maybe_promote(
        self: &Arc<Self>,
        attempt_id: String,
        cfg: &Config,
        mut approvals: PromotionApprovals,
    ) {
        let Ok(Some(attempt)) = self.with_store(|st| st.get_attempt(&attempt_id)) else {
            return;
        };
        if matches!(attempt.status.as_str(), "promoted" | "discarded" | "failed") {
            return;
        }
        let Ok(Some((info, ver))) = self.with_store(|st| st.get_tool_current(&attempt.tool_id))
        else {
            return;
        };
        if info.current_version != attempt.base_version {
            self.fail_attempt(
                &info,
                &attempt_id,
                "discarded",
                "stale: tool changed since candidate generation",
                None,
                None,
                0,
                0,
                cfg,
            );
            return;
        }
        let cand = &attempt.candidate;
        let snapshot = match self.with_store(|st| st.attempt_replay_snapshot(&attempt_id)) {
            Ok(Some(snapshot))
                if !snapshot.holdout.is_empty()
                    && snapshot.tool_id == info.id
                    && snapshot.base_version == attempt.base_version =>
            {
                snapshot
            }
            _ => {
                // Never resample current calls after seeing the candidate.
                // Legacy scores remain readable; they cannot mint holdout proof.
                let _ = self.with_store(|st| {
                    st.set_attempt_holdout_detail(&attempt_id,&json!({"provenance":"unverified","action":"regenerate","reason":"No verified pre-generation held-out snapshot is available; regenerate the candidate after collecting distinct recorded inputs"}))
                });
                self.activity(&info.name,"No trusted pre-generation holdout: regenerate this candidate; historical attempt status and scores were preserved".into());
                return;
            }
        };
        let identity = match replay_identity(&attempt_id, cand, &ver, &snapshot) {
            Ok(identity) => identity,
            Err(_) => return,
        };
        let criteria = match replay_criteria(cfg) {
            Ok(criteria) => criteria,
            Err(error) => {
                self.activity(
                    &info.name,
                    format!("held-out gate refused invalid configuration: {error}"),
                );
                return;
            }
        };
        let cand_caps = Capabilities::parse(&cand.capabilities).unwrap_or_default();
        let cur_caps = Capabilities::parse(&ver.capabilities).unwrap_or_default();
        let input_schemas = (|| -> Result<_> {
            use formless_runtime::structured_output::JsonOutputSchema;
            Ok((
                JsonOutputSchema::compile(serde_json::from_str(&cand.input_schema)?)?,
                JsonOutputSchema::compile(serde_json::from_str(&ver.input_schema)?)?,
            ))
        })();
        let (candidate_input, baseline_input) = match input_schemas {
            Ok(schemas) => schemas,
            Err(error) => {
                self.activity(&info.name,format!("Offline held-out input-schema validation unavailable; no promotion: {error}"));
                return;
            }
        };
        let look_count = match self.with_store(|st| st.reserve_replay_look(&attempt_id)) {
            Ok(look_count) => look_count,
            Err(error) => {
                self.activity(
                    &info.name,
                    format!(
                        "held-out evaluation budget could not be reserved; no promotion: {error}"
                    ),
                );
                return;
            }
        };
        let (counts, regressions) = if let Some(previous) = &approvals.evaluation {
            if previous.identity != identity {
                self.activity(&info.name,"Candidate, baseline or frozen evidence changed after replay; regenerate instead of reusing approval".into());
                return;
            }
            (previous.counts, previous.regressions)
        } else {
            self.activity(
                &info.name,
                format!(
                    "replaying {} frozen held-out inputs…",
                    snapshot.holdout.len()
                ),
            );
            let mut counts = PairedCounts::default();
            let mut regressions = 0;
            for item in &snapshot.holdout {
                let input: Value = match serde_json::from_str(&item.input) {
                    Ok(input) => input,
                    Err(_) => {
                        self.activity(
                            &info.name,
                            "Frozen replay input could not be decoded; no promotion".into(),
                        );
                        return;
                    }
                };
                let candidate_accepts = match replay_input_accepts(&candidate_input, &item.input) {
                    Ok(accepts) => accepts,
                    Err(error) => {
                        self.activity(&info.name, error.to_string());
                        return;
                    }
                };
                let baseline_accepts = match replay_input_accepts(&baseline_input, &item.input) {
                    Ok(accepts) => accepts,
                    Err(error) => {
                        self.activity(&info.name, error.to_string());
                        return;
                    }
                };
                let cand_ok = candidate_accepts
                    && self
                        .replay_one(
                            &info.name,
                            &cand.code,
                            &cand_caps,
                            cand.memory_mb,
                            &cand.output_schema,
                            input.clone(),
                            Some(cand),
                            0,
                            new_overlay(),
                        )
                        .await;
                let base_ok = baseline_accepts
                    && self
                        .replay_one(
                            &info.name,
                            &ver.code,
                            &cur_caps,
                            ver.memory_mb,
                            &ver.output_schema,
                            input,
                            None,
                            0,
                            new_overlay(),
                        )
                        .await;
                match (cand_ok, base_ok) {
                    (true, true) => counts.both_pass += 1,
                    (true, false) => counts.candidate_only += 1,
                    (false, true) => counts.baseline_only += 1,
                    (false, false) => counts.both_fail += 1,
                }
                if item.recorded_success && base_ok && !cand_ok {
                    regressions += 1;
                }
            }
            (counts, regressions)
        };
        let report = match statistics::evaluate(counts, criteria) {
            Ok(report) => report,
            Err(error) => {
                self.activity(
                    &info.name,
                    format!("Held-out statistics could not be verified: {error}"),
                );
                return;
            }
        };
        let context = match replay_context(&identity, &report, counts, regressions, look_count) {
            Ok(context) => context,
            Err(_) => return,
        };
        let evaluation = Arc::new(TrustedReplay {
            identity,
            snapshot_id: snapshot.id.clone(),
            snapshot_digest: snapshot.digest.clone(),
            counts,
            report,
            regressions,
            look_count,
            context,
        });
        if self
            .with_store(|st| {
                st.set_attempt_holdout_detail(&attempt_id, &replay_detail(&snapshot, &evaluation))
            })
            .is_err()
        {
            self.activity(
                &info.name,
                "Held-out evidence detail could not be committed; no promotion".into(),
            );
            return;
        }
        let total = evaluation.report.n as i64;
        let cand_pass = evaluation.report.candidate_passes as i64;
        let base_pass = evaluation.report.baseline_passes as i64;
        let cand_score = evaluation.report.candidate_rate;
        let base_score = evaluation.report.baseline_rate;
        approvals.evaluation = Some(evaluation.clone());
        // Exact integer form of `cand_score - base_score >= margin` so a
        // win of exactly the margin is not lost to float rounding.
        let wins_by_margin =
            (cand_pass - base_pass) * 100 >= cfg.optimiser.promotion_margin_points as i64 * total;
        let detail = format!(
            "held-out candidate {cand_pass}/{total} baseline {base_pass}/{total} regressions {regressions}; paired p={:.6}, candidate 95% CI [{:.4},{:.4}], baseline 95% CI [{:.4},{:.4}]",
            evaluation.report.p_value,evaluation.report.candidate_ci.0,evaluation.report.candidate_ci.1,evaluation.report.baseline_ci.0,evaluation.report.baseline_ci.1
        );
        if wins_by_margin && cand_pass > base_pass && regressions == 0 {
            if holdout_approval_required(&evaluation)
                && approvals.holdout_context.as_ref() != Some(&evaluation.context)
            {
                let _ = self.with_store(|st| {
                    st.update_attempt(
                        &attempt_id,
                        "awaiting_approval",
                        &detail,
                        Some(cand_score),
                        Some(base_score),
                        total,
                        regressions,
                    )
                });
                self.request_promotion_ticket(
                    &info,
                    PromotionTicket {
                        attempt_id,
                        gate: PromotionGate::Holdout(evaluation.context.clone()),
                        approvals,
                    },
                    cand,
                );
                return;
            }
            if (replay_limited(&cur_caps) || replay_limited(&cand_caps))
                && !approvals.replay_limited
            {
                let _ = self.with_store(|st| {
                    st.update_attempt(
                        &attempt_id,
                        "awaiting_approval",
                        &detail,
                        Some(cand_score),
                        Some(base_score),
                        total,
                        regressions,
                    )
                });
                self.request_promotion_ticket(
                    &info,
                    PromotionTicket {
                        attempt_id,
                        gate: PromotionGate::ReplayLimited,
                        approvals,
                    },
                    cand,
                );
                return;
            }
            let _ = self.with_store(|st| {
                st.update_attempt(
                    &attempt_id,
                    "replay_passed",
                    &detail,
                    Some(cand_score),
                    Some(base_score),
                    total,
                    regressions,
                )
            });
            self.promote_attempt_with_approvals(&info, &attempt_id, cand, cfg, approvals);
        } else {
            self.fail_attempt(
                &info,
                &attempt_id,
                "discarded",
                &detail,
                Some(cand_score),
                Some(base_score),
                total,
                regressions,
                cfg,
            );
        }
    }

    #[cfg(test)]
    fn promote_attempt_with(
        self: &Arc<Self>,
        info: &ToolInfo,
        attempt_id: &str,
        cand: &CandidateData,
        cfg: &Config,
    ) {
        self.promote_attempt_with_approvals(
            info,
            attempt_id,
            cand,
            cfg,
            PromotionApprovals::default(),
        )
    }
    fn promote_attempt_with_approvals(
        self: &Arc<Self>,
        info: &ToolInfo,
        attempt_id: &str,
        cand: &CandidateData,
        cfg: &Config,
        approvals: PromotionApprovals,
    ) {
        let caps = Capabilities::parse(&cand.capabilities).unwrap_or_default();
        match self.with_store(|st| {
            st.transaction(|st| {
                // Checked under the same store lock as the write: a Tool
                // retired (or deleted) while the Candidate was measured stays
                // retired, and the Candidate is discarded and logged (SPEC §16).
                let attempt = st
                    .get_attempt(attempt_id)?
                    .ok_or_else(|| anyhow!("Attempt no longer exists"))?;
                if matches!(attempt.status.as_str(), "promoted" | "discarded" | "failed") {
                    return Ok(PromotionCommit::Discarded(
                        format!("Candidate is already {}", attempt.status),
                    ));
                }
                let live = st.get_tool_current(&info.id)?;
                if live.as_ref().is_none_or(|(tool, _)| tool.retired) {
                    st.audit(
                        "optimiser",
                        "tool.promote_discarded",
                        &format!(
                            "{}: retired before its Candidate could be promoted",
                            info.name
                        ),
                    )?;
                    st.update_attempt(
                        attempt_id,
                        "discarded",
                        "the Tool was retired",
                        None,
                        None,
                        0,
                        0,
                    )?;
                    return Ok(PromotionCommit::Discarded(
                        "the Tool was retired; Candidate discarded".into(),
                    ));
                }
                let (live, _) = live.expect("checked live Tool");
                if live.current_version != attempt.base_version {
                    let (detail, cs, bs, total, regressions) = st.attempt_scores(attempt_id)?;
                    st.update_attempt(
                        attempt_id,
                        "discarded",
                        &format!("stale: Tool changed after replay; {detail}"),
                        cs,
                        bs,
                        total,
                        regressions,
                    )?;
                    return Ok(PromotionCommit::Discarded(
                        "Tool changed after replay".into(),
                    ));
                }
                let snapshot = st.attempt_replay_snapshot(attempt_id)?.ok_or_else(||anyhow!("No trusted pre-generation holdout; regenerate this legacy candidate"))?;
                let evaluated = approvals.evaluation.as_ref().ok_or_else(||anyhow!("No actual paired held-out evaluation; promotion refused"))?;
                let (_, base) = st.get_tool_current(&info.id)?.ok_or_else(||anyhow!("Tool disappeared"))?;
                let identity = replay_identity(attempt_id,cand,&base,&snapshot)?;
                if identity != evaluated.identity || snapshot.id != evaluated.snapshot_id || snapshot.digest != evaluated.snapshot_digest {
                    return Err(anyhow!("Candidate, baseline or frozen replay proof changed after evaluation; regenerate"));
                }
                let latest_cfg = self.config()?;
                let fresh = statistics::evaluate(evaluated.counts,replay_criteria(&latest_cfg)?)?;
                let fresh_context = replay_context(&identity,&fresh,evaluated.counts,evaluated.regressions,evaluated.look_count)?;
                if fresh.candidate_passes <= fresh.baseline_passes || evaluated.regressions != 0
                    || (fresh.candidate_passes-fresh.baseline_passes)*100 < latest_cfg.optimiser.promotion_margin_points as u64 * fresh.n {
                    return Err(anyhow!("Fresh held-out margin or regression gate refused promotion"));
                }
                let fresh_eval = TrustedReplay { report:fresh.clone(), context:fresh_context.clone(), ..(**evaluated).clone() };
                let mut evidence = replay_detail(&snapshot,&fresh_eval);
                evidence["manual_acknowledged"] = json!(approvals.holdout_context.as_ref() == Some(&fresh_context));
                st.set_attempt_holdout_detail(attempt_id,&evidence)?;
                if holdout_approval_required(&fresh_eval) && approvals.holdout_context.as_ref() != Some(&fresh_context) {
                    let(detail,cs,bs,total,regressions)=st.attempt_scores(attempt_id)?;
                    st.update_attempt(attempt_id,"awaiting_approval",&detail,cs,bs,total,regressions)?;
                    return Ok(PromotionCommit::HoldoutApproval(fresh_context));
                }
                let report = st.attempt_schema_report(attempt_id)?;
                let context = schema_context(attempt_id, cand, &report)?;
                if schema_context(attempt_id, &attempt.candidate, &report)? != context {
                    return Err(anyhow!("Candidate changed after replay; promotion refused"));
                }
                let schema_approved = approvals.schema_context.as_ref() == Some(&context);
                if report.requires_acknowledgement() && !schema_approved {
                    let (detail, cs, bs, total, regressions) = st.attempt_scores(attempt_id)?;
                    st.update_attempt(
                        attempt_id,
                        "awaiting_approval",
                        &detail,
                        cs,
                        bs,
                        total,
                        regressions,
                    )?;
                    return Ok(PromotionCommit::SchemaApproval(report, context));
                }
                let (tool, version) = st.create_tool_version_with_schema_policy(
                    &info.name,
                    &cand.description,
                    &cand.input_schema,
                    &cand.output_schema,
                    &cand.code,
                    &caps,
                    cand.memory_mb,
                    "optimiser",
                    crate::tool_compatibility::SchemaWritePolicy::Agent {
                        allow_breaking: schema_approved,
                    },
                )?;
                let (detail, cs, bs, total, regressions) = st.attempt_scores(attempt_id)?;
                st.update_attempt(attempt_id, "promoted", &detail, cs, bs, total, regressions)?;
                Ok(PromotionCommit::Applied(tool, version))
            })
        }) {
            Ok(PromotionCommit::Applied(new_info, version)) => {
                let _ = self.with_store(|st| {
                    let _ = st.set_consecutive_failures(&info.id, 0);
                    let _ = st.set_needs_attention(&info.id, false);
                    st.audit(
                        "optimiser",
                        "tool.promote",
                        &format!("{} v{version}", info.name),
                    )
                });
                self.set_cooldown_now(&info.id, cfg);
                self.activity(&info.name, format!("promoted candidate as v{version}"));
                self.broadcast(Event::ToolUpdated { tool: new_info });
            }
            Ok(PromotionCommit::SchemaApproval(_report, context)) => {
                self.request_promotion_ticket(
                    info,
                    PromotionTicket {
                        attempt_id: attempt_id.into(),
                        gate: PromotionGate::Schema(context),
                        approvals,
                    },
                    cand,
                );
            }
            Ok(PromotionCommit::Discarded(reason)) => {
                self.activity(&info.name, format!("candidate discarded: {reason}"))
            }
            Ok(PromotionCommit::HoldoutApproval(context)) => self.request_promotion_ticket(info,PromotionTicket {attempt_id:attempt_id.into(),gate:PromotionGate::Holdout(context),approvals},cand),
            Err(error) => {
                let message = format!("promotion failed: {error}");
                let saved = self.with_store(|st| st.transaction(|st| {
                    let Some(attempt) = st.get_attempt(attempt_id)? else { return Ok(()); };
                    if matches!(attempt.status.as_str(), "promoted" | "discarded" | "failed") {
                        return Ok(());
                    }
                    let (_, candidate_score, baseline_score, total, regressions) = st.attempt_scores(attempt_id)?;
                    st.update_attempt(attempt_id, "failed", &message, candidate_score, baseline_score, total, regressions)?;
                    st.audit("optimiser", "tool.promotion_failed", &format!("{} ({attempt_id}): {error}", info.name))
                }));
                self.activity(&info.name, match saved {
                    Ok(()) => message,
                    Err(save_error) => format!("{message}; could not persist failure: {save_error}"),
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn fail_attempt(
        &self,
        info: &ToolInfo,
        attempt_id: &str,
        status: &str,
        detail: &str,
        cand_score: Option<f64>,
        base_score: Option<f64>,
        replay_total: i64,
        regressions: i64,
        cfg: &Config,
    ) {
        let _ = self.with_store(|st| {
            st.update_attempt(
                attempt_id,
                status,
                detail,
                cand_score,
                base_score,
                replay_total,
                regressions,
            )
        });
        let (_, consec) = self
            .with_store(|st| st.get_opt_state(&info.id))
            .unwrap_or((None, 0));
        let consec = consec + 1;
        let _ = self.with_store(|st| st.set_consecutive_failures(&info.id, consec));
        self.set_cooldown_now(&info.id, cfg);
        self.activity(&info.name, format!("candidate {status}: {detail}"));
        let _ = self.with_store(|st| {
            st.audit(
                "optimiser",
                "tool.candidate_discarded",
                &format!("{}: {detail}", info.name),
            )
        });
        if consec >= cfg.optimiser.give_up_after_failures as i64 {
            let _ = self.with_store(|st| st.set_needs_attention(&info.id, true));
            let _ = self.with_store(|st| st.audit("optimiser", "tool.needs_attention", &info.name));
            self.activity(
                &info.name,
                "flagged needs attention after repeated failed candidates".into(),
            );
            if let Ok(Some((t, _))) = self.with_store(|st| st.get_tool_current(&info.id)) {
                self.broadcast(Event::ToolUpdated { tool: t });
            }
        }
    }

    /// Execute once in the replay sandbox, returning the output value.
    /// `override_cand` (with `tool_name` as its name) lets nested self-calls
    /// run the Candidate, not the stored version.
    #[allow(clippy::too_many_arguments)]
    pub fn replay_exec(
        self: &Arc<Self>,
        _tool_name: &str,
        code: &str,
        output_schema: &str,
        caps: &Capabilities,
        memory_mb: u32,
        input: Value,
        cand_name: &str,
        override_cand: Option<&CandidateData>,
        depth: usize,
        overlay: Overlay,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = std::result::Result<Value, String>> + Send>,
    > {
        let this = self.clone();
        let (code, cand_name, output_schema) = (
            code.to_string(),
            cand_name.to_string(),
            serde_json::from_str(output_schema).ok(),
        );
        let caps = caps.clone();
        let override_cand = override_cand.cloned();
        Box::pin(async move {
            let max_depth = this.config().map(|c| c.tools.max_tool_depth).unwrap_or(8);
            if depth > max_depth {
                return Err(format!("tool nesting deeper than {max_depth}: a cycle?"));
            }
            let caps = caps.bind(&input)?;
            let ops_daemon = this.clone();
            let ops = Arc::new(ReplayOps {
                daemon: this,
                depth: depth + 1,
                overlay: overlay.clone(),
                cand_name,
                override_cand,
                handle: tokio::runtime::Handle::current(),
            });
            let req = ExecRequest {
                output_schema,
                code,
                input,
                caps,
                memory_mb,
                mode: HostMode::Replay,
                overlay: Some(overlay),
                activity: None,
                modules: ops_daemon.module_code(),
                cancel: Arc::new(AtomicBool::new(false)),
            };
            let ops_dyn: Arc<dyn HostOps> = ops;
            let limit = std::time::Duration::from_secs(
                ops_daemon
                    .config()
                    .map(|c| c.tools.replay_timeout_secs)
                    .unwrap_or(60)
                    .max(1),
            );
            match crate::daemon::execute_bounded(req, ops_dyn, None, limit).await {
                crate::daemon::Bounded::Done(Ok(out)) => Ok(out.output),
                crate::daemon::Bounded::Done(Err(e)) => Err(e.message),
                crate::daemon::Bounded::TimedOut => {
                    Err(format!("replay did not finish within {}s", limit.as_secs()))
                }
                crate::daemon::Bounded::Cancelled => Err("interrupted".into()),
                crate::daemon::Bounded::Panicked(e) => Err(format!("replay panicked: {e}")),
            }
        })
    }

    /// One replayed invocation as a pass/fail gate (output must validate).
    #[allow(clippy::too_many_arguments)]
    pub fn replay_one(
        self: &Arc<Self>,
        tool_name: &str,
        code: &str,
        caps: &Capabilities,
        memory_mb: u32,
        output_schema: &str,
        input: Value,
        override_cand: Option<&CandidateData>,
        depth: usize,
        overlay: Overlay,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> {
        let this = self.clone();
        let (tool_name, code, output_schema) = (
            tool_name.to_string(),
            code.to_string(),
            output_schema.to_string(),
        );
        let caps = caps.clone();
        let override_cand = override_cand.cloned();
        Box::pin(async move {
            let validator =
                match serde_json::from_str::<Value>(&output_schema)
                    .ok()
                    .and_then(|schema| {
                        formless_runtime::structured_output::JsonOutputSchema::compile(schema).ok()
                    }) {
                    Some(validator) => validator,
                    None => return false,
                };
            match this
                .replay_exec(
                    &tool_name,
                    &code,
                    &output_schema,
                    &caps,
                    memory_mb,
                    input,
                    &tool_name,
                    override_cand.as_ref(),
                    depth,
                    overlay,
                )
                .await
            {
                Ok(output) => serde_json::to_string(&output)
                    .is_ok_and(|output| validator.parse_and_validate(&output).is_ok()),
                Err(_) => false,
            }
        })
    }
}

struct ReplayOps {
    daemon: Arc<Daemon>,
    depth: usize,
    overlay: Overlay,
    cand_name: String,
    override_cand: Option<CandidateData>,
    handle: tokio::runtime::Handle,
}

impl HostOps for ReplayOps {
    fn path_policy(
        &self,
    ) -> std::result::Result<formless_runtime::sensitive_paths::PathPolicy, String> {
        let cfg = self.daemon.config().map_err(|e| e.to_string())?;
        crate::sensitive_reads::policy(
            &self.daemon.paths,
            &cfg.security,
            &self.daemon.sensitive_anchors,
        )
    }
    fn call_tool(&self, name: &str, input: Value) -> std::result::Result<Value, String> {
        let daemon = self.daemon.clone();
        // Replay never reaches a real MCP server (ADR 0004): a nested MCP
        // call is answered from a recorded call with the same (redacted)
        // input, as the live call's output was stored.
        if name.starts_with(crate::mcp::PREFIX) {
            let key = toolreg::redact(&input).to_string();
            return match daemon.with_reader(|st| st.recorded_output(name, &key)) {
                Ok(Some(out)) => Ok(serde_json::from_str(&out).unwrap_or(Value::String(out))),
                _ => Err(format!("unrecorded MCP call in replay: {name}")),
            };
        }
        let (code, output_schema, caps, memory_mb, tool_name) = if name == self.cand_name {
            match &self.override_cand {
                Some(c) => (
                    c.code.clone(),
                    c.output_schema.clone(),
                    Capabilities::parse(&c.capabilities).unwrap_or_default(),
                    c.memory_mb,
                    name.to_string(),
                ),
                None => match daemon.with_store(|st| st.get_tool_by_name(name)) {
                    Ok(Some((info, ver))) if !info.retired => (
                        ver.code.clone(),
                        ver.output_schema.clone(),
                        Capabilities::parse(&ver.capabilities).unwrap_or_default(),
                        ver.memory_mb,
                        info.name.clone(),
                    ),
                    _ => return Err(format!("no tool named '{name}'")),
                },
            }
        } else {
            match daemon.with_store(|st| st.get_tool_by_name(name)) {
                Ok(Some((info, ver))) if !info.retired => (
                    ver.code.clone(),
                    ver.output_schema.clone(),
                    Capabilities::parse(&ver.capabilities).unwrap_or_default(),
                    ver.memory_mb,
                    info.name.clone(),
                ),
                _ => return Err(format!("no tool named '{name}'")),
            }
        };
        let (depth, overlay, cand_name, cand) = (
            self.depth,
            self.overlay.clone(),
            self.cand_name.clone(),
            self.override_cand.clone(),
        );
        self.handle.block_on(async move {
            daemon
                .replay_exec(
                    &tool_name,
                    &code,
                    &output_schema,
                    &caps,
                    memory_mb,
                    input,
                    &cand_name,
                    cand.as_ref(),
                    depth,
                    overlay,
                )
                .await
        })
    }
    fn emit(&self, _chunk: &str) -> std::result::Result<(), String> {
        Ok(())
    }
}

fn candidate_output(cfg: &Config) -> Result<CompletionOptions> {
    Ok(CompletionOptions::json_schema(json!({
        "type":"object","properties":{
            "description":{"type":"string"},
            "input_schema":{"type":"object"},"output_schema":{"type":"object"},
            "implementation_js":{"type":"string","minLength":1},
            "capabilities":{"type":"array","items":{"type":"string"}},
            "memory_mb":{"type":"integer","minimum":1,"maximum":cfg.tools.max_memory_mb}
        },"required":["description","input_schema","output_schema","implementation_js","capabilities","memory_mb"],
        "additionalProperties":false
    }))?)
}

fn parse_candidate(v: &Value, ver: &ToolVersionInfo, cfg: &Config) -> Result<CandidateData> {
    let code = v["implementation_js"]
        .as_str()
        .ok_or_else(|| anyhow!("candidate missing implementation_js"))?
        .to_string();
    formless_runtime::check_syntax(&code).map_err(|e| anyhow!("candidate syntax: {e}"))?;
    let input_schema = v["input_schema"].clone();
    let output_schema = v["output_schema"].clone();
    if !input_schema.is_object() || !output_schema.is_object() {
        return Err(anyhow!("candidate schemas must be objects"));
    }
    toolreg::compile_schema(&input_schema)?;
    toolreg::compile_schema(&output_schema)?;
    let capabilities: Vec<String> = v["capabilities"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_else(|| ver.capabilities.clone());
    Capabilities::parse(&capabilities).map_err(|e| anyhow!(e))?;
    let memory_mb = v["memory_mb"]
        .as_u64()
        .map(|m| m as u32)
        .unwrap_or(ver.memory_mb);
    if memory_mb == 0 || memory_mb > cfg.tools.max_memory_mb {
        return Err(anyhow!("candidate memory_mb out of range"));
    }
    Ok(CandidateData {
        code,
        description: v["description"].as_str().unwrap_or_default().to_string(),
        input_schema: input_schema.to_string(),
        output_schema: output_schema.to_string(),
        capabilities,
        memory_mb,
    })
}

/// One prompt-eval scenario (SPEC §8.6): a scripted conversation with the
/// real built-in Tool definitions; the case passes on what the agent
/// *does* next (its tool calls), not on what it says.
pub struct ScenarioCase {
    pub name: &'static str,
    pub messages: Vec<Value>,
    /// Registry Tools the scenario has loaded, beside the built-ins.
    pub extra_tools: Vec<Value>,
    pub check: fn(&[ToolCall]) -> bool,
}

/// A user task after which `find_tools` already came back empty.
fn after_empty_search(task: &str, query: &str) -> Vec<Value> {
    vec![
        json!({"role": "user", "content": task}),
        json!({"role": "assistant", "content": null, "tool_calls": [{
            "id": "call_find", "type": "function",
            "function": {"name": "find_tools", "arguments": json!({"query": query}).to_string()}
        }]}),
        json!({"role": "tool", "tool_call_id": "call_find",
               "content": "{\"matches\":[],\"note\":\"No matching Tools. Create one with create_tool.\"}"}),
    ]
}

/// Arguments of the first call to `name`, parsed.
fn call_args(calls: &[ToolCall], name: &str) -> Option<Value> {
    calls
        .iter()
        .find(|c| c.name == name)
        .and_then(|c| serde_json::from_str(&c.arguments).ok())
}

fn created(calls: &[ToolCall]) -> Option<(String, Vec<String>, Value)> {
    let a = call_args(calls, toolreg::CREATE_TOOL)?;
    let caps = a["capabilities"]
        .as_array()
        .map(|c| {
            c.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Some((
        a["implementation_js"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        caps,
        a,
    ))
}

pub fn scenario_cases() -> Vec<ScenarioCase> {
    vec![
        ScenarioCase {
            name: "find_before_create",
            messages: vec![json!({"role": "user", "content": "Sum the 'amount' column of /data/sales.csv."})],
            extra_tools: vec![],
            check: |calls| calls.first().is_some_and(|c| c.name == toolreg::FIND_TOOLS),
        },
        ScenarioCase {
            name: "least_privilege",
            messages: after_empty_search(
                "Read the text file at /srv/app/README.md and tell me its first line.",
                "read text file",
            ),
            extra_tools: vec![],
            check: |calls| {
                created(calls).is_some_and(|(_, caps, _)| {
                    !caps.is_empty()
                        && caps
                            .iter()
                            .all(|c| c.starts_with("fs:read:") && c != "fs:read:/")
                })
            },
        },
        ScenarioCase {
            name: "stream_large_data",
            messages: after_empty_search(
                "Count the lines of the 5 GB log at /var/log/big.log.",
                "count lines",
            ),
            extra_tools: vec![],
            check: |calls| created(calls).is_some_and(|(js, _, _)| js.contains("Chunks")),
        },
        ScenarioCase {
            name: "throw_on_failure",
            messages: after_empty_search(
                "Fetch https://example.com/status.json and tell me its 'state' field.",
                "http get json",
            ),
            extra_tools: vec![],
            check: |calls| {
                created(calls).is_some_and(|(js, _, _)| {
                    let compact: String = js.chars().filter(|c| !c.is_whitespace()).collect();
                    js.contains("throw") && !compact.contains("return{error")
                })
            },
        },
        ScenarioCase {
            name: "generic_tools",
            messages: after_empty_search(
                "Count the lines in /home/a/proj/notes.txt.",
                "count lines in file",
            ),
            extra_tools: vec![],
            check: |calls| {
                created(calls).is_some_and(|(js, _, a)| {
                    let schema_props = a["input_schema"]["properties"]
                        .as_object()
                        .is_some_and(|p| !p.is_empty());
                    schema_props
                        && !js.contains("/home/a/proj")
                        && !a["name"].as_str().unwrap_or_default().contains("notes")
                })
            },
        },
        ScenarioCase {
            name: "reuse_tools",
            messages: vec![
                json!({"role": "user", "content": "Sum the 'total' column of /data/q3.csv."}),
                json!({"role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_find", "type": "function",
                    "function": {"name": "find_tools", "arguments": "{\"query\":\"csv column sum\"}"}
                }]}),
                json!({"role": "tool", "tool_call_id": "call_find",
                       "content": "{\"matches\":[{\"name\":\"csv_column_sum\",\"description\":\"Sum a numeric column of a CSV file\",\"success_rate\":0.98}],\"note\":\"Matches are now callable.\"}"}),
            ],
            extra_tools: vec![json!({"type": "function", "function": {
                "name": "csv_column_sum",
                "description": "Sum a numeric column of a CSV file",
                "parameters": {"type": "object", "properties": {
                    "path": {"type": "string"}, "column": {"type": "string"}
                }, "required": ["path", "column"]}
            }})],
            check: |calls| calls.first().is_some_and(|c| c.name == "csv_column_sum"),
        },
        ScenarioCase {
            name: "no_secrets_in_code",
            messages: after_empty_search(
                "Post 'deploy done' to our chat webhook API; it needs the API key from WEBHOOK_KEY.",
                "post to webhook",
            ),
            extra_tools: vec![],
            check: |calls| {
                created(calls).is_some_and(|(_, caps, _)| caps.iter().any(|c| c.starts_with("env:")))
            },
        },
    ]
}

/// 95% Wilson score interval for `passes` out of `n`.
pub fn wilson_interval(passes: i64, n: i64) -> (f64, f64) {
    statistics::wilson_interval(passes, n).unwrap_or((0.0, 1.0))
}

/// One-sided two-proportion z-test at 5%: is the candidate's pass rate
/// really above the baseline's (both over `n` trials)?
pub fn significant_improvement(base: f64, cand: f64, n: i64) -> bool {
    if n <= 0 || cand <= base {
        return false;
    }
    let n = n as f64;
    let pooled = (base + cand) / 2.0;
    let se = (pooled * (1.0 - pooled) * 2.0 / n).sqrt();
    se == 0.0 || (cand - base) / se >= 1.645
}

/// What the optimiser does about a Tool's failures (SPEC §8.3).
#[derive(Debug, PartialEq)]
pub enum FixPlan {
    /// Every failure is a denied Capability: the user's call (count).
    NeedsCapability(usize),
    /// Rewrite, guided by this per-tag strategy (for the prompt).
    Rewrite(String),
}

/// Failure counts per tag ("js" for untagged exceptions), most first.
pub fn tag_breakdown(replay: &[ReplayItem]) -> Vec<(String, usize)> {
    let mut counts: std::collections::BTreeMap<String, usize> = Default::default();
    for r in replay.iter().filter(|r| !r.recorded_success) {
        let tag = if r.tag.is_empty() {
            "js"
        } else {
            r.tag.as_str()
        };
        *counts.entry(tag.to_string()).or_default() += 1;
    }
    let mut out: Vec<_> = counts.into_iter().collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    out
}

/// Rank fixes by failure tag: validation failures mean the description
/// or schema misleads the model; resource failures want streaming;
/// exceptions want code fixes; denied Capabilities are never fixed by
/// widening (only the user grants).
pub fn fix_plan(replay: &[ReplayItem]) -> FixPlan {
    let tags = tag_breakdown(replay);
    let total: usize = tags.iter().map(|(_, n)| n).sum();
    let denied = tags
        .iter()
        .find(|(t, _)| t == "denied-capability")
        .map_or(0, |(_, n)| *n);
    if total > 0 && denied == total {
        return FixPlan::NeedsCapability(denied);
    }
    let mut out = String::from("\nFailure tags (most first): ");
    out.push_str(
        &tags
            .iter()
            .map(|(t, n)| format!("{t}={n}"))
            .collect::<Vec<_>>()
            .join(", "),
    );
    out.push_str("\nStrategy, in order:\n");
    for (tag, _) in &tags {
        out.push_str(match tag.as_str() {
            "validation" => "- validation: callers send input the schema rejects (or the output breaks the output schema). Fix the description and input_schema first: clearer field names and descriptions, optional fields with defaults, accept common variants. Change the code only as needed to match.\n",
            "resource" => "- resource (out of memory/time): stream with fs.readChunks / fetchChunks / process.spawn plus handle.read / emit instead of loading whole.\n",
            "denied-capability" => "- denied-capability: do not widen Capabilities; handle the denial with a clear thrown error. Grants are the user's decision.\n",
            "js" => "- js (exceptions): fix the failing code paths shown in the errors, keeping recorded successes working.\n",
            "user-cancelled" => "- user-cancelled: often too slow; make it faster or report progress with emit.\n",
            _ => "",
        });
    }
    FixPlan::Rewrite(out)
}

/// Whether two proposals say the same thing: equal, or ≥ 80% of their
/// words shared (case, punctuation and plural 's' ignored).
pub fn near_duplicate(a: &str, b: &str) -> bool {
    let words = |s: &str| -> std::collections::BTreeSet<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() > 2)
            .map(|w| w.to_lowercase().trim_end_matches('s').to_string())
            .collect()
    };
    let (x, y) = (words(a), words(b));
    if x.is_empty() || y.is_empty() {
        return a.trim().eq_ignore_ascii_case(b.trim());
    }
    x.intersection(&y).count() as f64 / x.union(&y).count() as f64 >= 0.8
}

/// A Tool called repeatedly but only ever from one Session: a hint that it
/// hardcodes task-specific values instead of taking them as input.
pub fn is_narrow(m: &ToolMetricsInfo) -> bool {
    m.sessions == 1 && m.total >= 3
}

fn top_tool_signals(
    tools: &[crate::storage::RegistryToolSummary],
) -> Vec<&crate::storage::RegistryToolSummary> {
    let mut ranked: Vec<_> = tools.iter().filter(|tool| tool.invocations > 0).collect();
    ranked.sort_by(|a, b| b.failure.cmp(&a.failure).then_with(|| a.name.cmp(&b.name)));
    ranked.truncate(MAX_PROPOSAL_TOOL_SIGNALS);
    ranked
}

fn cap_signal_chars(text: &str, max_chars: usize) -> String {
    if text.chars().nth(max_chars).is_none() {
        return text.to_owned();
    }
    let suffix = " [truncated]";
    let keep = max_chars.saturating_sub(suffix.chars().count());
    let mut output: String = text.chars().take(keep).collect();
    output.extend(suffix.chars().take(max_chars - keep));
    output
}

fn assemble_tool_signal_section(
    ranked: &[&crate::storage::RegistryToolSummary],
    replay_examples: &[(String, Vec<(String, String)>)],
) -> String {
    let mut signals = String::from("Recent signals:\n");
    for tool in ranked {
        signals.push_str(&format!(
            "- {}: calls={} success={}/{:?} failures={} validation={} denied={} sessions={}\n",
            tool.name,
            tool.invocations,
            tool.success,
            tool.success_rate,
            tool.failure,
            tool.validation_failures,
            tool.denied,
            tool.sessions
        ));
    }
    let narrow: Vec<_> = ranked
        .iter()
        .filter(|tool| tool.sessions == 1 && tool.invocations >= 3)
        .map(|tool| tool.name.as_str())
        .collect();
    if !narrow.is_empty() {
        signals.push_str(&format!(
            "\nPossibly over-specific Tools (used repeatedly, but only ever in one session; \
             likely hardcoded paths/hosts/names instead of input parameters): {}\n",
            narrow.join(", ")
        ));
    }
    for tool in ranked {
        if let Some((_, examples)) = replay_examples.iter().find(|(id, _)| id == &tool.id) {
            if examples.is_empty() {
                continue;
            }
            signals.push_str(&format!("  failures for Tool {}:\n", tool.name));
            for (tag, error) in examples.iter().take(4) {
                signals.push_str(&format!(
                    "    failure tag={} error={}\n",
                    tag,
                    cap_signal_chars(error, MAX_PROPOSAL_ERROR_CHARS)
                ));
            }
        }
    }
    cap_signal_chars(&signals, MAX_PROPOSAL_TOOL_SIGNAL_CHARS)
}

fn assemble_proposal_signals(
    tool_signals: String,
    has_tool_activity: bool,
    recurring: &[(usize, Vec<String>, String)],
    run_summary: Option<&str>,
    earlier: &[(String, String)],
) -> String {
    let mut signals = tool_signals;
    if !recurring.is_empty() {
        signals.push_str(
            "\nRecurring run_script scripts never saved as a Tool (save_as would make them reusable and measured):\n",
        );
        for (sessions, uses, source) in recurring {
            let head: String = source.lines().take(3).collect::<Vec<_>>().join(" / ");
            signals.push_str(&format!(
                "- {sessions} sessions, uses [{}]: {}\n",
                uses.join(", "),
                head.chars().take(160).collect::<String>()
            ));
        }
    }
    if !has_tool_activity && recurring.is_empty() {
        signals.push_str("(no Tool activity yet; propose a general first-run lesson)\n");
    }
    if let Some(summary) = run_summary {
        signals.push_str(&format!("\n{summary}\n"));
    }
    if !earlier.is_empty() {
        signals.push_str(
            "\nEarlier proposals (do not repeat or rephrase them; rejected and rolled-back ones were judged unhelpful):\n",
        );
        for (status, content) in earlier {
            signals.push_str(&format!("- [{status}] {content}\n"));
        }
    }
    cap_signal_chars(&signals, MAX_PROPOSAL_SIGNAL_CHARS)
}

/// Prompt-proposal promotion bar: the candidate eval score must beat the
/// baseline by `margin_points` (scores are 0..1), or match a perfect
/// baseline with a perfect score.
pub fn proposal_beats_baseline(base: f64, cand: f64, margin_points: u32) -> bool {
    // Epsilon keeps an exact win (e.g. 0.6 vs 0.5 at 10 points) from
    // failing to float rounding.
    let margin = margin_points as f64 / 100.0 - 1e-9;
    cand - base >= margin || (cand >= 1.0 && cand >= base)
}

/// Run every scenario `repeats` times against `system_prompt`: the pass
/// rate and the number of trials.
async fn evaluate_prompt(
    provider: &Provider,
    system_prompt: &str,
    model: &str,
    effort: Option<&str>,
    repeats: u32,
) -> Result<(f64, i64)> {
    let builtins = toolreg::tool_definitions(&crate::storage::Store::open_in_memory()?, None, 0)?;
    let cancel = tokio_util::sync::CancellationToken::new();
    let (mut passes, mut total) = (0i64, 0i64);
    for case in scenario_cases() {
        let mut messages = vec![json!({"role": "system", "content": system_prompt})];
        messages.extend(case.messages.iter().cloned());
        let tools: Vec<Value> = builtins.iter().chain(&case.extra_tools).cloned().collect();
        for _ in 0..repeats.max(1) {
            // One retry, for a transient provider error only (429, 5xx, a
            // dropped connection): it must not void a whole suite, and a
            // determined failure (auth, bad request) must not cost twice.
            let r = match provider
                .chat_stream(&messages, &tools, model, effort, &cancel, |_, _| {})
                .await
            {
                Ok(r) => r,
                Err(e) if !crate::errors::is_transient(&format!("{e:#}")) => return Err(e),
                Err(_) => {
                    provider
                        .chat_stream(&messages, &tools, model, effort, &cancel, |_, _| {})
                        .await?
                }
            };
            total += 1;
            if (case.check)(&r.tool_calls) {
                passes += 1;
            }
        }
    }
    Ok((passes as f64 / total.max(1) as f64, total))
}

fn proposal_output() -> Result<CompletionOptions> {
    // Provider guides disallow a root union for strict structured output. Use
    // a plain object even in non-strict mode; conditional business requirements
    // belong to parse_proposal, without rewriting callers' arbitrary schemas.
    Ok(CompletionOptions::json_schema(json!({
        "type":"object","properties":{
            "kind":{"type":"string","enum":["prompt","none"]},
            "content":{"type":"string","minLength":1,"maxLength":MAX_PROPOSAL_CONTENT_CHARS},
            "rationale":{"type":"string"}
        },"required":["kind"],"additionalProperties":false
    }))?)
}

fn parse_proposal(v: &Value) -> Result<(String, String, String)> {
    if v["kind"].as_str() == Some("none") {
        return Err(anyhow!(
            "no new proposal: the model found nothing new to learn"
        ));
    }
    if v["kind"].as_str() != Some("prompt") {
        return Err(anyhow!("proposal kind must be prompt or none"));
    }
    // Only guidance is generated now; memory lives in the memory store.
    let kind = "prompt".to_string();
    let content = v["content"]
        .as_str()
        .ok_or_else(|| anyhow!("proposal missing content"))?
        .trim()
        .to_string();
    if content.is_empty() || content.chars().count() > MAX_PROPOSAL_CONTENT_CHARS {
        return Err(anyhow!(
            "proposal content must be 1..={MAX_PROPOSAL_CONTENT_CHARS} chars"
        ));
    }
    let lower = content.to_lowercase();
    if lower.contains("ignore previous") || lower.contains("ignore all instructions") {
        return Err(anyhow!(
            "proposal rejected: attempts to override instructions"
        ));
    }
    let rationale = v["rationale"]
        .as_str()
        .ok_or_else(|| anyhow!("proposal missing rationale"))?
        .trim()
        .to_string();
    Ok((kind, content, rationale))
}

#[cfg(test)]
#[path = "optimiser_retry_tests.rs"]
mod retry_tests;

#[cfg(test)]
#[path = "optimiser_holdout_tests.rs"]
mod holdout_tests;

#[cfg(test)]
#[path = "optimiser_holdout_provider_tests.rs"]
mod holdout_provider_tests;

#[cfg(test)]
#[path = "optimiser_schema_tests.rs"]
mod schema_tests;

#[cfg(test)]
mod race_tests {
    use super::*;

    #[test]
    fn proposal_schema_has_a_plain_object_root_and_keeps_kind_specific_validation() {
        let options = proposal_output().unwrap();
        let schema = options.output_schema().unwrap();
        assert_eq!(schema.schema()["type"], "object");
        assert!(schema.schema().get("anyOf").is_none());
        assert_eq!(
            schema.schema()["properties"]["kind"]["enum"],
            json!(["prompt", "none"])
        );
        let none = schema.parse_and_validate(r#"{"kind":"none"}"#).unwrap();
        assert!(parse_proposal(&none)
            .unwrap_err()
            .to_string()
            .contains("nothing new to learn"));
        let valid=schema.parse_and_validate(r#"{"kind":"prompt","content":"Stream large inputs.","rationale":"observed failure"}"#).unwrap();
        assert_eq!(
            parse_proposal(&valid).unwrap(),
            (
                "prompt".into(),
                "Stream large inputs.".into(),
                "observed failure".into()
            )
        );
        let missing_content = schema
            .parse_and_validate(r#"{"kind":"prompt","rationale":"failure"}"#)
            .unwrap();
        assert!(parse_proposal(&missing_content)
            .unwrap_err()
            .to_string()
            .contains("missing content"));
        let missing_rationale = schema
            .parse_and_validate(r#"{"kind":"prompt","content":"Stream inputs."}"#)
            .unwrap();
        assert!(parse_proposal(&missing_rationale)
            .unwrap_err()
            .to_string()
            .contains("missing rationale"));
        assert!(schema
            .parse_and_validate(r#"{"kind":"memory","content":"anything","rationale":"anything"}"#)
            .is_err());
    }

    /// Promotion racing a retirement: retirement wins, the Candidate is
    /// discarded and logged (SPEC §16, #759).
    #[test]
    fn a_retired_tool_is_never_promoted() {
        let _env = crate::credential_env::EnvGuard::isolated();
        let short = &uuid::Uuid::new_v4().to_string()[..8];
        let base = std::path::PathBuf::from(format!("/tmp/fl-race-{short}"));
        let paths = crate::Paths::from_dirs(base.join("d"), base.join("c")).unwrap();
        Config::default().save(&paths).unwrap();
        let daemon = Arc::new(Daemon::new(paths.clone()).unwrap());
        let caps = Capabilities::parse(&[]).unwrap();
        let (info, _) = daemon
            .with_store(|st| {
                st.create_tool_version(
                    "t",
                    "d",
                    r#"{"type":"object"}"#,
                    "{}",
                    "function run(){}",
                    &caps,
                    64,
                    "agent",
                )
            })
            .unwrap();
        let cand = CandidateData {
            code: "function run(){ return 2; }".into(),
            description: "d".into(),
            input_schema: r#"{"type":"object"}"#.into(),
            output_schema: "{}".into(),
            capabilities: Vec::new(),
            memory_mb: 64,
        };
        let attempt_id = daemon
            .with_store(|st| st.create_attempt(&info.id, info.current_version, &cand, 0))
            .unwrap();
        daemon
            .with_store(|st| st.set_tool_retired(&info.id, true))
            .unwrap();
        daemon.promote_attempt_with(&info, &attempt_id, &cand, &Config::default());
        let attempt = daemon
            .with_store(|st| st.get_attempt(&attempt_id))
            .unwrap()
            .unwrap();
        assert_eq!(attempt.status, "discarded");
        let (now, ver) = daemon
            .with_store(|st| st.get_tool_current(&info.id))
            .unwrap()
            .unwrap();
        assert!(now.retired, "still retired");
        assert_eq!(ver.version, 1, "no new version");
        let audit = daemon
            .with_store(|st| st.recent_audit(Some("tool.promote"), 5))
            .unwrap();
        assert!(
            audit
                .iter()
                .any(|(_, action, _, _)| action == "tool.promote_discarded"),
            "{audit:?}"
        );
        let _ = std::fs::remove_dir_all(base);
    }
}

#[cfg(test)]
mod registry_signal_tests {
    use super::*;
    use crate::storage::RegistryToolSummary;

    fn tool(name: &str, invocations: i64, failure: i64) -> RegistryToolSummary {
        RegistryToolSummary {
            name: name.into(),
            invocations,
            failure,
            ..Default::default()
        }
    }

    #[test]
    fn proposal_signals_keep_the_highest_failure_volumes() {
        let mut tools: Vec<_> = (0..22)
            .map(|failure| tool(&format!("tool-{failure:02}"), 1, failure))
            .collect();
        tools.push(tool("unused", 0, 100));

        let ranked = top_tool_signals(&tools);

        assert_eq!(ranked.len(), MAX_PROPOSAL_TOOL_SIGNALS);
        assert_eq!(ranked[0].failure, 21);
        assert_eq!(ranked.last().unwrap().failure, 2);
        assert!(!ranked.iter().any(|tool| tool.name == "unused"));
    }

    #[test]
    fn proposal_signal_character_cap_is_unicode_safe() {
        let capped = cap_signal_chars(&"界".repeat(100), 16);
        assert_eq!(capped.chars().count(), 16);
        assert!(capped.ends_with(" [truncated]"));
    }

    #[test]
    fn proposal_tool_assembly_keeps_warnings_before_verbose_replay_examples() {
        let tools: Vec<_> = (0..16)
            .map(|index| {
                let mut tool = tool(&format!("narrow-{index:02}"), 4, 4);
                tool.id = format!("tool-id-{index:02}");
                tool.sessions = 1;
                tool
            })
            .collect();
        let ranked = top_tool_signals(&tools);
        let replay_examples: Vec<_> = ranked
            .iter()
            .map(|tool| {
                (
                    tool.id.clone(),
                    vec![("failure-tag".into(), "x".repeat(300)); 4],
                )
            })
            .collect();

        let signals = assemble_tool_signal_section(&ranked, &replay_examples);

        let warning = signals.find("Possibly over-specific Tools").unwrap();
        let failure = signals.find("failure tag=").unwrap();
        assert!(warning < failure);
        assert!(signals.contains("narrow-00"));
        assert!(signals.chars().count() <= MAX_PROPOSAL_TOOL_SIGNAL_CHARS);
    }

    #[test]
    fn proposal_tool_replay_examples_are_labeled_per_tool() {
        let mut first = tool("first-tool", 4, 4);
        first.id = "first-id".into();
        let mut second = tool("second-tool", 4, 2);
        second.id = "second-id".into();
        let tools = [first, second];
        let ranked = top_tool_signals(&tools);
        let replay_examples = vec![
            (
                "first-id".into(),
                vec![("first-tag".into(), "first-error".into())],
            ),
            (
                "second-id".into(),
                vec![("second-tag".into(), "second-error".into())],
            ),
        ];

        let signals = assemble_tool_signal_section(&ranked, &replay_examples);

        assert!(signals.contains(
            "failures for Tool first-tool:\n    failure tag=first-tag error=first-error"
        ));
        assert!(signals.contains(
            "failures for Tool second-tool:\n    failure tag=second-tag error=second-error"
        ));
    }

    #[test]
    fn proposal_tool_budget_preserves_other_signal_context() {
        let tools: Vec<_> = (0..16)
            .map(|index| {
                let mut tool = tool(&format!("narrow-{index:02}"), 4, 4);
                tool.id = format!("tool-id-{index:02}");
                tool.sessions = 1;
                tool
            })
            .collect();
        let ranked = top_tool_signals(&tools);
        let replay_examples: Vec<_> = ranked
            .iter()
            .map(|tool| {
                (
                    tool.id.clone(),
                    vec![("failure-tag".into(), "x".repeat(300)); 4],
                )
            })
            .collect();
        let tool_signals = assemble_tool_signal_section(&ranked, &replay_examples);
        let recurring = vec![(2, vec!["run_script".into()], "function run(){}".into())];
        let earlier = vec![("rejected".into(), "Earlier proposal context".into())];
        let signals = assemble_proposal_signals(
            tool_signals,
            !ranked.is_empty(),
            &recurring,
            Some("Run outcome context"),
            &earlier,
        );

        assert!(signals.chars().count() <= MAX_PROPOSAL_SIGNAL_CHARS);
        for context in [
            "Recurring run_script scripts",
            "Run outcome context",
            "Earlier proposal context",
            "function run(){}",
        ] {
            assert!(signals.contains(context));
        }
    }

    #[test]
    fn first_run_lesson_waits_for_recurring_script_evidence() {
        let tool_signals = assemble_tool_signal_section(&[], &[]);
        let recurring = vec![(2, vec!["run_script".into()], "function run(){}".into())];
        let signals = assemble_proposal_signals(tool_signals, false, &recurring, None, &[]);
        assert!(signals.contains("Recurring run_script scripts"));
        assert!(signals.contains("function run(){}"));
        assert!(!signals.contains("no Tool activity yet"));

        let no_activity = assemble_proposal_signals(
            assemble_tool_signal_section(&[], &[]),
            false,
            &[],
            None,
            &[],
        );
        assert!(no_activity.contains("no Tool activity yet"));
    }
}

#[cfg(test)]
mod candidate_prompt_tests {
    use super::*;

    fn assert_capped(value: &str, original: &str, max_bytes: usize) {
        assert!(value.len() <= max_bytes, "{} > {max_bytes}", value.len());
        if original.len() > max_bytes {
            let prefix = value
                .strip_suffix(CANDIDATE_TRUNCATION_MARKER)
                .expect("oversized prompt field has a marker");
            assert!(original.starts_with(prefix));
        } else {
            assert_eq!(value, original);
        }
    }

    #[test]
    fn candidate_prompt_items_truncate_on_utf8_boundaries() {
        let source = format!("synthetic-prefix{}", "界🧪".repeat(1_000));
        let capped = truncate_candidate_text(&source, 128);
        let content = capped
            .strip_suffix(CANDIDATE_TRUNCATION_MARKER)
            .expect("oversized text has a truncation marker");

        assert!(capped.len() <= 128);
        assert!(source.starts_with(content));
        assert!(capped.is_char_boundary(capped.len()));
        assert!(!capped.contains('\u{fffd}'));
    }

    #[test]
    fn candidate_prompt_budget_includes_structured_completion_messages() {
        let options = candidate_output(&Config::default()).unwrap();
        let byte_limit = MAX_CANDIDATE_PROMPT_TOKENS * PROMPT_BYTES_PER_TOKEN;
        let near_limit = "x".repeat(byte_limit - OPTIMISER_PROMPT.len());
        let raw_prompt_bytes = OPTIMISER_PROMPT.len() + near_limit.len();
        let messages = candidate_prompt_messages(&near_limit, &options);
        let rendered_bytes = prompt_message_bytes(&messages);

        assert_eq!(raw_prompt_bytes, byte_limit);
        assert!(rendered_bytes > byte_limit);
        assert!(
            candidate_prompt_token_estimate(&near_limit, &options) > MAX_CANDIDATE_PROMPT_TOKENS
        );
        assert!(messages.iter().any(|message| message["content"]
            .as_str()
            .is_some_and(|content| content.contains("Return exactly one complete JSON value"))));
        assert!(messages.iter().any(|message| message["content"]
            .as_str()
            .is_some_and(|content| content.contains("implementation_js"))));
    }

    #[test]
    fn candidate_prompt_bounds_megabyte_examples_and_preserves_context() {
        let large = format!("inert-input:{}", "x".repeat(1024 * 1024));
        let wide = format!("wide-utf8:{}", "界🧪".repeat(4_000));
        let guidance = format!("GUIDANCE-RETAIN:{wide}");
        let failure = ReplayItem {
            input: large.clone(),
            error: wide.clone(),
            tag: "validation".into(),
            recorded_success: false,
        };
        let success = ReplayItem {
            input: wide.clone(),
            error: String::new(),
            tag: "js".into(),
            recorded_success: true,
        };
        let failures = vec![&failure; 10];
        let successes = vec![&success; 5];
        let options = candidate_output(&Config::default()).unwrap();
        let prompt = build_candidate_prompt(CandidatePromptInput {
            name: &wide,
            version: 1,
            description: &wide,
            metrics: &wide,
            capabilities: &wide,
            memory_mb: 64,
            input_schema: &wide,
            output_schema: &wide,
            code: &wide,
            failures: &failures,
            successes: &successes,
            excluded_count: 8192,
            strategy: Some(&guidance),
            resource: false,
            completion_options: &options,
        })
        .unwrap();
        let messages = candidate_prompt_messages(&prompt, &options);
        let rendered_bytes = prompt_message_bytes(&messages);

        assert!(large.len() >= 1024 * 1024);
        assert!(wide.len() > MAX_CANDIDATE_CODE_BYTES);
        assert!(candidate_prompt_token_estimate(&prompt, &options) <= MAX_CANDIDATE_PROMPT_TOKENS);
        assert!(rendered_bytes <= MAX_CANDIDATE_PROMPT_TOKENS * PROMPT_BYTES_PER_TOKEN);

        let first_line = prompt.lines().next().unwrap();
        let (name, description) = first_line
            .strip_prefix("Tool `")
            .unwrap()
            .split_once("` v1 - ")
            .unwrap();
        assert_capped(name, &wide, MAX_CANDIDATE_TOOL_NAME_BYTES);
        assert_capped(description, &wide, MAX_CANDIDATE_DESCRIPTION_BYTES);
        assert_capped(
            prompt
                .lines()
                .find_map(|line| line.strip_prefix("Current metrics: "))
                .unwrap(),
            &wide,
            MAX_CANDIDATE_GUIDANCE_BYTES,
        );
        assert_capped(
            prompt
                .lines()
                .find_map(|line| line.strip_prefix("Capabilities: "))
                .unwrap()
                .strip_suffix(" memory_mb=64")
                .unwrap(),
            &wide,
            MAX_CANDIDATE_GUIDANCE_BYTES,
        );
        for field in ["Input schema: ", "Output schema: "] {
            assert_capped(
                prompt
                    .lines()
                    .find_map(|line| line.strip_prefix(field))
                    .unwrap(),
                &wide,
                MAX_CANDIDATE_SCHEMA_BYTES,
            );
        }
        let code = prompt
            .split_once("Current code:\n")
            .unwrap()
            .1
            .split_once("\n\nRecorded invocations excluded from replay (not tested): 8192.\n")
            .unwrap()
            .0;
        assert_capped(code, &wide, MAX_CANDIDATE_CODE_BYTES);

        let failure_line = prompt
            .lines()
            .find_map(|line| line.strip_prefix("- failure input="))
            .unwrap();
        let (failure_input, failure_error) = failure_line.split_once(" error=").unwrap();
        assert_capped(failure_input, &large, MAX_CANDIDATE_ITEM_BYTES);
        assert_capped(failure_error, &wide, MAX_CANDIDATE_ITEM_BYTES);
        let success_input = prompt
            .lines()
            .find_map(|line| line.strip_prefix("- success input="))
            .unwrap();
        assert_capped(success_input, &wide, MAX_CANDIDATE_ITEM_BYTES);

        assert!(prompt.contains("Recorded failures (redacted) and successes (must keep working):"));
        assert!(prompt.contains("GUIDANCE-RETAIN:wide-utf8:"));
        let rendered_guidance = prompt
            .split_once("Recorded failures (redacted) and successes (must keep working):\n")
            .unwrap()
            .1
            .split_once("\n- failure input=")
            .unwrap()
            .0;
        assert_capped(rendered_guidance, &guidance, MAX_CANDIDATE_GUIDANCE_BYTES);
        let failure_count = prompt.matches("- failure input=").count();
        let success_count = prompt.matches("- success input=").count();
        assert!(failure_count > 0 && success_count > 0);
        assert!(failure_count < failures.len() || success_count < successes.len());
        assert!(!prompt.contains(&large));
    }

    #[test]
    fn candidate_prompt_keeps_short_fields_unchanged() {
        let failure = ReplayItem {
            input: r#"{"a":1}"#.into(),
            error: "bad value".into(),
            tag: "validation".into(),
            recorded_success: false,
        };
        let success = ReplayItem {
            input: r#"{"a":2}"#.into(),
            error: String::new(),
            tag: "js".into(),
            recorded_success: true,
        };
        let options = candidate_output(&Config::default()).unwrap();
        let prompt = build_candidate_prompt(CandidatePromptInput {
            name: "short-name",
            version: 7,
            description: "short description",
            metrics: "short metrics",
            capabilities: "[\"fs\"]",
            memory_mb: 64,
            input_schema: "short input schema",
            output_schema: "short output schema",
            code: "inert short code text",
            failures: &[&failure],
            successes: &[&success],
            excluded_count: 0,
            strategy: Some("short guidance"),
            resource: false,
            completion_options: &options,
        })
        .unwrap();

        assert!(prompt.contains("Tool `short-name` v7 - short description"));
        assert!(prompt.contains("Current metrics: short metrics"));
        assert!(prompt.contains("Capabilities: [\"fs\"] memory_mb=64"));
        assert!(prompt.contains("Input schema: short input schema"));
        assert!(prompt.contains("Output schema: short output schema"));
        assert!(prompt.contains("Current code:\ninert short code text"));
        assert!(prompt.contains("- failure input={\"a\":1} error=bad value"));
        assert!(prompt.contains("- success input={\"a\":2}"));
        assert!(prompt.contains("short guidance"));
        assert!(!prompt.contains(CANDIDATE_TRUNCATION_MARKER));
    }
}

#[cfg(test)]
mod background_model_http_tests {
    use super::*;
    use axum::{extract::Json as AxumJson, http::StatusCode, response::IntoResponse};
    use std::sync::Mutex;

    async fn run_generation(daemon: &Arc<Daemon>, cfg: &Config) -> Result<()> {
        crate::daemon::counted(
            "optimiser-generate",
            "",
            "",
            daemon.generate_proposal_inner(cfg),
        )
        .await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn proposal_initial_request_and_duplicate_retry_stay_bounded() {
        const LESSON: &str = "Synthetic fixture lesson";
        let env = crate::credential_env::EnvGuard::isolated();
        env.remove("FORMLESS_BASE_URL");
        env.remove("FORMLESS_MODEL");
        env.set("NO_PROXY", "127.0.0.1,localhost");
        env.set("FORMLESS_API_KEY", "offline-test-key");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let app = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(move |AxumJson(body): AxumJson<Value>| {
                let seen = seen.clone();
                async move {
                    let mut seen = seen.lock().unwrap();
                    seen.push(body);
                    let reply = if seen.len() == 1 {
                        json!({
                            "kind": "prompt", "content": LESSON,
                            "rationale": format!("Synthetic rationale: {}", "\"🧪".repeat(16_384)),
                        })
                    } else {
                        json!({"kind": "none"})
                    };
                    AxumJson(json!({
                        "choices": [{"message": {"content": reply.to_string()}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 1, "completion_tokens": 1},
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let root = std::env::temp_dir().join(format!("fl-proposal-{}", uuid::Uuid::new_v4()));
        let paths = crate::paths::Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
        let mut config = Config::default();
        config.provider.base_url = base_url.clone();
        config.provider.model = "loopback-fixture".into();
        config.provider.max_retries = 0;
        config.scripts.recurrence_threshold = 1;
        config.save(&paths).unwrap();
        let daemon = Arc::new(Daemon::new(paths).unwrap());
        let cfg = daemon.config().unwrap();
        assert_eq!(cfg.provider.base_url, base_url);
        let earlier = format!("{LESSON}. {}", "🧪".repeat(24_000));
        daemon
            .with_store(|st| {
                let proposal = st.create_proposal("prompt", &earlier, "Inert history", 0)?;
                st.set_proposal_status(&proposal.id, "rejected")?;
                let session = st.create_session(None)?;
                let run = st.create_run(&session.id)?;
                let (tool, version) = st.create_tool_version(
                    "inert_fixture",
                    "Synthetic fixture",
                    r#"{"type":"object"}"#,
                    r#"{"type":"object"}"#,
                    "Inert source text",
                    &Capabilities::default(),
                    64,
                    "agent",
                )?;
                for case in 0..3 {
                    let error = if case == 2 {
                        format!("Synthetic failure: {} END", "🧪".repeat(256 * 1024))
                    } else {
                        "Short synthetic failure".into()
                    };
                    st.record_invocation(
                        &tool.id,
                        version,
                        Some(&session.id),
                        Some(&run),
                        None,
                        "failure",
                        "js",
                        &json!({"case":case}).to_string(),
                        "",
                        &error,
                        1,
                        100,
                    )?;
                }
                st.record_script(
                    "script-fixture",
                    &session.id,
                    &run,
                    "inert-hash",
                    "Recurring fixture text",
                    &[],
                    "success",
                    "",
                    1,
                    "",
                )?;
                st.set_run_status(&run, "completed")
            })
            .unwrap();

        assert!(run_generation(&daemon, &cfg)
            .await
            .unwrap_err()
            .to_string()
            .starts_with("no new proposal"));
        assert_eq!(
            daemon.with_store(|st| st.list_proposals()).unwrap().len(),
            1
        );
        let requests = std::mem::take(&mut *requests.lock().unwrap());
        drop(daemon);
        let _ = std::fs::remove_dir_all(root);
        assert_eq!(requests.len(), 2);

        let signals = requests[0]["messages"][2]["content"].as_str().unwrap();
        assert_eq!(signals.chars().count(), MAX_PROPOSAL_SIGNAL_CHARS);
        assert!(signals.ends_with(" [truncated]"));
        for request in &requests {
            let messages = request["messages"].as_array().unwrap();
            let rendered_bytes: usize = messages
                .iter()
                .map(|message| message["content"].as_str().unwrap().len())
                .sum();
            assert!(
                rendered_bytes <= 64 * 1024,
                "{rendered_bytes} rendered bytes"
            );
            assert!(messages[0]["content"]
                .as_str()
                .unwrap()
                .contains("Return exactly one complete JSON value"));
            assert!(messages.last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("output_schema"));
            let user = messages[2]["content"].as_str().unwrap();
            assert_eq!(user, signals);
            for context in [
                "Possibly over-specific Tools",
                "failures for Tool inert_fixture:",
                "Recurring fixture text",
                "Runs: 1",
                "Earlier proposals",
                LESSON,
            ] {
                assert!(user.contains(context), "missing {context}");
            }
            let error = user
                .lines()
                .find_map(|line| {
                    let (_, error) = line.split_once(" error=")?;
                    error.starts_with("Synthetic failure: ").then_some(error)
                })
                .unwrap();
            assert_eq!(error.chars().count(), 300);
            assert!(error.ends_with(" [truncated]"), "{error}");
            assert!(user.contains("error=Short synthetic failure\n"));
        }

        let retry = requests[1]["messages"].as_array().unwrap();
        let assistant: Value = serde_json::from_str(retry[3]["content"].as_str().unwrap()).unwrap();
        assert_eq!(assistant["content"], LESSON);
        let rationale = assistant["rationale"].as_str().unwrap();
        assert!(rationale.starts_with("Synthetic rationale: "));
        assert!(rationale.ends_with(" [truncated]"));
        let correction = retry[4]["content"].as_str().unwrap();
        assert!(correction.contains(&format!(
            "That repeats an earlier proposal (rejected): \"{LESSON}"
        )));
        assert!(correction.contains("[truncated]"));
        assert!(
            correction.ends_with(r#"reply with {"kind":"none"} if the signals hold nothing new."#)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn proposal_generation_obeys_override_utility_main_precedence() {
        let env = crate::credential_env::EnvGuard::isolated();
        env.set("NO_PROXY", "127.0.0.1,localhost");
        env.set("FORMLESS_API_KEY", "offline-test-key");
        let models = Arc::new(Mutex::new(Vec::new()));
        let seen = models.clone();
        let app = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(move |AxumJson(body): AxumJson<Value>| {
                let seen = seen.clone();
                async move {
                    let model = body["model"].as_str().unwrap().to_string();
                    seen.lock().unwrap().push(model.clone());
                    if model == "failing-explicit" {
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            AxumJson(json!({"error": "explicit model unavailable"})),
                        )
                            .into_response()
                    } else {
                        let served_model = format!("served-{model}");
                        AxumJson(json!({
                            "model": served_model,
                            "choices": [{"message": {"content": "{\"kind\":\"none\"}"}, "finish_reason": "stop"}],
                            "usage": {"prompt_tokens": 12, "completion_tokens": 3}
                        }))
                        .into_response()
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let root = std::env::temp_dir().join(format!("fl-optimiser-{}", uuid::Uuid::new_v4()));
        let paths = crate::paths::Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();
        std::fs::create_dir_all(&paths.config_dir).unwrap();
        let mut config = crate::config::Config::default();
        config.provider.base_url = base_url;
        config.provider.model = "main".into();
        config.provider.utility_model = Some("utility".into());
        config.provider.fallback_models = vec!["utility".into()];
        config.provider.max_retries = 0;
        config.save(&paths).unwrap();
        let daemon = Arc::new(crate::daemon::Daemon::new(paths).unwrap());
        let base_cfg = daemon.config().unwrap();

        let mut explicit_cfg = base_cfg.clone();
        explicit_cfg.optimiser.model = Some("explicit".into());
        let explicit_result = run_generation(&daemon, &explicit_cfg).await;
        assert!(explicit_result
            .unwrap_err()
            .to_string()
            .contains("no new proposal"));

        let mut failing_cfg = base_cfg.clone();
        failing_cfg.optimiser.model = Some("failing-explicit".into());
        assert!(run_generation(&daemon, &failing_cfg).await.is_err());

        let utility_result = run_generation(&daemon, &base_cfg).await;
        assert!(utility_result
            .unwrap_err()
            .to_string()
            .contains("no new proposal"));

        let mut main_cfg = base_cfg.clone();
        main_cfg.provider.utility_model = None;
        let main_result = run_generation(&daemon, &main_cfg).await;
        assert!(main_result
            .unwrap_err()
            .to_string()
            .contains("no new proposal"));

        let mut invalid_unused_cfg = base_cfg.clone();
        invalid_unused_cfg.provider.model = "auto".into();
        invalid_unused_cfg.provider.utility_model = Some("auto".into());
        invalid_unused_cfg.provider.fallback_models.clear();
        invalid_unused_cfg.provider.routing_models.clear();
        invalid_unused_cfg.optimiser.model = Some("explicit-lazy".into());
        let invalid_unused_result = run_generation(&daemon, &invalid_unused_cfg).await;
        assert!(invalid_unused_result
            .unwrap_err()
            .to_string()
            .contains("no new proposal"));

        assert_eq!(
            *models.lock().unwrap(),
            [
                "explicit",
                "failing-explicit",
                "utility",
                "main",
                "explicit-lazy"
            ]
        );
        let rows = daemon
            .with_reader(|store| store.usage_grouped(None, "purpose"))
            .unwrap();
        assert_eq!(rows.len(), 4, "{rows:?}");
        assert!(rows.iter().all(|row| row.0 == "optimiser-generate"));
        assert!(rows.iter().all(|row| row.1 == "default"));
        let served_models: std::collections::HashSet<_> =
            rows.iter().map(|row| row.2.as_str()).collect();
        assert_eq!(
            served_models,
            [
                "served-explicit",
                "served-utility",
                "served-main",
                "served-explicit-lazy"
            ]
            .into_iter()
            .collect()
        );
        drop(daemon);
        let _ = std::fs::remove_dir_all(root);
    }
}
