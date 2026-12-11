//! The Discord pane, drawn on its own: what each channel row, stop and sync row says, which
//! command a press produces, and that drawing alone sends nothing.
use super::super::discord::{DiscordState, Editing, Listing};
use super::super::discord_pane::{Pane, Pressed, draw};
use super::discord_tests::capture;
use super::*;
use egui_kittest::kittest::{NodeT, Queryable};
use workbench_protocol::namespaces::settings::{
    DiscordBindingStatus, DiscordBindingView, DiscordClosedReason, DiscordConnectionState,
    DiscordObservationFailure, DiscordProblem, DiscordReplyPause, DiscordReplyState,
    DiscordSourceView, DiscordWriteScope, DiscordWriteState, ResumeProjectDiscordWrites,
    SettingsCommand,
};

struct Shown {
    state: Option<DiscordState>,
    pane: Pane,
    pressed: Vec<Pressed>,
}

fn source(
    guild: &str,
    channel: &str,
    replies: DiscordReplyState,
    deletes: DiscordWriteState,
    roles: DiscordWriteState,
    sync: bool,
) -> DiscordSourceView {
    DiscordSourceView {
        guild_name: Some(format!("Server {guild}")),
        channel_name: Some(format!("chan-{channel}")),
        guild_id: guild.into(),
        channel_id: channel.into(),
        connection: DiscordConnectionState::Connected {
            verified_at_ms: None,
        },
        replies,
        deletes,
        roles,
        sync_incomplete: sync,
    }
}

fn ready(sources: Vec<DiscordSourceView>, lead: Option<&str>) -> DiscordState {
    DiscordState::Ready {
        revision: 1,
        status: DiscordBindingStatus::Binding(Box::new(DiscordBindingView {
            binding: "main".into(),
            intake_thread: "intake-1".into(),
            lead_thread: lead.map(str::to_owned),
            waiting: Vec::new(),
            posts: Vec::new(),
            sources,
        })),
    }
}

fn harness(state: Option<DiscordState>) -> egui_kittest::Harness<'static, Shown> {
    egui_kittest::Harness::builder()
        .allow_missing_glyphs()
        .with_size(egui::vec2(420.0, 700.0))
        .build_ui_state(
            |ui, shown: &mut Shown| {
                let pressed = draw(
                    ui,
                    "evorch",
                    shown.state.as_ref(),
                    &mut shown.pane,
                    "p",
                    &|id| format!("Title of {id}"),
                );
                shown.pressed.extend(pressed);
            },
            Shown {
                state,
                pane: Pane::default(),
                pressed: Vec::new(),
            },
        )
}

fn button<'a>(
    harness: &'a egui_kittest::Harness<'static, Shown>,
    label: &'a str,
) -> egui_kittest::Node<'a> {
    harness
        .get_all_by_label_contains(label)
        .find(|node| node.accesskit_node().role() == egui::accesskit::Role::Button)
        .unwrap_or_else(|| panic!("no button {label:?}"))
}

const PAUSED: DiscordReplyState = DiscordReplyState::Paused {
    reason: DiscordReplyPause::Forbidden,
};

fn paused(reason: DiscordReplyPause) -> DiscordWriteState {
    DiscordWriteState::Paused { reason }
}

// Given: two channels of one binding, one healthy and one with three kinds of stop, in two guilds
// When: the pane is drawn
// Then: it counts the channels that are fully fine, lists every stop once with its reason and the
//       range it holds for (the guild for role changes), and draws without pressing anything
#[test]
fn the_pane_counts_the_healthy_channels_and_lists_each_stop_once() {
    let mut harness = harness(Some(ready(
        vec![
            source(
                "111",
                "222",
                DiscordReplyState::Automatic,
                DiscordWriteState::Ready,
                DiscordWriteState::Ready,
                false,
            ),
            source(
                "333",
                "444",
                PAUSED,
                paused(DiscordReplyPause::OutcomeUnknown),
                paused(DiscordReplyPause::OutcomeUnknown),
                false,
            ),
            source(
                "333",
                "555",
                DiscordReplyState::Approval,
                DiscordWriteState::Ready,
                paused(DiscordReplyPause::OutcomeUnknown),
                false,
            ),
        ],
        Some("lead-1"),
    )));
    harness.run_steps(3);
    capture(&mut harness, "discord-pane");
    harness.get_by_label_contains("1 / 3 channels OK");
    harness.get_by_label("STOPPED");
    harness.get_by_label("Missing permission (403)");
    harness.get_by_label("Outcome unknown. Check Discord");
    assert_eq!(
        harness
            .query_all_by_label("Outcome unknown. Check members in Discord")
            .count(),
        1,
        "role changes are kept per guild and listed once"
    );
    harness.get_by_label("guild Server 333");
    assert_eq!(harness.query_all_by_label("#chan-444 + threads").count(), 2);
    harness.get_by_label_contains("Title of lead-1");
    assert!(harness.state().pressed.is_empty());
}

// Given: a stopped delete
// When: Resume is pressed, then Cancel, then Resume and the confirmation
// Then: nothing is pressed until the confirmation, the stop's channel and scope are what it names,
//       and the question says an unknown outcome is never repeated
#[test]
fn a_stop_is_lifted_by_one_press_and_one_confirmation() {
    let mut harness = harness(Some(ready(
        vec![source(
            "111",
            "222",
            DiscordReplyState::Approval,
            paused(DiscordReplyPause::OutcomeUnknown),
            DiscordWriteState::Ready,
            false,
        )],
        None,
    )));
    harness.run_steps(2);
    harness.get_by_label_contains("Off");
    button(&harness, "Resume").click();
    harness.run_steps(2);
    harness.get_by_label_contains("never repeated");
    assert!(harness.state().pressed.is_empty());
    harness.get_by_label("Cancel").click();
    harness.run_steps(2);
    assert!(harness.query_by_label_contains("never repeated").is_none());

    button(&harness, "Resume").click();
    harness.run_steps(2);
    button(&harness, "Resume").click();
    harness.run_steps(2);
    assert_eq!(
        harness.state().pressed,
        [Pressed::Resume {
            channel_id: "222".into(),
            scope: DiscordWriteScope::Deletes,
        }]
    );
}

// Given: a stop whose state the core could not read
// When: the pane is drawn
// Then: it says so, offers no Resume and counts the channel as not fine
#[test]
fn an_unreadable_stop_state_is_not_shown_as_fine_and_cannot_be_lifted() {
    let harness = {
        let mut harness = harness(Some(ready(
            vec![source(
                "111",
                "222",
                DiscordReplyState::Unknown,
                DiscordWriteState::Unknown,
                DiscordWriteState::Ready,
                false,
            )],
            None,
        )));
        harness.run_steps(2);
        harness
    };
    harness.get_by_label("Replies: the stop state could not be read");
    harness.get_by_label("Deletes: the stop state could not be read");
    harness.get_by_label_contains("0 / 1 channels OK");
    assert!(harness.query_by_label_contains("Resume").is_none());
}

// Given: a channel whose sync is incomplete
// When: Open intake is pressed
// Then: the intake thread is asked for, and the guidance is the one of the wire flag
#[test]
fn an_incomplete_sync_offers_the_intake_thread_and_nothing_else() {
    let mut harness = harness(Some(ready(
        vec![source(
            "111",
            "222",
            DiscordReplyState::Approval,
            DiscordWriteState::Ready,
            DiscordWriteState::Ready,
            true,
        )],
        None,
    )));
    harness.run_steps(2);
    harness.get_by_label("SYNC");
    harness.get_by_label_contains("send a message there");
    harness.get_by_label("Open intake").click();
    harness.run_steps(2);
    assert_eq!(
        harness.state().pressed,
        [Pressed::OpenIntake("intake-1".into())]
    );
}

// Given: a project whose status is not read, unreadable, not set up, closed or not observed
// When: the pane is drawn
// Then: each says what it is, none is shown as healthy, and a project with no binding has no list
#[test]
fn a_project_without_a_listable_binding_says_why() {
    let cases: [(Option<DiscordState>, &str); 5] = [
        (None, "Reading the Discord status…"),
        (
            Some(DiscordState::Unavailable),
            "The Discord status could not be read",
        ),
        (
            Some(DiscordState::Ready {
                revision: 1,
                status: DiscordBindingStatus::NotConfigured,
            }),
            "Not set up",
        ),
        (
            Some(DiscordState::Ready {
                revision: 1,
                status: DiscordBindingStatus::Closed {
                    reason: DiscordClosedReason::PhaseOneFormat,
                },
            }),
            "Closed: set this project up again",
        ),
        (
            Some(DiscordState::Ready {
                revision: 1,
                status: DiscordBindingStatus::Unobserved {
                    reason: DiscordObservationFailure::StateUnreadable,
                },
            }),
            "The Discord status is not available",
        ),
    ];
    for (state, title) in cases {
        let mut harness = harness(state);
        harness.run_steps(2);
        harness.get_by_label(title);
        assert!(harness.query_by_label_contains("channels OK").is_none());
    }
}

// Given: replies, deletes and role changes stopped for different reasons
// When: the listing is built
// Then: each stop names its own scope and reason, role changes appear once per guild, and the
//       connection rows show the problem of their own connection
#[test]
fn the_listing_keeps_the_three_stops_and_the_connection_apart() {
    let mut view = DiscordBindingView {
        binding: "main".into(),
        intake_thread: "intake-1".into(),
        lead_thread: None,
        waiting: Vec::new(),
        posts: Vec::new(),
        sources: vec![
            source(
                "1",
                "10",
                PAUSED,
                paused(DiscordReplyPause::Unauthorized),
                paused(DiscordReplyPause::Identity),
                false,
            ),
            source(
                "1",
                "11",
                DiscordReplyState::Automatic,
                DiscordWriteState::Ready,
                paused(DiscordReplyPause::Identity),
                false,
            ),
        ],
    };
    view.sources[1].connection = DiscordConnectionState::Unavailable {
        reason: DiscordProblem::TokenRejected,
        next_attempt_at_ms: None,
    };
    let listing = Listing::of(&view, Editing::Form);
    let scopes: Vec<_> = listing
        .stops
        .iter()
        .map(|stop| (stop.scope, stop.channel_id.as_str()))
        .collect();
    assert_eq!(
        scopes,
        [
            (DiscordWriteScope::Replies, "10"),
            (DiscordWriteScope::Deletes, "10"),
            (DiscordWriteScope::Roles, "10"),
        ]
    );
    assert_eq!((listing.ok, listing.total), (0, 2));
    assert_eq!(listing.rows[1].title, "Bot token rejected (401)");
    assert!(
        listing.stops.iter().all(|stop| stop
            .block
            .steps
            .iter()
            .any(|step| step.contains("Resume"))),
        "every stop says what lifts it"
    );
}

// Given: the feature and a project
// When: a stop is lifted
// Then: one ResumeProjectDiscordWrites leaves, for that channel and scope only, no second is
//       offered while it is on its way, and its end clears the wait and says how it ended
#[test]
fn lifting_a_stop_sends_one_command_and_waits_for_its_end() {
    let mut feature = WorkspaceFeature::default();
    feature.open_discord_pane("p");
    feature.resume_write("p", "222", DiscordWriteScope::Roles);
    let sent: Vec<_> = feature
        .take_outbox()
        .into_iter()
        .filter_map(|outgoing| match outgoing {
            Outgoing::Command(
                _,
                Command::Settings(SettingsCommand::ResumeProjectDiscordWrites(
                    ResumeProjectDiscordWrites {
                        project,
                        channel_id,
                        scope,
                        ..
                    },
                )),
            ) => Some((project.to_string(), channel_id, scope)),
            _ => None,
        })
        .collect();
    assert_eq!(sent, [("p".into(), "222".into(), DiscordWriteScope::Roles)]);
    assert!(feature.discord_pane.sending);
    feature
        .discord_pane
        .settled("p", false, "The stop was not lifted: no.".into());
    assert!(!feature.discord_pane.sending);
}

// Given: a channel that cannot connect because its intake thread was archived
// When: the pane is drawn
// Then: the row says why and what to do about it, not only that it is waiting
#[test]
fn a_channel_that_cannot_connect_says_why_and_what_to_do() {
    let mut view = source(
        "111",
        "222",
        DiscordReplyState::Approval,
        DiscordWriteState::Ready,
        DiscordWriteState::Ready,
        false,
    );
    view.connection = DiscordConnectionState::Unresolved {
        reason:
            workbench_protocol::namespaces::settings::DiscordUnresolvedReason::ThreadNotDedicated,
    };
    let mut harness = harness(Some(ready(vec![view], None)));
    harness.run_steps(2);
    harness.get_by_label_contains("Waiting for a usable intake thread");
    harness.get_by_label_contains("Create a new thread for this project");
    capture(&mut harness, "discord-pane-unresolved");
    harness.get_by_label_contains("0 / 1 channels OK");
}

// Given: a stopped channel whose name the core has not seen, beside one whose name it has
// When: the pane is drawn
// Then: the known channel is said by name and the unknown one as unknown; no ID of either appears
#[test]
fn a_channel_is_said_by_name_and_never_by_id() {
    let mut nameless = source(
        "777000111",
        "888000222",
        PAUSED,
        DiscordWriteState::Ready,
        DiscordWriteState::Ready,
        false,
    );
    nameless.guild_name = None;
    nameless.channel_name = None;
    let named = source(
        "666000111",
        "555000222",
        DiscordReplyState::Automatic,
        DiscordWriteState::Ready,
        DiscordWriteState::Ready,
        false,
    );
    let mut harness = harness(Some(ready(vec![named, nameless], None)));
    harness.run_steps(3);
    harness.get_by_label_contains("chan-555000222");
    harness.get_by_label_contains("Server 666000111");
    harness.get_by_label_contains("Unknown channel + threads");
    harness.get_by_label_contains("Unknown server");
    for id in ["777000111", "888000222"] {
        assert_eq!(
            harness.query_all_by_label_contains(id).count(),
            0,
            "{id} is shown"
        );
    }
}

fn post(
    id: &str,
    place: (&str, Option<&str>),
    author: &str,
    outcome: Option<workbench_protocol::namespaces::settings::DiscordPostOutcome>,
    reply: Option<workbench_protocol::namespaces::settings::DiscordPostReply>,
) -> workbench_protocol::namespaces::settings::DiscordPostView {
    workbench_protocol::namespaces::settings::DiscordPostView {
        post_id: id.into(),
        author_name: Some(author.into()),
        guild_name: Some("Acme".into()),
        channel_name: Some(place.0.into()),
        thread_name: place.1.map(str::to_owned),
        outcome,
        reply,
    }
}

fn with_activity(
    waiting: Vec<workbench_protocol::namespaces::settings::DiscordWaitingView>,
    posts: Vec<workbench_protocol::namespaces::settings::DiscordPostView>,
) -> DiscordState {
    let DiscordState::Ready { status, revision } = ready(
        vec![source(
            "111",
            "222",
            DiscordReplyState::Automatic,
            DiscordWriteState::Ready,
            DiscordWriteState::Ready,
            false,
        )],
        Some("lead-1"),
    ) else {
        unreachable!()
    };
    let DiscordBindingStatus::Binding(mut view) = status else {
        unreachable!()
    };
    view.waiting = waiting;
    view.posts = posts;
    DiscordState::Ready {
        revision,
        status: DiscordBindingStatus::Binding(view),
    }
}

// Given: two kinds of waiting (one conversation stopped, one that was archived) and posts in every
//        state, one of them only answered (never handed on)
// When: the pane is drawn, Open is pressed on the stopped one and Choose another on the archived
// Then: the counts, reasons, posts, outcomes and replies are shown by name only (no ID), the
//       answered-only post has no outcome, nothing is pressed by drawing, Open selects the
//       conversation and Choose another opens the settings
#[test]
fn the_pane_lists_what_waits_and_the_posts_by_name_and_opens_only_what_is_pressed() {
    use workbench_protocol::namespaces::settings::{
        DiscordPostOutcome as O, DiscordPostReply as R, DiscordWaitDirection, DiscordWaitReason,
        DiscordWaitingView,
    };
    let waiting = |direction, conversation: &str, count, reason| DiscordWaitingView {
        direction,
        conversation: conversation.into(),
        count,
        reason,
    };
    let state = with_activity(
        vec![
            waiting(
                DiscordWaitDirection::ToConversation,
                "Release planning",
                2,
                DiscordWaitReason::ConversationStopped,
            ),
            waiting(
                DiscordWaitDirection::ToIntake,
                "Discord intake",
                1,
                DiscordWaitReason::IntakeStopped,
            ),
        ],
        vec![
            post(
                "post-1",
                ("support", Some("Crash on startup")),
                "taro",
                Some(O::Done),
                Some(R::NeedsApproval),
            ),
            post("post-2", ("support", None), "dave", Some(O::Waiting), None),
            post(
                "post-3",
                ("feedback", None),
                "alice",
                Some(O::Declined),
                Some(R::Sent),
            ),
            post(
                "post-4",
                ("support", None),
                "bob",
                Some(O::InProgress),
                Some(R::Unknown),
            ),
            post("post-5", ("general", None), "carol", None, Some(R::Sent)),
        ],
    );
    let mut harness = harness(Some(state));
    harness.run_steps(3);
    capture(&mut harness, "discord-pane-activity");
    assert!(
        harness.state().pressed.is_empty(),
        "drawing presses nothing"
    );
    harness.get_by_label_contains("WAITING 3");
    harness.get_by_label_contains("POSTS 5");
    harness.get_by_label_contains("Conversation stopped");
    harness.get_by_label_contains("Intake stopped");
    harness.get_by_label_contains("support › Crash on startup");
    harness.get_by_label_contains("Needs approval");
    harness.get_by_label_contains("In progress");
    for id in ["post-1", "post-5"] {
        assert_eq!(
            harness.query_all_by_label_contains(id).count(),
            0,
            "{id} is shown"
        );
    }
    harness
        .get_all_by_label_contains("Open")
        .find(|node| node.accesskit_node().role() == egui::accesskit::Role::Button)
        .expect("an Open button")
        .click();
    harness.run_steps(3);
    assert_eq!(
        harness.state().pressed,
        [Pressed::OpenThread("lead-1".into())]
    );

    let archived = with_activity(
        vec![DiscordWaitingView {
            direction: DiscordWaitDirection::ToConversation,
            conversation: "Release planning".into(),
            count: 2,
            reason: DiscordWaitReason::ConversationArchived,
        }],
        Vec::new(),
    );
    harness.state_mut().state = Some(archived);
    harness.state_mut().pressed.clear();
    harness.run_steps(3);
    harness.get_by_label_contains("Conversation archived");
    harness.get_by_label_contains("Nothing here");
    assert!(
        harness.query_by_label("Open").is_none(),
        "no Open for an archived one"
    );
    button(&harness, "Choose another").click();
    harness.run_steps(3);
    assert_eq!(harness.state().pressed, [Pressed::OpenSettings]);
}

// Given: a binding with nothing waiting and no post
// When: the pane is drawn
// Then: it says there is nothing, shows no WAITING section, and presses nothing
#[test]
fn an_empty_pane_says_so() {
    let mut harness = harness(Some(with_activity(Vec::new(), Vec::new())));
    harness.run_steps(3);
    harness.get_by_label_contains("Nothing here");
    harness.get_by_label_contains("No posts handed off or being replied to.");
    assert!(harness.query_by_label_contains("WAITING").is_none());
    assert!(harness.state().pressed.is_empty());
}

// Given: two posts answered in channels of one name in two guilds, a thread post, and one whose
//        guild name the core has not seen
// When: the pane is drawn
// Then: each says guild › channel (› thread), so the two cannot be taken for each other, and the
//       unknown guild says so instead of showing an ID
#[test]
fn a_post_names_its_guild_so_channels_of_one_name_can_be_told_apart() {
    use workbench_protocol::namespaces::settings::DiscordPostReply as R;
    let mut acme = post("p-1", ("general", None), "taro", None, Some(R::Sent));
    acme.guild_name = Some("Acme".into());
    let mut other = post("p-2", ("general", None), "dave", None, Some(R::Sent));
    other.guild_name = Some("Other".into());
    let mut thread = post(
        "p-3",
        ("support", Some("Crash")),
        "bob",
        None,
        Some(R::Sent),
    );
    thread.guild_name = Some("Acme".into());
    let mut nameless = post("p-4", ("general", None), "eve", None, Some(R::Sent));
    nameless.guild_name = None;
    let mut harness = harness(Some(with_activity(
        Vec::new(),
        vec![acme, other, thread, nameless],
    )));
    harness.run_steps(3);
    harness.get_by_label("Acme › general");
    harness.get_by_label("Other › general");
    harness.get_by_label("Acme › support › Crash");
    harness.get_by_label("Unknown server › general");
}
