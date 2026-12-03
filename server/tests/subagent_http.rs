//! Exercises Cursor's independently optional parent headers through real HTTP routing.
#[path = "support/fake_provider.rs"]
mod fake_provider;
#[path = "support/fixtures.rs"]
mod fixtures;

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    Router,
};
use cursor_server::{
    api::cursor,
    cursor::{
        prompting::{PromptAssets, PromptCompiler},
        protocol::{
            connect,
            proto::{agent::v1 as pb, aiserver::v1 as ai},
        },
        TransportRegistry,
    },
    model::{ModelConfigInput, OPENAI_CHAT_ENDPOINT},
    network::NetworkClients,
    provider::{FinishReason, ModelEvent},
};
use futures_util::StreamExt;
use prost::Message;
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;

async fn append(
    app: &Router,
    id: &str,
    seqno: i64,
    message: pb::AgentClientMessage,
    parent: (&str, &str),
) {
    let body = ai::BidiAppendRequest {
        request_id: Some(ai::BidiRequestId {
            request_id: id.into(),
        }),
        append_seqno: seqno,
        data_binary: message.encode_to_vec(),
        ..Default::default()
    };
    let response = app
        .clone()
        .oneshot(
            Request::post("/aiserver.v1.BidiService/BidiAppend")
                .header(header::CONTENT_TYPE, "application/proto")
                .header(parent.0, parent.1)
                .body(Body::from(body.encode_to_vec()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "Cursor sends these parent headers independently"
    );
}

#[tokio::test]
async fn background_completion_with_either_parent_header_finishes_its_http_stream() {
    for parent in [
        ("x-parent-request-id", "parent-request"),
        ("x-parent-agent-tool-call-id", "parent-task"),
    ] {
        let (_directory, store) = fixtures::temp_store().await;
        let model = store.create_model(&serde_json::from_value::<ModelConfigInput>(serde_json::json!({
            "display_name":"wire-test", "type":"openai", "api_key":"test", "tooltip_data":"HTTP lifecycle regression",
            "base_url":"http://127.0.0.1:1", "model_id":"wire-test-model", "openai_endpoint": OPENAI_CHAT_ENDPOINT
        })).unwrap()).await.unwrap();
        let provider = fake_provider::FakeProvider::default();
        provider.push(vec![
            ModelEvent::Start {
                model_call_id: "completion-call".into(),
            },
            ModelEvent::TextStart,
            ModelEvent::TextDelta("continued".into()),
            ModelEvent::TextEnd,
            ModelEvent::Done(FinishReason::Stop),
        ]);
        let assets = PromptAssets::load(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("prompt/cursor"),
        )
        .unwrap();
        let registry = TransportRegistry::new(
            store.clone(),
            Arc::new(provider.clone()),
            PromptCompiler::new(assets),
        );
        let app = cursor::router(registry.clone(), NetworkClients::new(store)).unwrap();
        for id in ["http-completion", "http-completion-retry"] {
            let stream = app.clone().oneshot(
                Request::post("/agent.v1.AgentService/RunSSE")
                    .header(header::CONTENT_TYPE, "application/proto")
                    .body(Body::from(
                        pb::BidiRequestId {
                            request_id: id.into(),
                        }
                        .encode_to_vec(),
                    ))
                    .unwrap(),
            );
            tokio::pin!(stream);
            assert!(tokio::time::timeout(Duration::from_millis(20), &mut stream)
                .await
                .is_err());
            append(
                &app,
                id,
                0,
                pb::AgentClientMessage {
                    message: Some(pb::agent_client_message::Message::RunRequest(
                        pb::AgentRunRequest {
                            conversation_id: Some("child-conversation".into()),
                            requested_model: Some(pb::RequestedModel {
                                model_id: model.model_hash.clone(),
                                ..Default::default()
                            }),
                            action: Some(pb::ConversationAction {
                                action: Some(
                                    pb::conversation_action::Action::BackgroundTaskCompletionAction(
                                        pb::BackgroundTaskCompletionAction {
                                            completions: vec![pb::BackgroundTaskCompletion {
                                                task_id: "finished-child".into(),
                                                kind: pb::BackgroundTaskKind::Subagent as i32,
                                                status: pb::BackgroundTaskStatus::Success as i32,
                                                title: "Finished work".into(),
                                                subagent_id: Some("finished-child".into()),
                                                tool_call_id: Some("finished-task".into()),
                                                reason:
                                                    pb::BackgroundTaskCompletionReason::TaskFinished
                                                        as i32,
                                                ..Default::default()
                                            }],
                                        },
                                    ),
                                ),
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                    )),
                },
                parent,
            )
            .await;
            let response = tokio::time::timeout(Duration::from_secs(5), stream)
                .await
                .expect("accepted append must establish HTTP route")
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let mut output = response.into_body().into_data_stream();
            let mut seqno = 1;
            let mut ended = false;
            let mut checkpoint = false;
            let mut context_requested = false;
            loop {
                let frame = tokio::time::timeout(Duration::from_secs(5), output.next())
                    .await
                    .expect("completion HTTP stream stalled")
                    .expect("EOF before END_STREAM")
                    .unwrap();
                let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
                if flags & connect::END_STREAM_FLAG != 0 {
                    assert_eq!(payload.as_ref(), b"{}");
                    assert!(
                        ended && context_requested,
                        "every accepted completion, including a retry, needs turnEnded before EOF"
                    );
                    if id == "http-completion" {
                        assert!(checkpoint);
                    }
                    break;
                }
                let server = pb::AgentServerMessage::decode(payload).unwrap();
                let reply = match server.message {
                    Some(pb::agent_server_message::Message::KvServerMessage(kv)) => Some(
                        pb::agent_client_message::Message::KvClientMessage(pb::KvClientMessage {
                            id: kv.id,
                            message: Some(pb::kv_client_message::Message::SetBlobResult(
                                pb::SetBlobResult { error: None },
                            )),
                        }),
                    ),
                    Some(pb::agent_server_message::Message::ExecServerMessage(exec)) => {
                        assert!(matches!(
                            exec.message,
                            Some(pb::exec_server_message::Message::RequestContextArgs(_))
                        ));
                        context_requested = true;
                        Some(pb::agent_client_message::Message::ExecClientMessage(
                            pb::ExecClientMessage {
                                id: exec.id,
                                message: Some(
                                    pb::exec_client_message::Message::RequestContextResult(
                                        pb::RequestContextResult {
                                            result: Some(
                                                pb::request_context_result::Result::Success(
                                                    pb::RequestContextSuccess {
                                                        request_context: Some(
                                                            pb::RequestContext::default(),
                                                        ),
                                                        ..Default::default()
                                                    },
                                                ),
                                            ),
                                        },
                                    ),
                                ),
                                ..Default::default()
                            },
                        ))
                    }
                    Some(pb::agent_server_message::Message::InteractionUpdate(update)) => {
                        ended |= matches!(
                            update.message,
                            Some(pb::interaction_update::Message::TurnEnded(_))
                        );
                        None
                    }
                    Some(pb::agent_server_message::Message::ConversationCheckpointUpdate(_)) => {
                        checkpoint |= ended;
                        None
                    }
                    _ => None,
                };
                if let Some(message) = reply {
                    append(
                        &app,
                        id,
                        seqno,
                        pb::AgentClientMessage {
                            message: Some(message),
                        },
                        parent,
                    )
                    .await;
                    seqno += 1;
                }
            }
            assert!(tokio::time::timeout(Duration::from_secs(1), output.next())
                .await
                .unwrap()
                .is_none());
            assert_eq!(
                provider.requests().len(),
                1,
                "a retry must not call the model again"
            );
        }
        registry.shutdown().await;
    }
}
