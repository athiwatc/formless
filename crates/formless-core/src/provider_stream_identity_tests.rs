use super::{Provider, ProviderCfg};
use axum::{
    body::Body,
    http::{header::CONTENT_TYPE, HeaderValue, Response, StatusCode},
    response::IntoResponse,
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

async fn scripted_provider(
    failed_model: Option<&str>,
    fallback_models: Vec<String>,
    returned_model: &str,
) -> (
    Provider,
    Arc<Mutex<Vec<String>>>,
    tokio::task::JoinHandle<()>,
) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let failed_model = failed_model.map(str::to_owned);
    let returned_model = returned_model.to_owned();
    let app = Router::new().route(
        "/v1/chat/completions",
        post({
            let seen = seen.clone();
            move |Json(request): Json<Value>| {
                let seen = seen.clone();
                let failed_model = failed_model.clone();
                let returned_model = returned_model.clone();
                async move {
                    let requested_model = request["model"].as_str().unwrap_or_default().to_owned();
                    seen.lock().unwrap().push(requested_model.clone());
                    if failed_model.as_deref() == Some(requested_model.as_str()) {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"error":{"message":"synthetic failover"}})),
                        )
                            .into_response();
                    }
                    let events = [
                        json!({"model":returned_model,"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":null}]}),
                        json!({"model":requested_model,"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":1}}),
                        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                    ];
                    let mut payload = events
                        .into_iter()
                        .map(|event| format!("data: {event}\n\n"))
                        .collect::<String>();
                    payload.push_str("data: [DONE]\n\n");
                    let mut response = Response::new(Body::from(payload));
                    response
                        .headers_mut()
                        .insert(CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
                    response
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let provider = Provider::new(
        ProviderCfg {
            base_url: format!("http://{address}/v1"),
            fallback_models,
            max_retries: 0,
            ..Default::default()
        },
        "synthetic-provider-key".into(),
    )
    .unwrap();
    (provider, seen, server)
}

#[test]
fn anthropic_usage_only_identity_does_not_replace_the_response_model() {
    let mut reported = Some("served-anthropic".to_owned());
    Provider::update_stream_reported_model(
        &mut reported,
        &json!({
            "type":"message_delta",
            "message":{"model":"requested-anthropic"},
            "usage":{"output_tokens":1}
        }),
    );
    assert_eq!(reported.as_deref(), Some("served-anthropic"));
}

#[tokio::test]
async fn reported_stream_model_survives_usage_chunks_for_normal_and_fallback_calls() {
    let env = crate::credential_env::EnvGuard::isolated();
    env.set("NO_PROXY", "127.0.0.1,localhost");
    env.set("no_proxy", "127.0.0.1,localhost");
    for (requested, fallbacks, failed, returned, used_fallback, expected_requests) in [
        (
            "deployment-normal",
            Vec::new(),
            None,
            "served-normal",
            false,
            vec!["deployment-normal"],
        ),
        (
            "deployment-primary",
            vec!["deployment-fallback".to_owned()],
            Some("deployment-primary"),
            "served-fallback",
            true,
            vec!["deployment-primary", "deployment-fallback"],
        ),
    ] {
        let (provider, seen, server) = scripted_provider(failed, fallbacks, returned).await;
        let result = provider
            .chat_stream(
                &[json!({"role":"user","content":"hello"})],
                &[],
                requested,
                None,
                &CancellationToken::new(),
                |_, _| {},
            )
            .await
            .unwrap();
        assert_eq!(result.model_used, returned);
        assert_eq!(
            result.attempted_model,
            expected_requests.last().unwrap().to_string()
        );
        assert_eq!(result.used_fallback, used_fallback);
        assert_eq!(result.content, "ok");
        assert_eq!(
            *seen.lock().unwrap(),
            expected_requests
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        );
        server.abort();
    }
}
