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
