use anyhow::{bail, Context, Result};
use formless_core::{presets, Config, Paths};
use std::io::{self, BufRead, IsTerminal, Write};

pub(super) fn run(paths: &Paths) -> Result<()> {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let stderr = io::stderr();
    let mut output = stderr.lock();
    run_with(
        paths,
        &mut input,
        &mut output,
        read_hidden_line,
        formless_core::provider::list_models_with_prices_blocking,
        formless_core::provider::probe_blocking,
    )
}

fn run_with<R, W, H, L, P>(
    paths: &Paths,
    input: &mut R,
    output: &mut W,
    mut read_secret: H,
    mut list_models: L,
    mut probe: P,
) -> Result<()>
where
    R: BufRead,
    W: Write,
    H: FnMut(&mut R, &mut W, &str) -> Result<String>,
    L: FnMut(
        &formless_core::config::ProviderCfg,
        &str,
    ) -> Result<(
        Vec<String>,
        std::collections::HashMap<String, formless_core::config::ModelPrice>,
    )>,
    P: FnMut(
        &formless_core::config::ProviderCfg,
        &str,
        &str,
    ) -> Result<formless_core::provider::ProbeResult>,
{
    let mut cfg = Config::load_file_only(paths)?;
    if cfg.provider.is_configured() {
        bail!(
            "profile '{}' already has a configured provider; use its settings or the TUI setup wizard",
            paths.profile
        );
    }

    writeln!(output, "First-time setup for profile '{}'.", paths.profile)?;
    writeln!(output, "Choose a provider preset:")?;
    for (index, preset) in presets::PRESETS.iter().enumerate() {
        writeln!(output, "  {}. {} ({})", index + 1, preset.name, preset.id)?;
    }
    let choice = prompt_line(input, output, "Provider number or ID")?;
    let preset = select_preset(&choice)?;

    let (api_key, save_key) = if preset.local {
        (String::new(), None)
    } else {
        let env_hint = preset.key_env.unwrap_or("FORMLESS_API_KEY");
        let entered = read_secret(
            input,
            output,
            &format!(
                "API key for {} (hidden; Enter uses ${env_hint} or $FORMLESS_API_KEY if set)",
                preset.name
            ),
        )?;
        let entered = entered.trim().to_owned();
        if entered.chars().any(char::is_whitespace) {
            bail!("API key must not contain internal whitespace");
        }
        let runtime_override = runtime_api_key_override();
        let key = if !entered.is_empty() {
            (entered.clone(), Some(entered))
        } else if let Some((_, key)) = presets::env_key(preset) {
            (key.clone(), Some(key))
        } else if let Some((_, key)) = &runtime_override {
            (key.clone(), None)
        } else {
            (String::new(), None)
        };
        if let (Some((source, override_key)), Some(saved)) = (&runtime_override, &key.1) {
            if override_key != saved {
                writeln!(
                    output,
                    "Note: {source} is set in your environment and overrides the saved key at runtime until unset."
                )?;
            }
        }
        if key.0.is_empty() {
            bail!(
                "an API key is required for {}; setup was not saved",
                preset.name
            );
        }
        key
    };

    cfg.provider.base_url = preset.base_url.to_owned();
    cfg.provider.preset = Some(preset.id.to_owned());
    cfg.provider.api_style = preset.api_style.to_owned();
    cfg.provider.model = preset.default_model.to_owned();

    let (models, listed_prices) = match list_models(&cfg.provider, &api_key) {
        Ok(catalog) => catalog,
        Err(_) => {
            writeln!(output, "Could not list models; enter a model ID manually.")?;
            (Vec::new(), Default::default())
        }
    };
    if models.is_empty() {
        writeln!(
            output,
            "No models were listed; type a model ID to continue."
        )?;
    } else {
        writeln!(output, "Available models:")?;
        for (index, model) in models.iter().enumerate() {
            writeln!(
                output,
                "  {}. {}",
                index + 1,
                crate::table::cell_text(model)
            )?;
        }
    }
    let selection = prompt_line(
        input,
        output,
        "Model number or model ID (Enter for preset default)",
    )?;
    let model = select_model(&selection, &models, &preset.default_model)?;
    cfg.provider.model = model.clone();
    if let Some(suggestion) = cfg
        .provider
        .utility_model_suggestion(&model, &models, &listed_prices)
    {
        writeln!(
            output,
            "A lower-cost utility model is available: {}. It serves compaction, approval summaries, skill distillation and prompt proposals unless a task-specific model is set.",
            crate::table::cell_text(&suggestion)
        )?;
        let utility_selection = prompt_line(
            input,
            output,
            "Utility model number or model ID (Enter to skip)",
        )?;
        if !utility_selection.is_empty() {
            cfg.provider.utility_model =
                Some(select_model(&utility_selection, &models, &suggestion)?);
        }
    }

    for (model, price) in listed_prices {
        if !cfg
            .provider
            .prices
            .get(&model)
            .is_some_and(|saved| saved.retrieved_at.is_none())
        {
            cfg.provider.prices.insert(model, price);
        }
    }
    writeln!(output, "Probing {}...", crate::table::cell_text(&model))?;
    let verdict = match probe(&cfg.provider, &api_key, &model) {
        Ok(verdict) if verdict.tool_calling => verdict,
        Ok(_) => {
            writeln!(
                output,
                "Probe verdict: failed (model does not support tool-calling)."
            )?;
            bail!("setup was not saved because the model cannot run agent Tools");
        }
        Err(error) => {
            writeln!(
                output,
                "Probe verdict: failed ({}).",
                crate::table::cell_text(&format!("{error:#}"))
            )?;
            bail!("setup was not saved");
        }
    };
    writeln!(
        output,
        "Probe verdict: passed (streaming: {}; tool-calling: yes{}).",
        if verdict.streaming { "yes" } else { "no" },
        if verdict.prompt_fallback {
            "; prompt fallback"
        } else {
            ""
        }
    )?;
    formless_core::profile_setup::save_verified_provider(
        paths,
        &mut cfg,
        verdict.prompt_fallback,
        save_key.as_deref(),
    )?;
    let open = formless_core::profile_setup::open_command(&paths.profile);
    writeln!(
        output,
        "Setup saved. Start chatting with `{open} chat` or run `{open} run TASK`."
    )?;
    Ok(())
}

fn prompt_line<R: BufRead, W: Write>(
    input: &mut R,
    output: &mut W,
    prompt: &str,
) -> Result<String> {
    write!(output, "{prompt}: ")?;
    output.flush()?;
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        bail!("setup cancelled: no input received");
    }
    Ok(line.trim().to_owned())
}

fn read_hidden_line<R: BufRead, W: Write>(
    input: &mut R,
    output: &mut W,
    prompt: &str,
) -> Result<String> {
    write!(output, "{prompt}: ")?;
    output.flush()?;
    if !io::stdin().is_terminal() {
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            bail!("setup cancelled: no input received");
        }
        return Ok(line.trim().to_owned());
    }

    crossterm::terminal::enable_raw_mode().context("hide terminal echo for the API key")?;
    let secret = read_hidden_events(|| crossterm::event::read().map_err(Into::into));
    let restored = crossterm::terminal::disable_raw_mode();
    writeln!(output)?;
    restored.context("restore terminal after API key entry")?;
    secret
}

fn read_hidden_events<F>(mut next_event: F) -> Result<String>
where
    F: FnMut() -> Result<crossterm::event::Event>,
{
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
    let mut secret = String::new();
    loop {
        if let Event::Key(event) = next_event()? {
            if event.kind != KeyEventKind::Press {
                continue;
            }
            match event.code {
                KeyCode::Enter => break,
                KeyCode::Backspace => {
                    secret.pop();
                }
                KeyCode::Char('c') if event.modifiers.contains(KeyModifiers::CONTROL) => {
                    bail!("setup cancelled")
                }
                KeyCode::Char(character) => secret.push(character),
                _ => {}
            }
        }
    }
    Ok(secret)
}

fn runtime_api_key_override() -> Option<(&'static str, String)> {
    if let Ok(value) = std::env::var("FORMLESS_API_KEY") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(("FORMLESS_API_KEY", trimmed.to_owned()));
        }
    }
    if let Ok(path) = std::env::var("FORMLESS_API_KEY_FILE") {
        let path = path.trim();
        if !path.is_empty() {
            if let Ok(contents) = std::fs::read_to_string(path) {
                let trimmed = contents.trim();
                if !trimmed.is_empty() {
                    return Some(("FORMLESS_API_KEY_FILE", trimmed.to_owned()));
                }
            }
        }
    }
    None
}

fn select_preset(input: &str) -> Result<&'static presets::Preset> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(&presets::PRESETS[0]);
    }
    if let Ok(index) = input.parse::<usize>() {
        return index
            .checked_sub(1)
            .and_then(|index| presets::PRESETS.get(index))
            .with_context(|| {
                format!(
                    "provider choice must be 1 through {}",
                    presets::PRESETS.len()
                )
            });
    }
    presets::find(input).with_context(|| format!("unknown provider preset '{input}'"))
}

fn select_model(input: &str, models: &[String], default: &str) -> Result<String> {
    let input = input.trim();
    if input.is_empty() {
        if !default.trim().is_empty() {
            return Ok(default.trim().to_owned());
        }
        bail!("a model ID is required");
    }
    if let Ok(index) = input.parse::<usize>() {
        if let Some(model) = index.checked_sub(1).and_then(|index| models.get(index)) {
            return Ok(model.clone());
        }
    }
    Ok(input.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use formless_core::config;
    use formless_core::provider::ProbeResult;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct CleanupKey(Paths);
    impl Drop for CleanupKey {
        fn drop(&mut self) {
            config::delete_api_key(&self.0);
        }
    }

    fn ephemeral_paths(root: &std::path::Path, suffix: &str) -> (Paths, CleanupKey) {
        let profile = format!("setup-test-{}-{suffix}", std::process::id());
        let paths = Paths::from_dirs(root.join("data"), root.join("config"))
            .unwrap()
            .named(&profile)
            .unwrap();
        let cleanup = CleanupKey(paths.clone());
        (paths, cleanup)
    }

    #[test]
    fn setup_picks_numbered_preset_and_model_probes_then_saves_without_echoing_key() {
        let root = tempfile::tempdir().unwrap();
        let (paths, _cleanup) = ephemeral_paths(root.path(), "save");
        let mut input = io::Cursor::new(b"1\nprivate-setup-test-key\n2\n".to_vec());
        let mut output = Vec::new();
        let listed = AtomicBool::new(false);
        let probed = AtomicBool::new(false);

        run_with(
            &paths,
            &mut input,
            &mut output,
            prompt_line,
            |provider, key| {
                assert_eq!(provider.base_url, "https://api.openai.com/v1");
                assert_eq!(key, "private-setup-test-key");
                listed.store(true, Ordering::SeqCst);
                Ok((
                    vec!["gpt-5".into(), "custom-model".into()],
                    Default::default(),
                ))
            },
            |provider, key, model| {
                assert_eq!(provider.preset.as_deref(), Some("openai"));
                assert_eq!(provider.api_style, "chat");
                assert_eq!(key, "private-setup-test-key");
                assert_eq!(model, "custom-model");
                probed.store(true, Ordering::SeqCst);
                Ok(ProbeResult {
                    models: vec!["gpt-5".into(), "custom-model".into()],
                    streaming: true,
                    tool_calling: true,
                    prompt_fallback: false,
                })
            },
        )
        .unwrap();

        let cfg = Config::load_file_only(&paths).unwrap();
        assert!(listed.load(Ordering::SeqCst));
        assert!(probed.load(Ordering::SeqCst));
        assert_eq!(cfg.provider.preset.as_deref(), Some("openai"));
        assert_eq!(cfg.provider.model, "custom-model");
        assert_eq!(
            config::read_secret_file(&paths.key_fallback_file()).as_deref(),
            Some("private-setup-test-key")
        );
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("1. OpenAI"));
        assert!(output.contains("2. custom-model"));
        assert!(output.contains("Probe verdict: passed"));
        assert!(output.contains(&format!("formless --profile {} chat", paths.profile)));
        assert!(output.contains(&format!("formless --profile {} run TASK", paths.profile)));
        assert!(!output.contains("private-setup-test-key"));
    }

    #[test]
    fn failed_probe_reports_verdict_without_saving_provider_or_key() {
        let root = tempfile::tempdir().unwrap();
        let (paths, _cleanup) = ephemeral_paths(root.path(), "fail");
        let mut input = io::Cursor::new(b"1\nprivate-setup-test-key\n1\n".to_vec());
        let mut output = Vec::new();

        let result = run_with(
            &paths,
            &mut input,
            &mut output,
            prompt_line,
            |_, _| Ok((vec!["gpt-5".into()], Default::default())),
            |_, _, _| Err(anyhow::anyhow!("fixture probe failure")),
        );

        assert!(result.is_err());
        assert!(!paths.config_file().exists());
        assert!(config::read_secret_file(&paths.key_fallback_file()).is_none());
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("Probe verdict: failed (fixture probe failure)"));
        assert!(!output.contains("private-setup-test-key"));
    }

    #[test]
    fn hidden_key_events_handle_typing_backspace_enter_and_cancel() {
        use crossterm::event::{
            Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers,
        };
        let press = |code, modifiers| {
            Event::Key(KeyEvent {
                code,
                modifiers,
                kind: KeyEventKind::Press,
                state: KeyEventState::NONE,
            })
        };
        let release = |code| {
            Event::Key(KeyEvent {
                code,
                modifiers: KeyModifiers::NONE,
                kind: KeyEventKind::Release,
                state: KeyEventState::NONE,
            })
        };

        let mut events = vec![
            press(KeyCode::Char('s'), KeyModifiers::NONE),
            release(KeyCode::Char('s')),
            press(KeyCode::Char('x'), KeyModifiers::NONE),
            press(KeyCode::Backspace, KeyModifiers::NONE),
            press(KeyCode::Char('k'), KeyModifiers::NONE),
            press(KeyCode::Enter, KeyModifiers::NONE),
        ]
        .into_iter();
        let secret = read_hidden_events(|| Ok(events.next().unwrap())).unwrap();
        assert_eq!(secret, "sk");

        let mut cancel = vec![
            press(KeyCode::Char('a'), KeyModifiers::NONE),
            press(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ]
        .into_iter();
        let err = read_hidden_events(|| Ok(cancel.next().unwrap())).unwrap_err();
        assert!(err.to_string().contains("setup cancelled"));
    }

    #[test]
    fn model_listing_escapes_terminal_control_sequences() {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::from_dirs(root.path().join("data"), root.path().join("config"))
            .unwrap()
            .named("setup-control-test")
            .unwrap();
        let mut input = io::Cursor::new(b"1\nprivate-setup-test-key\n1\n".to_vec());
        let mut output = Vec::new();
        let malicious = "spoof\u{1b}[2J\n2. fake\u{202e}";

        let result = run_with(
            &paths,
            &mut input,
            &mut output,
            prompt_line,
            |_, _| Ok((vec![malicious.into()], Default::default())),
            |_, _, _| Err(anyhow::anyhow!("bad\u{1b}[31merr")),
        );

        assert!(result.is_err());
        let output = String::from_utf8(output).unwrap();
        assert!(!output.contains('\u{1b}'), "{output:?}");
        assert!(!output.contains('\u{202e}'), "{output:?}");
        assert!(output.contains("\\u{1b}[2J"), "{output:?}");
        assert!(output.contains("\\u{202e}"), "{output:?}");
    }

    #[test]
    fn setup_suggests_and_saves_a_cheaper_utility_model_from_the_listing() {
        let root = tempfile::tempdir().unwrap();
        let (paths, _cleanup) = ephemeral_paths(root.path(), "utility");
        let mut input = io::Cursor::new(b"1\nprivate-setup-test-key\n1\n2\n".to_vec());
        let mut output = Vec::new();
        let retrieved_at = chrono::Utc::now().to_rfc3339();
        let prices = std::collections::HashMap::from([
            (
                "main".into(),
                config::ModelPrice {
                    input: 10.0,
                    output: 20.0,
                    cached_input: None,
                    cache_write_input: None,
                    retrieved_at: Some(retrieved_at.clone()),
                },
            ),
            (
                "cheap".into(),
                config::ModelPrice {
                    input: 2.0,
                    output: 4.0,
                    cached_input: None,
                    cache_write_input: None,
                    retrieved_at: Some(retrieved_at),
                },
            ),
        ]);

        run_with(
            &paths,
            &mut input,
            &mut output,
            prompt_line,
            |_, _| Ok((vec!["main".into(), "cheap".into()], prices.clone())),
            |_, _, model| {
                assert_eq!(model, "main");
                Ok(ProbeResult {
                    models: vec!["main".into()],
                    streaming: true,
                    tool_calling: true,
                    prompt_fallback: false,
                })
            },
        )
        .unwrap();

        let cfg = Config::load_file_only(&paths).unwrap();
        assert_eq!(cfg.provider.utility_model.as_deref(), Some("cheap"));
        assert!(cfg.provider.prices["cheap"].retrieved_at.is_some());
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("A lower-cost utility model is available: cheap"));
        assert!(output
            .contains("compaction, approval summaries, skill distillation and prompt proposals"));
    }

    #[test]
    fn setup_preserves_saved_manual_prices_when_utility_selection_is_skipped() {
        let root = tempfile::tempdir().unwrap();
        let (paths, _cleanup) = ephemeral_paths(root.path(), "manual-prices");
        let manual = config::ModelPrice {
            input: 17.0,
            output: 31.0,
            cached_input: Some(8.0),
            cache_write_input: None,
            retrieved_at: None,
        };
        let mut saved = Config::default();
        saved
            .provider
            .prices
            .insert("manual-model".into(), manual.clone());
        saved.save(&paths).unwrap();

        let retrieved_at = chrono::Utc::now().to_rfc3339();
        let listed_prices = std::collections::HashMap::from([
            (
                "main".into(),
                config::ModelPrice {
                    input: 10.0,
                    output: 20.0,
                    cached_input: None,
                    cache_write_input: None,
                    retrieved_at: Some(retrieved_at.clone()),
                },
            ),
            (
                "cheap".into(),
                config::ModelPrice {
                    input: 2.0,
                    output: 4.0,
                    cached_input: None,
                    cache_write_input: None,
                    retrieved_at: Some(retrieved_at.clone()),
                },
            ),
            (
                "manual-model".into(),
                config::ModelPrice {
                    input: 1.0,
                    output: 2.0,
                    cached_input: None,
                    cache_write_input: None,
                    retrieved_at: Some(retrieved_at),
                },
            ),
        ]);
        let mut input = io::Cursor::new(b"1\nprivate-setup-test-key\n1\n\n".to_vec());
        let mut output = Vec::new();

        run_with(
            &paths,
            &mut input,
            &mut output,
            prompt_line,
            |_, _| {
                Ok((
                    vec!["main".into(), "cheap".into()],
                    listed_prices.clone(),
                ))
            },
            |_, _, model| {
                assert_eq!(model, "main");
                Ok(ProbeResult {
                    models: vec!["main".into()],
                    streaming: true,
                    tool_calling: true,
                    prompt_fallback: false,
                })
            },
        )
        .unwrap();

        let cfg = Config::load_file_only(&paths).unwrap();
        assert_eq!(cfg.provider.utility_model, None);
        assert_eq!(cfg.provider.prices["manual-model"], manual);
        assert!(cfg.provider.prices["main"].retrieved_at.is_some());
        assert!(cfg.provider.prices["cheap"].retrieved_at.is_some());
    }
}
