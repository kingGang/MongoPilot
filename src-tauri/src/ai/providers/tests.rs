use super::*;
use axum::{
    body::{Body, Bytes},
    extract::{Request, State},
    response::Response,
    Router,
};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::net::TcpListener;

pub(crate) enum Reply {
    Json(Value),
    Sse(String),
    Error(u16, String),
    Hang,
    CompletedHang(String),
}
type MockState = (Arc<Mutex<Vec<Value>>>, Arc<Mutex<VecDeque<Reply>>>);
pub(crate) struct TestApi {
    pub config: AiConfig,
    pub requests: Arc<Mutex<Vec<Value>>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for TestApi {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl TestApi {
    pub async fn start(protocol: ApiProtocol, replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let requests = Arc::new(Mutex::new(vec![]));
        let state = (
            requests.clone(),
            Arc::new(Mutex::new(VecDeque::from(replies))),
        );
        let app = Router::new().fallback(async |State((requests, replies)): State<MockState>, request: Request| {
            let path = request.uri().path().to_string();
            let authorization = request.headers().get("authorization").and_then(|h| h.to_str().ok()).map(str::to_owned);
            let key = request.headers().get("x-api-key").and_then(|h| h.to_str().ok()).map(str::to_owned);
            let bytes = axum::body::to_bytes(request.into_body(), 1024 * 1024).await.unwrap();
            requests.lock().unwrap().push(json!({"path": path, "body": serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null), "authorization": authorization, "key": key}));
            let reply = replies.lock().unwrap().pop_front().unwrap_or(Reply::Error(500, "unexpected extra request".into()));
            let (status, mime, body) = match reply {
                Reply::Json(value) => (200, "application/json", Body::from(value.to_string())),
                Reply::Sse(text) => (200, "text/event-stream", Body::from(text)),
                Reply::Error(status, text) => (status, "application/json", Body::from(text)),
                Reply::Hang => (200, "text/event-stream", Body::from_stream(futures::stream::pending::<Result<Bytes, std::io::Error>>())),
                Reply::CompletedHang(text) => (200, "text/event-stream", Body::from_stream(futures::stream::once(async move { Ok::<_, std::io::Error>(Bytes::from(text)) }).chain(futures::stream::pending()))),
            };
            Response::builder().status(status).header("content-type", mime).body(body).unwrap()
        }).with_state(state);
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            config: AiConfig {
                provider: "custom".into(),
                api_key: "test-secret-key".into(),
                model: "mock-model".into(),
                base_url: Some(base),
                temperature: None,
                protocol: Some(protocol),
                max_output_tokens: 4096,
                request_timeout_secs: 10,
                context_window_tokens: 65536,
            },
            requests,
            task,
        }
    }
}
pub(crate) fn chat_tools(calls: Vec<(&str, &str, Value)>) -> Value {
    json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": null,
        "tool_calls": calls.into_iter().map(|(id, name, input)| json!({"id": id, "type": "function", "function": {"name": name, "arguments": input.to_string()}})).collect::<Vec<_>>()}}]})
}
pub(crate) fn chat_text(text: &str) -> Value {
    json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": text}}], "usage": {"prompt_tokens": 12, "completion_tokens": 3}})
}
fn events(values: Vec<Value>) -> String {
    values.iter().map(|v| format!("data: {v}\n\n")).collect()
}
fn user() -> Vec<AgentMessage> {
    vec![AgentMessage {
        role: "user".into(),
        content: Some("测试".into()),
        ..Default::default()
    }]
}

#[test]
fn sse_handles_every_utf8_boundary_crlf_and_multiline_data() {
    let wire = ": keepalive\r\ndata: {\"内容\":\r\ndata: \"你好🌍\"}\r\n\r\n";
    let mut decoder = SseDecoder::default();
    let mut frames = vec![];
    for byte in wire.as_bytes() {
        frames.extend(decoder.push(&[*byte]).unwrap());
    }
    frames.extend(decoder.finish().unwrap());
    assert_eq!(frames.len(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&frames[0]).unwrap()["内容"],
        "你好🌍"
    );
    assert!(SseDecoder::default()
        .push(&vec![b'x'; 512 * 1024 + 1])
        .is_err());
    let many_small = "data: {}\n\n".repeat(60_000);
    assert_eq!(
        SseDecoder::default()
            .push(many_small.as_bytes())
            .unwrap()
            .len(),
        60_000
    );
}

#[tokio::test]
async fn model_ids_are_loaded_from_service_and_endpoint_suffixes_normalize() {
    let api = TestApi::start(ApiProtocol::Responses, vec![Reply::Json(json!({"data": [{"id": "model-x", "display_name": "Service Model"}, {"id": "model-y"}]}))]).await;
    let mut config = api.config.clone();
    config.model.clear();
    config.base_url = Some(format!("{}/responses/", config.base()));
    let models = list_models(&config).await.unwrap();
    assert_eq!(models[0].id, "model-x");
    assert_eq!(models[0].name, "Service Model");
    assert_eq!(models[1].name, "model-y");
    assert_eq!(api.requests.lock().unwrap()[0]["path"], "/v1/models");
    config.base_url = Some("https://user:password@example.com/v1".into());
    assert!(config.validate(false).is_err());
    config.base_url = Some("http://localhost:1234/v1".into());
    config.api_key.clear();
    assert!(config.validate(false).is_ok());
}

#[test]
fn chat_fragmented_tool_arguments_and_reasoning_are_preserved() {
    let mut acc = Accumulator::new(ApiProtocol::ChatCompletions);
    for delta in [
        json!({"content": "正在", "reasoning_content": "opaque", "tool_calls": [{"index": 0, "id": "call_1", "function": {"name": "find_documents", "arguments": "{\"filter\":"}}]}),
        json!({"content": "查询", "tool_calls": [{"index": 0, "function": {"arguments": "{\"n\":1}}"}}]}),
    ] {
        acc.event(json!({"choices": [{"delta": delta}]}), &|_| {})
            .unwrap();
    }
    acc.event(
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
        &|_| {},
    )
    .unwrap();
    let turn = acc.finish(true).unwrap();
    assert_eq!(turn.text.as_deref(), Some("正在查询"));
    assert_eq!(turn.tool_calls[0].input["filter"]["n"], 1);
    assert_eq!(
        turn.provider_items.unwrap().items[0]["reasoning_content"],
        "opaque"
    );
}

#[test]
fn anthropic_tool_json_thinking_signature_and_usage_survive_continuation() {
    let mut acc = Accumulator::new(ApiProtocol::Anthropic);
    for value in [
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 5, "cache_read_input_tokens": 8}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "opaque"}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "signed"}}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "c1", "name": "describe_collection", "input": {}}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"collection\":"}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "\"订单\"}"}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 7}}),
        json!({"type": "message_stop"}),
    ] {
        acc.event(value, &|_| {}).unwrap();
    }
    let turn = acc.finish(true).unwrap();
    let items = turn.provider_items.unwrap();
    assert_eq!(turn.usage.input_tokens, 13);
    assert_eq!(turn.usage.output_tokens, 7);
    assert_eq!(items.items[0]["signature"], "signed");
    assert_eq!(items.items[1]["input"]["collection"], "订单");
}

#[tokio::test]
async fn all_protocols_probe_native_endpoints_auth_and_tool_grammar() {
    for protocol in [
        ApiProtocol::Responses,
        ApiProtocol::Anthropic,
        ApiProtocol::ChatCompletions,
    ] {
        let reply = match protocol {
            ApiProtocol::Responses => {
                json!({"status": "completed", "output": [{"type": "reasoning", "id": "r", "encrypted_content": "opaque"}, {"type": "function_call", "call_id": "c1", "name": "mongopilot_probe", "arguments": "{\"ok\":true}"}]})
            }
            ApiProtocol::Anthropic => {
                json!({"stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "c1", "name": "mongopilot_probe", "input": {"ok": true}}]})
            }
            ApiProtocol::ChatCompletions => {
                chat_tools(vec![("c1", "mongopilot_probe", json!({"ok": true}))])
            }
        };
        let api = TestApi::start(protocol, vec![Reply::Json(reply)]).await;
        let report = probe(&api.config).await.unwrap();
        assert!(report.tool_calling);
        assert!(!report.streaming);
        let requests = api.requests.lock().unwrap();
        let r = &requests[0];
        match protocol {
            ApiProtocol::Responses => {
                assert_eq!(r["path"], "/v1/responses");
                assert_eq!(r["body"]["tools"][0]["strict"], false);
                assert_eq!(r["body"]["store"], false);
            }
            ApiProtocol::Anthropic => {
                assert_eq!(r["path"], "/v1/messages");
                assert_eq!(r["key"], "test-secret-key");
                assert_eq!(r["body"]["tool_choice"]["type"], "tool");
            }
            ApiProtocol::ChatCompletions => {
                assert_eq!(r["path"], "/v1/chat/completions");
                assert_eq!(
                    r["body"]["tools"][0]["function"]["name"],
                    "mongopilot_probe"
                );
            }
        }
        assert!(r["body"].get("temperature").is_none());
    }
}

#[tokio::test]
async fn native_completed_stream_returns_without_waiting_for_socket_close() {
    let output = json!({"status": "completed", "output": [{"type": "reasoning", "encrypted_content": "opaque"}, {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "你好"}]}]});
    let api = TestApi::start(
        ApiProtocol::Responses,
        vec![Reply::CompletedHang(events(vec![
            json!({"type": "response.output_text.delta", "delta": "你"}),
            json!({"type": "response.completed", "response": output}),
        ]))],
    )
    .await;
    let received = Mutex::new(String::new());
    let turn = tokio::time::timeout(
        Duration::from_secs(2),
        stream_turn(
            &api.config,
            &user(),
            &[],
            None,
            &CancellationToken::new(),
            &|s| received.lock().unwrap().push_str(&s),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(turn.streaming);
    assert_eq!(*received.lock().unwrap(), "你好");
    let message = AgentMessage {
        role: "assistant".into(),
        provider_items: turn.provider_items,
        content: turn.text,
        ..Default::default()
    };
    let body = request_body(&api.config, &[message], &[], None);
    assert_eq!(body["input"][0]["encrypted_content"], "opaque");
}

#[tokio::test]
async fn malformed_cut_off_and_output_limited_streams_never_execute_tools() {
    let first = json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c", "function": {"name": "x", "arguments": "{bad"}}]}}]});
    for wire in [
        events(vec![first.clone()]),
        format!("{}data: [DONE]\n\n", events(vec![first.clone()])),
        events(vec![
            first.clone(),
            json!({"choices": [{"finish_reason": "tool_calls", "delta": {}}]}),
        ]),
        events(vec![
            first,
            json!({"choices": [{"finish_reason": "length", "delta": {}}]}),
        ]),
    ] {
        let api = TestApi::start(ApiProtocol::ChatCompletions, vec![Reply::Sse(wire)]).await;
        assert!(stream_turn(
            &api.config,
            &user(),
            &[],
            None,
            &CancellationToken::new(),
            &|_| {}
        )
        .await
        .is_err());
    }
}

#[tokio::test]
async fn cancellation_interrupts_hanging_response_and_errors_do_not_fallback_or_leak_key() {
    let api = TestApi::start(ApiProtocol::ChatCompletions, vec![Reply::Hang]).await;
    let cancel = CancellationToken::new();
    let signal = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        signal.cancel();
    });
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        stream_turn(&api.config, &user(), &[], None, &cancel, &|_| {}),
    )
    .await
    .unwrap();
    assert!(result.unwrap_err().to_string().contains("AI_CANCELLED"));
    for reply in [
        Reply::Error(400, "tools unsupported test-secret-key".into()),
        Reply::Sse(events(vec![
            json!({"type": "error", "error": {"message": "test-secret-key rejected"}}),
        ])),
    ] {
        let api = TestApi::start(ApiProtocol::ChatCompletions, vec![reply]).await;
        let error = stream_turn(
            &api.config,
            &user(),
            &[],
            None,
            &CancellationToken::new(),
            &|_| {},
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(!error.contains("test-secret-key"));
        assert!(error.contains("[redacted]"));
        assert_eq!(api.requests.lock().unwrap().len(), 1);
    }
}
