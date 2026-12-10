//! Runtime-owned meta operations, ordered as they appear in provider tool specs.

use super::lane_verification;
use providers::ToolSpec;
use serde_json::Value;

use super::{
    DispatchResult, compaction, delegation, error, escalation, finish, lanes, ledger, messaging,
    parse, questions, runs, skills, specs,
};
use crate::{AgentRuntime, agent_loop::LoopState};

/// Define each operation's public name, model-facing spec and callable handler.
/// A new entry must provide both function paths before the crate compiles.
macro_rules! define_meta_ops {
    ($( $variant:ident => $name:literal => $spec:path => |$state:ident, $runtime:ident, $input:ident| $handler:block ),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum MetaOp {
            $( $variant, )+
        }

        impl MetaOp {
            pub(crate) fn from_name(name: &str) -> Option<Self> {
                match name {
                    $( $name => Some(Self::$variant), )+
                    _ => None,
                }
            }

            pub(crate) fn spec(self) -> ToolSpec {
                match self {
                    $( Self::$variant => $spec($name).with_codex_nullable_closed_mark(), )+
                }
            }

            #[allow(unused_variables)]
            pub(crate) async fn handle(
                self,
                state: &mut LoopState,
                runtime: &AgentRuntime,
                input: Value,
            ) -> DispatchResult {
                match self {
                    $( Self::$variant => {
                        let $state = state;
                        let $runtime = runtime;
                        let $input = input;
                        $handler
                    }, )+
                }
            }
        }

        pub const META_OPS: &[&str] = &[ $( $name, )+ ];
    };
}

define_meta_ops! {
    SetupProposeRouting => "setup_propose_routing" => crate::setup::spec => |state, runtime, input| {
        crate::setup::dispatch(state, runtime, input)
    },
    LaneSetPolicy => "lane_set_policy" => super::lane_management::spec => |state, runtime, input| { super::lane_management::manage(state, runtime, "lane_set_policy", input) },
    LaneDetach => "lane_detach" => super::lane_management::spec => |state, runtime, input| { super::lane_management::manage(state, runtime, "lane_detach", input) },
    LaneSend => "lane_send" => super::lane_instructions::spec => |state, runtime, input| { super::lane_instructions::send(state, runtime, "lane_send", input) },
    LaneReviseBrief => "lane_revise_brief" => super::lane_instructions::spec => |state, runtime, input| { super::lane_instructions::send(state, runtime, "lane_revise_brief", input) },
    LaneVerify => "lane_verify" => lane_verification::spec => |state, runtime, input| { lane_verification::verify(state, runtime, input).await },
    LaneClose => "lane_close" => lane_verification::spec => |state, runtime, input| { lane_verification::close(state, runtime, input) },
    SubmitLaneVerification => "submit_lane_verification" => lane_verification::spec => |state, runtime, input| { lane_verification::submit(state, runtime, input) },
    LaneOpen => "lane_open" => lanes::open_spec => |state, runtime, input| { lanes::open(state, runtime, input) },
    LaneList => "lane_list" => lanes::list_spec => |state, runtime, input| { lanes::list(state, runtime, input) },
    LaneQuestions => "lane_questions" => lanes::questions_spec => |state, runtime, input| { lanes::questions(state, runtime, input) },
    LaneAnswer => "lane_answer" => lanes::answer_spec => |state, runtime, input| { lanes::answer(state, runtime, input) },
    LaneForwardQuestion => "lane_forward_question" => questions::forward_spec => |state, runtime, input| { questions::forward(state, runtime, input) },
    LaneReport => "lane_report" => lanes::report_spec => |state, runtime, input| { lanes::report(state, runtime, input) },
    PlanRead => "plan_read" => crate::conversation_plan::tools::read_spec => |state, runtime, input| {
        crate::conversation_plan::tools::dispatch_read(state, runtime, input)
    },
    PlanUpdate => "plan_update" => crate::conversation_plan::tools::update_spec => |state, runtime, input| {
        crate::conversation_plan::tools::dispatch_update(state, runtime, input)
    },
    CreateGoal => "create_goal" => crate::thread_goals::tools::spec => |state, runtime, input| {
        crate::thread_goals::tools::dispatch(state, runtime, "create_goal", input)
    },
    GetGoal => "get_goal" => crate::thread_goals::tools::spec => |state, runtime, input| {
        crate::thread_goals::tools::dispatch(state, runtime, "get_goal", input)
    },
    SubmitGoalCheck => "submit_goal_check" => crate::thread_goals::tools::spec => |state, runtime, input| {
        crate::thread_goals::tools::dispatch(state, runtime, "submit_goal_check", input)
    },
    SubmitGoalReview => "submit_goal_review" => crate::thread_goals::tools::spec => |state, runtime, input| {
        crate::thread_goals::tools::dispatch(state, runtime, "submit_goal_review", input)
    },
    ScheduleReminder => "schedule_reminder" => crate::scheduled_reminders::spec => |state, runtime, input| {
        crate::scheduled_reminders::dispatch(state, runtime, "schedule_reminder", input)
    },
    ListReminders => "list_reminders" => crate::scheduled_reminders::spec => |state, runtime, input| {
        crate::scheduled_reminders::dispatch(state, runtime, "list_reminders", input)
    },
    CancelReminder => "cancel_reminder" => crate::scheduled_reminders::spec => |state, runtime, input| {
        crate::scheduled_reminders::dispatch(state, runtime, "cancel_reminder", input)
    },
    Delegate => "delegate" => specs::delegate => |state, runtime, input| {
        delegation::delegate(state, runtime, input).await
    },
    SendMessage => "send_message" => specs::send_message => |state, runtime, input| {
        messaging::send_message(state, runtime, input)
    },
    SkillLoad => "skill_load" => specs::skill_load => |state, runtime, input| {
        skills::skill_load(state, input)
    },
    Wait => "wait" => specs::wait => |state, runtime, input| {
        runs::wait(state, runtime, input).await
    },
    RunOutput => "run_output" => specs::run_output => |state, runtime, input| {
        runs::run_output(state, runtime, input)
    },
    Cancel => "cancel" => specs::cancel => |state, runtime, input| {
        runs::cancel(runtime, input)
    },
    ListAgents => "list_agents" => specs::list_agents => |state, runtime, input| {
        runs::list_agents(runtime, input)
    },
    InspectAgent => "inspect_agent" => specs::inspect_agent => |state, runtime, input| {
        runs::inspect_agent(runtime, input)
    },
    Compact => "compact" => specs::compact => |state, runtime, input| {
        compaction::compact(state, input).await
    },
    Finish => "finish" => specs::finish => |state, runtime, input| {
        finish(state, runtime, input)
    },
    Send => "send" => specs::send => |state, runtime, input| {
        messaging::send(state, runtime, input)
    },
    Inbox => "inbox" => specs::inbox => |state, runtime, input| {
        messaging::inbox(state, runtime, input)
    },
    HandoffToLane => "handoff_to_lane" => specs::handoff_to_lane => |state, runtime, input| {
        escalation::handoff_to_lane(state, runtime, input).await
    },
    WorkingNoteWrite => "working_note_write" => specs::working_note_write => |state, runtime, input| {
        ledger::append(state, runtime, input)
    },
    WorkingNoteRead => "working_note_read" => specs::working_note_read => |state, runtime, input| {
        ledger::read(state, runtime, input)
    },
    HistoryRead => "history_read" => specs::history_read => |state, runtime, input| {
        super::history::read(state, input)
    },
    ThreadSearch => "thread_search" => specs::thread_search => |state, runtime, input| {
        super::threads::search(state, runtime, input)
    },
    ThreadGrep => "thread_grep" => specs::thread_grep => |state, runtime, input| {
        super::threads::grep(state, runtime, input)
    },
    ThreadRead => "thread_read" => specs::thread_read => |state, runtime, input| {
        super::threads::read(state, runtime, input)
    },
    AskUser => "ask_user" => specs::ask_user => |state, runtime, input| {
        questions::ask_user(state, runtime, input)
    },
    UserAnswers => "user_answers" => specs::user_answers => |state, runtime, input| {
        questions::user_answers(state, runtime, input)
    },
    SubagentQuestions => "subagent_questions" => specs::subagent_questions => |state, runtime, input| {
        questions::subagent_questions(state, runtime, input)
    },
    AnswerSubagentQuestion => "answer_subagent_question" => specs::answer_subagent_question => |state, runtime, input| {
        questions::answer_subagent_question(state, runtime, input).await
    },
    InspectLearningSource => "inspect_learning_source" => specs::inspect_learning_source => |state, runtime, input| {
        learning_result(parse(input).and_then(|args| {
            runtime.inspect_learning_source(state.caller_run_id(), state.run_config(), args)
        }))
    },
    InspectLessonSnapshot => "inspect_lesson_snapshot" => specs::inspect_lesson_snapshot => |state, runtime, input| {
        learning_result(parse(input).and_then(|args| {
            runtime.inspect_lesson_snapshot(state.caller_run_id(), state.run_config(), args)
        }))
    },
    InspectFileSnapshot => "inspect_file_snapshot" => specs::inspect_file_snapshot => |state, runtime, input| {
        learning_result(parse(input).and_then(|args| {
            runtime.inspect_file_snapshot(state.caller_run_id(), state.run_config(), args)
        }))
    },
    StackLessonCandidate => "stack_lesson_candidate" => specs::stack_lesson_candidate => |state, runtime, input| {
        learning_result(parse(input).and_then(|args| {
            runtime.stack_lesson_candidate(state.caller_run_id(), state.run_config(), args)
        }))
    },
    ListLessonCandidates => "list_lesson_candidates" => specs::list_lesson_candidates => |state, runtime, input| {
        learning_result(parse(input).and_then(|args| {
            runtime.list_lesson_candidates(state.caller_run_id(), state.run_config(), args)
        }))
    },
    SubmitLessonReview => "submit_lesson_review" => specs::submit_lesson_review => |state, runtime, input| {
        learning_result(parse(input).and_then(|args| {
            runtime.submit_lesson_review(state.caller_run_id(), state.run_config(), args)
        }))
    },
    GenerateImage => "generate_image" => crate::image_generation::spec => |state, runtime, input| {
        crate::image_generation::dispatch(state, runtime, input).await
    },
    RenderArtifact => "render_artifact" => crate::artifacts::render_spec => |state, runtime, input| {
        crate::artifacts::render(state, runtime, input)
    },
    Present => "present" => crate::artifacts::present_spec => |state, runtime, input| {
        crate::artifacts::present(state, runtime, input)
    },
    InspectArtifact => "inspect_artifact" => crate::artifacts::inspect_spec => |state, runtime, input| {
        crate::artifacts::inspect(state, runtime, input).await
    },
    DiscordRead => "discord_read" => crate::discord_tools::read_spec => |state, runtime, input| {
        crate::discord_tools::dispatch(state, runtime, crate::discord_intake::DISCORD_READ, input).await
    },
    DiscordReply => "discord_reply" => crate::discord_tools::reply_spec => |state, runtime, input| {
        crate::discord_tools::dispatch(state, runtime, crate::discord_intake::DISCORD_REPLY, input).await
    },
    DiscordSubscribe => "discord_subscribe" => crate::discord_tools::subscribe_spec => |state, runtime, input| {
        crate::discord_tools::dispatch(state, runtime, crate::discord_intake::DISCORD_SUBSCRIBE, input).await
    },
    DiscordDeleteMessage => "discord_delete_message" => crate::discord_tools::delete_spec => |state, runtime, input| {
        crate::discord_tools::dispatch(state, runtime, crate::discord_intake::DISCORD_DELETE_MESSAGE, input).await
    },
    DiscordSetMemberRole => "discord_set_member_role" => crate::discord_tools::role_spec => |state, runtime, input| {
        crate::discord_tools::dispatch(state, runtime, crate::discord_intake::DISCORD_SET_MEMBER_ROLE, input).await
    },
    IntakeProposeWork => "intake_propose_work" => crate::discord_tools::propose_spec => |state, runtime, input| {
        crate::discord_tools::dispatch(state, runtime, crate::discord_intake::INTAKE_PROPOSE_WORK, input).await
    },
}

fn learning_result(result: Result<Value, String>) -> DispatchResult {
    match result {
        Ok(value) => crate::meta::structured_success(value.to_string()),
        Err(reason) => error(reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learning_result_is_redacted_in_the_agent_copy() {
        let secret = ["AK", "IA", "ABCDEFGHIJKLMNOP"].concat();
        let value = serde_json::json!({"note": format!("x\n{secret}")});
        let prepared = learning_result(Ok(value)).result.prepare_for_agent();
        let safe = !prepared.content.contains(&secret);
        assert!(safe, "the agent copy kept the credential");
    }

    #[test]
    fn registered_names_are_unique() {
        let mut names = std::collections::BTreeSet::new();
        for name in META_OPS {
            assert!(names.insert(*name), "duplicate meta operation: {name}");
        }
    }

    /// A person's close or discard is reachable only from the trusted host path. The agent
    /// catalog has one close-shaped tool, the lead's `lane_close`, and neither it nor any
    /// other tool takes an argument that could name who decided or choose a human kind.
    #[test]
    fn no_agent_tool_can_end_a_lane_as_a_person() {
        const HUMAN_ONLY: [&str; 6] = [
            "discard",
            "surface",
            "client_id",
            "closed_by",
            "actor",
            "provenance",
        ];
        for name in META_OPS {
            assert!(
                !name.contains("human") && !name.contains("discard"),
                "{name} reads like a person's lane operation"
            );
            let spec = MetaOp::from_name(name).unwrap().spec();
            let properties = spec.input_schema["properties"].as_object();
            let lane_tool = name.starts_with("lane_");
            for field in HUMAN_ONLY.into_iter().chain(lane_tool.then_some("kind")) {
                assert!(
                    !properties.is_some_and(|properties| properties.contains_key(field)),
                    "{name} accepts `{field}`"
                );
            }
        }
        let close = MetaOp::from_name("lane_close").unwrap().spec();
        assert_eq!(close.input_schema["additionalProperties"], false);
        let lane_tools: Vec<_> = META_OPS
            .iter()
            .filter(|name| name.starts_with("lane_") && name.contains("close"))
            .collect();
        assert_eq!(lane_tools, [&"lane_close"]);
    }
}
