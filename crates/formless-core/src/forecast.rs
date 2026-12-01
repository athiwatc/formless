//! Read-only local forecasts. No provider factory, credentials or HTTP requests.
use crate::{config::ProviderCfg, provider::Provider, storage::Store, Config, Paths};
use anyhow::{Context, Result};
use formless_protocol::*;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub fn hash(value: &impl serde::Serialize) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(value).unwrap_or_default())
    )
}

/// Shared with live Session snapshots; callers decide whether to persist it.
pub fn effective_prompt(st: &Store, cfg: &Config) -> Result<String> {
    let mut prompt = crate::provenance::mandatory_system(
        &st.effective_system_prompt(crate::provider::SYSTEM_PROMPT)?,
    );
    let skills: Vec<_> = st
        .skill_summaries()?
        .into_iter()
        .filter(|s| s.enabled && !s.retired)
        .map(|s| {
            format!(
                "- {}: {}",
                s.name,
                crate::descriptions::model_text(&s.description)
            )
        })
        .collect();
    if !skills.is_empty() {
        prompt.push_str("\n\nSkills (load one with load_skill before a task it covers):\n");
        prompt.push_str(&crate::provenance::frame(
            "skill_index",
            &[],
            &skills.join("\n"),
        ));
    }
    if !cfg.roles.is_empty() {
        prompt.push_str("\n\nRoles (pass {role: name} to agents.run or llm.complete from a Tool with the agent/llm Capability):");
        for (name, r) in &cfg.roles {
            prompt.push_str(&format!(
                "\n- {name}: {} [{} · {}]",
                if r.description.is_empty() {
                    "(no description)"
                } else {
                    &r.description
                },
                r.provider
                    .as_deref()
                    .unwrap_or(crate::config::DEFAULT_PROVIDER),
                if r.model.is_empty() {
                    "provider default"
                } else {
                    &r.model
                }
            ));
        }
    }
    prompt.push_str(&crate::memory::prompt_block(&st.list_memories()?));
    Ok(prompt)
}

pub fn fresh_prompt(
    st: &Store,
    cfg: &Config,
    session: Option<&SessionInfo>,
    model: &str,
    cwd: Option<&str>,
) -> Result<String> {
    let mut prompt = effective_prompt(st, cfg)?;
    if let Some(cwd) = cwd {
        prompt.push_str(&format!("\n\nWorking directory: {cwd}. Paths the user gives without a leading / are relative to it; pass absolute paths to Tools."));
    }
    if let Some(extra) = cfg
        .provider
        .tool_use_nudge
        .then(|| crate::provider::model_family_addendum(model))
        .flatten()
    {
        prompt.push_str("\n\n");
        prompt.push_str(extra);
    }
    if let Some(instructions) = session.and_then(|s| s.instructions.as_deref()) {
        prompt.push_str(&format!(
            "\n\nStanding instructions for this Session, from the user:\n{instructions}"
        ));
    }
    Ok(prompt)
}

pub fn attachment(name: String, bytes: &[u8]) -> ForecastAttachment {
    let name = crate::daemon::attachment_name(&name);
    let dims = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|r| r.into_dimensions().ok());
    ForecastAttachment {
        mime: crate::daemon::resolve_mime(None, &crate::daemon::cap_name(&name, 120), bytes),
        name,
        bytes: bytes.len() as u64,
        sha256: format!("{:x}", Sha256::digest(bytes)),
        reference: None,
        directory: false,
        width: dims.map(|d| d.0),
        height: dims.map(|d| d.1),
    }
}

/// A display-only reference, never resolved or read by the forecast RPC.
pub fn reference(path: &std::path::Path, directory: bool, bytes: u64) -> ForecastAttachment {
    let value = path.to_string_lossy().into_owned();
    ForecastAttachment {
        name: crate::daemon::attachment_name(
            &path.file_name().unwrap_or_default().to_string_lossy(),
        ),
        bytes,
        sha256: hash(&(json!(value), json!(directory), json!(bytes))),
        reference: Some(value),
        directory,
        ..Default::default()
    }
}

/// A tiny local image header carrying dimensions, only for estimator input.
/// Pixels are never decoded or dispatched: the shared counter reads dimensions.
pub(crate) fn dimension_image(dims: Option<(u32, u32)>) -> String {
    use base64::Engine;
    let Some((w, h)) = dims else {
        return "data:image/png;base64,".into();
    };
    let mut png=base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZkAAAAASUVORK5CYII=").unwrap();
    png[16..20].copy_from_slice(&w.to_be_bytes());
    png[20..24].copy_from_slice(&h.to_be_bytes());
    let mut crc = 0xffff_ffffu32;
    for b in &png[12..29] {
        crc ^= *b as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ if crc & 1 != 0 { 0xedb88320 } else { 0 };
        }
    }
    png[29..33].copy_from_slice(&(!crc).to_be_bytes());
    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png)
    )
}

/// Interrupted calls acquire the same terminal result at admission. Previews
/// render these virtual messages without changing the original transcript.
pub(crate) fn dangling_messages(st: &Store, session: &str) -> Result<Vec<MessageInfo>> {
    Ok(st.dangling_tool_calls(session)?.into_iter().map(|(id,name)|MessageInfo {
        generated_by: None,
        id: String::new(), session_id:session.into(),seq:0,role:"tool".into(),
        content:"error: the run stopped before this call finished; it was not retried. Run it again if it is still needed.".into(),
        created_at:String::new(),meta:Some(crate::daemon::tool_result_meta(&id,&name,true,None)),
    }).collect())
}

pub fn estimate(paths: &Paths, input: &ForecastInput) -> Result<RunForecast> {
    let st = match Store::open_forecast_snapshot(paths)? {
        Some(snapshot) => snapshot,
        None => Store::open_in_memory()?,
    };
    // The private snapshot retains its configuration namespace freeze while quoting.
    let cfg = Config::load(paths)?; // Configuration only, never provider_key/auth.
    estimate_store(&st, &cfg, input)
}

fn range(mut values: Vec<f64>) -> Option<ForecastRange> {
    values.retain(|v| v.is_finite() && *v >= 0.0);
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let q = |p: f64| {
        values[((values.len() as f64 * p).ceil() as usize)
            .saturating_sub(1)
            .min(values.len() - 1)]
    };
    Some(ForecastRange {
        p50: q(0.5),
        p90: q(0.9),
    })
}

pub fn estimate_store(st: &Store, cfg: &Config, input: &ForecastInput) -> Result<RunForecast> {
    estimate_store_with_window(st, cfg, input, None, None)
}

pub(crate) fn estimate_store_with_window(
    st: &Store,
    cfg: &Config,
    input: &ForecastInput,
    cached: Option<&dyn Fn(&str, &ProviderCfg, &str) -> Option<u32>>,
    selected: Option<&str>,
) -> Result<RunForecast> {
    estimate_store_with_window_and_pending_attachments(st, cfg, input, cached, selected, true)
}

pub(crate) struct ModelSelection {
    pub model: String,
    pub role: Option<String>,
    pub provider: String,
    pub main_effort: Option<String>,
    pub main_provider: bool,
}

pub(crate) fn model_selection(
    st: &Store,
    cfg: &Config,
    session: Option<&SessionInfo>,
    override_model: Option<&str>,
) -> Result<ModelSelection> {
    let backend = st.session_main_chat_backend(session.map(|s| s.id.as_str()))?;
    let (wanted, selected_provider, main_effort) = match backend {
        formless_protocol::MainChatBackend::Provider {
            name,
            model,
            effort,
        } => {
            let p = cfg.provider_cfg_ref(Some(&name))?;
            let wanted = p.resolve_alias(override_model.or(model.as_deref()).unwrap_or(&p.model));
            anyhow::ensure!(
                !p.base_url.trim().is_empty() && !wanted.trim().is_empty(),
                "Main Chat provider '{name}' is not configured with an endpoint and model"
            );
            (wanted, Some(name), effort)
        }
        _ => (
            cfg.provider.resolve_alias(
                override_model
                    .or_else(|| session.and_then(|s| s.model.as_deref()))
                    .unwrap_or(&cfg.provider.model),
            ),
            None,
            None,
        ),
    };
    let role = wanted.strip_prefix("role:").map(str::to_owned);
    let role_cfg = role.as_deref().map(|r| cfg.role(r)).transpose()?;
    let role_provider = role_cfg
        .and_then(|r| r.provider.as_deref())
        .unwrap_or(crate::config::DEFAULT_PROVIDER);
    if let Some(selected) = &selected_provider {
        anyhow::ensure!(
            role_cfg.is_none() || selected == role_provider,
            "model '{wanted}' does not use selected Main Chat provider '{selected}'"
        );
    }
    let main_provider = selected_provider.is_some();
    let provider = selected_provider.unwrap_or_else(|| role_provider.to_owned());
    let pcfg = cfg.provider_cfg_ref(Some(&provider))?;
    let model = role_cfg.map_or(wanted, |r| {
        pcfg.resolve_alias(if r.model.is_empty() {
            &pcfg.model
        } else {
            &r.model
        })
    });
    Ok(ModelSelection {
        model,
        role,
        provider,
        main_effort,
        main_provider,
    })
}

pub(crate) fn estimate_store_with_window_and_pending_attachments(
    st: &Store,
    cfg: &Config,
    input: &ForecastInput,
    cached: Option<&dyn Fn(&str, &ProviderCfg, &str) -> Option<u32>>,
    selected: Option<&str>,
    include_pending_attachments: bool,
) -> Result<RunForecast> {
    estimate_store_with_window_and_pending_attachments_and_decision(
        st,
        cfg,
        input,
        cached,
        selected,
        None,
        include_pending_attachments,
    )
}

pub(crate) fn estimate_store_with_window_and_pending_attachments_and_decision(
    st: &Store,
    cfg: &Config,
    input: &ForecastInput,
    cached: Option<&dyn Fn(&str, &ProviderCfg, &str) -> Option<u32>>,
    selected: Option<&str>,
    selected_decision: Option<&Value>,
    include_pending_attachments: bool,
) -> Result<RunForecast> {
    if let Some(forecast) = crate::daemon::main_chat_backend::harness_forecast(st, cfg, input)? {
        return Ok(forecast);
    }
    let mut canonical = input.clone();
    if let Some(model) = &input.options.model {
        anyhow::ensure!(
            input.model.as_ref().is_none_or(|outer| outer == model),
            "forecast model conflicts with Run-only model selector"
        );
        canonical.model = Some(model.clone());
    }
    let input = &canonical;
    let pipeline = crate::pipeline::CompiledRunOptions::compile(input.options.clone())?;
    if usize::from(input.edit_message_id.is_some())
        + usize::from(input.resume)
        + usize::from(input.retry)
        > 1
    {
        anyhow::bail!("choose one forecast operation");
    }
    if input.edit_message_id.is_some() || input.resume || input.retry {
        let session = input
            .session_id
            .as_deref()
            .context("rerun forecast requires a Session")?;
        let copy = st.preview_copy()?;
        if let Some(edit) = &input.edit_message_id {
            copy.edit_message(session, edit, &input.draft)?
                .context("user message not found")?;
        } else if input.retry {
            let (id, _, content) = copy
                .last_user_message(session)?
                .context("nothing to retry")?;
            copy.edit_message(session, &id, &content)?
                .context("user message not found")?;
        } else {
            let (id, status) = copy
                .last_run(session)?
                .filter(|(_, s)| s == "paused" || s == "interrupted")
                .context("nothing to resume")?;
            copy.set_run_status(&id, "resumed")?;
            copy.append_message(session, "system-note", &resume_note(&status))?;
        }
        let projected = ForecastInput {
            draft: String::new(),
            edit_message_id: None,
            resume: false,
            retry: false,
            attachments: Vec::new(),
            ..input.clone()
        };
        let mut result = estimate_store_with_window_and_pending_attachments_and_decision(
            &copy,
            cfg,
            &projected,
            cached,
            selected,
            selected_decision,
            include_pending_attachments,
        )?;
        result.fingerprint = hash(&(
            result.fingerprint,
            &input.edit_message_id,
            input.resume,
            input.retry,
        ));
        return Ok(result);
    }
    let session = input
        .session_id
        .as_deref()
        .map(|id| st.get_session(id))
        .transpose()?
        .flatten();
    if input.session_id.is_some() && session.is_none() {
        anyhow::bail!("no such Session for forecast");
    }
    let selection = model_selection(st, cfg, session.as_ref(), input.model.as_deref())?;
    let selected_role = selection.role.as_deref();
    let role = selected_role
        .map(|r| format!("role:{r}"))
        .unwrap_or_else(|| "main".into());
    let rcfg = selected_role.map(|r| cfg.role(r)).transpose()?;
    let name = selection.provider.as_str();
    let pcfg = cfg.provider_cfg(Some(name))?;
    let mut model = selection.model;
    let requested_model = model.clone();
    let was_routed = ProviderCfg::is_auto_model(&model);
    let mut routing_decision = None;
    if was_routed && selected.is_none() {
        let choice = if let Some(r) = rcfg.filter(|r| !r.candidates.is_empty()) {
            let candidates: Vec<_> = r.candidates.iter().map(|m| pcfg.resolve_alias(m)).collect();
            st.routing_role_choice(cfg, selected_role.unwrap(), name, &candidates, false)?
                .context("no model candidates")?
        } else {
            st.routing_auto_choice(cfg, name, false)?
                .context("no model candidates")?
        };
        model = choice.model.clone();
        let mut explanation = choice.explanation;
        explanation["kind"] = json!(role);
        explanation["requested"] = json!(requested_model);
        explanation["reason_kind"] = json!(choice.reason.kind());
        routing_decision = Some(explanation);
    }
    if let Some(selected) = selected {
        model = selected.to_string();
        if let Some(decision) = selected_decision {
            anyhow::ensure!(
                decision["picked"].as_str() == Some(selected),
                "routing decision does not match selected model"
            );
            routing_decision = Some(decision.clone());
        }
    }
    let routing_pick = was_routed.then(|| model.clone());
    let (window, window_source) = if let Some(window) = pcfg.model_context_tokens.get(&model) {
        (*window, "configured")
    } else if let Some(window) = cached.and_then(|f| f(name, &pcfg, &model)) {
        (window, "cached_endpoint")
    } else {
        (pcfg.context_tokens, "default")
    };
    let cwd = input
        .cwd
        .as_deref()
        .or_else(|| session.as_ref().and_then(|s| s.cwd.as_deref()));
    let defs = crate::tools::preview_tool_definitions(
        st,
        input.session_id.as_deref(),
        cfg.tools.inline_limit,
    )?;
    let prompt = match input
        .session_id
        .as_deref()
        .map(|id| st.session_system_prompt(id))
        .transpose()?
        .flatten()
    {
        Some(p) => p,
        None => fresh_prompt(st, cfg, session.as_ref(), &model, cwd)?,
    };
    let legacy_skill_index = crate::descriptions::has_legacy_skill_index(&prompt);
    let mut ctx = if let Some(id) = input.session_id.as_deref() {
        crate::storage::build_context(st, id, &prompt, window, cfg.compaction.fraction())?.0
    } else {
        vec![json!({"role":"system","content":prompt})]
    };
    pipeline.project_context(&mut ctx)?;
    let context_hash = hash(&ctx);
    let held = if include_pending_attachments {
        input
            .session_id
            .as_deref()
            .map(|id| st.pending_attachments(id))
            .transpose()?
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut logical = Vec::new();
    let mut normalized = held.clone();
    let held_markers: Vec<_> = held
        .iter()
        .filter(|a| a["reference"] != true)
        .take(crate::provider::MAX_NATIVE_ATTACHMENTS)
        .map(|a| {
            let mut marker = a.clone();
            marker["_source_session"] = json!(input.session_id);
            marker["_source_seq"] = json!(0);
            marker
        })
        .collect();
    let held_access = crate::attachment_access::AttachmentAccess::snapshot(
        st,
        &[json!({"_attachments":held_markers})],
    )?;
    let mut descriptor_attempts = 0usize;
    let mut descriptor_source_remaining = crate::provider::MAX_NATIVE_SOURCE_BYTES;
    let mut unknown_held = false;
    for a in &held {
        let eligible = a["reference"] != true;
        let bytes = if eligible && descriptor_attempts < crate::provider::MAX_NATIVE_ATTACHMENTS {
            let marker = &held_markers[descriptor_attempts];
            descriptor_attempts += 1;
            held_access.as_ref().and_then(|access| {
                access
                    .read_charged(
                        marker,
                        crate::daemon::MAX_ATTACHMENT_BYTES,
                        &mut descriptor_source_remaining,
                    )
                    .ok()
            })
        } else {
            None
        };
        if eligible && bytes.is_none() {
            unknown_held = true;
        }
        let mut descriptor = if let Some(bytes) = bytes {
            attachment(
                a["full_name"]
                    .as_str()
                    .or_else(|| a["name"].as_str())
                    .unwrap_or_default()
                    .into(),
                &bytes,
            )
        } else {
            ForecastAttachment {
                name: a["name"].as_str().unwrap_or_default().into(),
                mime: a["mime"].as_str().unwrap_or_default().into(),
                bytes: a["bytes"].as_u64().unwrap_or(0),
                ..Default::default()
            }
        };
        if let Some(mime) = a["mime"].as_str() {
            descriptor.mime = mime.into();
        }
        if a["reference"] == true {
            descriptor.sha256 = hash(&(a["path"].clone(), a["dir"].clone(), a["bytes"].clone()));
            descriptor.reference = a["path"].as_str().map(str::to_string);
            descriptor.directory = a["dir"] == true;
        }
        logical.push(descriptor);
    }
    logical.extend(input.attachments.clone());
    for a in &mut normalized {
        a["_artifact_id"] = a["id"].clone();
        a["id"] = json!("00000000-0000-0000-0000-000000000000");
    }
    for a in &input.attachments {
        if let Some(path) = &a.reference {
            normalized.push(json!({"reference":true,"name":a.name,"path":path,"dir":a.directory,"bytes":a.bytes}));
        } else {
            normalized.push(json!({"id":"00000000-0000-0000-0000-000000000000","name":crate::daemon::cap_name(&a.name,120),"mime":a.mime,"bytes":a.bytes}));
        }
    }
    let preview_images: Vec<_> = input
        .attachments
        .iter()
        .filter(|a| {
            a.reference.is_none()
                && (crate::daemon::is_raster_image(&a.mime)
                    || a.mime == "application/pdf"
                    || a.mime.starts_with("audio/"))
        })
        .cloned()
        .collect();
    let mut preview_range = None;
    if !input.draft.is_empty() {
        let message = MessageInfo {
            generated_by: None,
            id: "forecast".into(),
            session_id: input.session_id.clone().unwrap_or_default(),
            seq: 0,
            role: "user".into(),
            content: input.draft.clone(),
            created_at: String::new(),
            meta: Some(json!({"attachments":normalized}).to_string()),
        };
        let projected = crate::storage::provider_message(&message);
        let markers = projected["_attachments"].as_array().map_or(0, Vec::len);
        if !preview_images.is_empty() {
            preview_range = Some((
                ctx.len(),
                markers.saturating_sub(preview_images.len()),
                preview_images.as_slice(),
            ));
        }
        ctx.push(projected);
    }
    if let Some(session) = input.session_id.as_deref() {
        ctx.extend(
            dangling_messages(st, session)?
                .iter()
                .map(crate::storage::provider_message),
        );
    }
    // A keyless Provider only formats local context; this engine never calls a
    // provider factory or sends through its explicitly proxy-free HTTP client.
    let provider = Provider::with_key(
        pcfg.clone(),
        String::new(),
        reqwest::Client::builder().no_proxy().build()?,
    )
    .with_name(name)
    .resolved_dispatch(&model)
    .with_attachment_snapshot(st, &ctx)?;
    let key = crate::tokens::provider_key(name, &pcfg);
    let ratio = st.token_ratio(&key, &model)?;
    let fallback_native_possible = ctx
        .iter()
        .flat_map(|m| m["_attachments"].as_array().into_iter().flatten())
        .any(|a| {
            let mime = a["mime"].as_str().unwrap_or_default();
            (mime == "application/pdf" || mime.starts_with("audio/"))
                && pcfg.fallback_models.iter().any(|fallback| {
                    provider.accepts_attachment(mime, &pcfg.resolve_alias(fallback))
                })
        });
    let ctx = provider.prepare_forecast_attachments(&ctx, &model, preview_range);
    let unknown_media_tokens = crate::tokens::has_native_media(&json!(&ctx));
    let prompt_tokens =
        crate::tokens::calibrated(provider.prompt_tokens(&ctx, &defs, &model), ratio);
    let basis = ForecastBasis {
        provider_key: key,
        model: model.clone(),
        role: role.clone(),
        reasoning_effort: input
            .options
            .reasoning_effort
            .clone()
            .or(selection.main_effort)
            .or_else(|| {
                if let Some(r) = rcfg {
                    r.reasoning_effort.clone().or(pcfg.reasoning_effort.clone())
                } else if selection.main_provider {
                    pcfg.reasoning_effort.clone()
                } else {
                    session
                        .as_ref()
                        .and_then(|s| s.reasoning_effort.clone())
                        .or(pcfg.reasoning_effort.clone())
                }
            }),
        session_id: input.session_id.clone(),
        cwd_hash: hash(&cwd),
        tools_hash: hash(&defs),
        prompt_tokens,
    };
    let share_cwd = basis.cwd_hash != hash(&Option::<String>::None);
    let comparables = st.forecast_comparables(&basis, name, share_cwd, cfg)?;
    let mut steps = Vec::new();
    let mut tokens = Vec::new();
    let mut costs = Vec::new();
    let mut durations = Vec::new();
    let mut caches = Vec::new();
    let mut crossings = 0;
    let threshold = window as f64 * cfg.compaction.fraction();
    for run in &comparables {
        let scale = prompt_tokens as f64 / run.prompt_tokens.max(1) as f64;
        steps.push(run.steps as f64);
        tokens.push(run.tokens as f64 * scale);
        durations.push(run.duration_ms as f64);
        if let Some(cost) = run.cost_usd {
            costs.push(cost * scale);
        }
        if run.peak_prompt_tokens as f64 * scale > threshold {
            crossings += 1;
        }
        if let Some(cached) = run.cached_fraction {
            caches.push(cached);
        }
    }
    let n = steps.len();
    let unpriced = pcfg.price_for(&model).is_none();
    let cost_usd = if unpriced || costs.len() != n {
        None
    } else {
        range(costs)
    };
    let will_compact = prompt_tokens as f64 > threshold;
    let confirmation_required = cfg
        .limits
        .forecast_confirm_usd
        .zip(cost_usd.as_ref())
        .is_some_and(|(limit, r)| r.p90 > limit);
    let mut warnings = vec![
        "Local calibrated heuristic; empirical ranges are forecasts, not limits or guarantees"
            .into(),
        "Legacy Runs without frozen inputs excluded; interrupted/unknown outcomes excluded; at most 50 newest comparable observations from the last 2000 recorded Runs".into(),
    ];
    if pipeline.has_schema() {
        warnings.push("A schema mismatch can add one paid repair request; this is not a guaranteed cost ceiling".into());
    }
    if legacy_skill_index {
        warnings.push(crate::descriptions::LEGACY_SKILL_INDEX_ERROR.into());
    }
    if window_source == "default" {
        warnings.push("Endpoint context window is not cached; compaction risk uses configured/default window and may differ at dispatch".into());
    }
    warnings.push("Crossing the compaction trigger also requires a complete older turn; the flag is not a guarantee".into());
    if !logical.is_empty() {
        warnings.push("Attachment token counts use local dimensions/detail and reference metadata; unsupported media are uncertain".into());
    }
    if fallback_native_possible {
        warnings.push("A configured fallback can use native audio/PDF; its media token expansion/cost is unknown and may differ from the initial-model estimate".into());
    }
    if unknown_media_tokens {
        warnings.push("Native audio/PDF input tokens and media pricing are unknown locally; prompt tokens cover text/known images only, excluding the encoded payload and provider-side document/audio expansion".into());
    }
    if unknown_held {
        warnings.push("Some held attachment hashes/dimensions remain unknown: ownership, size, or the bounded descriptor-read budget could not be verified".into());
    }
    if logical
        .iter()
        .any(|a| crate::daemon::is_raster_image(&a.mime))
    {
        warnings.push("Image resource reservations are conservative for metadata-only previews; native parts may change when owned bytes are verified".into());
    }
    if n > 0 && n < 10 {
        warnings.push(format!("Small empirical sample (N={n}); p50/p90 are observed quantiles, not statistical confidence bounds"));
    }
    if n == 0 {
        warnings.push(
            "Cache behaviour and future compaction risk unknown without comparable history".into(),
        );
        warnings.push("No comparable history yet: prompt-size-only estimate".into());
    }
    if unpriced {
        warnings.push("Unpriced model: no dollar forecast".into());
    } else if n > 0 && cost_usd.is_none() {
        warnings.push("Incomplete historical prices: no dollar forecast".into());
    }
    if was_routed || rcfg.is_some_and(|r| ProviderCfg::is_auto_model(&r.model)) {
        warnings.push("Auto-model estimate uses local deterministic selection; routing/exploration/fallback may choose differently".into());
    }
    let mut f = RunForecast {
        fingerprint: String::new(),
        basis,
        routing_pick,
        routing_decision,
        comparable_runs: n,
        comparables,
        steps: range(steps),
        tokens: range(tokens),
        cost_usd,
        duration_ms: range(durations),
        context_tokens: window,
        context_source: window_source.into(),
        will_compact,
        compaction_probability: if will_compact {
            Some(1.0)
        } else if n > 0 {
            Some(crossings as f64 / n as f64)
        } else {
            None
        },
        cached_fraction: range(caches),
        unpriced,
        warnings,
        confirmation_required,
        confirmation_id: None,
        hint: String::new(),
    };
    // Comparables and the measured values used by this quote are part of f.
    // Updates in other Runs do not invalidate an otherwise identical quote.
    let mut fingerprint_cfg = cfg.clone();
    fingerprint_cfg.naming.auto_download_migration_done = false;
    let mut fingerprint_forecast = f.clone();
    if let Some(decision) = fingerprint_forecast.routing_decision.as_mut() {
        if let Some(fields) = decision.as_object_mut() {
            fields.remove("as_of");
        }
    }
    f.fingerprint = hash(&(
        context_hash,
        &input.draft,
        &input.options,
        session
            .as_ref()
            .map(|s| (&s.model, &s.reasoning_effort, &s.cwd, &s.instructions)),
        st.session_main_chat_backend(input.session_id.as_deref())?,
        &logical,
        &fingerprint_cfg,
        ratio,
        &fingerprint_forecast,
    ));
    f.hint = format!(
        "{} prompt tokens · {}{}{}",
        prompt_tokens,
        match &f.cost_usd {
            Some(c) => format!("~${:.2}–{:.2} · ", c.p50, c.p90),
            None => String::new(),
        },
        match &f.steps {
            Some(s) => format!("~{:.0} steps · {n} comparable Runs ({model}/{role})", s.p50),
            None => format!("no history yet ({model}/{role})"),
        },
        if will_compact {
            " · will compact"
        } else if unpriced {
            " · unpriced"
        } else {
            ""
        }
    );
    if legacy_skill_index {
        f.hint = format!("Blocked: legacy Skill index; use /fork · {}", f.hint);
    }
    Ok(f)
}

pub fn resume_note(status: &str) -> String {
    format!("The previous run was {status} before it finished. Continue the user's task from where it stopped; do not repeat work already done above.")
}

fn forecast_count(value: f64) -> String {
    let rounded = format!("{value:.0}");
    let digits = rounded.strip_prefix('-').unwrap_or(&rounded);
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return rounded;
    }
    let mut grouped = String::new();
    if rounded.starts_with('-') {
        grouped.push('-');
    }
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

fn forecast_duration(ms: f64) -> String {
    let millis = ms.round() as u64;
    if millis > 0 && millis < 1_000 {
        let fractional = format!("{millis:03}");
        return format!("0.{}s", fractional.trim_end_matches('0'));
    }
    let seconds = millis / 1_000;
    let mut text = String::new();
    for (n, unit) in [
        (seconds / 3600, "h"),
        (seconds / 60 % 60, "m"),
        (seconds % 60, "s"),
    ] {
        if n > 0 {
            text.push_str(&format!("{n}{unit}"));
        }
    }
    if text.is_empty() {
        "0s".into()
    } else {
        text
    }
}

fn forecast_cost(value: f64) -> String {
    if value != 0.0 && value.abs() < 0.00005 {
        format!("${value:.2e}")
    } else if value != 0.0 && value.abs() < 0.01 {
        format!("${value:.4}")
    } else {
        format!("${value:.2}")
    }
}

pub fn describe(f: &RunForecast) -> String {
    let show = |range: &Option<ForecastRange>, format: fn(f64) -> String| {
        range.as_ref().map_or_else(
            || "unknown (no comparable history or price)".into(),
            |range| format!("p50 {} / p90 {}", format(range.p50), format(range.p90)),
        )
    };
    let percent = |p| format!("{:.0}%", 100.0 * p);
    let mut lines = vec![
        f.hint.clone(),
        format!("Steps: {}", show(&f.steps, forecast_count)),
        format!("Tokens: {}", show(&f.tokens, forecast_count)),
        format!("Cost: {}", show(&f.cost_usd, forecast_cost)),
        format!("Duration: {}", show(&f.duration_ms, forecast_duration)),
        format!("Cached fraction: {}", show(&f.cached_fraction, percent)),
        format!(
            "Compaction probability: {}",
            f.compaction_probability
                .map_or_else(|| "unknown".into(), percent)
        ),
    ];
    lines.extend(f.warnings.iter().cloned());
    lines.join("\n")
}

pub fn metrics(st: &Store, cfg: &Config) -> Result<Value> {
    // The forecast window and its observations come from one read snapshot.
    st.read_transaction(|st| {
        let forecasts = st.recorded_forecasts_limited(200)?;
        let ids: Vec<_> = forecasts.iter().map(|(id, _)| id.as_str()).collect();
        let facts = st.forecast_metric_inputs(&ids, cfg)?;
        Ok(render_metrics(forecasts, facts))
    })
}

fn render_metrics(
    forecasts: Vec<(String, RunForecast)>,
    mut facts: std::collections::HashMap<String, crate::storage::ForecastMetricInput>,
) -> Value {
    let mut rows = Vec::new();
    for (id, f) in forecasts {
        let Some(run) = facts.remove(&id) else {
            continue;
        };
        let cost = run.cost;
        let main_peak = run.main_peak;
        let served = run.served;
        let quoted_provider = f
            .basis
            .provider_key
            .rsplit_once(':')
            .map(|(name, _)| name)
            .unwrap_or(crate::config::DEFAULT_PROVIDER);
        let basis_match = !served.is_empty()
            && served
                .iter()
                .all(|(provider, model)| provider == quoted_provider && model == &f.basis.model);
        let served_main: Vec<_> = served
            .into_iter()
            .map(|(provider, model)| json!({"provider":provider,"model":model}))
            .collect();
        let complete = run.complete;
        let actual = (run.prompt_tokens + run.completion_tokens) as f64;
        let finished = run.status == "completed" && complete;
        let error = f
            .tokens
            .as_ref()
            .filter(|_| finished)
            .map(|r| actual - r.p50);
        let coverage = f
            .tokens
            .as_ref()
            .filter(|_| finished)
            .map(|r| actual >= r.p50 && actual <= r.p90);
        let comparison = |range: &Option<ForecastRange>, actual: Option<f64>| match (
            range,
            actual.filter(|_| finished),
        ) {
            (Some(r), Some(actual)) => {
                json!({"error":actual-r.p50,"covered_p50_p90":actual>=r.p50 && actual<=r.p90})
            }
            _ => json!({"error":null,"covered_p50_p90":null}),
        };
        let comparisons = json!({"steps":comparison(&f.steps,Some(run.steps as f64)),"tokens":comparison(&f.tokens,complete.then_some(actual)),"cost_usd":comparison(&f.cost_usd,cost.filter(|_|complete)),"duration_ms":comparison(&f.duration_ms,Some(run.duration_ms as f64))});
        rows.push(json!({"run_id":id,"model":f.basis.model,"role":f.basis.role,"status":run.status,"comparable_runs":f.comparable_runs,"forecast":f,"actual":{"steps":run.steps,"tokens":complete.then_some(actual),"cost_usd":cost.filter(|_|complete),"usage_complete":complete,"peak_main_prompt_tokens":main_peak,"served_main":served_main,"basis_match":basis_match,"duration_ms":run.duration_ms},"comparison":comparisons,"token_error":error,"token_covered_p50_p90":coverage,"calibration_eligible":finished && basis_match && main_peak>0}));
    }
    json!(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn forecast_description_formats_history_and_unknowns_without_blank_lines() {
        let mut f: RunForecast = serde_json::from_value(json!({
            "fingerprint": "fixture",
            "basis": {
                "provider_key": "fixture", "model": "fixture", "role": "fixture",
                "session_id": null, "cwd_hash": "fixture", "tools_hash": "fixture",
                "prompt_tokens": 0
            },
            "comparable_runs": 0, "steps": null, "tokens": null,
            "cost_usd": null, "duration_ms": null, "context_tokens": 0,
            "context_source": "fixture", "will_compact": false,
            "compaction_probability": null, "cached_fraction": null,
            "unpriced": true, "warnings": [], "confirmation_required": false,
            "hint": "Synthetic forecast"
        }))
        .unwrap();
        assert_eq!(
            describe(&f),
            "Synthetic forecast\nSteps: unknown (no comparable history or price)\nTokens: unknown (no comparable history or price)\nCost: unknown (no comparable history or price)\nDuration: unknown (no comparable history or price)\nCached fraction: unknown (no comparable history or price)\nCompaction probability: unknown"
        );

        let range = |p50, p90| Some(ForecastRange { p50, p90 });
        f.comparable_runs = 3;
        f.steps = range(12.0, 31.0);
        f.tokens = range(48_213.0, 90_551.0);
        f.cost_usd = range(0.0002, 0.004);
        f.duration_ms = range(84_211.0, 240_000.0);
        f.cached_fraction = range(0.42, 0.8);
        f.compaction_probability = Some(0.1);
        f.warnings = vec![
            "First fixture warning".into(),
            "Second fixture warning".into(),
        ];
        let original = serde_json::to_value(&f).unwrap();
        assert_eq!(
            describe(&f),
            "Synthetic forecast\nSteps: p50 12 / p90 31\nTokens: p50 48,213 / p90 90,551\nCost: p50 $0.0002 / p90 $0.0040\nDuration: p50 1m24s / p90 4m\nCached fraction: p50 42% / p90 80%\nCompaction probability: 10%\nFirst fixture warning\nSecond fixture warning"
        );
        assert_eq!(serde_json::to_value(&f).unwrap(), original);
    }

    #[test]
    fn forecast_human_rounding_preserves_subsecond_and_small_cost_information() {
        assert_eq!(forecast_count(999.6), "1,000");
        assert_eq!(forecast_duration(400.0), "0.4s");
        assert_eq!(forecast_duration(999.49), "0.999s");
        assert_eq!(forecast_duration(999.5), "1s");
        assert_eq!(forecast_duration(3_600_000.0), "1h");
        assert_eq!(forecast_cost(0.0), "$0.00");
        assert_eq!(forecast_cost(0.000001), "$1.00e-6");
        assert_eq!(forecast_cost(0.0001), "$0.0001");
        assert_eq!(forecast_cost(0.3456), "$0.35");
    }

    fn config() -> Config {
        let mut c = Config::default();
        c.provider.model = "model".into();
        c.provider.base_url = "http://127.0.0.1:9".into();
        c.provider
            .model_context_tokens
            .insert("model".into(), 100_000);
        c.provider.prices.insert(
            "model".into(),
            crate::config::ModelPrice {
                input: 10.0,
                output: 20.0,
                ..Default::default()
            },
        );
        c.naming.enabled = false;
        c
    }

    #[test]
    fn forecast_routing_provenance_tracks_effective_model_selector() {
        let st = Store::open_in_memory().unwrap();
        let mut cfg = config();
        cfg.provider.model = "auto".into();
        cfg.provider.routing_models = vec!["routed-model".into()];
        let session_id = st.create_session(None).unwrap().id;
        let explicit = estimate_store(
            &st,
            &cfg,
            &ForecastInput {
                session_id: Some(session_id.clone()),
                options: RunOptions {
                    model: Some("explicit-model".into()),
                    ..Default::default()
                },
                draft: "task".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(explicit.basis.model, "explicit-model");
        assert_eq!(explicit.routing_pick, None);

        let automatic_input = ForecastInput {
            session_id: Some(session_id),
            model: Some("auto".into()),
            draft: "task".into(),
            ..Default::default()
        };
        let automatic = estimate_store(&st, &cfg, &automatic_input).unwrap();
        assert_eq!(automatic.basis.model, "routed-model");
        assert_eq!(automatic.routing_pick.as_deref(), Some("routed-model"));
        let decision = automatic.routing_decision.as_ref().unwrap();
        assert_eq!(decision["picked"], automatic.basis.model);
        assert_eq!(decision["requested"], "auto");
        assert_eq!(decision["reason_kind"], "explore");

        std::thread::sleep(std::time::Duration::from_millis(10));
        let refreshed = estimate_store(&st, &cfg, &automatic_input).unwrap();
        assert_ne!(
            decision["as_of"],
            refreshed.routing_decision.as_ref().unwrap()["as_of"]
        );
        assert_eq!(automatic.fingerprint, refreshed.fingerprint);
    }

    #[test]
    fn naming_download_migration_marker_does_not_change_forecast_fingerprint() {
        let st = Store::open_in_memory().unwrap();
        let mut cfg = config();
        let session = st.create_session(None).unwrap().id;
        let input = ForecastInput {
            session_id: Some(session),
            draft: "task".into(),
            ..Default::default()
        };
        let before = estimate_store(&st, &cfg, &input).unwrap();
        cfg.naming.auto_download_migration_done = true;
        let after = estimate_store(&st, &cfg, &input).unwrap();
        assert_eq!(before.fingerprint, after.fingerprint);
    }

    fn completed(st: &Store, cfg: &Config, f: &RunForecast, steps: i64, status: &str) -> String {
        let id = st
            .create_run(f.basis.session_id.as_deref().unwrap())
            .unwrap();
        st.record_forecast(&id, f).unwrap();
        for step in 0..steps {
            st.bump_run_steps(&id).unwrap();
            st.record_forecast_request(&id, "run").unwrap();
            st.record_usage_full(
                f.basis.session_id.as_deref().unwrap(),
                &id,
                "default",
                "model",
                &crate::provider::Usage {
                    prompt_tokens: 100,
                    completion_tokens: if step == 0 { 20 } else { 0 },
                    cached_tokens: 50,
                    reported: 3,
                    ..Default::default()
                },
                "run",
            )
            .unwrap();
        }
        st.set_run_status(&id, status).unwrap();
        assert!(st.forecast_usage(&id, cfg).unwrap().0.is_some());
        id
    }
    #[test]
    fn previews_are_read_only_and_without_history_invent_no_ranges() {
        let st = Store::open_in_memory().unwrap();
        let c = config();
        let sid = st.create_session(None).unwrap().id;
        let input = ForecastInput {
            session_id: Some(sid.clone()),
            draft: "你好 inspect JSON".into(),
            ..Default::default()
        };
        let f = estimate_store(&st, &c, &input).unwrap();
        assert!(f.basis.prompt_tokens > 0);
        assert_eq!(f.comparable_runs, 0);
        assert!(
            f.steps.is_none()
                && f.tokens.is_none()
                && f.cost_usd.is_none()
                && f.duration_ms.is_none()
        );
        assert!(!st.session_has_filler(&sid).unwrap());
        assert!(st.session_system_prompt(&sid).unwrap().is_none());
        assert!(st.list_messages(&sid).unwrap().is_empty());
        assert!(st.run_metrics(10).unwrap().is_empty());
        assert!(st.pending_attachments(&sid).unwrap().is_empty());
        assert_eq!(f, estimate_store(&st, &c, &input).unwrap());
        let legacy = st.create_run(&sid).unwrap();
        st.set_run_status(&legacy, "completed").unwrap();
        assert_eq!(estimate_store(&st, &c, &input).unwrap().comparable_runs, 0);
    }
    #[test]
    fn a_full_history_keeps_the_same_ordered_samples_and_quote_ranges() {
        let st = Store::open_in_memory().unwrap();
        let mut cfg = config();
        let session = st.create_session(None).unwrap().id;
        let input = ForecastInput {
            session_id: Some(session.clone()),
            draft: "draft with a bounded quote".into(),
            ..Default::default()
        };
        let quote = estimate_store(&st, &cfg, &input).unwrap();
        let mut unrelated = quote.clone();
        unrelated.basis.role = "other role".into();
        for _ in 0..1948 {
            let id = st.create_run(&session).unwrap();
            st.record_forecast(&id, &unrelated).unwrap();
            st.set_run_status(&id, "completed").unwrap();
        }
        assert_eq!(estimate_store(&st, &cfg, &input).unwrap(), quote);
        let first = completed(&st, &cfg, &quote, 1, "completed");
        let second = completed(&st, &cfg, &quote, 2, "completed");
        let few = estimate_store(&st, &cfg, &input).unwrap();
        let (_, few_statements) = st.count_forecast_statements(|| {
            st.forecast_comparables(&few.basis, "default", false, &cfg)
                .unwrap()
        });
        assert_eq!(
            few.comparables
                .iter()
                .map(|c| c.run_id.as_str())
                .collect::<Vec<_>>(),
            [second.as_str(), first.as_str()]
        );
        assert_eq!(few.steps, Some(ForecastRange { p50: 1.0, p90: 2.0 }));
        assert_ne!(quote.fingerprint, few.fingerprint);
        let mut expected = Vec::new();
        for _ in 0..50 {
            expected.push(completed(&st, &cfg, &quote, 1, "completed"));
        }
        expected.reverse();
        assert_eq!(st.recorded_forecasts().unwrap().len(), 2000);
        let full = estimate_store(&st, &cfg, &input).unwrap();
        let (selected, full_statements) = st.count_forecast_statements(|| {
            st.forecast_comparables(&full.basis, "default", false, &cfg)
                .unwrap()
        });
        assert_eq!(selected, full.comparables);
        assert_eq!(few_statements, full_statements);
        assert!(full_statements <= 5, "{full_statements} SQL statements");
        assert_eq!(
            full.comparables
                .iter()
                .map(|c| &c.run_id)
                .collect::<Vec<_>>(),
            expected.iter().collect::<Vec<_>>()
        );
        let legacy = st
            .run_metrics(2000)
            .unwrap()
            .into_iter()
            .map(|run| (run.run_id.clone(), run))
            .collect::<std::collections::HashMap<_, _>>();
        for sample in &full.comparables {
            let metrics = &legacy[&sample.run_id];
            let (cost, peak, cache) = st.forecast_usage(&sample.run_id, &cfg).unwrap();
            assert_eq!(sample.steps, metrics.steps);
            assert_eq!(
                sample.tokens,
                metrics.prompt_tokens + metrics.completion_tokens
            );
            assert_eq!(sample.duration_ms, metrics.duration_ms);
            assert_eq!(sample.cost_usd, cost);
            assert_eq!(sample.peak_prompt_tokens, peak);
            assert_eq!(
                sample.cached_fraction,
                Some(cache as f64 / metrics.prompt_tokens as f64)
            );
        }
        assert_eq!(full.steps, Some(ForecastRange { p50: 1.0, p90: 1.0 }));
        assert_eq!(
            full.tokens,
            Some(ForecastRange {
                p50: 120.0,
                p90: 120.0
            })
        );
        assert_eq!(
            full.warnings.as_slice(),
            &few.warnings[..full.warnings.len()]
        );
        assert!(few
            .warnings
            .last()
            .unwrap()
            .starts_with("Small empirical sample (N=2)"));
        assert!(full.hint.contains("50 comparable Runs"));
        let id = st.create_run(&session).unwrap();
        st.record_forecast(&id, &unrelated).unwrap();
        assert_eq!(estimate_store(&st, &cfg, &input).unwrap(), full);

        cfg.provider.prices.clear();
        let unpriced = estimate_store(&st, &cfg, &input).unwrap();
        assert!(unpriced
            .comparables
            .iter()
            .all(|sample| sample.cost_usd.is_none()));
        assert!(unpriced.cost_usd.is_none());
        assert!(unpriced.hint.ends_with(" · unpriced"));
        assert_ne!(unpriced.fingerprint, full.fingerprint);
    }

    #[test]
    fn comparable_quantiles_unknown_prices_outcomes_and_metrics_are_truthful() {
        let st = Store::open_in_memory().unwrap();
        let mut c = config();
        let sid = st.create_session(None).unwrap().id;
        let input = ForecastInput {
            session_id: Some(sid),
            draft: "a task".into(),
            ..Default::default()
        };
        let first = estimate_store(&st, &c, &input).unwrap();
        for steps in [1, 2, 8, 10] {
            completed(&st, &c, &first, steps, "completed");
        }
        completed(&st, &c, &first, 100, "paused");
        let f = estimate_store(&st, &c, &input).unwrap();
        assert_eq!(f.comparable_runs, 4);
        assert_eq!(f.steps.as_ref().unwrap().p50, 2.0);
        assert_eq!(f.steps.as_ref().unwrap().p90, 10.0);
        assert_eq!(f.tokens.as_ref().unwrap().p50, 220.0);
        assert_eq!(f.tokens.as_ref().unwrap().p90, 1020.0);
        assert!(f.cost_usd.as_ref().unwrap().p90 > 0.0);
        assert!(f.cached_fraction.is_some());
        let id = completed(&st, &c, &f, 3, "completed");
        assert!(
            st.record_forecast(&id, &first).is_err(),
            "admission snapshots are immutable"
        );
        let rows = metrics(&st, &c).unwrap();
        let row = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["run_id"] == id)
            .unwrap();
        assert_eq!(row["token_error"].as_f64(), Some(100.0));
        assert_eq!(row["comparison"]["tokens"]["error"].as_f64(), Some(100.0));
        assert_eq!(row["comparison"]["steps"]["error"].as_f64(), Some(1.0));
        assert_eq!(row["forecast"]["comparables"].as_array().unwrap().len(), 4);
        assert_eq!(row["token_covered_p50_p90"], true);
        let paused = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["status"] == "paused")
            .unwrap();
        assert_eq!(paused["token_error"], Value::Null);
        assert_eq!(paused["calibration_eligible"], false);
        c.provider.prices.clear();
        let f = estimate_store(&st, &c, &input).unwrap();
        assert!(f.unpriced && f.cost_usd.is_none() && f.steps.is_some());
    }
    #[test]
    fn unrelated_model_tools_location_and_compaction_are_not_hidden() {
        let st = Store::open_in_memory().unwrap();
        let mut c = config();
        let sid = st.create_session(None).unwrap().id;
        let input = ForecastInput {
            session_id: Some(sid.clone()),
            draft: "task".into(),
            ..Default::default()
        };
        let f = estimate_store(&st, &c, &input).unwrap();
        let mut foreign = f.clone();
        foreign.basis.tools_hash = "other snapshot".into();
        completed(&st, &c, &foreign, 2, "completed");
        assert_eq!(estimate_store(&st, &c, &input).unwrap().comparable_runs, 0);
        completed(&st, &c, &f, 2, "completed");
        let other = st.create_session(None).unwrap().id;
        let other = ForecastInput {
            session_id: Some(other),
            draft: "task".into(),
            ..Default::default()
        };
        assert_eq!(
            estimate_store(&st, &c, &other).unwrap().comparable_runs,
            0,
            "unknown cwd does not make other Sessions comparable"
        );
        c.provider.model_context_tokens.insert("model".into(), 1);
        let f = estimate_store(&st, &c, &input).unwrap();
        assert!(f.will_compact);
        assert_eq!(f.compaction_probability, Some(1.0));
    }
    #[test]
    fn byte_bound_attachment_previews_equal_uploaded_input_and_do_not_read_rpc_paths() {
        let root = std::env::temp_dir().join(format!("fl-forecast-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let st = Store::open(&root.join("formless.db")).unwrap();
        let mut c = config();
        c.provider.vision = Some(true);
        let sid = st.create_session(None).unwrap().id;
        std::fs::create_dir_all(root.join("artifacts")).unwrap();
        let path = root.join("artifacts/real.png");
        image::DynamicImage::new_rgb8(512, 512).save(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let descriptor = attachment("[real].png".into(), &bytes);
        let input = ForecastInput {
            session_id: Some(sid.clone()),
            draft: "inspect this".into(),
            attachments: vec![descriptor.clone()],
            ..Default::default()
        };
        let preview = estimate_store(&st, &c, &input).unwrap();
        let artifact_id = st
            .save_artifact(Some(&sid), path.to_str().unwrap(), "", bytes.len() as i64)
            .unwrap();
        st.add_pending_attachment(&sid,&json!({"id":artifact_id,"name":descriptor.name,"mime":descriptor.mime,"path":path,"bytes":bytes.len()})).unwrap();
        let uploaded = estimate_store(
            &st,
            &c,
            &ForecastInput {
                attachments: vec![],
                ..input.clone()
            },
        )
        .unwrap();
        assert_eq!(
            preview.fingerprint, uploaded.fingerprint,
            "upload nonce does not change confirmed semantic inputs"
        );
        assert_eq!(preview.basis.prompt_tokens, uploaded.basis.prompt_tokens);
        let forged:ForecastAttachment=serde_json::from_value(json!({"name":"rpc","mime":"image/png","bytes":10,"width":null,"height":null,"path":"/private/not/a/preview/file"})).unwrap();
        assert!(forged.sha256.is_empty());
        assert!(estimate_store(
            &st,
            &c,
            &ForecastInput {
                attachments: vec![forged],
                ..input.clone()
            }
        )
        .is_ok());
        let changed = ForecastInput {
            draft: "changed".into(),
            attachments: vec![],
            ..input
        };
        assert_ne!(
            uploaded.fingerprint,
            estimate_store(&st, &c, &changed).unwrap().fingerprint
        );
        drop(st);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn missing_or_partial_usage_is_unknown_in_metrics_and_never_a_comparable() {
        let st = Store::open_in_memory().unwrap();
        let c = config();
        let sid = st.create_session(None).unwrap().id;
        let input = ForecastInput {
            session_id: Some(sid.clone()),
            draft: "task".into(),
            ..Default::default()
        };
        let f = estimate_store(&st, &c, &input).unwrap();
        for reported in [0, 1, 2] {
            let run = st.create_run(&sid).unwrap();
            st.record_forecast(&run, &f).unwrap();
            st.bump_run_steps(&run).unwrap();
            st.record_forecast_request(&run, "run").unwrap();
            if reported != 0 {
                st.record_usage_full(
                    &sid,
                    &run,
                    "default",
                    "model",
                    &crate::provider::Usage {
                        prompt_tokens: 100,
                        completion_tokens: 20,
                        reported,
                        ..Default::default()
                    },
                    "run",
                )
                .unwrap();
            }
            st.set_run_status(&run, "completed").unwrap();
            let rows = metrics(&st, &c).unwrap();
            let row = rows
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["run_id"] == run)
                .unwrap();
            assert_eq!(row["actual"]["tokens"], Value::Null);
            assert_eq!(row["actual"]["cost_usd"], Value::Null);
            assert_eq!(row["calibration_eligible"], false);
            assert_eq!(row["token_error"], Value::Null);
            assert_eq!(estimate_store(&st, &c, &input).unwrap().comparable_runs, 0);
        }
    }

    #[test]
    fn quote_binds_session_calibration_and_newly_completed_history() {
        let st = Store::open_in_memory().unwrap();
        let c = config();
        let sid = st.create_session(None).unwrap().id;
        let input = ForecastInput {
            session_id: Some(sid.clone()),
            draft: "task".into(),
            ..Default::default()
        };
        let first = estimate_store(&st, &c, &input).unwrap();
        let foreign = ForecastInput {
            session_id: Some(st.create_session(None).unwrap().id),
            ..input.clone()
        };
        assert_ne!(
            first.fingerprint,
            estimate_store(&st, &c, &foreign).unwrap().fingerprint
        );
        st.set_session_model(&sid, None, Some("high".into()))
            .unwrap();
        let effort = estimate_store(&st, &c, &input).unwrap();
        assert_ne!(first.fingerprint, effort.fingerprint);
        assert_eq!(effort.basis.reasoning_effort.as_deref(), Some("high"));
        st.set_session_model(&sid, None, None).unwrap();
        st.observe_prompt_tokens(&first.basis.provider_key, "model", 100, 400)
            .unwrap();
        let calibrated = estimate_store(&st, &c, &input).unwrap();
        assert!(calibrated.basis.prompt_tokens > first.basis.prompt_tokens);
        assert_ne!(first.fingerprint, calibrated.fingerprint);
        let id = completed(&st, &c, &calibrated, 2, "running");
        let running = estimate_store(&st, &c, &input).unwrap();
        st.set_run_status(&id, "completed").unwrap();
        let done = estimate_store(&st, &c, &input).unwrap();
        assert_ne!(running.fingerprint, done.fingerprint);
        assert_eq!(done.comparable_runs, 1);
    }

    #[test]
    fn role_named_main_and_local_cached_windows_match_actual_selection() {
        let st = Store::open_in_memory().unwrap();
        let mut c = config();
        let mut named = c.provider.clone();
        named.base_url = "http://127.0.0.1:8".into();
        named.model = "named-model".into();
        named.model_context_tokens.clear();
        c.providers.insert("named".into(), named.clone());
        c.roles.insert(
            "main".into(),
            crate::config::RoleCfg {
                provider: Some("named".into()),
                model: "named-model".into(),
                ..Default::default()
            },
        );
        let input = ForecastInput {
            model: Some("role:main".into()),
            draft: "task".into(),
            ..Default::default()
        };
        let f = estimate_store_with_window(
            &st,
            &c,
            &input,
            Some(&|name, _, model| {
                assert_eq!((name, model), ("named", "named-model"));
                Some(1)
            }),
            None,
        )
        .unwrap();
        assert_eq!(f.basis.role, "role:main");
        assert_eq!(f.basis.model, "named-model");
        assert_eq!(
            f.basis.provider_key,
            crate::tokens::provider_key("named", &named)
        );
        assert_eq!(f.context_source, "cached_endpoint");
        assert!(f.will_compact);
        let offline = estimate_store(&st, &c, &input).unwrap();
        assert_eq!(offline.context_source, "default");
        assert!(offline.warnings.iter().any(|w| w.contains("window")));
        c.providers
            .get_mut("named")
            .unwrap()
            .model_context_tokens
            .insert("named-model".into(), 100_000);
        let configured = estimate_store_with_window(
            &st,
            &c,
            &input,
            Some(&|_, _, _| panic!("explicit configured window wins")),
            None,
        )
        .unwrap();
        assert_eq!(configured.context_source, "configured");
    }

    #[test]
    fn prospective_resume_edit_and_retry_never_mutate_source_and_are_stable() {
        let st = Store::open_in_memory().unwrap();
        let c = config();
        let sid = st.create_session(None).unwrap().id;
        let user = st.append_message(&sid, "user", "original").unwrap();
        st.append_message(&sid, "assistant", "answer").unwrap();
        let run = st.create_run(&sid).unwrap();
        st.set_run_status(&run, "paused").unwrap();
        let before = st.list_messages(&sid).unwrap();
        for operation in 0..3 {
            let input = ForecastInput {
                session_id: Some(sid.clone()),
                draft: if operation == 0 {
                    "edited".into()
                } else {
                    String::new()
                },
                edit_message_id: (operation == 0).then(|| user.id.clone()),
                retry: operation == 1,
                resume: operation == 2,
                ..Default::default()
            };
            let first = estimate_store(&st, &c, &input).unwrap();
            let second = estimate_store(&st, &c, &input).unwrap();
            assert_eq!(
                first.fingerprint, second.fingerprint,
                "prospective operation {operation}"
            );
            assert_eq!(
                serde_json::to_value(st.list_messages(&sid).unwrap()).unwrap(),
                serde_json::to_value(&before).unwrap()
            );
            assert_eq!(st.last_run(&sid).unwrap().unwrap().1, "paused");
        }
    }
    #[test]
    fn rerun_forecasts_preserve_the_selected_routing_decision() {
        let st = Store::open_in_memory().unwrap();
        let mut cfg = config();
        cfg.provider.model = "auto".into();
        cfg.provider
            .model_context_tokens
            .insert("premium".into(), 100_000);
        let session_id = st.create_session(None).unwrap().id;
        let user = st.append_message(&session_id, "user", "original").unwrap();
        st.append_message(&session_id, "assistant", "answer")
            .unwrap();
        let prior = st.create_run(&session_id).unwrap();
        st.set_run_status(&prior, "paused").unwrap();
        let decision = json!({
            "kind":"auto",
            "requested":"auto",
            "picked":"premium",
            "reason":"approved choice",
            "reason_kind":"explore",
            "candidates":[]
        });

        for operation in 0..3 {
            let input = ForecastInput {
                session_id: Some(session_id.clone()),
                model: Some("auto".into()),
                draft: if operation == 0 {
                    "edited".into()
                } else {
                    String::new()
                },
                edit_message_id: (operation == 0).then(|| user.id.clone()),
                retry: operation == 1,
                resume: operation == 2,
                ..Default::default()
            };
            let forecast = estimate_store_with_window_and_pending_attachments_and_decision(
                &st,
                &cfg,
                &input,
                None,
                Some("premium"),
                Some(&decision),
                true,
            )
            .unwrap();
            assert_eq!(forecast.basis.model, "premium");
            assert_eq!(forecast.routing_decision.as_ref(), Some(&decision));
            let run = st.create_run(&session_id).unwrap();
            st.record_forecast(&run, &forecast).unwrap();
            let persisted = st
                .routing_decisions(20)
                .unwrap()
                .into_iter()
                .find(|entry| entry["run_id"] == run)
                .unwrap();
            assert_eq!(persisted["reason"], "approved choice");
            st.set_run_status(&run, "paused").unwrap();
        }
    }
    #[test]
    fn held_descriptor_count_and_source_bytes_are_bounded_before_file_reads() {
        for (size, repeats) in [(1u64, 16usize), (16 * 1024 * 1024, 2)] {
            let root =
                std::env::temp_dir().join(format!("fl-held-read-budget-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(root.join("artifacts")).unwrap();
            let st = Store::open(&root.join("formless.db")).unwrap();
            let sid = st.create_session(None).unwrap().id;
            let attach = |name: &str| {
                let path = root.join("artifacts").join(name);
                std::fs::File::create(&path).unwrap().set_len(size).unwrap();
                let id = st
                    .save_artifact(Some(&sid), path.to_str().unwrap(), "", size as i64)
                    .unwrap();
                json!({"id":id,"path":path,"bytes":size,"mime":"application/octet-stream","name":name})
            };
            let known = attach("known.bin");
            let omitted = attach("omitted.bin");
            // Inert references do not consume the descriptor's candidate cap.
            for n in 0..16 {
                st.add_pending_attachment(
                    &sid,
                    &json!({"reference":true,"path":format!("inert-{n}"),"bytes":0}),
                )
                .unwrap();
            }
            for _ in 0..repeats {
                st.add_pending_attachment(&sid, &known).unwrap();
            }
            for _ in 0..100 {
                st.add_pending_attachment(&sid, &omitted).unwrap();
            }
            let input = ForecastInput {
                session_id: Some(sid),
                ..Default::default()
            };
            let c = config();
            let first = estimate_store(&st, &c, &input).unwrap();
            assert!(first
                .warnings
                .iter()
                .any(|w| w.contains("hashes/dimensions remain unknown")));
            use std::io::{Seek, Write};
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .open(omitted["path"].as_str().unwrap())
                .unwrap();
            file.seek(std::io::SeekFrom::Start(0)).unwrap();
            file.write_all(b"x").unwrap();
            drop(file);
            let second = estimate_store(&st, &c, &input).unwrap();
            assert_eq!(
                first.fingerprint, second.fingerprint,
                "outside budget stays unknown, not purportedly hashed"
            );
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .open(known["path"].as_str().unwrap())
                .unwrap();
            file.write_all(b"y").unwrap();
            drop(file);
            assert_ne!(
                first.fingerprint,
                estimate_store(&st, &c, &input).unwrap().fingerprint,
                "eligible known bytes still bind identity"
            );
            drop(st);
            std::fs::remove_dir_all(root).unwrap();
        }
    }
    #[test]
    fn repeated_owned_images_and_metadata_previews_share_request_wide_preparation() {
        let root = std::env::temp_dir().join(format!(
            "fl-forecast-native-budget-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(root.join("artifacts")).unwrap();
        let st = Store::open(&root.join("formless.db")).unwrap();
        let sid = st.create_session(None).unwrap().id;
        let path = root.join("artifacts/image.png");
        image::DynamicImage::new_rgb8(8, 8).save(&path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let id = st
            .save_artifact(Some(&sid), path.to_str().unwrap(), "", bytes.len() as i64)
            .unwrap();
        let attachment =
            json!({"id":id,"path":path,"name":"image.png","mime":"image/png","bytes":bytes.len()});
        for count in [8, 20, 1] {
            st.append_message_meta(
                &sid,
                "user",
                "repeated images",
                Some(json!({"attachments":vec![attachment.clone();count]}).to_string()),
            )
            .unwrap();
        }
        let mut c = config();
        c.provider.vision = Some(true);
        let session = st.get_session(&sid).unwrap().unwrap();
        let prompt = fresh_prompt(&st, &c, Some(&session), &c.provider.model, None).unwrap();
        let ctx = crate::storage::build_context(
            &st,
            &sid,
            &prompt,
            c.provider.context_tokens,
            c.compaction.fraction(),
        )
        .unwrap()
        .0;
        let defs =
            crate::tools::preview_tool_definitions(&st, Some(&sid), c.tools.inline_limit).unwrap();
        let p = Provider::with_key(c.provider.clone(), String::new(), reqwest::Client::new())
            .with_attachment_snapshot(&st, &ctx)
            .unwrap();
        let prepared = p.prepare_attachments(&ctx, &c.provider.model);
        let images = prepared
            .iter()
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .filter(|v| v["type"] == "image_url")
            .count();
        assert_eq!(images, 16);
        assert_eq!(
            p.prepare_attachments(&ctx, &c.provider.model),
            prepared,
            "cache cannot change bounded prefix"
        );
        let quote = estimate_store(
            &st,
            &c,
            &ForecastInput {
                session_id: Some(sid.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            quote.basis.prompt_tokens,
            p.prompt_tokens(&ctx, &defs, &c.provider.model)
        );
        // A new metadata-only draft shares the same exhausted count budget;
        // preview upload nonce/held identity cannot reset it.
        let descriptor = super::attachment("image.png".into(), &bytes);
        let preview = estimate_store(
            &st,
            &c,
            &ForecastInput {
                session_id: Some(sid.clone()),
                draft: "next".into(),
                attachments: vec![descriptor],
                ..Default::default()
            },
        )
        .unwrap();
        st.add_pending_attachment(&sid, &attachment).unwrap();
        let held = estimate_store(
            &st,
            &c,
            &ForecastInput {
                session_id: Some(sid),
                draft: "next".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(preview.basis.prompt_tokens, held.basis.prompt_tokens);
        assert_eq!(preview.fingerprint, held.fingerprint);
        drop(st);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn attachment_preview_matches_resize_prompt_tools_and_reference_semantics() {
        let root =
            std::env::temp_dir().join(format!("fl-forecast-geometry-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("wide.png");
        image::DynamicImage::new_rgb8(4096, 1024)
            .save(&path)
            .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        for prompt_tools in [false, true] {
            let profile = root.join(if prompt_tools { "prompt" } else { "native" });
            std::fs::create_dir_all(profile.join("artifacts")).unwrap();
            let owned = profile.join("artifacts/wide.png");
            std::fs::copy(&path, &owned).unwrap();
            let st = Store::open(&profile.join("formless.db")).unwrap();
            let mut c = config();
            c.provider.vision = Some(true);
            c.provider.image_max_px = 256;
            if prompt_tools {
                c.provider.tool_mode = "prompt".into();
            }
            let sid = st.create_session(None).unwrap().id;
            let input = ForecastInput {
                session_id: Some(sid.clone()),
                draft: "inspect image".into(),
                attachments: vec![attachment("wide.png".into(), &bytes)],
                ..Default::default()
            };
            let preview = estimate_store(&st, &c, &input).unwrap();
            let artifact_id = st
                .save_artifact(Some(&sid), owned.to_str().unwrap(), "", bytes.len() as i64)
                .unwrap();
            st.add_pending_attachment(&sid,&json!({"id":artifact_id,"path":owned,"name":"wide.png","mime":"image/png","bytes":bytes.len()})).unwrap();
            let uploaded = estimate_store(
                &st,
                &c,
                &ForecastInput {
                    attachments: vec![],
                    ..input
                },
            )
            .unwrap();
            assert_eq!(
                preview.basis.prompt_tokens, uploaded.basis.prompt_tokens,
                "prompt_tools={prompt_tools}"
            );
            assert_eq!(preview.fingerprint, uploaded.fingerprint);
        }
        let st = Store::open_in_memory().unwrap();
        let c = config();
        let sid = st.create_session(None).unwrap().id;
        // Arbitrary reference metadata cannot cause a local read. It is the
        // exact text that an independently validated AttachPath would supply.
        let absent = root.join("not-a-real-directory");
        let descriptor = reference(&absent, true, 0);
        let input = ForecastInput {
            session_id: Some(sid.clone()),
            draft: "inspect reference".into(),
            attachments: vec![descriptor],
            ..Default::default()
        };
        let preview = estimate_store(&st, &c, &input).unwrap();
        st.add_pending_attachment(&sid,&json!({"reference":true,"name":"not-a-real-directory","path":absent,"dir":true,"bytes":0})).unwrap();
        let uploaded = estimate_store(
            &st,
            &c,
            &ForecastInput {
                attachments: vec![],
                ..input
            },
        )
        .unwrap();
        assert_eq!(preview.fingerprint, uploaded.fingerprint);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn owned_offline_quote_release_is_process_isolated() {
        use std::process::{Command, Stdio};
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "forecast::tests::owned_offline_quote_releases_source_freeze_before_any_output",
                "--ignored",
                "--test-threads=1",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let start = std::time::Instant::now();
        while child.try_wait().unwrap().is_none() {
            if start.elapsed() > std::time::Duration::from_secs(10) {
                let _ = child.kill();
                let _ = child.wait();
                panic!("owned offline quote fixture did not settle");
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let result = child.wait_with_output().unwrap();
        assert!(
            String::from_utf8_lossy(&result.stdout).contains("running 1 test"),
            "private release fixture must actually execute"
        );
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }
    // The positive kernel-release assertion must run without sibling test
    // processes briefly inheriting its pre-exec lock descriptors.
    #[test]
    #[ignore = "private subprocess fixture, exercised by owned_offline_quote_release_is_process_isolated"]
    fn owned_offline_quote_releases_source_freeze_before_any_output() {
        let env = crate::credential_env::EnvGuard::isolated();
        for key in ["FORMLESS_MODEL", "FORMLESS_BASE_URL", "FORMLESS_SECURE"] {
            env.remove(key);
        }
        let root = std::env::temp_dir().join(format!("fl-forecast-owned-{}", uuid::Uuid::new_v4()));
        let paths = Paths::from_dirs(root.join("data"), root.join("config")).unwrap();
        config().save(&paths).unwrap();
        let st = Store::open(&paths.db_file()).unwrap();
        let sid = st.create_session(None).unwrap().id;
        drop(st);
        let reader = Store::open_forecast_snapshot(&paths).unwrap().unwrap();
        assert!(
            crate::profile_lock::ProfileLock::hierarchy_shared(&paths).is_err(),
            "configuration writer must not race a live snapshot quote"
        );
        Config::load_file_only(&paths).unwrap();
        drop(reader);
        let quote = estimate(
            &paths,
            &ForecastInput {
                session_id: Some(sid),
                draft: "task".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let lease = crate::profile_lock::ProfileLock::hierarchy_shared(&paths)
            .expect("owned quote cannot retain source maintenance during output");
        assert!(!serde_json::to_string_pretty(&quote).unwrap().is_empty());
        drop(lease);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn nested_request_costs_count_without_inventing_main_session_compaction_risk() {
        let st = Store::open_in_memory().unwrap();
        let c = config();
        let sid = st.create_session(None).unwrap().id;
        let input = ForecastInput {
            session_id: Some(sid.clone()),
            draft: "task".into(),
            ..Default::default()
        };
        let initial = estimate_store(&st, &c, &input).unwrap();
        assert!(!initial.will_compact);
        let run = completed(&st, &c, &initial, 1, "completed");
        st.record_forecast_request(&run, "llm").unwrap();
        st.record_usage_full(
            &sid,
            &run,
            "default",
            "model",
            &crate::provider::Usage {
                prompt_tokens: 1_000_000,
                completion_tokens: 1,
                reported: 3,
                ..Default::default()
            },
            "llm",
        )
        .unwrap();
        let following = estimate_store(&st, &c, &input).unwrap();
        assert_eq!(following.comparable_runs, 1);
        assert_eq!(following.compaction_probability, Some(0.0));
        assert_eq!(following.comparables[0].peak_prompt_tokens, 100);
        assert_eq!(following.tokens.as_ref().unwrap().p50, 1_000_121.0);
        assert!(
            following.cost_usd.unwrap().p50 > 10.0,
            "nested paid work remains in the total"
        );
    }
    #[test]
    fn metrics_exposes_served_identity_and_excludes_fallbacks_from_model_calibration() {
        let st = Store::open_in_memory().unwrap();
        let c = config();
        let sid = st.create_session(None).unwrap().id;
        let input = ForecastInput {
            session_id: Some(sid.clone()),
            draft: "task".into(),
            ..Default::default()
        };
        let first = estimate_store(&st, &c, &input).unwrap();
        completed(&st, &c, &first, 1, "completed");
        let quoted = estimate_store(&st, &c, &input).unwrap();
        for (provider, model) in [("default", "fallback"), ("other-provider", "model")] {
            let id = st.create_run(&sid).unwrap();
            st.record_forecast(&id, &quoted).unwrap();
            st.bump_run_steps(&id).unwrap();
            st.record_forecast_request(&id, "run").unwrap();
            st.record_usage_full(
                &sid,
                &id,
                provider,
                model,
                &crate::provider::Usage {
                    prompt_tokens: 100,
                    completion_tokens: 40,
                    reported: 3,
                    ..Default::default()
                },
                "run",
            )
            .unwrap();
            st.set_run_status(&id, "completed").unwrap();
            let rows = metrics(&st, &c).unwrap();
            let row = rows
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["run_id"] == id)
                .unwrap();
            assert_eq!(row["actual"]["tokens"].as_f64(), Some(140.0));
            assert_eq!(
                row["actual"]["served_main"],
                json!([{"provider":provider,"model":model}])
            );
            assert_eq!(row["actual"]["basis_match"], false);
            assert_eq!(row["calibration_eligible"], false);
            assert_eq!(
                row["token_error"].as_f64(),
                Some(20.0),
                "forecast errors remain measurable even when dispatch differs"
            );
        }
        assert_eq!(estimate_store(&st, &c, &input).unwrap().comparable_runs, 1);
    }
}
