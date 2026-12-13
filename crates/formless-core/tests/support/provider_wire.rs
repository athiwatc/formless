//! Provider wire contracts through a real daemon Run and its IPC events.
use crate::common::{
    scripted_provider::{ProviderCall, SCRIPTED_MODEL},
    EventWatcher, Scenario, SCRIPTED_KEY,
};
use axum::http::StatusCode;
use formless_core::{profile_setup::save_verified_provider, provider::probe, Config};
use formless_protocol::{Event, SendMode};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

const MAX_RETRIES: u32 = 2;
const USER_MESSAGE: &str = "Exercise the offline provider wire.";
const FINAL_ANSWER: &str = "The scripted Run finished.";
const PARTIAL_REASONING: &str = "The partial tool frame has arrived.";
const PARTIAL_ID: &str = "abandoned-tool-call";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Chat,
    Responses,
    Prompt,
}

impl Mode {
    fn api_style(self) -> &'static str {
        match self {
            Self::Chat | Self::Prompt => "chat",
            Self::Responses => "responses",
        }
    }

    fn assert_request(self, call: &ProviderCall) {
        let body = &call.body;
        assert_eq!(body["model"], SCRIPTED_MODEL);
        assert_eq!(body["stream"], true);
        let (path, input) = if self == Self::Responses {
            ("/responses", "input")
        } else {
            ("/chat/completions", "messages")
        };
        assert_eq!(call.path, path);
        assert!(body[input].to_string().contains(USER_MESSAGE));
        if self == Self::Prompt {
            assert!(body.get("tools").is_none());
            let messages = body["messages"].to_string();
            assert!(messages.contains("Tool call format: this endpoint has no native tool-calling"));
            assert!(messages.contains("find_tools"));
        } else {
            let tool_name = |tool: &Value| {
                if self == Self::Responses {
                    tool["name"] == "find_tools"
                } else {
                    tool["function"]["name"] == "find_tools"
                }
            };
            assert!(body["tools"].as_array().unwrap().iter().any(tool_name));
        }
    }

    fn text_frames(self, text: &str) -> Vec<String> {
        match self {
            Self::Responses => vec![
                sse(json!({"type":"response.output_text.delta","delta":text})),
                sse(json!({"type":"response.completed","response":{"status":"completed"}})),
            ],
            _ => vec![
                sse(
                    json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]}),
                ),
                "data: [DONE]\n\n".into(),
            ],
        }
    }

    fn partial_tool_frames(self) -> Vec<String> {
        // Put an observable reasoning delta after the unfinished tool call.
        // It lets the test cut the connection only after the parser saw it,
        // including prompt mode, where ordinary text deltas are buffered.
        match self {
            Self::Chat => vec![
                sse(json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                    "index":0,"id":PARTIAL_ID,"type":"function",
                    "function":{"name":"find_tools","arguments":"{\"query\":"}
                }]}}]})),
                sse(
                    json!({"choices":[{"index":0,"delta":{"reasoning_content":PARTIAL_REASONING}}]}),
                ),
            ],
            Self::Responses => vec![
                sse(
                    json!({"type":"response.output_item.added","output_index":0,"item":{
                        "type":"function_call","id":"fc_partial","call_id":PARTIAL_ID,"name":"find_tools","arguments":""
                    }}),
                ),
                sse(
                    json!({"type":"response.function_call_arguments.delta","output_index":0,
                    "item_id":"fc_partial","delta":"{\"query\":"}),
                ),
                sse(
                    json!({"type":"response.reasoning_summary_text.delta","delta":PARTIAL_REASONING}),
                ),
            ],
            Self::Prompt => vec![
                sse(json!({"choices":[{"index":0,"delta":{"content":format!(
                    "{{\"tool_calls\":[{{\"id\":\"{PARTIAL_ID}\",\"name\":\"find_tools\",\"arguments\":{{\"query\":"
                )}}]})),
                sse(
                    json!({"choices":[{"index":0,"delta":{"reasoning_content":PARTIAL_REASONING}}]}),
                ),
            ],
        }
    }
}

fn sse(event: Value) -> String {
    format!("data: {event}\n\n")
}

#[derive(Clone, Copy, Debug)]
enum Fault {
    RateLimit,
    ServerError,
    MalformedFrame,
    DropMidTool,
}

#[derive(Default, Debug)]
struct RunOutcome {
    retries: Vec<(String, u64, u32, u32)>,
    pause: Option<(String, String)>,
    restarts: usize,
    tool_calls: Vec<String>,
    status: String,
}

async fn collect_outcome(events: &mut EventWatcher, run: &str) -> RunOutcome {
    let mut result = RunOutcome::default();
    loop {
        match events.next_event().await {
            Event::ProviderRetrying {
                run_id,
                reason,
                wait_secs,
                attempt,
                max_attempts,
                ..
            } if run_id == run => result
                .retries
                .push((reason, wait_secs, attempt, max_attempts)),
            Event::RunPaused {
                run_id,
                error,
                explained,
                ..
            } if run_id == run => {
                assert!(result.pause.is_none(), "duplicate RunPaused: {error}");
                result.pause = Some((
                    explained.expect("classified provider error").category,
                    error,
                ));
            }
            Event::StreamRestarted { run_id, .. } if run_id == run => result.restarts += 1,
            Event::ToolCallStarted {
                run_id, tool_name, ..
            } if run_id == run => result.tool_calls.push(tool_name),
            Event::RunFinished { run_id, status, .. } if run_id == run => {
                result.status = status;
                return result;
            }
            _ => {}
        }
    }
}

fn assert_retry(outcome: &RunOutcome, reason: &str, wait_secs: Option<u64>, count: u32) {
    assert_eq!(outcome.retries.len(), count as usize, "{outcome:?}");
    for (i, (actual_reason, actual_wait, attempt, max)) in outcome.retries.iter().enumerate() {
        assert_eq!(actual_reason, reason);
        if let Some(wait_secs) = wait_secs {
            assert_eq!(*actual_wait, wait_secs);
        }
        assert_eq!(*attempt, i as u32 + 1);
        assert_eq!(*max, MAX_RETRIES);
    }
}

async fn run_case(mode: Mode, fault: Fault) {
    let tool_mode = if mode == Mode::Prompt {
        "prompt"
    } else {
        "native"
    };
    let mut fixture =
        Scenario::with_wire_mode(MAX_RETRIES as usize, mode.api_style(), tool_mode).await;
    let session = fixture.session.clone();
    let mut events = fixture.watch_events(&session).await;
    let run = fixture.send(&session, USER_MESSAGE, SendMode::Send).await;
    let first = fixture.next_call().await;
    mode.assert_request(&first);
    let original = first.body.clone();

    let expected_requests = match fault {
        Fault::RateLimit => {
            let before = Instant::now();
            first.http_error(StatusCode::TOO_MANY_REQUESTS, &[("retry-after", "1")]);
            let retry = fixture.next_call().await;
            assert!(
                before.elapsed() >= Duration::from_secs(1),
                "retried before Retry-After"
            );
            mode.assert_request(&retry);
            assert_eq!(retry.body, original);
            retry.sse(mode.text_frames(FINAL_ANSWER));
            2
        }
        Fault::ServerError => {
            first.http_error(StatusCode::INTERNAL_SERVER_ERROR, &[]);
            for _ in 0..MAX_RETRIES {
                let retry = fixture.next_call().await;
                mode.assert_request(&retry);
                assert_eq!(retry.body, original);
                retry.http_error(StatusCode::INTERNAL_SERVER_ERROR, &[]);
            }
            MAX_RETRIES as usize + 1
        }
        Fault::MalformedFrame => {
            let mut frames = mode.text_frames(FINAL_ANSWER);
            frames.insert(0, "data: {malformed JSON\n\n".into());
            first.sse(frames);
            1
        }
        Fault::DropMidTool => {
            let release = first.drop_sse_after(mode.partial_tool_frames());
            loop {
                match events.next_event().await {
                    Event::ReasoningDelta { run_id, delta, .. } if run_id == run => {
                        assert_eq!(delta, PARTIAL_REASONING);
                        break;
                    }
                    event @ (Event::ProviderRetrying { .. }
                    | Event::RunPaused { .. }
                    | Event::ToolCallStarted { .. }
                    | Event::RunFinished { .. }) => {
                        panic!("stream ended before the partial call arrived: {event:?}")
                    }
                    _ => {}
                }
            }
            release.send(()).expect("partial stream must still be open");
            let retry = fixture.next_call().await;
            mode.assert_request(&retry);
            assert_eq!(
                retry.body, original,
                "partial tool call leaked into the retry"
            );
            retry.sse(mode.text_frames(FINAL_ANSWER));
            2
        }
    };

    let outcome = collect_outcome(&mut events, &run).await;
    assert!(outcome.tool_calls.is_empty(), "{outcome:?}");
    match fault {
        Fault::RateLimit => assert_retry(&outcome, "rate limited", Some(1), 1),
        Fault::ServerError => {
            assert_retry(&outcome, "server error 500", None, MAX_RETRIES);
            let (category, error) = outcome.pause.as_ref().expect("Run should report its pause");
            assert_eq!(category, "server");
            assert!(
                error.contains("500") && error.contains("failed after retries"),
                "{error}"
            );
        }
        Fault::MalformedFrame => assert!(outcome.retries.is_empty(), "{outcome:?}"),
        Fault::DropMidTool => {
            assert_retry(&outcome, "stream dropped", None, 1);
            assert_eq!(
                outcome.restarts, 1,
                "discard the partial streamed reasoning"
            );
        }
    }
    let messages = fixture.store.list_messages(&session).unwrap();
    assert!(messages.iter().all(|m| m.role != "tool"), "{messages:?}");
    let transcript = serde_json::to_string(&messages).unwrap();
    assert!(!transcript.contains(PARTIAL_ID), "{transcript}");
    assert!(!transcript.contains(PARTIAL_REASONING), "{transcript}");
    if matches!(fault, Fault::ServerError) {
        assert_eq!(outcome.status, "paused");
        assert_eq!(
            fixture.store.run_status(&run).unwrap().as_deref(),
            Some("paused")
        );
        assert!(
            messages.iter().all(|m| m.role != "assistant"),
            "{messages:?}"
        );
    } else {
        assert_eq!(outcome.status, "completed");
        assert!(outcome.pause.is_none(), "{outcome:?}");
        fixture.finish(&session, &run).await;
        let answers: Vec<_> = messages
            .iter()
            .filter(|m| m.role == "assistant")
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(answers, [FINAL_ANSWER]);
    }
    assert_eq!(fixture.provider.request_count(), expected_requests);
    events.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ordinary_provider_reliability_matrix() {
    for mode in [Mode::Chat, Mode::Responses, Mode::Prompt] {
        for fault in [
            Fault::RateLimit,
            Fault::ServerError,
            Fault::MalformedFrame,
            Fault::DropMidTool,
        ] {
            eprintln!("provider wire case: {mode:?}/{fault:?}");
            tokio::time::timeout(Duration::from_secs(20), run_case(mode, fault))
                .await
                .unwrap_or_else(|_| panic!("timed out in {mode:?}/{fault:?}"));
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_native_probe_selects_prompt_tools_for_a_run() {
    let mut fixture = Scenario::new(MAX_RETRIES as usize).await;
    let mut config = Config::load_file_only(fixture.paths()).unwrap();
    assert!(!config.provider.prompt_tools());
    let (verdict, ()) = tokio::join!(
        probe(&config.provider, SCRIPTED_KEY, SCRIPTED_MODEL),
        async {
            let streaming = fixture.next_call().await;
            assert_eq!(streaming.path, "/chat/completions");
            assert_eq!(streaming.body["stream"], true);
            streaming.text("ok");

            let native = fixture.next_call().await;
            assert_eq!(native.body["stream"], false);
            assert_eq!(native.body["tool_choice"], "required");
            assert_eq!(native.body["tools"][0]["function"]["name"], "probe_ping");
            native.text("This endpoint did not return a native tool call.");

            let prompted = fixture.next_call().await;
            assert!(prompted.body.get("tools").is_none());
            assert!(prompted.body["messages"]
                .to_string()
                .contains("Tool call format:"));
            prompted.text(r#"{"tool_calls":[{"name":"probe_ping","arguments":{}}]}"#);
        }
    );
    let verdict = verdict.unwrap();
    assert!(
        verdict.streaming && verdict.tool_calling && verdict.prompt_fallback,
        "{verdict:?}"
    );
    assert_eq!(verdict.models, [SCRIPTED_MODEL]);
    save_verified_provider(fixture.paths(), &mut config, verdict.prompt_fallback, None).unwrap();
    assert!(Config::load_file_only(fixture.paths())
        .unwrap()
        .provider
        .prompt_tools());

    let session = fixture.session.clone();
    let mut events = fixture.watch_events(&session).await;
    let run = fixture.send(&session, USER_MESSAGE, SendMode::Send).await;
    let call = fixture.next_call().await;
    Mode::Prompt.assert_request(&call);
    call.text(r#"{"tool_calls":[{"name":"find_tools","arguments":{"query":"no matching offline wire Tool"}}]}"#);

    let next = fixture.next_call().await;
    Mode::Prompt.assert_request(&next);
    assert!(next.body["messages"]
        .to_string()
        .contains("No matching Tool; create one."));
    next.text(FINAL_ANSWER);
    let outcome = collect_outcome(&mut events, &run).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.tool_calls, ["find_tools"]);
    assert!(
        outcome.pause.is_none() && outcome.retries.is_empty(),
        "{outcome:?}"
    );
    fixture.finish(&session, &run).await;
    let messages = fixture.store.list_messages(&session).unwrap();
    assert!(messages
        .iter()
        .any(|m| m.role == "tool" && m.content.contains("No matching Tool; create one.")));
    assert_eq!(messages.last().unwrap().content, FINAL_ANSWER);
    assert_eq!(fixture.provider.request_count(), 5);
    events.shutdown().await;
}
