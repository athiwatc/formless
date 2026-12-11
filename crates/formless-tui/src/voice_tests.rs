//! Local test doubles only: no microphone, sound device, daemon or provider.
use super::*;
use crate::tests::test_app;
use ratatui::{backend::TestBackend, Terminal};
use std::{fs, path::PathBuf, sync::OnceLock, thread};

fn helper(code: &str, mark: &Path) -> Vec<String> {
    static PYTHON: OnceLock<String> = OnceLock::new();
    let interpreter = PYTHON.get_or_init(|| {
        let python = std::env::var("FORMLESS_TEST_PYTHON")
            .unwrap_or_else(|_| if cfg!(windows) { "python" } else { "python3" }.into());
        let output = Command::new(python)
            .args(["-I", "-B", "-c", "import sys; print(sys.executable)"])
            .output()
            .expect("Python 3 test fixture");
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    });
    vec![
        interpreter.clone(),
        "-I".into(),
        "-B".into(),
        "-c".into(),
        format!("import sys,time,pathlib; marker=pathlib.Path(sys.argv[1]); {code}"),
        mark.to_str().unwrap().into(),
    ]
}

fn synthetic() -> (App, PathBuf) {
    let mut app = test_app();
    app.enhanced_keys = true;
    fs::create_dir_all(&app.paths.data_dir).unwrap();
    let mark = app.paths.data_dir.join("voice-fixture");
    app.voice.cfg = VoiceCfg {
        record: helper("sys.stdout.buffer.write(b'\\x01\\x02'*160); sys.stdout.buffer.flush(); marker.write_bytes(b'recording'); time.sleep(20)", &mark),
        transcribe: helper("import io,wave; w=wave.open(io.BytesIO(sys.stdin.buffer.read())); assert (w.getnchannels(),w.getsampwidth(),w.getframerate())==(1,2,16000); assert w.readframes(160)==b'\\x01\\x02'*160; print('/new draft')", &mark),
        speak: helper("marker.write_bytes(sys.stdin.buffer.read()); time.sleep(20)", &mark),
    };
    (app, mark)
}

fn hold(kind: KeyEventKind) -> KeyEvent {
    KeyEvent::new_with_kind(KeyCode::F(8), KeyModifiers::NONE, kind)
}

fn wait_for(mut condition: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(8);
    while !condition() {
        assert!(Instant::now() < until, "voice fixture did not finish");
        thread::sleep(Duration::from_millis(10));
    }
}

fn start(app: &mut App, mark: &Path) {
    app.key(hold(KeyEventKind::Press));
    app.key(hold(KeyEventKind::Repeat));
    assert!(app.voice.job.is_none());
    let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
    let frame = terminal.draw(|f| crate::draw(f, app)).unwrap();
    let row: String = frame
        .buffer
        .content()
        .iter()
        .take(90)
        .map(|c| c.symbol())
        .collect();
    assert!(row.starts_with("MIC RECORDING"), "{row}");
    assert!(!mark.exists());
    app.voice_after_draw(frame.area);
    wait_for(|| fs::read(mark).is_ok_and(|s| s == b"recording"));
}

#[test]
fn held_key_has_visible_indicator_and_only_creates_an_editable_literal_draft() {
    let (mut app, mark) = synthetic();
    app.input.set("before ");
    start(&mut app, &mark);
    app.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.input.expanded(), "before ");
    app.key(hold(KeyEventKind::Release));
    assert!(app.voice.label().unwrap().contains("Transcribing"));
    wait_for(|| {
        app.voice_tick();
        app.voice.job.is_none()
    });
    assert_eq!(app.input.expanded(), "before /new draft", "{:?}", app.notes);
    assert!(app.input.is_literal());
    assert!(app.messages.is_empty() && !app.running());
    assert!(app.input.undo());
    assert_eq!(app.input.expanded(), "before ");
}

#[test]
fn no_start_on_tap_repeat_or_tiny_terminal_and_escape_stops_recording() {
    let (mut app, mark) = synthetic();
    app.key(hold(KeyEventKind::Repeat));
    app.voice_after_draw(Rect::new(0, 0, 80, 24));
    app.key(hold(KeyEventKind::Press));
    app.key(hold(KeyEventKind::Release));
    app.voice_after_draw(Rect::new(0, 0, 80, 24));
    app.key(hold(KeyEventKind::Press));
    app.voice_after_draw(Rect::new(0, 0, 8, 1));
    app.key(hold(KeyEventKind::Release));
    assert!(!mark.exists() && app.voice.label().is_none());
    start(&mut app, &mark);
    app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.key(hold(KeyEventKind::Repeat));
    app.key(hold(KeyEventKind::Press));
    assert!(app.voice.label().is_none());
    app.key(hold(KeyEventKind::Release));
    app.voice_tick();
    assert!(app.voice.label().is_none() && app.input.is_empty());
}

#[test]
fn missing_and_failed_helpers_issue_one_note_and_preserve_the_draft() {
    let mut app = test_app();
    let baseline = app.notes.len();
    app.key(hold(KeyEventKind::Press));
    assert_eq!(app.notes.len(), baseline + 1);
    assert!(app.notes.last().unwrap().contains("[voice]"));
    let (mut app, mark) = synthetic();
    let baseline = app.notes.len();
    app.input.set("user draft");
    app.voice.cfg.transcribe = helper("sys.stdin.buffer.read(); sys.exit(1)", &mark);
    start(&mut app, &mark);
    app.key(hold(KeyEventKind::Release));
    wait_for(|| {
        app.voice_tick();
        app.voice.job.is_none()
    });
    app.voice_tick();
    assert_eq!(app.notes.len(), baseline + 1);
    assert_eq!(app.notes.last().unwrap(), TRANSCRIBE);
    assert_eq!(app.input.expanded(), "user draft");
}

fn event(text: &str) -> Event {
    Event::MessageComplete {
        session_id: "s1".into(),
        run_id: "run".into(),
        message: MessageInfo {
            id: "a".into(),
            session_id: "s1".into(),
            role: "assistant".into(),
            seq: 1,
            content: text.into(),
            meta: None,
            created_at: String::new(),
            generated_by: None,
        },
    }
}

#[test]
fn only_successful_final_answers_are_spoken_and_escape_interrupts() {
    let (mut app, mark) = synthetic();
    app.on_event(Event::RunStarted {
        session_id: "s1".into(),
        run_id: "run".into(),
    });
    app.on_event(Event::MessageDelta {
        session_id: "s1".into(),
        run_id: "run".into(),
        delta: "partial".into(),
    });
    app.slash("speak");
    assert!(app.voice.job.is_none());
    app.on_event(event("the complete answer"));
    app.slash("speak");
    assert!(app.voice.job.is_none());
    app.on_event(Event::RunFinished {
        session_id: "s1".into(),
        run_id: "run".into(),
        status: "completed".into(),
    });
    assert!(!mark.exists());
    app.slash("speak");
    wait_for(|| fs::read(&mark).is_ok_and(|s| s == b"the complete answer"));
    app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(app.voice.job.is_none());
    assert!(!app.should_quit && !app.quit_confirm);
    app.switch_session("other".into());
    assert!(app.voice.answer.is_none());
}

#[test]
fn voice_commands_are_file_only_and_off_by_default() {
    use formless_core::Config;
    let app = test_app();
    let mut cfg = Config::default();
    assert!(
        cfg.voice.record.is_empty()
            && cfg.voice.transcribe.is_empty()
            && cfg.voice.speak.is_empty()
    );
    assert!(!formless_core::config::SETTABLE
        .iter()
        .any(|s| s.starts_with("voice.")));
    cfg.voice.speak = vec!["example".into(), "--stdin".into()];
    cfg.save(&app.paths).unwrap();
    let read = Config::load_file_only(&app.paths).unwrap();
    assert_eq!(read.voice.speak, cfg.voice.speak);
    assert!(cfg
        .set_key("voice.record", serde_json::json!(["example"]))
        .is_err());
    let listing = cfg.local_settings(Some("voice")).unwrap();
    assert_eq!(
        listing["settings"]["voice.speak"]["effective_kind"],
        "redacted"
    );
    assert!(cfg.portable().0.get("voice").is_none());
}

#[test]
fn completed_envelope_does_not_make_an_early_stop_speakable() {
    let (mut app, _) = synthetic();
    let v = &mut app.voice;
    for reason in ["content_filter", "pause_turn", "refusal", "max_tokens"] {
        v.observe(&Event::RunStarted {
            session_id: "s1".into(),
            run_id: "run".into(),
        });
        v.observe(&event("earlier attempt"));
        let mut partial = event("incomplete answer");
        let Event::MessageComplete { message, .. } = &mut partial else {
            unreachable!()
        };
        message.meta = Some(serde_json::json!({"stop_reason":reason}).to_string());
        v.observe(&partial);
        assert!(!v.observe(&Event::RunFinished {
            session_id: "s1".into(),
            run_id: "run".into(),
            status: "completed".into(),
        }));
        assert!(v.answer.is_none() && v.job.is_none());
    }
}

#[test]
fn speech_obeys_builtin_and_profile_rules_without_disabling_the_next_answer() {
    let (app, mark) = synthetic();
    let cfg = app.voice.cfg.clone();
    let mut voice = Voice::new(cfg.clone(), &["fictional-private-[0-9]+".into()]);
    let start = Event::RunStarted {
        session_id: "s1".into(),
        run_id: "run".into(),
    };
    let finish = Event::RunFinished {
        session_id: "s1".into(),
        run_id: "run".into(),
        status: "completed".into(),
    };
    let mut enabled = true;
    for text in ["fictional-private-42", "password=example-only-for-testing"] {
        voice.observe(&start);
        voice.observe(&event(text));
        assert!(voice.observe(&finish));
        assert!(matches!(voice.answer, Some(Err(_))));
        assert!(voice
            .auto_speak(&mut enabled)
            .unwrap_err()
            .contains("redaction"));
        assert!(enabled && voice.job.is_none());
    }
    voice.observe(&start);
    voice.observe(&event("ordinary answer"));
    assert!(voice.observe(&finish));
    assert_eq!(
        voice.answer.as_ref().unwrap().as_deref(),
        Ok("ordinary answer")
    );
    let mut invalid = Voice::new(cfg, &["[".into()]);
    invalid.observe(&start);
    invalid.observe(&event("ordinary answer"));
    assert!(invalid.observe(&finish));
    assert!(invalid.speak().unwrap_err().contains("secret_patterns"));
    assert!(invalid.job.is_none() && !mark.exists());
}

#[test]
fn failure_retries_and_other_runs_never_trigger_auto_speech() {
    let (mut app, _) = synthetic();
    let start = Event::RunStarted {
        session_id: "s1".into(),
        run_id: "run".into(),
    };
    let finish = |id: &str, status: &str| Event::RunFinished {
        session_id: "s1".into(),
        run_id: id.into(),
        status: status.into(),
    };
    let v = &mut app.voice;
    for status in ["interrupted", "failed", "paused"] {
        assert!(!v.observe(&start));
        assert!(!v.observe(&event("not final")));
        assert!(!v.observe(&finish("run", status)));
        assert!(v.answer.is_none());
    }
    v.observe(&start);
    v.observe(&event("old attempt"));
    v.observe(&Event::StreamRestarted {
        session_id: "s1".into(),
        run_id: "run".into(),
    });
    assert!(v.answer.is_none());
    v.observe(&event("current attempt"));
    assert!(!v.observe(&finish("stale", "completed")));
    assert!(v.observe(&finish("run", "completed")));
    assert!(!v.observe(&finish("run", "completed")));
    assert_eq!(v.answer.as_ref().unwrap().as_deref(), Ok("current attempt"));
    v.observe(&start);
    v.observe(&event(&"x".repeat(MAX_TEXT + 1)));
    assert!(v.observe(&finish("run", "completed")));
    assert!(matches!(v.answer, Some(Err(_))));
    assert!(v.speak().unwrap_err().contains("64 KiB"));
    assert!(v.job.is_none());
}

#[test]
fn stale_transcript_does_not_replace_new_text_or_survive_focus_loss() {
    let (mut app, mark) = synthetic();
    start(&mut app, &mark);
    app.key(hold(KeyEventKind::Release));
    app.input.set("a newer draft");
    wait_for(|| {
        app.voice_tick();
        app.voice.job.is_none()
    });
    assert_eq!(app.input.expanded(), "a newer draft");
    assert!(!app.input.is_literal());
    fs::remove_file(&mark).unwrap();
    start(&mut app, &mark);
    app.focused = false;
    app.voice_tick();
    app.key(hold(KeyEventKind::Release));
    assert!(app.voice.job.is_none() && app.voice.draft.is_none());
    assert_eq!(app.input.expanded(), "a newer draft");
}

#[test]
fn missing_recorder_and_failed_recorder_never_invoke_transcription() {
    let (mut app, mark) = synthetic();
    app.voice.cfg.record = vec![mark.to_str().unwrap().into()];
    let before = app.notes.len();
    app.key(hold(KeyEventKind::Press));
    app.key(hold(KeyEventKind::Release));
    assert_eq!(app.notes.len(), before + 1);
    assert!(app.voice.draft.is_none());
    app.voice.cfg.record = helper("sys.exit(1)", &mark);
    app.voice.cfg.transcribe = helper("marker.touch()", &mark);
    app.key(hold(KeyEventKind::Press));
    let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
    let frame = terminal.draw(|f| crate::draw(f, &mut app)).unwrap();
    app.voice_after_draw(frame.area);
    wait_for(|| {
        app.voice_tick();
        app.voice.job.is_none()
    });
    app.key(hold(KeyEventKind::Release));
    assert_eq!(app.notes.len(), before + 2);
    assert_eq!(app.notes.last().unwrap(), RECORD);
    assert!(!mark.exists());
}

#[test]
fn bounds_reject_empty_incomplete_and_overlong_audio() {
    assert!(wav(&[]).is_err());
    assert!(wav(&[0]).is_err());
    assert!(wav(&vec![0; MAX_PCM + 2]).is_err());
    assert_eq!(wav(&[0; 10]).unwrap().len(), 54);
    assert!(!configured(&["relative/path".into()]));
}
