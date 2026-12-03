//! Verifies message delivery before, during, and after a Run.
#[path = "support/fake_provider.rs"]
mod fake_provider;
#[path = "support/fixtures.rs"]
mod fixtures;

use std::{collections::HashMap, sync::Arc};

use cursor_server::{
    cursor::{
        prompting::{PromptAssets, PromptCompiler},
        protocol::connect,
        protocol::proto::agent::v1 as pb,
        TransportCommand, TransportHandle, TransportRegistry,
    },
    model::{ContentPart, MessageContent, ProjectedContent, Role},
    provider::{FinishReason, ModelEvent},
};
use prost::Message;

const FOLLOW_UP: &str = "Perform any necessary follow-up actions in response to the subagent completion above. If no follow-up work is needed, no further action is required. If you mention an agent or subagent in your response, link it with the `[Name](id)` Don't use generic label such as `[agent]`, `[worker]`, or `[subagent]`.";
const SHELL_FOLLOW_UP: &str = "Briefly inform the user about the task result and perform any follow-up actions (if needed). If there's no follow-ups needed, don't explicitly say that.";

#[tokio::test]
async fn background_subagent_completion_starts_a_simulated_parent_turn() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    provider.push(stop_response("model-call", "followed up"));
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store.clone(),
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );
    let handle = registry.get_or_create("completion-request").await.unwrap();
    let (checkpoint, blobs) = drive_completion(
        &handle,
        completion_run(
            "child-id",
            "reusable-parent-run",
            pb::ConversationStateStructure {
                mode: Some(pb::AgentMode::Multitask as i32),
                ..Default::default()
            },
        ),
    )
    .await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let [runtime] = requests[0].history.as_slice() else {
        panic!("completion Run must add exactly one runtime message")
    };
    assert_eq!(runtime.role, Role::User);
    let ProjectedContent::Parts(parts) = &runtime.content else {
        panic!("completion context must be text")
    };
    let [ContentPart::Text { text }] = parts.as_slice() else {
        panic!("completion context must have one text part")
    };
    assert!(text.contains("kind: subagent"));
    assert!(text.contains("agent_id: child-id"));
    assert!(text.contains("child result"));
    assert!(text.contains(FOLLOW_UP));

    let messages = store
        .load_current_messages(&cursor_server::model::ConversationId::new(
            "parent-conversation",
        ))
        .await
        .unwrap();
    assert!(messages.iter().any(|message| {
        message.runtime_event_id.as_deref()
            == Some("background-completed:BACKGROUND_TASK_KIND_SUBAGENT:child-id:task-child-id")
            && matches!(&message.content, MessageContent::Parts { parts } if !parts.is_empty())
    }));

    let turn = pb::ConversationTurnStructure::decode(
        blobs
            .get(checkpoint.turns.last().expect("completion Turn"))
            .expect("completion Turn Blob")
            .as_slice(),
    )
    .unwrap();
    let pb::conversation_turn_structure::Turn::AgentConversationTurn(turn) = turn.turn.unwrap()
    else {
        panic!("expected agent conversation Turn")
    };
    let user = pb::UserMessage::decode(
        blobs
            .get(&turn.user_message)
            .expect("simulated UserMessage Blob")
            .as_slice(),
    )
    .unwrap();
    assert!(user.text.contains(FOLLOW_UP));
    assert_eq!(user.is_simulated_msg, Some(true));
    assert_eq!(
        user.simulated_msg_reason,
        Some(pb::SimulatedMsgReason::BackgroundTaskCompletion as i32)
    );
    assert_eq!(
        user.simulated_message_metadata.unwrap().task_id.as_deref(),
        Some("child-id")
    );

    provider.push(stop_response("model-call-2", "followed up again"));
    let second = registry
        .get_or_create("completion-request-2")
        .await
        .unwrap();
    drive_completion(
        &second,
        completion_run("child-id-2", "reusable-parent-run-2", checkpoint),
    )
    .await;

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let runtime_ids = requests[1]
        .history
        .iter()
        .map(|message| message.message_id.as_str())
        .filter(|id| id.starts_with("runtime:"))
        .collect::<Vec<_>>();
    assert_eq!(
        runtime_ids,
        [
            "runtime:background-completed:BACKGROUND_TASK_KIND_SUBAGENT:child-id:task-child-id",
            "runtime:background-completed:BACKGROUND_TASK_KIND_SUBAGENT:child-id-2:task-child-id-2"
        ]
    );
}

#[tokio::test]
async fn background_completion_joins_the_active_run_instead_of_replacing_it() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    let first_ready = provider.push_gated(stop_response("model-call-1", "first response"));
    provider.push(stop_response("model-call-2", "processed both completions"));
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store.clone(),
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );
    let first = registry.get_or_create("active-completion-1").await.unwrap();
    let first_run = tokio::spawn(async move {
        drive_completion(
            &first,
            completion_run(
                "child-1",
                "parent-run-1",
                pb::ConversationStateStructure::default(),
            ),
        )
        .await
    });
    while provider.requests().is_empty() {
        tokio::task::yield_now().await;
    }

    let second = registry.get_or_create("active-completion-2").await.unwrap();
    let second_run = tokio::spawn(async move {
        drive_forwarded_completion(
            &second,
            completion_run(
                "child-2",
                "parent-run-2",
                pb::ConversationStateStructure::default(),
            ),
        )
        .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    first_ready.notify_one();

    second_run.await.unwrap();
    let (checkpoint, _) = first_run.await.unwrap();
    assert_eq!(
        checkpoint.subagent_runs_by_parent_tool_call_id["task-child-2"].status,
        pb::SubagentRunStatus::Success as i32,
        "a completion on another transport must update the active parent's checkpoint"
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let history = serde_json::to_string(&requests[1].history).unwrap();
    assert!(history.contains("child-1"));
    assert!(history.contains("first response"));
    assert!(history.contains("child-2"));
    let statuses: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM runs WHERE conversation_id = 'parent-conversation' ORDER BY created_at_ms",
    )
    .fetch_all(store.pool())
    .await
    .unwrap();
    assert_eq!(statuses, ["completed"]);
}

#[tokio::test]
async fn retrying_one_background_completion_reuses_its_runtime_message() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    provider.push(stop_response("model-call", "followed up"));
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store.clone(),
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );
    let first = registry.get_or_create("completion-retry-1").await.unwrap();
    let (checkpoint, _) = drive_completion(
        &first,
        completion_run(
            "retry-child",
            "completion-retry-run-1",
            pb::ConversationStateStructure {
                mode: Some(pb::AgentMode::Multitask as i32),
                ..Default::default()
            },
        ),
    )
    .await;

    let second = registry.get_or_create("completion-retry-2").await.unwrap();
    drive_forwarded_completion(
        &second,
        completion_run("retry-child", "completion-retry-run-2", checkpoint),
    )
    .await;
    assert_eq!(
        provider.requests().len(),
        1,
        "a retry must not run the model again"
    );

    let messages = store
        .load_current_messages(&cursor_server::model::ConversationId::new(
            "parent-conversation",
        ))
        .await
        .unwrap();
    assert_eq!(
        messages
            .iter()
            .filter(|message| {
                message.runtime_event_id.as_deref()
                    == Some(
                        "background-completed:BACKGROUND_TASK_KIND_SUBAGENT:retry-child:task-retry-child",
                    )
            })
            .count(),
        1
    );
}

#[tokio::test]
async fn runtime_background_completion_reaches_the_active_parent_without_interrupting_it() {
    for status in [
        pb::BackgroundTaskStatus::Success,
        pb::BackgroundTaskStatus::Error,
        pb::BackgroundTaskStatus::Aborted,
    ] {
        runtime_background_completion(status, true).await;
    }
}

#[tokio::test]
async fn runtime_background_completion_wakes_the_idle_parent_once() {
    for status in [
        pb::BackgroundTaskStatus::Success,
        pb::BackgroundTaskStatus::Error,
        pb::BackgroundTaskStatus::Aborted,
    ] {
        runtime_background_completion(status, false).await;
    }
}

async fn runtime_background_completion(status: pb::BackgroundTaskStatus, active: bool) {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    let first_ready = provider.push_gated(stop_response("first-call", "parent first response"));
    provider.push(stop_response(
        "completion-call",
        "parent received the child result",
    ));
    // A duplicate must not consume this response.
    provider.push(stop_response("unexpected-call", "duplicate response"));
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store.clone(),
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );
    let handle = registry
        .get_or_create("runtime-completion-request")
        .await
        .unwrap();
    let (actions, input) = tokio::sync::mpsc::unbounded_channel();
    let (turns, mut completed_turns) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(async move {
        drive_completion_with_actions(
            &handle,
            completion_run(
                "seed-child",
                "runtime-parent",
                background_state("finished-child"),
            ),
            input,
            turns,
            None,
        )
        .await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while provider.requests().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("parent model started");

    let pb::agent_client_message::Message::RunRequest(request) = completion_run(
        "finished-child",
        "unused",
        pb::ConversationStateStructure::default(),
    )
    .message
    .unwrap() else {
        unreachable!()
    };
    let mut action = request.action.unwrap();
    let Some(pb::conversation_action::Action::BackgroundTaskCompletionAction(completion)) =
        action.action.as_mut()
    else {
        unreachable!()
    };
    completion.completions[0].status = status as i32;
    completion.completions[0].detail = Some(format!("child final payload {status:?}"));

    if !active {
        first_ready.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), completed_turns.recv())
            .await
            .unwrap()
            .expect("parent first turn ended");
    }
    actions.send(action.clone()).unwrap();
    if active {
        actions.send(action.clone()).unwrap();
        // The notification is append-only: it must not cancel the gated call.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(provider.requests().len(), 1);
        first_ready.notify_one();
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), completed_turns.recv())
        .await
        .unwrap()
        .expect("completion reached a parent turn");
    actions.send(action).unwrap();
    drop(actions);
    let (checkpoint, blobs) = task.await.unwrap();
    let run = &checkpoint.subagent_runs_by_parent_tool_call_id["task-finished-child"];
    let expected = match status {
        pb::BackgroundTaskStatus::Success => pb::SubagentRunStatus::Success,
        pb::BackgroundTaskStatus::Error => pb::SubagentRunStatus::Error,
        pb::BackgroundTaskStatus::Aborted => pb::SubagentRunStatus::Aborted,
        _ => unreachable!(),
    };
    assert_eq!(run.status, expected as i32);
    assert!(run.completed_timestamp_ms.is_some());
    assert_eq!(
        run.completion_reason,
        Some(pb::BackgroundTaskCompletionReason::TaskFinished as i32)
    );
    assert_eq!(run.transcript_path.as_deref(), Some("child-transcript"));
    assert!(
        checkpoint.subagent_states.contains_key("finished-child"),
        "completed child history remains available"
    );
    for index in 0..6 {
        assert_eq!(
            checkpoint.subagent_runs_by_parent_tool_call_id[&format!("other-task-{index}")].status,
            pb::SubagentRunStatus::Backgrounded as i32,
            "a completion must not clear unrelated running tasks"
        );
    }
    assert!(
        checkpoint.root_prompt_messages_json.iter().any(|id| {
            blobs.get(id).is_some_and(|data| {
                data.windows(b"child final payload".len())
                    .any(|part| part == b"child final payload")
            })
        }),
        "the completion payload must persist into checkpoint roots"
    );

    let requests = provider.requests();
    assert_eq!(
        requests.len(),
        2,
        "duplicate completion must not run the parent again"
    );
    let history = serde_json::to_string(&requests[1].history).unwrap();
    assert!(
        history.contains("parent first response"),
        "the active response was preserved"
    );
    assert!(history.contains(&format!("child final payload {status:?}")));
    let expected_status = match status {
        pb::BackgroundTaskStatus::Success => "success",
        pb::BackgroundTaskStatus::Error => "error",
        pb::BackgroundTaskStatus::Aborted => "aborted",
        _ => unreachable!(),
    };
    assert!(history.contains(&format!("status: {expected_status}")));
    let messages = store
        .load_current_messages(&cursor_server::model::ConversationId::new(
            "parent-conversation",
        ))
        .await
        .unwrap();
    assert_eq!(
        messages
            .iter()
            .filter(|message| message.runtime_event_id.as_deref()
                == Some(
                    "background-completed:BACKGROUND_TASK_KIND_SUBAGENT:finished-child:task-finished-child"
                ))
            .count(),
        1
    );
}

#[tokio::test]
async fn runtime_background_completion_during_finalizing_preserves_the_checkpoint_and_wakes_once() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    provider.push(stop_response("first-call", "parent first response"));
    provider.push(stop_response(
        "completion-call",
        "parent received the child result",
    ));
    provider.push(stop_response("unexpected-call", "duplicate response"));
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store.clone(),
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );
    let handle = registry
        .get_or_create("finalizing-completion-request")
        .await
        .unwrap();
    let pb::agent_client_message::Message::RunRequest(request) = completion_run_with_detail(
        "finalizing-child",
        "unused",
        pb::ConversationStateStructure::default(),
        "finalizing child payload",
    )
    .message
    .unwrap() else {
        unreachable!()
    };
    let (_, actions) = tokio::sync::mpsc::unbounded_channel();
    let (turns, _) = tokio::sync::mpsc::unbounded_channel();
    let (checkpoint, _) = drive_completion_with_actions(
        &handle,
        completion_run(
            "seed-child",
            "finalizing-parent",
            background_state("finalizing-child"),
        ),
        actions,
        turns,
        request.action,
    )
    .await;

    assert!(checkpoint.pending_tool_calls.is_empty());
    assert_eq!(
        checkpoint.subagent_runs_by_parent_tool_call_id["task-finalizing-child"].status,
        pb::SubagentRunStatus::Success as i32
    );
    let requests = provider.requests();
    assert_eq!(
        requests.len(),
        2,
        "a Finalizing notification and its retry wake the parent once"
    );
    let history = serde_json::to_string(&requests[1].history).unwrap();
    assert!(history.contains("parent first response"));
    assert!(history.contains("finalizing child payload"));
    let statuses: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM runs WHERE conversation_id = 'parent-conversation' ORDER BY created_at_ms",
    ).fetch_all(store.pool()).await.unwrap();
    assert_eq!(
        statuses,
        ["completed", "completed"],
        "Finalizing must finish instead of being superseded"
    );
    let messages = store
        .load_current_messages(&cursor_server::model::ConversationId::new(
            "parent-conversation",
        ))
        .await
        .unwrap();
    assert_eq!(
        messages
            .iter()
            .filter(|message| message.runtime_event_id.as_deref()
                == Some(
                    "background-completed:BACKGROUND_TASK_KIND_SUBAGENT:finalizing-child:task-finalizing-child"
                ))
            .count(),
        1
    );
}

#[tokio::test]
async fn background_shell_completion_wakes_the_parent_with_the_captured_notification() {
    let (_directory, store) = fixtures::temp_store().await;
    let provider = fake_provider::FakeProvider::default();
    provider.push(stop_response(
        "shell-wakeup",
        "The background server was stopped.",
    ));
    let assets = PromptAssets::load(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("prompt/cursor")
            .as_path(),
    )
    .unwrap();
    let registry = TransportRegistry::new(
        store,
        Arc::new(provider.clone()),
        PromptCompiler::new(assets),
    );
    let handle = registry
        .get_or_create("shell-completion-request")
        .await
        .unwrap();
    let (checkpoint, blobs) = drive_completion(
        &handle,
        shell_completion_run(pb::ConversationStateStructure {
            mode: Some(pb::AgentMode::Agent as i32),
            ..Default::default()
        }),
    )
    .await;

    let requests = provider.requests();
    let [runtime] = requests[0].history.as_slice() else {
        panic!("Shell completion Run must add exactly one runtime message")
    };
    let ProjectedContent::Parts(parts) = &runtime.content else {
        panic!("Shell completion context must be text")
    };
    let [ContentPart::Text { text }] = parts.as_slice() else {
        panic!("Shell completion context must have one text part")
    };
    assert!(text.contains("<system_notification>"));
    assert!(text.contains("kind: shell"));
    assert!(text.contains("status: aborted"));
    assert!(text.contains("task_id: 977679"));
    assert!(text.contains("detail: terminated_by_user"));
    assert!(text.contains("output_path: /tmp/977679.txt"));
    assert!(text.contains(SHELL_FOLLOW_UP));
    assert!(text.starts_with("<timestamp>"));
    assert!(!text.contains("You are still in **Agent Mode**"));
    assert!(text.find("<system_notification>").unwrap() < text.find("<user_query>").unwrap());

    let turn = pb::ConversationTurnStructure::decode(
        blobs
            .get(checkpoint.turns.last().expect("Shell completion Turn"))
            .expect("Shell completion Turn Blob")
            .as_slice(),
    )
    .unwrap();
    let pb::conversation_turn_structure::Turn::AgentConversationTurn(turn) = turn.turn.unwrap()
    else {
        panic!("expected agent conversation Turn")
    };
    let user = pb::UserMessage::decode(
        blobs
            .get(&turn.user_message)
            .expect("simulated Shell UserMessage Blob")
            .as_slice(),
    )
    .unwrap();
    assert_eq!(user.text, *text);
    assert_eq!(user.is_simulated_msg, Some(true));
    assert_eq!(
        user.simulated_msg_reason,
        Some(pb::SimulatedMsgReason::BackgroundTaskCompletion as i32)
    );
    let metadata = user.simulated_message_metadata.unwrap();
    assert_eq!(
        metadata.title.as_deref(),
        Some("Start Python HTTP server on 9000")
    );
    assert_eq!(metadata.task_id.as_deref(), Some("977679"));
}

async fn drive_completion(
    handle: &TransportHandle,
    message: pb::AgentClientMessage,
) -> (pb::ConversationStateStructure, HashMap<Vec<u8>, Vec<u8>>) {
    let (_, actions) = tokio::sync::mpsc::unbounded_channel();
    let (turns, _) = tokio::sync::mpsc::unbounded_channel();
    drive_completion_with_actions(handle, message, actions, turns, None).await
}

async fn drive_completion_with_actions(
    handle: &TransportHandle,
    message: pb::AgentClientMessage,
    mut actions: tokio::sync::mpsc::UnboundedReceiver<pb::ConversationAction>,
    turns: tokio::sync::mpsc::UnboundedSender<()>,
    mut finalizing_action: Option<pb::ConversationAction>,
) -> (pb::ConversationStateStructure, HashMap<Vec<u8>, Vec<u8>>) {
    let mut output = handle.subscribe();
    handle
        .command(TransportCommand::Append {
            seqno: 0,
            message: Box::new(message),
        })
        .await
        .unwrap();

    let mut append_seqno = 1;
    let mut blobs = HashMap::new();
    let mut final_checkpoint = None;
    let mut actions_open = true;
    loop {
        let frame = tokio::select! {
            biased;
            action = actions.recv(), if actions_open => {
                let Some(action) = action else {
                    actions_open = false;
                    continue;
                };
                handle.command(TransportCommand::Append {
                    seqno: append_seqno,
                    message: Box::new(pb::AgentClientMessage {
                        message: Some(pb::agent_client_message::Message::ConversationAction(action)),
                    }),
                }).await.unwrap();
                append_seqno += 1;
                continue;
            }
            frame = tokio::time::timeout(std::time::Duration::from_secs(5), output.recv()) => {
                frame.unwrap().unwrap()
            }
        };
        let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
        if flags & connect::END_STREAM_FLAG != 0 {
            break;
        }
        let server = pb::AgentServerMessage::decode(payload).unwrap();
        match server.message {
            Some(pb::agent_server_message::Message::ExecServerMessage(exec)) => {
                assert_eq!(exec.id, 0);
                assert!(matches!(
                    exec.message,
                    Some(pb::exec_server_message::Message::RequestContextArgs(_))
                ));
                handle
                    .command(TransportCommand::Append {
                        seqno: append_seqno,
                        message: Box::new(pb::AgentClientMessage {
                            message: Some(
                                pb::agent_client_message::Message::ExecClientControlMessage(
                                    pb::ExecClientControlMessage {
                                        message: Some(
                                            pb::exec_client_control_message::Message::StreamClose(
                                                pb::ExecClientStreamClose { id: 0 },
                                            ),
                                        ),
                                    },
                                ),
                            ),
                        }),
                    })
                    .await
                    .unwrap();
                append_seqno += 1;
                handle
                    .command(TransportCommand::Append {
                        seqno: append_seqno,
                        message: Box::new(pb::AgentClientMessage {
                            message: Some(pb::agent_client_message::Message::ExecClientMessage(
                                pb::ExecClientMessage {
                                    id: 0,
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
                            )),
                        }),
                    })
                    .await
                    .unwrap();
                append_seqno += 1;
            }
            Some(pb::agent_server_message::Message::KvServerMessage(kv)) => {
                if let Some(pb::kv_server_message::Message::SetBlobArgs(set)) = &kv.message {
                    blobs.insert(set.blob_id.clone(), set.blob_data.clone());
                    // FinalTurn is waiting for its checkpoint to persist this
                    // assistant. Inject before acknowledging its blob so this
                    // is deterministically inside the Finalizing barrier.
                    if set
                        .blob_data
                        .windows(b"parent first response".len())
                        .any(|part| part == b"parent first response")
                    {
                        if let Some(action) = finalizing_action.take() {
                            for _ in 0..2 {
                                handle.command(TransportCommand::Append {
                                    seqno: append_seqno,
                                    message: Box::new(pb::AgentClientMessage {
                                        message: Some(pb::agent_client_message::Message::ConversationAction(action.clone())),
                                    }),
                                }).await.unwrap();
                                append_seqno += 1;
                            }
                        }
                    }
                }
                handle
                    .command(TransportCommand::Append {
                        seqno: append_seqno,
                        message: Box::new(kv_ack(kv.id)),
                    })
                    .await
                    .unwrap();
                append_seqno += 1;
            }
            Some(pb::agent_server_message::Message::ConversationCheckpointUpdate(state))
                if state.pending_tool_calls.is_empty() =>
            {
                final_checkpoint = Some(state);
            }
            Some(pb::agent_server_message::Message::InteractionUpdate(update))
                if matches!(
                    update.message,
                    Some(pb::interaction_update::Message::TurnEnded(_))
                ) =>
            {
                let _ = turns.send(());
            }
            _ => {}
        }
    }
    (
        final_checkpoint.expect("settled completion checkpoint"),
        blobs,
    )
}

async fn drive_forwarded_completion(handle: &TransportHandle, message: pb::AgentClientMessage) {
    let mut output = handle.subscribe();
    handle
        .command(TransportCommand::Append {
            seqno: 0,
            message: Box::new(message),
        })
        .await
        .unwrap();
    let mut append_seqno = 1;
    let mut ended = false;
    loop {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(5), output.recv())
            .await
            .unwrap()
            .unwrap();
        let (flags, payload) = connect::decode_frames(&frame).unwrap().pop().unwrap();
        if flags & connect::END_STREAM_FLAG != 0 {
            assert_eq!(payload.as_ref(), b"{}");
            assert!(
                ended,
                "forwarded notifications must finish their own Cursor turn before EOF"
            );
            return;
        }
        let server = pb::AgentServerMessage::decode(payload).unwrap();
        match server.message {
            Some(pb::agent_server_message::Message::InteractionUpdate(update)) => {
                ended |= matches!(
                    update.message,
                    Some(pb::interaction_update::Message::TurnEnded(_))
                );
            }
            Some(pb::agent_server_message::Message::ExecServerMessage(exec)) => {
                assert_eq!(exec.id, 0);
                handle
                    .command(TransportCommand::Append {
                        seqno: append_seqno,
                        message: Box::new(pb::AgentClientMessage {
                            message: Some(
                                pb::agent_client_message::Message::ExecClientControlMessage(
                                    pb::ExecClientControlMessage {
                                        message: Some(
                                            pb::exec_client_control_message::Message::StreamClose(
                                                pb::ExecClientStreamClose { id: 0 },
                                            ),
                                        ),
                                    },
                                ),
                            ),
                        }),
                    })
                    .await
                    .unwrap();
                append_seqno += 1;
                handle
                    .command(TransportCommand::Append {
                        seqno: append_seqno,
                        message: Box::new(pb::AgentClientMessage {
                            message: Some(pb::agent_client_message::Message::ExecClientMessage(
                                pb::ExecClientMessage {
                                    id: 0,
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
                            )),
                        }),
                    })
                    .await
                    .unwrap();
                append_seqno += 1;
            }
            Some(pb::agent_server_message::Message::KvServerMessage(kv)) => {
                handle
                    .command(TransportCommand::Append {
                        seqno: append_seqno,
                        message: Box::new(kv_ack(kv.id)),
                    })
                    .await
                    .unwrap();
                append_seqno += 1;
            }
            _ => {}
        }
    }
}

fn background_state(child_id: &str) -> pb::ConversationStateStructure {
    let mut state = pb::ConversationStateStructure::default();
    state
        .subagent_states
        .insert(child_id.into(), pb::SubagentPersistedState::default());
    let id = format!("task-{child_id}");
    state.subagent_runs_by_parent_tool_call_id.insert(
        id.clone(),
        pb::SubagentRunState {
            parent_tool_call_id: id,
            subagent_id: Some(child_id.into()),
            status: pb::SubagentRunStatus::Backgrounded as i32,
            environment: pb::SubagentExecutionEnvironment::Local as i32,
            transcript_path: Some("child-transcript".into()),
            ..Default::default()
        },
    );
    for index in 0..6 {
        let id = format!("other-task-{index}");
        state.subagent_runs_by_parent_tool_call_id.insert(
            id.clone(),
            pb::SubagentRunState {
                parent_tool_call_id: id,
                subagent_id: Some(format!("other-child-{index}")),
                status: pb::SubagentRunStatus::Backgrounded as i32,
                ..Default::default()
            },
        );
    }
    state
}

fn completion_run(
    child_id: &str,
    run_id: &str,
    conversation_state: pb::ConversationStateStructure,
) -> pb::AgentClientMessage {
    completion_run_with_detail(child_id, run_id, conversation_state, "child result")
}

fn completion_run_with_detail(
    child_id: &str,
    run_id: &str,
    conversation_state: pb::ConversationStateStructure,
    detail: &str,
) -> pb::AgentClientMessage {
    pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::RunRequest(
            pb::AgentRunRequest {
                action: Some(pb::ConversationAction {
                    action: Some(
                        pb::conversation_action::Action::BackgroundTaskCompletionAction(
                            pb::BackgroundTaskCompletionAction {
                                completions: vec![pb::BackgroundTaskCompletion {
                                    task_id: child_id.into(),
                                    kind: pb::BackgroundTaskKind::Subagent as i32,
                                    status: pb::BackgroundTaskStatus::Success as i32,
                                    title: "Inspect protocol".into(),
                                    detail: Some(detail.into()),
                                    output_path: Some("/tmp/child.jsonl".into()),
                                    reason: pb::BackgroundTaskCompletionReason::TaskFinished as i32,
                                    subagent_id: Some(child_id.into()),
                                    tool_call_id: Some(format!("task-{child_id}")),
                                    ..Default::default()
                                }],
                            },
                        ),
                    ),
                    ..Default::default()
                }),
                conversation_id: Some("parent-conversation".into()),
                requested_model: Some(pb::RequestedModel {
                    model_id: "test-model".into(),
                    ..Default::default()
                }),
                conversation_state: Some(conversation_state),
                run_id: Some(run_id.into()),
                ..Default::default()
            },
        )),
    }
}

fn shell_completion_run(
    conversation_state: pb::ConversationStateStructure,
) -> pb::AgentClientMessage {
    pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::RunRequest(
            pb::AgentRunRequest {
                action: Some(pb::ConversationAction {
                    action: Some(
                        pb::conversation_action::Action::BackgroundTaskCompletionAction(
                            pb::BackgroundTaskCompletionAction {
                                completions: vec![pb::BackgroundTaskCompletion {
                                    task_id: "977679".into(),
                                    kind: pb::BackgroundTaskKind::Shell as i32,
                                    status: pb::BackgroundTaskStatus::Aborted as i32,
                                    title: "Start Python HTTP server on 9000".into(),
                                    detail: Some("terminated_by_user".into()),
                                    output_path: Some("/tmp/977679.txt".into()),
                                    reason: pb::BackgroundTaskCompletionReason::TaskFinished as i32,
                                    tool_call_id: Some("shell-call".into()),
                                    ..Default::default()
                                }],
                            },
                        ),
                    ),
                    ..Default::default()
                }),
                conversation_id: Some("parent-conversation".into()),
                requested_model: Some(pb::RequestedModel {
                    model_id: "test-model".into(),
                    ..Default::default()
                }),
                conversation_state: Some(conversation_state),
                run_id: Some("shell-parent-run".into()),
                ..Default::default()
            },
        )),
    }
}

fn stop_response(model_call_id: &str, text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::Start {
            model_call_id: model_call_id.into(),
        },
        ModelEvent::TextStart,
        ModelEvent::TextDelta(text.into()),
        ModelEvent::TextEnd,
        ModelEvent::Done(FinishReason::Stop),
    ]
}

fn kv_ack(id: u32) -> pb::AgentClientMessage {
    pb::AgentClientMessage {
        message: Some(pb::agent_client_message::Message::KvClientMessage(
            pb::KvClientMessage {
                id,
                message: Some(pb::kv_client_message::Message::SetBlobResult(
                    pb::SetBlobResult { error: None },
                )),
            },
        )),
    }
}
