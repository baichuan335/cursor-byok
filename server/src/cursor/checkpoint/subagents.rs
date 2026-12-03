//! Shares Cursor subagent run state across parent transports and checkpoint workers.
use std::{collections::HashMap, sync::Arc};

use crate::cursor::protocol::proto::agent::v1 as pb;

#[derive(Clone, Default)]
pub(crate) struct SubagentRunStates {
    state: Arc<parking_lot::Mutex<SubagentState>>,
}

#[derive(Default)]
struct SubagentState {
    runs: HashMap<String, pb::SubagentRunState>,
    agents: HashMap<String, pb::SubagentPersistedState>,
}

fn terminal(status: i32) -> bool {
    matches!(
        pb::SubagentRunStatus::try_from(status),
        Ok(pb::SubagentRunStatus::Success
            | pb::SubagentRunStatus::Error
            | pb::SubagentRunStatus::Aborted)
    )
}

impl SubagentRunStates {
    pub fn merge_checkpoint(&self, checkpoint: &mut pb::ConversationStateStructure) {
        let mut shared = self.state.lock();
        shared.agents.extend(checkpoint.subagent_states.clone());
        checkpoint.subagent_states.clone_from(&shared.agents);
        for (id, incoming) in &checkpoint.subagent_runs_by_parent_tool_call_id {
            let existing = shared
                .runs
                .entry(id.clone())
                .or_insert_with(|| incoming.clone());
            // A late background acknowledgement must not revive a finished run.
            if !terminal(existing.status) {
                *existing = incoming.clone();
            } else if existing.environment == pb::SubagentExecutionEnvironment::Unspecified as i32 {
                existing.environment = incoming.environment;
                existing
                    .transcript_path
                    .clone_from(&incoming.transcript_path);
            }
        }
        checkpoint
            .subagent_runs_by_parent_tool_call_id
            .clone_from(&shared.runs);
    }

    /// Called only after the completion action has passed protocol validation.
    pub fn complete(&self, action: &pb::BackgroundTaskCompletionAction) {
        let mut shared = self.state.lock();
        let runs = &mut shared.runs;
        for completion in &action.completions {
            if completion.kind != pb::BackgroundTaskKind::Subagent as i32
                || completion.reason != pb::BackgroundTaskCompletionReason::TaskFinished as i32
            {
                continue;
            }
            let (Some(id), Some(agent_id)) = (
                completion.tool_call_id.as_ref(),
                completion.subagent_id.as_ref(),
            ) else {
                continue;
            };
            let status = match pb::BackgroundTaskStatus::try_from(completion.status) {
                Ok(pb::BackgroundTaskStatus::Success) => pb::SubagentRunStatus::Success,
                Ok(pb::BackgroundTaskStatus::Error) => pb::SubagentRunStatus::Error,
                Ok(pb::BackgroundTaskStatus::Aborted) => pb::SubagentRunStatus::Aborted,
                _ => continue,
            };
            let run = runs
                .entry(id.clone())
                .or_insert_with(|| pb::SubagentRunState {
                    parent_tool_call_id: id.clone(),
                    subagent_id: Some(agent_id.clone()),
                    title: Some(completion.title.clone()),
                    ..Default::default()
                });
            if terminal(run.status)
                || run
                    .subagent_id
                    .as_ref()
                    .is_some_and(|known| known != agent_id)
            {
                continue;
            }
            run.subagent_id = Some(agent_id.clone());
            run.status = status as i32;
            if let Some(detail) = &completion.detail {
                run.detail = Some(detail.clone());
            }
            run.output_path.clone_from(&completion.output_path);
            run.completed_timestamp_ms = Some(crate::cursor::tools::runtime::now_ms());
            run.completion_reason = Some(completion.reason);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn background() -> pb::ConversationStateStructure {
        let mut checkpoint = pb::ConversationStateStructure::default();
        checkpoint.subagent_runs_by_parent_tool_call_id.insert(
            "task".into(),
            pb::SubagentRunState {
                parent_tool_call_id: "task".into(),
                subagent_id: Some("child".into()),
                environment: pb::SubagentExecutionEnvironment::Local as i32,
                status: pb::SubagentRunStatus::Backgrounded as i32,
                transcript_path: Some("transcript".into()),
                ..Default::default()
            },
        );
        checkpoint
    }

    fn completion() -> pb::BackgroundTaskCompletionAction {
        pb::BackgroundTaskCompletionAction {
            completions: vec![pb::BackgroundTaskCompletion {
                task_id: "child".into(),
                kind: pb::BackgroundTaskKind::Subagent as i32,
                status: pb::BackgroundTaskStatus::Success as i32,
                subagent_id: Some("child".into()),
                tool_call_id: Some("task".into()),
                reason: pb::BackgroundTaskCompletionReason::TaskFinished as i32,
                ..Default::default()
            }],
        }
    }

    #[test]
    fn completion_survives_late_background_state_retries_and_checkpoint_restore() {
        let shared = SubagentRunStates::default();
        let mut checkpoint = background();
        shared.merge_checkpoint(&mut checkpoint);
        shared.complete(&completion());
        shared.merge_checkpoint(&mut checkpoint);
        let finished = checkpoint.subagent_runs_by_parent_tool_call_id["task"].clone();
        assert_eq!(finished.status, pb::SubagentRunStatus::Success as i32);
        assert!(finished.completed_timestamp_ms.is_some());
        assert_eq!(finished.transcript_path.as_deref(), Some("transcript"));

        let mut late = background();
        shared.merge_checkpoint(&mut late);
        shared.complete(&completion());
        shared.merge_checkpoint(&mut late);
        assert_eq!(late.subagent_runs_by_parent_tool_call_id["task"], finished);

        // A new service instance recovers the terminal state from Cursor's checkpoint.
        let restored = SubagentRunStates::default();
        restored.merge_checkpoint(&mut checkpoint);
        restored.complete(&completion());
        restored.merge_checkpoint(&mut checkpoint);
        assert_eq!(
            checkpoint.subagent_runs_by_parent_tool_call_id["task"],
            finished
        );
    }

    #[test]
    fn unrelated_child_and_progress_notifications_cannot_finish_a_running_task() {
        let shared = SubagentRunStates::default();
        let mut checkpoint = background();
        shared.merge_checkpoint(&mut checkpoint);
        let mut action = completion();
        action.completions[0].subagent_id = Some("different-child".into());
        shared.complete(&action);
        action.completions[0].subagent_id = Some("child".into());
        action.completions[0].reason = pb::BackgroundTaskCompletionReason::TaskProgress as i32;
        shared.complete(&action);
        shared.merge_checkpoint(&mut checkpoint);
        assert_eq!(
            checkpoint.subagent_runs_by_parent_tool_call_id["task"].status,
            pb::SubagentRunStatus::Backgrounded as i32
        );
    }
}
