use super::*;
use ratatui::backend::TestBackend;
use ratatui::buffer::{Buffer, Cell as BufferCell};
use ratatui::layout::Position;
use ratatui::{TerminalOptions, Viewport};

const SIZES: [(u16, u16); 3] = [(48, 14), (80, 24), (120, 30)];

fn guarded_render(
    frame_area: Rect,
    allowed: Rect,
    title: &str,
    render: impl FnOnce(&mut Frame),
) -> Buffer {
    let canvas = Rect::new(0, 0, frame_area.right() + 8, frame_area.bottom() + 8);
    let backend = TestBackend::new(canvas.width, canvas.height);
    let mut terminal = Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Fixed(frame_area),
        },
    )
    .unwrap();
    let mut frame = terminal.get_frame();
    let mut guard = BufferCell::new("~");
    guard.set_style(Style::default().fg(Color::Red).bg(Color::Blue));
    let mut before = Buffer::filled(canvas, guard);
    for p in allowed.positions() {
        before[p].reset();
    }
    // Give widgets a real margin to write into: the usual frame buffer clips
    // widgets at its edges and would silently hide those writes.
    *frame.buffer_mut() = before.clone();
    render(&mut frame);
    let after = frame.buffer_mut();
    assert_eq!(after.area, canvas, "{title}: buffer area changed");
    assert_eq!(
        after.content.len(),
        before.content.len(),
        "{title}: buffer length changed"
    );
    let mut screen = Buffer::empty(Rect::new(0, 0, allowed.width, allowed.height));
    for p in canvas.positions() {
        if allowed.contains(p) {
            screen[Position::new(p.x - allowed.x, p.y - allowed.y)] = after[p].clone();
        } else {
            assert_eq!(
                after[p], before[p],
                "{title}: wrote outside {allowed:?} at {p:?}"
            );
        }
    }
    screen
}

fn screen_snapshots(screen: &str, fixture: impl Fn(&mut App)) {
    let _theme = theme::test_theme("dark");
    i18n::with_lang(i18n::Lang::En, || {
        for (width, height) in SIZES {
            for (mode, color) in [("color", true), ("no_color", false)] {
                let name = format!("{screen}_{width}x{height}_{mode}");
                let mut app = test_app();
                app.color = color;
                app.show_timestamps = false;
                app.animations = false;
                fixture(&mut app);
                let area = Rect::new(4, 3, width, height);
                let buffer = guarded_render(area, area, &name, |f| draw(f, &mut app));
                assert_eq!(
                    buffer
                        .content
                        .iter()
                        .any(|c| c.fg != Color::Reset || c.bg != Color::Reset),
                    color,
                    "{name}: unexpected color mode",
                );
                insta::assert_snapshot!(name, format!("{buffer:?}"));
            }
        }
    });
}

fn streaming_chat(app: &mut App) {
    app.messages = vec![msg("user", "Summarize the release notes.")];
    app.running_sessions.insert("s1".into());
    app.streaming = "The **release** includes:\n\n- Faster search\n- Unicode labels: 東京\n".into();
    app.input.set("Add an example.");
}

#[test]
fn chat_streaming() {
    screen_snapshots("chat_streaming", streaming_chat);
}

#[test]
fn chat_multi_pane() {
    screen_snapshots("chat_multi_pane", |app| {
        streaming_chat(app);
        app.multi_pane = true;
        app.sessions.push(
            serde_json::from_value(serde_json::json!({
                "id": "s1", "name": "Release notes", "created_at": "", "updated_at": "today"
            }))
            .unwrap(),
        );
    });
}

#[test]
fn approval() {
    screen_snapshots("approval", |app| {
        app.approvals.push_back(ApprovalReq {
            context: None,
            approval_id: "approval-1".into(),
            tool_name: "read_notes".into(),
            version: 1,
            capabilities: vec!["fs:read".into()],
            memory_mb: 64,
            detail: Some("Read the chosen notes file. ".repeat(14)),
            already_allowed: vec![],
            code_preview: Some("return notes;".into()),
            tool_id: None,
            session_id: None,
        });
    });
}

fn question_fixture(app: &mut App) {
    app.questions.push(OpenQuestion::new(
        "question-1".into(),
        "s1".into(),
        vec![Question {
            question: "Which format should the release notes use?".into(),
            header: Some("Release notes".into()),
            options: vec![
                QuestionOption {
                    label: "Markdown".into(),
                    description: Some("Headings and links".into()),
                },
                QuestionOption {
                    label: "Plain text".into(),
                    description: None,
                },
            ],
            multi_select: false,
        }],
    ));
}

#[test]
fn question_panel() {
    screen_snapshots("question_panel", question_fixture);
}

#[test]
fn wizard() {
    screen_snapshots("wizard", |app| {
        app.wizard = Some(Wizard::new(&Config::default()))
    });
}

#[test]
fn editor() {
    screen_snapshots("editor", |app| {
        let text = "const label = \"東京\";\n// Return a short release note.\nreturn { label, published: true };";
        app.editor = Some(viewport_editor(text, text.chars().count()));
    });
}

fn metrics_fixture(app: &mut App) {
    app.view = View::Metrics;
    app.usage_rows = vec![UsageRow {
        key: "2026-01-10".into(),
        prompt_tokens: 3200,
        completion_tokens: 800,
        cached_tokens: 1600,
        cost: Some(0.12),
    }];
    app.model_stats = vec![formless_protocol::ModelStatInfo {
        model: "fixture-model".into(),
        successes: 8,
        failures: 2,
        total_ms: 6000,
        prompt_tokens: 3200,
        completion_tokens: 800,
        cached_tokens: 1600,
    }];
}

#[test]
fn metrics() {
    screen_snapshots("metrics", metrics_fixture);
}

#[test]
fn model_picker() {
    screen_snapshots("model_picker", |app| {
        app.model_overlay = Some(ModelOverlay {
            picker: picker::ModelPicker::new(vec![
                picker::ModelItem {
                    id: "fixture-fast".into(),
                    source: Some("local".into()),
                    recent: true,
                    detail: Some("32k ctx · tools".into()),
                },
                picker::ModelItem {
                    id: "fixture-long".into(),
                    source: Some("local".into()),
                    recent: false,
                    detail: Some("128k ctx · vision · tools".into()),
                },
            ]),
            meta: serde_json::Value::Null,
            selected_effort: None,
            default_only: false,
        });
    });
}

#[test]
fn settings() {
    screen_snapshots("settings", |app| app.view = View::Settings);
}

#[test]
fn proposal_generation() {
    screen_snapshots("proposal_generation", |app| {
        app.view = View::Proposals;
        app.proposal_generating = true;
    });
}

#[test]
fn panels_stay_within_their_assigned_region() {
    let _theme = theme::test_theme("dark");
    for (width, height) in SIZES {
        let frame = Rect::new(4, 3, width, height);
        // Unlike the full-screen cases, these panels have neighbors on
        // every side inside the viewport that they must not change.
        let region = Rect::new(frame.x + 2, frame.y + 2, width - 4, height - 4);

        let mut app = test_app();
        question_fixture(&mut app);
        guarded_render(frame, region, "question", |f| {
            draw_question_panel(f, region, &app.questions[0], None, false, app.color);
        });

        metrics_fixture(&mut app);
        guarded_render(frame, region, "metrics", |f| draw_metrics(f, region, &app));
    }
}

#[test]
#[should_panic(expected = "wrote outside")]
fn guard_rejects_style_only_overflow() {
    let frame = Rect::new(3, 3, 12, 6);
    guarded_render(frame, frame, "fixture", |f| {
        let outside = Rect::new(frame.right(), frame.top(), 1, 1);
        f.buffer_mut()
            .set_style(outside, Style::default().add_modifier(Modifier::BOLD));
    });
}

#[test]
#[should_panic(expected = "wrote outside")]
fn guard_rejects_erasing_a_neighbor() {
    let frame = Rect::new(3, 3, 12, 6);
    let region = Rect::new(4, 4, 6, 3);
    guarded_render(frame, region, "fixture", |f| {
        f.render_widget(Clear, Rect::new(region.left() - 1, region.top(), 1, 1));
    });
}
