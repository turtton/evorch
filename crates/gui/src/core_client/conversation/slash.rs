//! The slash commands the core client carries out, with the embedded workbench's
//! wording. A command the core client has no way to carry (external commands) is not
//! offered and reads as unknown.
use workbench_protocol::commands::{Command, ComposerRole, ContinueChat, SubmitGoal, ThreadTarget};
use workbench_protocol::ids::{ProjectId, ThreadId};
use workbench_protocol::namespaces::{ConversationCommand, ExecutionCommand};

use crate::composer_input::slash::{ComposerInput, help_text_among, parse_input};

/// The built-in commands offered here, in the embedded workbench's order.
pub(super) const OFFERED: &[&str] = &[
    "goal",
    "help",
    "new",
    "compaction",
    "continue",
    "run",
    "btw",
];

pub(super) struct Ctx<'a> {
    pub project: &'a ProjectId,
    pub thread: &'a ThreadId,
    /// The core has the thread: a goal is submitted to it rather than creating it.
    pub exists: bool,
    /// The composer's role, which a continued conversation resumes as.
    pub role: ComposerRole,
}

#[derive(Debug, PartialEq)]
pub(super) enum Outcome {
    /// Not a command: the draft is sent as a message.
    Chat,
    /// Sent as is; the draft is cleared.
    Command(Box<Command>),
    /// Shown in the transcript; the draft is cleared.
    Help(String),
    /// Shown in the transcript; the draft is kept to be corrected.
    Usage(String),
    /// A new conversation in the project; the draft is cleared.
    NewConversation,
    /// A side question about the thread, asked without joining its conversation.
    Btw(String),
    /// A background Worker run in a new thread of the project, started without
    /// leaving the screen.
    Run(String),
}

pub(super) fn dispatch(text: &str, ctx: &Ctx<'_>) -> Outcome {
    let (spec, args) = match parse_input(text) {
        ComposerInput::Empty | ComposerInput::Chat => return Outcome::Chat,
        ComposerInput::UnknownCommand { name } => return unknown(name),
        ComposerInput::Command { spec, args } => (spec, args),
    };
    match spec.name {
        "compaction" if !args.is_empty() => Outcome::Usage("usage: /compaction".into()),
        "compaction" if !ctx.exists => Outcome::Usage("Select or start a thread first".into()),
        "compaction" => Outcome::Command(Box::new(Command::Conversation(
            ConversationCommand::CompactChat(ThreadTarget {
                thread: ctx.thread.clone(),
            }),
        ))),
        "continue" if !args.is_empty() => Outcome::Usage("usage: /continue".into()),
        "continue" if !ctx.exists => Outcome::Usage("Select or start a thread first".into()),
        "continue" => Outcome::Command(Box::new(Command::Conversation(
            ConversationCommand::ContinueChat(ContinueChat {
                project: ctx.project.clone(),
                thread: ctx.thread.clone(),
                composer_role: ctx.role,
                model_preference: None,
            }),
        ))),
        "btw" if args.is_empty() => Outcome::Usage("usage: /btw <question>".into()),
        "btw" if !ctx.exists => Outcome::Usage("Select or start a thread first".into()),
        "btw" => Outcome::Btw(args.into()),
        "run" if args.is_empty() => Outcome::Usage("usage: /run <text>".into()),
        "run" => Outcome::Run(args.into()),
        "goal" if args.is_empty() => Outcome::Usage("usage: /goal <text>".into()),
        "goal" => goal(ctx, args),
        "help" => Outcome::Help(help_text_among(Some(OFFERED))),
        "new" => Outcome::NewConversation,
        name => unknown(name),
    }
}

fn unknown(name: &str) -> Outcome {
    Outcome::Usage(format!("unknown command /{name} — type /help"))
}

fn goal(ctx: &Ctx<'_>, objective: &str) -> Outcome {
    let goal = SubmitGoal {
        project: ctx.project.clone(),
        thread: ctx.thread.clone(),
        objective: objective.into(),
        references: vec![],
        constraints: vec![],
        delegation: None,
        thread_review: None,
    };
    Outcome::Command(Box::new(if ctx.exists {
        Command::Execution(ExecutionCommand::SubmitGoal(goal))
    } else {
        Command::Conversation(ConversationCommand::CreateGoal(goal))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str, exists: bool) -> Outcome {
        dispatch(
            text,
            &Ctx {
                project: &ProjectId::new("p").unwrap(),
                thread: &ThreadId::new("t").unwrap(),
                exists,
                role: ComposerRole::Orchestrator,
            },
        )
    }

    fn goal_of(outcome: Outcome) -> (bool, SubmitGoal) {
        let Outcome::Command(command) = outcome else {
            panic!("not a command: {outcome:?}");
        };
        match *command {
            Command::Execution(ExecutionCommand::SubmitGoal(goal)) => (true, goal),
            Command::Conversation(ConversationCommand::CreateGoal(goal)) => (false, goal),
            other => panic!("not a goal: {other:?}"),
        }
    }

    // The existing thread gets SubmitGoal and a new one gets CreateGoal.
    #[test]
    fn goal_submits_or_creates_the_goal() {
        for exists in [true, false] {
            let (submitted, goal) = goal_of(run("/goal  ship it ", exists));
            assert_eq!(submitted, exists);
            assert_eq!(
                (goal.objective.as_str(), goal.delegation),
                ("ship it", None)
            );

            assert_eq!(run("/team review | ship it", exists), unknown("team"));
        }
    }

    #[test]
    fn usage_errors_keep_the_legacy_wording() {
        for (text, exists, notice) in [
            ("/goal", true, "usage: /goal <text>"),
            ("/compaction now", true, "usage: /compaction"),
            ("/compaction", false, "Select or start a thread first"),
            ("/btw", true, "usage: /btw <question>"),
            ("/btw why?", false, "Select or start a thread first"),
            ("/run", true, "usage: /run <text>"),
            ("/continue now", true, "usage: /continue"),
            ("/continue", false, "Select or start a thread first"),
            ("/foo", true, "unknown command /foo — type /help"),
        ] {
            assert_eq!(run(text, exists), Outcome::Usage(notice.into()), "{text}");
        }
    }

    #[test]
    fn compaction_continue_help_new_and_chat() {
        assert_eq!(
            run("/compaction", true),
            Outcome::Command(Box::new(Command::Conversation(
                ConversationCommand::CompactChat(ThreadTarget {
                    thread: ThreadId::new("t").unwrap()
                })
            )))
        );
        assert_eq!(
            run("/continue", true),
            Outcome::Command(Box::new(Command::Conversation(
                ConversationCommand::ContinueChat(ContinueChat {
                    project: ProjectId::new("p").unwrap(),
                    thread: ThreadId::new("t").unwrap(),
                    composer_role: ComposerRole::Orchestrator,
                    model_preference: None,
                })
            )))
        );
        let Outcome::Help(help) = run("/help", true) else {
            panic!("help")
        };
        assert!(!help.contains("/team"));
        assert!(help.contains("/continue — Resume the current conversation after a stop or error"));
        assert!(help.contains("/run <text> — ") && help.contains("/btw <question> — "));
        assert_eq!(run("/new", false), Outcome::NewConversation);
        assert_eq!(run("/btw  why? ", true), Outcome::Btw("why?".into()));
        assert_eq!(run("/run  fix it ", false), Outcome::Run("fix it".into()));
        assert_eq!(run("hello /goal", true), Outcome::Chat);
        assert_eq!(run("", true), Outcome::Chat);
    }
}
