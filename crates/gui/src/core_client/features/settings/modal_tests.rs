//! The settings modal drawn headless: Routing and Agent roles are seeded from the core's view of a
//! role profile, save one route or one role with a typed command that quotes the revision of that
//! view, keep what they do not edit, and wait for the view that follows a save (or the next
//! snapshot when the file moved under them).
use super::modal::{PROFILE_GONE, STALE_DRAFT, UNCONFIRMED};
use super::tests::{
    add_provider, provider, provider_save, revision, select_provider, settings_command, view,
};
use super::*;
use crate::core_client::features::execution::tests::{Screen, answer, asked, query_of, screen};
use crate::core_client::features::{FeatureError, FeatureRequest};
use crate::model::bindings::Bindings;
use crate::model::role_settings::{ChainEntry as DraftChain, ROLES, parts_mut};
use crate::model::view_fixture::{
    candidate, category as view_category, provider as view_provider, role as view_role,
    route as view_route, view as binding_view,
};
use egui::accesskit::Role;
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use workbench_protocol::namespaces::settings::{
    BindingSettingsView, CategoryBinding, CredentialRef, GeneratedRoute, GeneratedRouteCounts,
    GeneratedRoutePreview, ImageInputCheck, ImageInputStatus, ImageInputWarning, ModelKind,
    OpenaiCompatibleKind, ProviderInput, ProviderKind, RouteCandidateView, SaveRouting,
};

const DOCUMENT: &str = "version = 3\n";

/// The profile the core shows: one provider, the route `fast` that the Explorer names, and
/// every role (the others bound to nothing).
fn bindings_view(letter: char) -> BindingSettingsView {
    let local = view_provider(
        "local",
        ProviderKind::OpenaiCompatible,
        "m",
        &[("m", ModelKind::Chat)],
        false,
    );
    let mut fast = view_route("fast", vec![candidate("local", None, ModelKind::Chat)]);
    fast.explicit_users = vec!["explorer".into()];
    let roles = ROLES
        .iter()
        .map(|role| {
            let chain: &[&str] = if role.address == "explorer" {
                &["fast"]
            } else {
                &[]
            };
            view_role(role.address, chain)
        })
        .collect();
    let mut view = binding_view(vec![local], vec![fast], roles);
    view.revision = revision(letter);
    view
}

fn slow_route() -> workbench_protocol::namespaces::settings::RouteView {
    view_route("slow", vec![candidate("local", None, ModelKind::Chat)])
}

fn snapshot_reply(saved: char, document: &str, problem: Option<SettingsProblem>) -> FeatureReply {
    let mut api = provider("api");
    api.kind = ProviderKind::GithubCopilot;
    FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(Box::new(
        SettingsSnapshot {
            include_notices: Vec::new(),
            resident_sessions: None,
            revision: revision(saved),
            applied_revision: Some(revision(saved)),
            apply_failure: None,
            document: document.into(),
            providers: vec![provider("local"), api],
            problem,
            provider_templates: super::tests::provider_templates(),
        },
    )))))
}

fn loaded_with(document: &str, problem: Option<SettingsProblem>) -> Harness<'static, Screen> {
    let mut screen = screen(Box::new(SettingsFeature::file_read()), None);
    let first = asked(&mut screen);
    assert_eq!(first.len(), 1);
    answer(
        &mut screen,
        first[0].tag,
        snapshot_reply('a', document, problem),
    );
    screen
}

fn answer_snapshot(screen: &mut Harness<'static, Screen>, saved: char, document: &str) {
    let sent = asked(screen);
    let query = sent
        .iter()
        .find(|action| {
            matches!(
                query_of(action),
                Query::Settings(SettingsQuery::GetSettingsSnapshot {})
            )
        })
        .expect("the snapshot is asked for again");
    answer(screen, query.tag, snapshot_reply(saved, document, None));
    screen.run();
}

/// The profile of the view query among `sent`, with its tag.
fn view_query(
    sent: &[crate::core_client::features::FeatureAction],
) -> Option<(u64, Option<String>)> {
    sent.iter().find_map(|action| match query_of(action) {
        Query::Settings(SettingsQuery::GetBindingSettings { profile }) => {
            Some((action.tag, profile.clone()))
        }
        _ => None,
    })
}

/// Answers the view the screen asks for with `view`.
fn answer_view(screen: &mut Harness<'static, Screen>, view: BindingSettingsView) {
    let sent = asked(screen);
    let (tag, _) = view_query(&sent).expect("the view is asked for");
    answer_view_at(screen, tag, view);
}

fn answer_view_at(screen: &mut Harness<'static, Screen>, tag: u64, view: BindingSettingsView) {
    answer(
        screen,
        tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::BindingSettings(
            Box::new(view),
        )))),
    );
    screen.run();
}

/// Opens Routing or Agent roles and answers the view it asks for.
fn open_modal(screen: &mut Harness<'static, Screen>, tab: &str) {
    open_with(screen, tab, bindings_view('a'));
}

fn open_with(screen: &mut Harness<'static, Screen>, tab: &str, view: BindingSettingsView) {
    super::tests::open_modal(screen, tab);
    if tab != "Providers" {
        answer_view(screen, view);
    }
}

fn type_into(screen: &mut Harness<'static, Screen>, label: &str, text: &str) {
    screen
        .get_by_role_and_label(Role::TextInput, label)
        .scroll_to_me();
    screen.run();
    screen.get_by_role_and_label(Role::TextInput, label).focus();
    screen.run();
    screen
        .get_by_role_and_label(Role::TextInput, label)
        .type_text(text);
    screen.run();
}

/// Presses the control named `label`, scrolled into view first: the section's body scrolls.
fn click(screen: &mut Harness<'static, Screen>, label: &str) {
    screen.get_by_label(label).scroll_to_me();
    screen.run();
    screen.get_by_label(label).click();
    screen.run();
}

/// The one command a click sent.
fn typed_save(screen: &mut Harness<'static, Screen>) -> SettingsCommand {
    let sent = asked(screen);
    assert_eq!(sent.len(), 1, "one click, one command");
    settings_command(&sent[0]).clone()
}

/// The one routing save a click sent.
fn typed_routing(screen: &mut Harness<'static, Screen>) -> SaveRouting {
    let SettingsCommand::SaveRouting(save) = typed_save(screen) else {
        panic!("a routing save was expected");
    };
    save
}

/// The names a routing save carries, in order, with the saved name each replaces.
fn edited(save: &SaveRouting) -> Vec<(Option<&str>, &str)> {
    save.edits
        .iter()
        .map(|edit| (edit.original_name.as_deref(), edit.name.as_str()))
        .collect()
}

fn end(screen: &mut Harness<'static, Screen>, command: &SettingsCommand, state: OperationState) {
    end_with(screen, command, state, None);
}

fn end_with(
    screen: &mut Harness<'static, Screen>,
    command: &SettingsCommand,
    state: OperationState,
    message: Option<&str>,
) {
    end_at(screen, command, state, message, 'e');
}

fn end_at(
    screen: &mut Harness<'static, Screen>,
    command: &SettingsCommand,
    state: OperationState,
    message: Option<&str>,
    wrote: char,
) {
    let mut ended = view(command.operation_id(), command.kind(), state);
    if matches!(state, OperationState::Ready) {
        ended.revision = Some(revision(wrote));
    }
    ended.message = message.map(Into::into);
    screen.state_mut().feature.event(&UiEvent::Settings(
        SettingsEvent::SettingsOperationCompleted { operation: ended },
    ));
    screen.run();
}

/// Adds a route through the pinned Add button and names it: the name field of a new route
/// is open and selected, so what is typed replaces the placeholder.
fn add_route(screen: &mut Harness<'static, Screen>, name: &str) {
    click(screen, "Add route");
    type_into(screen, "Logical model name", name);
    click(screen, "Accept name");
}

/// Opens the card of the route `name`.
fn open_route(screen: &mut Harness<'static, Screen>, name: &str) {
    screen.get_by_label(&format!("Route {name}")).click();
    screen.run();
}

/// Picks the role named `label` in the table (its row is a button).
fn pick_role(screen: &mut Harness<'static, Screen>, label: &str) {
    screen
        .get_by_role_and_label(Role::Button, label)
        .scroll_to_me();
    screen.run();
    screen.get_by_role_and_label(Role::Button, label).click();
    screen.run();
}

/// Turns the Advanced Temperature override of the selected role on: a small edit that makes
/// the role unsaved.
fn edit_selected_role(screen: &mut Harness<'static, Screen>) {
    // The stage choices under each route push the Advanced header below the fold of a small
    // window, so it is scrolled to before it is pressed.
    screen
        .query_all_by_label_contains("ADVANCED")
        .next()
        .expect("the Advanced header")
        .scroll_to_me();
    screen.run_steps(6);
    screen
        .query_all_by_label_contains("ADVANCED")
        .next()
        .expect("the Advanced header")
        .click();
    screen.run();
    screen.get_by_label("Temperature").scroll_to_me();
    screen.run_steps(6);
    click(screen, "Temperature");
}

// Given: two providers, one of a type this screen cannot edit
// When: the Providers tab is opened, and Delete is pressed, kept, then pressed and confirmed
// Then: each row names its type, the other type cannot be edited here, and nothing is sent
//       until the confirmation, which deletes that profile at the snapshot revision
#[test]
fn a_provider_row_names_its_type_and_is_deleted_only_after_its_confirmation() {
    let mut screen = loaded_with(DOCUMENT, None);
    super::tests::open_modal(&mut screen, "Providers");
    screen.get_by_label("Sign-in and models");
    screen.get_by_label("OpenAI-compatible");
    select_provider(&mut screen, "api");
    screen.get_by_label("GitHub Copilot");
    screen.get_by_label("Open Config file");
    assert!(
        screen.query_by_label("Save").is_none(),
        "a type the form cannot write has nothing to save"
    );
    select_provider(&mut screen, "local");

    let delete_local = |screen: &mut Harness<'static, Screen>| {
        screen.get_by_label("Delete provider").click();
        screen.run();
    };
    delete_local(&mut screen);
    assert!(asked(&mut screen).is_empty());
    screen.get_by_label("Delete local?");
    click(&mut screen, "Cancel");
    assert!(asked(&mut screen).is_empty());
    assert!(screen.query_by_label("Delete").is_none());

    delete_local(&mut screen);
    click(&mut screen, "Delete");
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let SettingsCommand::DeleteProvider(delete) = settings_command(&sent[0]) else {
        panic!("a provider delete was expected");
    };
    assert_eq!(delete.expected_revision, revision('a'));
    assert_eq!(delete.name, "local");
}

// Given: a provider delete sent at the revision this screen holds
// When: the core refuses it as stale
// Then: the modal says so and asks the core to re-read the file, once
#[test]
fn a_stale_provider_delete_asks_the_core_to_re_read_the_file() {
    let mut screen = loaded_with(DOCUMENT, None);
    super::tests::open_modal(&mut screen, "Providers");
    screen.get_by_label("Delete provider").click();
    screen.run();
    click(&mut screen, "Delete");
    let sent = asked(&mut screen);
    let SettingsCommand::DeleteProvider(delete) = settings_command(&sent[0]).clone() else {
        panic!("a provider delete was expected");
    };
    screen.state_mut().feature.event(&UiEvent::Settings(
        SettingsEvent::SettingsOperationCompleted {
            operation: view(
                &delete.operation_id,
                SettingsOperationKind::DeleteProvider,
                OperationState::Failed {
                    code: ErrorCode::StaleRevision,
                },
            ),
        },
    ));
    screen.run();
    screen.get_by_label(STALE_REREAD);
    let refreshes = asked(&mut screen)
        .iter()
        .filter(|action| {
            matches!(
                &action.request,
                FeatureRequest::Command(Command::Settings(SettingsCommand::RefreshSettings(_)))
            )
        })
        .count();
    assert_eq!(refreshes, 1);
}

// Given: a screen whose first settings snapshot has not arrived
// When: the Routing tab of the modal is opened
// Then: it says the settings are loading, not that the tab could not be loaded
#[test]
fn a_tab_opened_before_the_first_snapshot_says_it_is_loading() {
    let mut screen = screen(Box::new(SettingsFeature::file_read()), None);
    let _ = asked(&mut screen);
    settings(&mut screen).open_modal(SettingsTab::Routing);
    screen.run();
    screen.get_by_label("Loading settings…");
}

// Given: the Providers tab
// When: a Kimi subscription is added and saved as prefilled
// Then: one new OpenAI-compatible provider of the Kimi kind is sent, named after its type,
//       with its endpoint and models filled in and the typed key sent with it, for the core to
//       store under an account it names
#[test]
fn a_kimi_subscription_is_added_with_its_defaults() {
    let mut screen = loaded_with(DOCUMENT, None);
    super::tests::open_modal(&mut screen, "Providers");
    add_provider(&mut screen, "Kimi");
    super::tests::type_api_key(&mut screen, "test-kimi-key");
    click(&mut screen, "Save");
    let sent = asked(&mut screen);
    assert_eq!(sent.len(), 1);
    let save = provider_save(&sent[0]);
    assert_eq!(save.expected_revision, revision('a'));
    assert!(
        save.api_key.is_some(),
        "the typed key goes with the provider"
    );
    assert_eq!(save.original_name, None);
    let ProviderInput::OpenaiCompatible {
        name,
        kind,
        base_url,
        credential,
        models,
        default_model,
        ..
    } = save.provider
    else {
        panic!("an OpenAI-compatible input was expected");
    };
    assert_eq!(kind, OpenaiCompatibleKind::KimiSubscription);
    assert_eq!(name, "kimi");
    assert!(!base_url.is_empty());
    assert!(!models.is_empty());
    assert!(models.iter().any(|model| model.id == default_model));
    assert_eq!(
        credential,
        CredentialRef::Keyring {
            service: "evorch".into(),
            account: String::new(),
        }
    );
}

// Given: the Routing tab of a profile the core shows
// When: a route is added and the routing saved, and the save ends
// Then: a typed save of that one route is sent at the view's revision, naming the profile; the
//       end names the route; nothing can be saved until the view that holds the write is in, and
//       that view leaves nothing unsaved
#[test]
fn a_routing_save_quotes_its_revision_and_waits_for_the_view_that_holds_it() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    screen.get_by_label(
        "Logical model name to real provider and model. Candidates are tried from the top",
    );
    add_route(&mut screen, "slow");
    click(&mut screen, "Save routing");
    let save = typed_routing(&mut screen);
    assert_eq!(save.expected_revision, revision('a'));
    assert_eq!(save.profile, "default");
    assert_eq!(edited(&save), [(None, "slow")]);
    assert_eq!(save.edits[0].candidates.len(), 1);
    assert_eq!(save.edits[0].candidates[0].provider_profile, "local");

    end(
        &mut screen,
        &SettingsCommand::SaveRouting(save),
        OperationState::Ready,
    );
    assert!(
        screen
            .query_by_label_contains("Route 'slow' saved")
            .is_none()
    );
    // The write is in the file, but its view is not here yet: no command can quote the old
    // revision, and the screen does not look edited again.
    assert!(disabled(&screen, "Save routing"));
    assert!(disabled(&screen, "Profile menu"));
    let mut written = bindings_view('e');
    written.routes.push(slow_route());
    answer_view(&mut screen, written);
    screen.get_by_label("Route 'slow' saved. Applied to the running core.");
    assert!(screen.query_by_label(STALE_DRAFT).is_none());
    assert!(screen.query_by_label_contains("Unsaved").is_none());
    assert!(!disabled(&screen, "Profile menu"));
}

// Given: a routing draft with an added route
// When: its save is refused as stale while the core still holds the refused revision, and
//       the file the core then re-reads changed only a provider
// Then: the modal asks the core to re-read the file, keeps the draft unsaved until the newer
//       snapshot arrives, then rebases it so its save quotes the new revision
#[test]
fn a_stale_routing_save_is_rebased_onto_a_view_whose_routes_did_not_change() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    add_route(&mut screen, "slow");
    click(&mut screen, "Save routing");
    let save = typed_save(&mut screen);
    end(
        &mut screen,
        &save,
        OperationState::Failed {
            code: ErrorCode::StaleRevision,
        },
    );
    screen.get_by_label(STALE_DRAFT);
    let sent = asked(&mut screen);
    let refresh = sent
        .iter()
        .find_map(|action| match &action.request {
            FeatureRequest::Command(Command::Settings(SettingsCommand::RefreshSettings(
                refresh,
            ))) => Some(refresh.operation_id.clone()),
            _ => None,
        })
        .expect("the core is asked to re-read the file");
    let cached = sent
        .iter()
        .find(|action| {
            matches!(
                &action.request,
                FeatureRequest::Query(Query::Settings(SettingsQuery::GetSettingsSnapshot {}))
            )
        })
        .expect("the snapshot is asked for again");
    answer(&mut screen, cached.tag, snapshot_reply('a', DOCUMENT, None));
    screen.run();
    screen.get_by_label(STALE_DRAFT);
    click(&mut screen, "Save routing");
    assert!(asked(&mut screen).is_empty());

    screen.state_mut().feature.event(&UiEvent::Settings(
        SettingsEvent::SettingsOperationCompleted {
            operation: view(
                &refresh,
                SettingsOperationKind::Refresh,
                OperationState::Ready,
            ),
        },
    ));
    screen.run();
    screen.get_by_label(STALE_REREAD);
    answer_snapshot(&mut screen, 'c', DOCUMENT);
    let mut elsewhere = bindings_view('c');
    elsewhere.providers.push(view_provider(
        "other",
        ProviderKind::OpenaiCompatible,
        "m",
        &[("m", ModelKind::Chat)],
        false,
    ));
    answer_view(&mut screen, elsewhere);
    assert!(screen.query_by_label(STALE_DRAFT).is_none());

    click(&mut screen, "Save routing");
    let again = typed_routing(&mut screen);
    assert_eq!(again.expected_revision, revision('c'));
    assert_eq!(edited(&again), [(None, "slow")]);
}

// Given: a draft of the route `fast` (a candidate added), and a draft of a new route
// When: the file changes elsewhere, in `fast` itself
// Then: `fast` is flagged as changed elsewhere and Save sends nothing at all, not even the new
//       route; Discard takes the saved routes for both, and a route added afterwards saves at
//       the new revision
#[test]
fn a_route_changed_elsewhere_under_unsaved_edits_is_not_saved_over() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    add_route(&mut screen, "slow");
    open_route(&mut screen, "fast");
    click(&mut screen, "Add candidate");
    snapshot_changed(&mut screen, 'c');
    answer_snapshot(&mut screen, 'c', DOCUMENT);
    answer_view(&mut screen, fast_with_a_model('c'));
    screen.get_by_label("Changed elsewhere");
    click(&mut screen, "Save routing");
    assert!(asked(&mut screen).is_empty());

    click(&mut screen, "Discard");
    assert!(screen.query_by_label("Changed elsewhere").is_none());
    assert!(screen.query_by_label("Route slow").is_none());
    assert!(screen.query_by_label_contains("unsaved").is_none());
    add_route(&mut screen, "slow");
    click(&mut screen, "Save routing");
    let save = typed_routing(&mut screen);
    assert_eq!(save.expected_revision, revision('c'));
    assert_eq!(edited(&save), [(None, "slow")]);
}

/// The view in which \`fast\` was changed elsewhere: its candidate names a model.
fn fast_with_a_model(letter: char) -> BindingSettingsView {
    let mut view = bindings_view(letter);
    view.routes[0].candidates[0].model = Some("m".into());
    view
}

// Given: a new route whose name was typed but not accepted
// When: Save routing is pressed
// Then: the typed name is what is saved, not the placeholder
#[test]
fn save_takes_the_name_still_being_typed() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    click(&mut screen, "Add route");
    type_into(&mut screen, "Logical model name", "typed-name");
    click(&mut screen, "Save routing");
    let save = typed_routing(&mut screen);
    assert_eq!(edited(&save), [(None, "typed-name")]);
}

/// The profile of `bindings_view` with the routes `slow` and `spare` besides `fast`.
fn routes_view(letter: char) -> BindingSettingsView {
    let mut view = bindings_view(letter);
    view.routes.push(slow_route());
    view.routes.push(view_route(
        "spare",
        vec![candidate("local", None, ModelKind::Chat)],
    ));
    view
}

/// The count the footer shows of the routes with unsaved edits.
fn unsaved_label(count: usize) -> String {
    let routes = if count == 1 { "route" } else { "routes" };
    format!("● {count} {routes} unsaved")
}

fn routing_model<'a>(
    screen: &'a mut Harness<'static, Screen>,
) -> &'a crate::model::routing_settings::RoutingSettingsModel {
    &settings(screen)
        .modal
        .as_ref()
        .and_then(|modal| modal.routing.as_ref())
        .expect("the routing draft")
        .model
}

// Given: edits of the saved routes `fast` and `slow`, the card of a clean route open, and the
//        filter hiding both edited routes
// When: the footer is read and Save is pressed
// Then: the footer counts two routes, and one command carries both edits, whichever card is open
//       and whatever the filter shows
#[test]
fn save_sends_every_unsaved_route_whatever_is_open_or_shown() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Routing", routes_view('a'));
    open_route(&mut screen, "fast");
    click(&mut screen, "Add candidate");
    open_route(&mut screen, "slow");
    click(&mut screen, "Add candidate");
    open_route(&mut screen, "spare");
    type_into(&mut screen, "Filter routes", "spare");
    assert!(screen.query_by_label("Route fast").is_none());
    assert!(screen.query_by_label("Route slow").is_none());
    screen.get_by_label(&unsaved_label(2));
    assert!(!disabled(&screen, "Save routing"));
    assert!(!disabled(&screen, "Discard"));

    let save = typed_routing_after_click(&mut screen, "Save routing");
    assert_eq!(save.expected_revision, revision('a'));
    assert_eq!(
        edited(&save),
        [(Some("fast"), "fast"), (Some("slow"), "slow")]
    );
    assert!(save.edits.iter().all(|edit| edit.candidates.len() == 2));
}

// Given: the saved route `fast` with a new name typed but not accepted, and with a candidate added
// When: another route's card is opened and Save is pressed
// Then: the route counts once, and the name still in the field is the one saved, for the route
//       the field belongs to rather than the one that is open
#[test]
fn the_name_in_the_open_field_is_saved_for_its_own_route_and_counted_once() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Routing", routes_view('a'));
    open_route(&mut screen, "fast");
    click(&mut screen, "Add candidate");
    click(&mut screen, "Rename route fast");
    type_into(&mut screen, "Logical model name", "quick");
    screen.get_by_label(&unsaved_label(1));
    open_route(&mut screen, "slow");
    screen.get_by_label(&unsaved_label(1));

    let save = typed_routing_after_click(&mut screen, "Save routing");
    assert_eq!(edited(&save), [(Some("fast"), "quick")]);
    assert_eq!(save.edits[0].candidates.len(), 2);
}

// Given: a valid edit of one route, and a new route whose name clashes with a saved route
// When: Save is pressed
// Then: the reason names the route, nothing is sent, and both edits stay as drafts
#[test]
fn one_route_that_cannot_be_saved_stops_the_save_and_keeps_every_draft() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Routing", routes_view('a'));
    open_route(&mut screen, "slow");
    click(&mut screen, "Add candidate");
    click(&mut screen, "Add route");
    type_into(&mut screen, "Logical model name", "fast");
    click(&mut screen, "Save routing");
    assert!(asked(&mut screen).is_empty());
    screen.get_by_label_contains("unique logical model name");
    screen.get_by_label_contains("route 'new-route'");
    screen.get_by_label(&unsaved_label(2));
    assert_eq!(routing_model(&mut screen).routes["slow"].len(), 2);
}

// Given: edits of `fast` and `slow`, and `fast` changed elsewhere while its card is hidden by
//        the filter
// When: a clean route is opened and Save is pressed, then Discard
// Then: nothing is sent at all, not even for the route that was not touched elsewhere; Discard
//       takes the saved routes for both, with the file's version of `fast`
#[test]
fn a_conflict_in_a_hidden_route_stops_the_whole_save_until_everything_is_discarded() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Routing", routes_view('a'));
    open_route(&mut screen, "fast");
    click(&mut screen, "Add candidate");
    open_route(&mut screen, "slow");
    click(&mut screen, "Add candidate");
    snapshot_changed(&mut screen, 'c');
    answer_snapshot(&mut screen, 'c', DOCUMENT);
    let mut elsewhere = routes_view('c');
    elsewhere.routes[0].candidates[0].model = Some("m".into());
    answer_view(&mut screen, elsewhere);
    type_into(&mut screen, "Filter routes", "spare");
    open_route(&mut screen, "spare");
    assert!(screen.query_by_label("Route fast").is_none());
    screen.get_by_label(&unsaved_label(2));
    assert!(disabled(&screen, "Save routing"));
    click(&mut screen, "Save routing");
    assert!(asked(&mut screen).is_empty());

    click(&mut screen, "Discard");
    assert!(asked(&mut screen).is_empty());
    assert!(screen.query_by_label_contains("unsaved").is_none());
    let model = routing_model(&mut screen);
    assert!(model.dirty_routes().is_empty() && model.conflicted.is_empty());
    assert_eq!(model.routes["fast"].len(), 1);
    assert_eq!(model.routes["fast"][0].model.as_deref(), Some("m"));
    assert_eq!(model.routes["slow"].len(), 1);
}

// Given: edits of `fast` and a new route, and another route changed elsewhere
// When: the file's routes arrive
// Then: no draft is flagged, the untouched route follows the file, and Save sends both edits at the
//       new revision
#[test]
fn a_change_to_an_unrelated_route_rebases_every_draft() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Routing", routes_view('a'));
    open_route(&mut screen, "fast");
    click(&mut screen, "Add candidate");
    add_route(&mut screen, "extra");
    snapshot_changed(&mut screen, 'c');
    answer_snapshot(&mut screen, 'c', DOCUMENT);
    let mut elsewhere = routes_view('c');
    elsewhere.routes[1].candidates[0].model = Some("m".into());
    answer_view(&mut screen, elsewhere);
    assert!(screen.query_by_label("Changed elsewhere").is_none());
    screen.get_by_label(&unsaved_label(2));
    assert_eq!(
        routing_model(&mut screen).routes["slow"][0]
            .model
            .as_deref(),
        Some("m")
    );

    let save = typed_routing_after_click(&mut screen, "Save routing");
    assert_eq!(save.expected_revision, revision('c'));
    assert_eq!(edited(&save), [(Some("fast"), "fast"), (None, "extra")]);
}

// Given: the saved route `fast` with a new name typed but not accepted, and nothing else edited
// When: the file changes `fast`, or removes it, elsewhere
// Then: the route is flagged as changed elsewhere (it is not taken as clean), and Save sends
//       nothing
#[test]
fn a_route_with_only_a_typed_name_is_flagged_when_the_file_changes_it() {
    let changed = |letter| {
        let mut view = routes_view(letter);
        view.routes[0].candidates[0].model = Some("m".into());
        view
    };
    let removed = |letter| {
        let mut view = routes_view(letter);
        view.routes.remove(0);
        view
    };
    for elsewhere in [changed('c'), removed('c')] {
        let mut screen = loaded_with(DOCUMENT, None);
        open_with(&mut screen, "Routing", routes_view('a'));
        open_route(&mut screen, "fast");
        click(&mut screen, "Rename route fast");
        type_into(&mut screen, "Logical model name", "quick");
        snapshot_changed(&mut screen, 'c');
        answer_snapshot(&mut screen, 'c', DOCUMENT);
        answer_view(&mut screen, elsewhere);
        screen.get_by_label("Changed elsewhere");
        screen.get_by_label(&unsaved_label(1));
        assert!(disabled(&screen, "Save routing"));
        click(&mut screen, "Save routing");
        assert!(asked(&mut screen).is_empty());
    }
}

// Given: an unsaved new route named `quick` (its temporary key is `new-route`), another unsaved
//        edit, and another client that saves a route under `new-route` with the same candidates
// When: the file's routes arrive, Save is pressed, and the same file arrives again
// Then: the new route is flagged as changed elsewhere (not taken as an edit of the other client's
//       route) and stays flagged after the second view; nothing is ever sent and both drafts are
//       kept until Discard, which shows the other client's route and drops `quick`
#[test]
fn a_new_route_whose_temporary_key_another_client_saved_is_never_sent_as_a_rename() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Routing", routes_view('a'));
    add_route(&mut screen, "quick");
    let theirs = |letter| {
        let mut view = routes_view(letter);
        view.routes.push(view_route(
            "new-route",
            vec![candidate("local", None, ModelKind::Chat)],
        ));
        view
    };
    snapshot_changed(&mut screen, 'c');
    answer_snapshot(&mut screen, 'c', DOCUMENT);
    answer_view(&mut screen, theirs('c'));
    open_route(&mut screen, "fast");
    click(&mut screen, "Add candidate");
    screen.get_by_label("Changed elsewhere");
    screen.get_by_label(&unsaved_label(2));
    assert!(disabled(&screen, "Save routing"));
    click(&mut screen, "Save routing");
    assert!(asked(&mut screen).is_empty());

    snapshot_changed(&mut screen, 'd');
    answer_snapshot(&mut screen, 'd', DOCUMENT);
    answer_view(&mut screen, theirs('d'));
    screen.get_by_label("Changed elsewhere");
    screen.get_by_label(&unsaved_label(2));
    assert!(routing_model(&mut screen).route_is_new("new-route"));
    assert!(disabled(&screen, "Save routing"));
    click(&mut screen, "Save routing");
    assert!(asked(&mut screen).is_empty());

    click(&mut screen, "Discard");
    assert!(asked(&mut screen).is_empty());
    assert!(screen.query_by_label_contains("unsaved").is_none());
    assert!(screen.query_by_label("Changed elsewhere").is_none());
    screen.get_by_label("Route new-route");
    assert!(screen.query_by_label("Route quick").is_none());
    assert!(!routing_model(&mut screen).route_is_new("new-route"));
}

// Given: a new route that was only added (its name is still the temporary one), and another client
//        that saves a route under that name with the same candidates
// When: the file's routes arrive twice in a row, and the route is then renamed and Save is pressed
// Then: after each view the route is flagged as changed elsewhere and counted as the one unsaved
//       route (Save off, Discard on), and nothing is ever sent
#[test]
fn an_unnamed_new_route_stays_unsaved_and_in_conflict_across_views() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Routing", routes_view('a'));
    click(&mut screen, "Add route");
    let theirs = |letter| {
        let mut view = routes_view(letter);
        view.routes.push(view_route(
            "new-route",
            vec![candidate("local", None, ModelKind::Chat)],
        ));
        view
    };
    for letter in ['c', 'd'] {
        snapshot_changed(&mut screen, letter);
        answer_snapshot(&mut screen, letter, DOCUMENT);
        answer_view(&mut screen, theirs(letter));
        screen.get_by_label("Changed elsewhere");
        screen.get_by_label(&unsaved_label(1));
        assert!(disabled(&screen, "Save routing"), "view {letter}");
        assert!(!disabled(&screen, "Discard"), "view {letter}");
        assert!(routing_model(&mut screen).route_is_dirty("new-route"));
        assert!(routing_model(&mut screen).route_is_new("new-route"));
    }
    type_into(&mut screen, "Logical model name", "quick");
    click(&mut screen, "Accept name");
    screen.get_by_label("Changed elsewhere");
    screen.get_by_label(&unsaved_label(1));
    assert!(disabled(&screen, "Save routing"));
    click(&mut screen, "Save routing");
    assert!(asked(&mut screen).is_empty());
}

/// Opens the card of `name` unless it is open already (opening an open card closes it).
fn ensure_open(screen: &mut Harness<'static, Screen>, name: &str) {
    if screen.query_by_label("Add candidate").is_none() {
        open_route(screen, name);
    }
}

/// `routes_view` with another client's route `new-route` (the candidate a new route starts with).
fn with_their_new_route(letter: char) -> BindingSettingsView {
    let mut view = routes_view(letter);
    view.routes.push(view_route(
        "new-route",
        vec![candidate("local", None, ModelKind::Chat)],
    ));
    view
}

// Given: a new route that another client saved under its temporary name, with the same candidates
// When: Discard is pressed, and the route that is now the saved one is renamed and saved
// Then: the rename is sent as a change of that saved route (`new-route` is a saved name again)
#[test]
fn after_a_discard_the_other_clients_route_is_a_saved_route_that_can_be_renamed() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Routing", routes_view('a'));
    click(&mut screen, "Add route");
    snapshot_changed(&mut screen, 'c');
    answer_snapshot(&mut screen, 'c', DOCUMENT);
    answer_view(&mut screen, with_their_new_route('c'));
    screen.get_by_label("Changed elsewhere");

    click(&mut screen, "Discard");
    assert!(screen.query_by_label_contains("unsaved").is_none());
    assert!(!routing_model(&mut screen).route_is_new("new-route"));
    ensure_open(&mut screen, "new-route");
    click(&mut screen, "Rename route new-route");
    type_into(&mut screen, "Logical model name", "renamed");
    click(&mut screen, "Accept name");
    let save = typed_routing_after_click(&mut screen, "Save routing");
    assert_eq!(save.expected_revision, revision('c'));
    assert_eq!(edited(&save), [(Some("new-route"), "renamed")]);
}

// Given: a new route that another client saved under its temporary name, with the same candidates
// When: the new route's Delete is pressed
// Then: only the draft is dropped (no delete is sent), and the other client's route is shown as
//       saved
#[test]
fn deleting_a_new_route_whose_name_another_client_saved_sends_nothing() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Routing", routes_view('a'));
    click(&mut screen, "Add route");
    snapshot_changed(&mut screen, 'c');
    answer_snapshot(&mut screen, 'c', DOCUMENT);
    answer_view(&mut screen, with_their_new_route('c'));
    screen.get_by_label("Changed elsewhere");

    click(&mut screen, "Delete route new-route");
    assert!(asked(&mut screen).is_empty());
    assert!(screen.query_by_label_contains("unsaved").is_none());
    assert!(screen.query_by_label("Changed elsewhere").is_none());
    screen.get_by_label("Route new-route");
    assert!(!routing_model(&mut screen).route_is_new("new-route"));
}

// Given: a new route saved as it is (temporary name) and one saved after being named
// When: the file with the write arrives, and the route is edited and saved again
// Then: it is a saved route: nothing is unsaved after the confirmation, and the next save sends
//       it as a change of the name it was saved under
#[test]
fn a_confirmed_save_makes_a_new_route_a_saved_one() {
    for (typed, saved_as) in [(None, "new-route"), (Some("quick"), "quick")] {
        let mut screen = loaded_with(DOCUMENT, None);
        open_with(&mut screen, "Routing", routes_view('a'));
        match typed {
            Some(name) => add_route(&mut screen, name),
            None => click(&mut screen, "Add route"),
        }
        let save = typed_routing_after_click(&mut screen, "Save routing");
        assert_eq!(edited(&save), [(None, saved_as)]);
        end(
            &mut screen,
            &SettingsCommand::SaveRouting(save),
            OperationState::Ready,
        );
        let mut written = routes_view('e');
        written.routes.push(view_route(
            saved_as,
            vec![candidate("local", None, ModelKind::Chat)],
        ));
        answer_view(&mut screen, written);
        assert!(screen.query_by_label_contains("unsaved").is_none());
        assert!(!routing_model(&mut screen).route_is_new(saved_as));

        ensure_open(&mut screen, saved_as);
        click(&mut screen, "Add candidate");
        screen.get_by_label(&unsaved_label(1));
        let again = typed_routing_after_click(&mut screen, "Save routing");
        assert_eq!(again.expected_revision, revision('e'));
        assert_eq!(edited(&again), [(Some(saved_as), saved_as)]);
    }
}

// Given: a route created for a role from Agent Roles
// When: its save is confirmed, and Routing is opened and the route edited and saved
// Then: it is a saved route, sent as a change of the name it was saved under
#[test]
fn a_route_created_from_a_role_is_a_saved_route_after_its_save_is_confirmed() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Agent roles");
    click(&mut screen, "Create route");
    let save = typed_routing_after_click(&mut screen, "Save routing");
    assert_eq!(edited(&save), [(None, "orchestrator")]);
    end(
        &mut screen,
        &SettingsCommand::SaveRouting(save),
        OperationState::Ready,
    );
    let mut written = bindings_view('e');
    written.routes.push(view_route(
        "orchestrator",
        vec![candidate("local", None, ModelKind::Chat)],
    ));
    answer_view(&mut screen, written);
    screen.get_by_label("Which route each agent role uses, and how it is tuned");
    settings(&mut screen)
        .modal
        .as_mut()
        .expect("the modal")
        .select(SettingsTab::Routing);
    screen.run();
    assert!(!routing_model(&mut screen).route_is_new("orchestrator"));
    assert!(screen.query_by_label_contains("unsaved").is_none());

    ensure_open(&mut screen, "orchestrator");
    click(&mut screen, "Add candidate");
    let again = typed_routing_after_click(&mut screen, "Save routing");
    assert_eq!(again.expected_revision, revision('e'));
    assert_eq!(edited(&again), [(Some("orchestrator"), "orchestrator")]);
}

// Given: edits of two saved routes, a new route and a name typed for a fourth, and an edit of a
//        role
// When: Discard is pressed
// Then: nothing is sent, every route is back as saved (the new one is gone, the name field is
//       closed) and the role's edit is not touched
#[test]
fn discard_puts_back_every_route_and_leaves_the_roles_alone() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Routing", routes_view('a'));
    open_route(&mut screen, "fast");
    click(&mut screen, "Add candidate");
    open_route(&mut screen, "slow");
    click(&mut screen, "Add candidate");
    add_route(&mut screen, "extra");
    open_route(&mut screen, "spare");
    click(&mut screen, "Rename route spare");
    type_into(&mut screen, "Logical model name", "spared");
    {
        let modal = settings(&mut screen).modal.as_mut().expect("the modal");
        let roles = modal.roles.as_mut().expect("the roles draft");
        parts_mut(&mut roles.model.agents, "orchestrator").0.models =
            vec![DraftChain::route("slow")];
    }
    screen.get_by_label(&unsaved_label(4));

    click(&mut screen, "Discard");
    assert!(asked(&mut screen).is_empty());
    assert!(screen.query_by_label_contains("route unsaved").is_none());
    assert!(screen.query_by_label_contains("routes unsaved").is_none());
    assert!(
        screen
            .query_by_role_and_label(Role::TextInput, "Logical model name")
            .is_none(),
        "the open name field is closed"
    );
    assert!(screen.query_by_label("Route extra").is_none());
    let model = routing_model(&mut screen);
    let names: Vec<_> = model.routes.keys().map(String::as_str).collect();
    assert_eq!(names, ["fast", "slow", "spare"]);
    assert!(
        model
            .routes
            .values()
            .all(|candidates| candidates.len() == 1)
    );
    assert!(model.dirty_routes().is_empty() && model.route_name_edits.is_empty());
    let modal = settings(&mut screen).modal.as_ref().unwrap();
    assert!(
        !modal.roles.as_ref().unwrap().model.dirty_roles().is_empty(),
        "the role's edit stays"
    );
}

// Given: two routes saved in one command
// When: the save ends and the view that follows is of another revision than the write
// Then: neither route is taken as saved: both stay unsaved under the unconfirmed notice, and
//       Save is off while Discard is not
#[test]
fn a_view_of_another_revision_confirms_none_of_the_saved_routes() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    add_route(&mut screen, "first");
    add_route(&mut screen, "second");
    let save = typed_routing_after_click(&mut screen, "Save routing");
    end(
        &mut screen,
        &SettingsCommand::SaveRouting(save),
        OperationState::Ready,
    );
    let mut later = bindings_view('f');
    for name in ["first", "second"] {
        later.routes.push(view_route(
            name,
            vec![candidate("local", None, ModelKind::Chat)],
        ));
    }
    answer_view(&mut screen, later);
    screen.get_by_label(UNCONFIRMED);
    screen.get_by_label(&unsaved_label(2));
    let model = routing_model(&mut screen);
    assert!(model.route_is_unconfirmed("new-route") && model.route_is_unconfirmed("new-route-2"));
    assert!(disabled(&screen, "Save routing"));
    assert!(!disabled(&screen, "Discard"));
}

// Given: `fast` and `slow` both renamed, and an Agent Roles draft naming each of them
// When: the two renames are saved in one command and the view that holds the write arrives
// Then: the role draft's references follow both renames, once
#[test]
fn two_renames_saved_together_move_the_role_draft_references() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Routing", routes_view('a'));
    {
        let modal = settings(&mut screen).modal.as_mut().expect("the modal");
        let roles = modal.roles.as_mut().expect("the roles draft");
        parts_mut(&mut roles.model.agents, "orchestrator").0.models =
            vec![DraftChain::route("fast")];
        parts_mut(&mut roles.model.agents, "worker").0.models = vec![DraftChain::route("slow")];
    }
    for (route, name) in [("fast", "faster"), ("slow", "slower")] {
        open_route(&mut screen, route);
        click(&mut screen, &format!("Rename route {route}"));
        type_into(&mut screen, "Logical model name", name);
        click(&mut screen, "Accept name");
    }
    let save = typed_routing_after_click(&mut screen, "Save routing");
    assert_eq!(
        edited(&save),
        [(Some("fast"), "faster"), (Some("slow"), "slower")]
    );
    end(
        &mut screen,
        &SettingsCommand::SaveRouting(save),
        OperationState::Ready,
    );
    let mut written = routes_view('e');
    written.routes[0].name = "faster".into();
    written.routes[1].name = "slower".into();
    answer_view(&mut screen, written);
    screen.get_by_label("2 routes saved. Applied to the running core.");
    let modal = settings(&mut screen).modal.as_mut().expect("the modal");
    let roles = modal.roles.as_mut().expect("the roles draft");
    let route_of = |agents: &mut _, role| parts_mut(agents, role).0.models[0].route.clone();
    assert_eq!(route_of(&mut roles.model.agents, "orchestrator"), "faster");
    assert_eq!(route_of(&mut roles.model.agents, "worker"), "slower");
}

// Given: edits of two roles, and the Orchestrator changed elsewhere
// When: the Explorer is saved and its end seen, then the Orchestrator is picked and saved
// Then: the Orchestrator is still flagged as changed elsewhere and sends nothing
#[test]
fn saving_another_role_does_not_clear_a_conflict() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Agent roles");
    edit_selected_role(&mut screen);
    pick_role(&mut screen, "Explorer");
    edit_selected_role(&mut screen);
    snapshot_changed(&mut screen, 'c');
    answer_snapshot(&mut screen, 'c', DOCUMENT);
    let mut elsewhere = bindings_view('c');
    elsewhere.roles[0].binding.generation.temperature = Some("0.7".into());
    answer_view(&mut screen, elsewhere.clone());

    click(&mut screen, "Save role");
    let explorer = typed_save(&mut screen);
    end(&mut screen, &explorer, OperationState::Ready);
    let mut written = elsewhere;
    written.revision = revision('e');
    written.roles[1].binding.generation.temperature = Some("0".into());
    answer_view(&mut screen, written);

    pick_role(&mut screen, "Orchestrator");
    screen.get_by_label_contains("Changed elsewhere");
    click(&mut screen, "Save role");
    assert!(asked(&mut screen).is_empty());
    click(&mut screen, "Discard");
    assert!(
        screen
            .query_by_label_contains("Changed elsewhere")
            .is_none()
    );
}

// Given: the saved route `fast` whose new name is typed but not accepted
// When: the footer and the profile control are looked at, then Discard is pressed
// Then: the typed name counts as unsaved (the profile control is locked) until it is discarded
#[test]
fn a_name_typed_for_a_saved_route_is_an_unsaved_edit() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    open_route(&mut screen, "fast");
    assert!(!disabled(&screen, "Profile menu"));
    click(&mut screen, "Rename route fast");
    type_into(&mut screen, "Logical model name", "quick");
    screen.get_by_label("● 1 route unsaved");
    assert!(disabled(&screen, "Profile menu"));

    click(&mut screen, "Discard");
    assert!(!disabled(&screen, "Profile menu"));
    assert!(screen.query_by_label_contains("unsaved").is_none());
    assert!(asked(&mut screen).is_empty());
}

// Given: two routes added one after the other
// When: Routing is drawn
// Then: the one added last is on top
#[test]
fn the_route_added_last_is_listed_first() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    add_route(&mut screen, "first");
    add_route(&mut screen, "second");
    let top = |screen: &Harness<'static, Screen>, name: &str| {
        screen.get_by_label(&format!("Route {name}")).rect().min.y
    };
    assert!(top(&screen, "second") < top(&screen, "first"));
    assert!(top(&screen, "first") < top(&screen, "fast"));
}

// Given: unsaved drafts of two routes, and the card of neither open
// When: Save is pressed, and the save ends
// Then: one command carries both routes; until the view that holds the write is in, nothing
//       can be saved or discarded and both still show as unsaved; that view settles both at
//       once, and the notice says that two routes were saved
#[test]
fn one_save_sends_every_unsaved_route_and_settles_them_together() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    add_route(&mut screen, "first");
    add_route(&mut screen, "second");
    screen.get_by_label("● 2 routes unsaved");
    let save = typed_routing_after_click(&mut screen, "Save routing");
    assert_eq!(save.expected_revision, revision('a'));
    assert_eq!(edited(&save), [(None, "first"), (None, "second")]);
    end(
        &mut screen,
        &SettingsCommand::SaveRouting(save),
        OperationState::Ready,
    );
    screen.get_by_label("● 2 routes unsaved");
    assert!(disabled(&screen, "Save routing"));
    assert!(disabled(&screen, "Discard"));
    let mut written = bindings_view('e');
    for name in ["first", "second"] {
        written.routes.push(view_route(
            name,
            vec![candidate("local", None, ModelKind::Chat)],
        ));
    }
    answer_view(&mut screen, written);
    screen.get_by_label("2 routes saved. Applied to the running core.");
    assert!(screen.query_by_label_contains("unsaved").is_none());
    assert!(screen.query_by_label("Changed elsewhere").is_none());
    assert!(disabled(&screen, "Save routing"));
}

/// Presses `label` and returns the one routing save it sent.
fn typed_routing_after_click(screen: &mut Harness<'static, Screen>, label: &str) -> SaveRouting {
    click(screen, label);
    typed_routing(screen)
}

// Given: the Agent roles tab
// When: a role is saved, then a profile is created from the selected one, switched to, and
//       deleted
// Then: each command quotes the revision of the view it was made from and names the profile it
//       edits, a created profile is shown once its view is in, and a deleted one gives way to
//       the default profile
#[test]
fn agent_roles_and_role_profiles_are_saved_at_the_revision_they_were_made_from() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Agent roles");
    screen.get_by_label("Which route each agent role uses, and how it is tuned");
    edit_selected_role(&mut screen);
    click(&mut screen, "Save role");
    let SettingsCommand::SaveRoleBinding(roles) = typed_save(&mut screen) else {
        panic!("a role save was expected");
    };
    assert_eq!(roles.expected_revision, revision('a'));
    assert_eq!(roles.profile, "default");
    assert_eq!(roles.role, "orchestrator");
    assert_eq!(roles.binding.generation.temperature.as_deref(), Some("0"));
    end(
        &mut screen,
        &SettingsCommand::SaveRoleBinding(roles),
        OperationState::Ready,
    );
    let mut written = bindings_view('e');
    written.roles[0].binding.generation.temperature = Some("0".into());
    answer_view(&mut screen, written.clone());
    screen.get_by_label("Orchestrator saved. Applied to the running core.");

    click(&mut screen, "Profile menu");
    type_into(&mut screen, "New profile name", "night");
    click(&mut screen, "New profile");
    let created = typed_save(&mut screen);
    let SettingsCommand::CreateRoleProfile(command) = &created else {
        panic!("a profile creation was expected");
    };
    assert_eq!(command.expected_revision, revision('e'));
    assert_eq!(
        (command.source.as_str(), command.name.as_str()),
        ("default", "night")
    );
    end_at(&mut screen, &created, OperationState::Ready, None, 'f');
    let sent = asked(&mut screen);
    assert_eq!(
        view_query(&sent).map(|(_, profile)| profile),
        Some(Some("night".to_owned())),
        "the created profile is the one asked for"
    );
    let mut night = written;
    night.revision = revision('f');
    night.profile = "night".into();
    night.profiles = vec!["default".into(), "night".into()];
    let (tag, _) = view_query(&sent).expect("the view is asked for");
    answer(
        &mut screen,
        tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::BindingSettings(
            Box::new(night),
        )))),
    );
    screen.run();
    screen.get_by_label("Role profile 'night' created. Applied to the running core.");

    click(&mut screen, "Profile menu");
    click(&mut screen, "Delete profile");
    let deleted = typed_save(&mut screen);
    let SettingsCommand::DeleteRoleProfile(command) = &deleted else {
        panic!("a profile deletion was expected");
    };
    assert_eq!(command.expected_revision, revision('f'));
    assert_eq!(command.name, "night");
    end(&mut screen, &deleted, OperationState::Ready);
    let sent = asked(&mut screen);
    assert_eq!(
        view_query(&sent).map(|(_, profile)| profile),
        Some(None),
        "the default profile is shown after a deletion"
    );
}

// Given: a view of a file that cannot be edited here (too large, or not valid), and a core that
//        cannot answer the query at all
// When: the Routing and the Agent roles tabs are opened
// Then: each names why it cannot be edited and offers no save, instead of staying on Loading
#[test]
fn an_unusable_view_is_named_and_offers_no_save() {
    let mut screen = loaded_with(DOCUMENT, None);
    super::tests::open_modal(&mut screen, "Routing");
    answer_view(
        &mut screen,
        BindingSettingsView::unavailable(
            revision('a'),
            "default".into(),
            SettingsProblem::DocumentTooLarge,
        ),
    );
    screen.get_by_label("The settings file is too large to edit here.");
    assert!(screen.query_by_label("Save routing").is_none());
    assert!(asked(&mut screen).is_empty());
    drop(screen);

    let mut screen = loaded_with(DOCUMENT, None);
    super::tests::open_modal(&mut screen, "Agent roles");
    answer_view(
        &mut screen,
        BindingSettingsView::unavailable(
            revision('a'),
            "default".into(),
            SettingsProblem::InvalidConfig,
        ),
    );
    screen.get_by_label("The settings file is not a valid configuration.");
    assert!(screen.query_by_label("Save role").is_none());
    drop(screen);

    let mut screen = loaded_with(DOCUMENT, None);
    super::tests::open_modal(&mut screen, "Routing");
    let sent = asked(&mut screen);
    let (tag, _) = view_query(&sent).expect("the view is asked for");
    answer(
        &mut screen,
        tag,
        FeatureReply::Query(Err(FeatureError::new("the core cannot answer this query"))),
    );
    screen.run();
    screen.get_by_label("the core cannot answer this query");
    assert!(screen.query_by_label("Loading settings…").is_none());
    assert!(asked(&mut screen).is_empty(), "no retry loop");
}

// Given: the Agent roles tab, whose roles name routes that do not exist
// When: Create route is pressed and the routing saved
// Then: the Routing tab opens with the route of that role, and the finished save returns to
//       Agent roles once its view is in
#[test]
fn create_route_opens_routing_and_returns_to_agent_roles_after_the_save() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Agent roles");
    click(&mut screen, "Create route");
    screen.get_by_label(
        "Logical model name to real provider and model. Candidates are tried from the top",
    );
    click(&mut screen, "Save routing");
    let save = typed_save(&mut screen);
    let SettingsCommand::SaveRouting(sent) = &save else {
        panic!("a routing save was expected");
    };
    assert_eq!(sent.expected_revision, revision('a'));
    assert_eq!(edited(sent), [(None, "orchestrator")]);
    end(&mut screen, &save, OperationState::Ready);
    let mut written = bindings_view('e');
    written.routes.push(view_route(
        "orchestrator",
        vec![candidate("local", None, ModelKind::Chat)],
    ));
    answer_view(&mut screen, written);
    screen.get_by_label("Which route each agent role uses, and how it is tuned");
}

fn snapshot_changed(screen: &mut Harness<'static, Screen>, saved: char) {
    screen
        .state_mut()
        .feature
        .event(&UiEvent::Settings(SettingsEvent::SettingsSnapshotChanged {
            revision: revision(saved),
            applied_revision: Some(revision('a')),
        }));
}

// Given: a routing draft with an added route, saved at the view's revision
// When: the newer snapshot arrives before the save is refused as stale
// Then: the view is deferred until the refusal; the rebased draft can quote the new revision
#[test]
fn a_stale_refusal_releases_the_deferred_view() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    add_route(&mut screen, "slow");
    click(&mut screen, "Save routing");
    let save = typed_save(&mut screen);
    snapshot_changed(&mut screen, 'c');
    answer_snapshot(&mut screen, 'c', DOCUMENT);
    assert!(asked(&mut screen).is_empty(), "no view while saving");
    end(
        &mut screen,
        &save,
        OperationState::Failed {
            code: ErrorCode::StaleRevision,
        },
    );
    answer_view(&mut screen, bindings_view('c'));
    assert!(screen.query_by_label(STALE_DRAFT).is_none());

    click(&mut screen, "Save routing");
    let again = typed_routing(&mut screen);
    assert_eq!(again.expected_revision, revision('c'));
    assert_eq!(edited(&again), [(None, "slow")]);
}

fn settings<'a>(screen: &'a mut Harness<'static, Screen>) -> &'a mut SettingsFeature {
    screen
        .state_mut()
        .feature
        .as_settings_mut()
        .expect("the settings feature")
}

// Given: an Agent roles draft with unsaved edits bound to route `fast`, and a routing save
//       that renames `fast` to `faster`
// When: the view the save wrote arrives before the save's own end
// Then: neither tab adopts that view; the confirmed view moves the role draft's reference
#[test]
fn a_rename_seen_in_the_view_before_its_own_save_ends_leaves_agent_roles_saveable() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Agent roles");
    screen.get_by_label("Which route each agent role uses, and how it is tuned");
    {
        let modal = settings(&mut screen).modal.as_mut().expect("the modal");
        let roles = modal.roles.as_mut().expect("the roles draft");
        parts_mut(&mut roles.model.agents, "orchestrator").0.models =
            vec![DraftChain::route("fast")];
        modal.select(SettingsTab::Routing);
    }
    screen.run();
    open_route(&mut screen, "fast");
    click(&mut screen, "Rename route fast");
    type_into(&mut screen, "Logical model name", "faster");
    click(&mut screen, "Accept name");
    snapshot_changed(&mut screen, 'c');
    answer_snapshot(&mut screen, 'c', DOCUMENT);
    let (early, _) = view_query(&asked(&mut screen)).expect("a read is already in flight");
    click(&mut screen, "Save routing");
    let save = typed_save(&mut screen);
    let SettingsCommand::SaveRouting(sent) = &save else {
        panic!("a routing save was expected");
    };
    assert_eq!(edited(sent), [(Some("fast"), "faster")]);

    let renamed = || {
        let mut view = bindings_view('e');
        view.routes[0].name = "faster".into();
        view.roles[1].binding.models[0].route = "faster".into();
        view
    };
    answer_view_at(&mut screen, early, renamed());
    let flagged = |screen: &mut Harness<'static, Screen>| {
        settings(screen)
            .modal
            .as_ref()
            .and_then(|modal| modal.routing.as_ref())
            .is_some_and(|routing| !routing.model.conflicted.is_empty())
    };
    assert!(!flagged(&mut screen));
    {
        let modal = settings(&mut screen).modal.as_ref().unwrap();
        assert_eq!(
            modal.routing.as_ref().unwrap().bindings.revision(),
            &revision('a')
        );
        assert_eq!(
            modal.roles.as_ref().unwrap().bindings.revision(),
            &revision('a')
        );
    }

    end(&mut screen, &save, OperationState::Ready);
    answer_view(&mut screen, renamed());
    assert!(!flagged(&mut screen));
    settings(&mut screen)
        .modal
        .as_mut()
        .expect("the modal")
        .select(SettingsTab::AgentRoles);
    screen.run();
    click(&mut screen, "Save role");
    let SettingsCommand::SaveRoleBinding(roles) = typed_save(&mut screen) else {
        panic!("a role save was expected");
    };
    assert_eq!(roles.expected_revision, revision('e'));
    assert_eq!(roles.role, "orchestrator");
    assert_eq!(roles.binding.models[0].route, "faster");
}

// Given: a route that `fast`'s explicit user still names
// When: its deletion is confirmed and the core refuses it as an unknown route
// Then: the reason is shown, the route, its card and the other draft stay as they were, and
//       nothing else is sent
#[test]
fn a_refused_route_deletion_keeps_the_route_and_the_other_drafts() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    add_route(&mut screen, "slow");
    open_route(&mut screen, "fast");
    click(&mut screen, "Delete route fast");
    click(&mut screen, "Delete route");
    let deletion = typed_save(&mut screen);
    let SettingsCommand::DeleteRoute(sent) = &deletion else {
        panic!("a route deletion was expected");
    };
    assert_eq!(
        (sent.profile.as_str(), sent.name.as_str()),
        ("default", "fast")
    );
    assert_eq!(sent.expected_revision, revision('a'));
    end_with(
        &mut screen,
        &deletion,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest,
        },
        Some("unknown route 'fast' in agents.explorer"),
    );
    screen.get_by_label_contains("unknown route 'fast' in agents.explorer");
    screen.get_by_label("Route fast");
    screen.get_by_label("Route slow");
    screen.get_by_label("● 1 route unsaved");
    assert!(
        asked(&mut screen)
            .iter()
            .all(|action| matches!(action.request, FeatureRequest::Query(_))),
        "only the snapshot is read again"
    );
    // The refusal changed nothing: the draft can still be saved at the same revision.
    click(&mut screen, "Save routing");
    let save = typed_routing(&mut screen);
    assert_eq!(save.expected_revision, revision('a'));
}

// Given: the Routing tab of the profile `night`, and the profile list the core sent
// When: another profile is picked, and a route is saved there
// Then: the core is asked for that profile, edits wait for its view, and the command names the
//       profile of the view the draft was seeded from
#[test]
fn switching_the_profile_waits_for_its_view_and_names_it_in_commands() {
    let mut screen = loaded_with(DOCUMENT, None);
    let mut view = bindings_view('a');
    view.profiles = vec!["default".into(), "night".into()];
    open_with(&mut screen, "Routing", view.clone());
    click(&mut screen, "Role profile");
    click(&mut screen, "night");
    let sent = asked(&mut screen);
    let (tag, profile) = view_query(&sent).expect("the view is asked for");
    assert_eq!(profile.as_deref(), Some("night"));
    assert!(disabled(&screen, "Profile menu"), "edits wait for the view");
    view.profile = "night".into();
    answer(
        &mut screen,
        tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::BindingSettings(
            Box::new(view),
        )))),
    );
    screen.run();
    assert!(!disabled(&screen, "Profile menu"));
    add_route(&mut screen, "slow");
    click(&mut screen, "Save routing");
    let save = typed_routing(&mut screen);
    assert_eq!(save.profile, "night");
}

// Given: a view that was asked for, and a snapshot of another revision that arrives before it
// When: the older view answers
// Then: it is dropped, not adopted; the newer one is asked for and adopted
#[test]
fn a_view_that_a_newer_need_overtook_is_dropped() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    snapshot_changed(&mut screen, 'c');
    let sent = asked(&mut screen);
    let snapshot = sent
        .iter()
        .find(|action| {
            matches!(
                query_of(action),
                Query::Settings(SettingsQuery::GetSettingsSnapshot {})
            )
        })
        .expect("the snapshot is asked for");
    answer(
        &mut screen,
        snapshot.tag,
        snapshot_reply('c', DOCUMENT, None),
    );
    screen.run();
    // The view of the new revision is asked for; one of the old revision that was still on its
    // way would be dropped, so ask twice and answer the older one last.
    let sent = asked(&mut screen);
    let (first, _) = view_query(&sent).expect("the new view is asked for");
    snapshot_changed(&mut screen, 'd');
    answer_snapshot(&mut screen, 'd', DOCUMENT);
    answer(
        &mut screen,
        first,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::BindingSettings(
            Box::new(bindings_view('c')),
        )))),
    );
    screen.run();
    let held = |screen: &mut Harness<'static, Screen>| {
        settings(screen)
            .modal
            .as_ref()
            .and_then(|modal| modal.routing.as_ref())
            .map(|routing| routing.bindings.revision().clone())
    };
    assert_eq!(
        held(&mut screen),
        Some(revision('a')),
        "the stale answer is not adopted"
    );
    answer_view(&mut screen, bindings_view('d'));
    assert_eq!(held(&mut screen), Some(revision('d')));
}

// Given: a draft on the profile `night`, and a profile that was removed elsewhere
// When: the view of that profile is refused as not found, with an unsaved route and without
// Then: the unsaved draft is kept, flagged, and not saved onto another profile; a clean screen
//       moves to the default profile
#[test]
fn a_profile_removed_elsewhere_is_never_replaced_by_the_default_under_a_draft() {
    let night = || {
        let mut view = bindings_view('a');
        view.profile = "night".into();
        view.profiles = vec!["default".into(), "night".into()];
        view
    };
    let gone = |screen: &mut Harness<'static, Screen>| {
        let sent = asked(screen);
        let (tag, _) = view_query(&sent).expect("the view is asked for");
        let mut error = FeatureError::new("no such role profile");
        error.code = Some(ErrorCode::NotFound);
        answer(screen, tag, FeatureReply::Query(Err(error)));
        screen.run();
    };

    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Routing", night());
    add_route(&mut screen, "slow");
    snapshot_changed(&mut screen, 'c');
    answer_snapshot(&mut screen, 'c', DOCUMENT);
    gone(&mut screen);
    screen.get_by_label(PROFILE_GONE);
    click(&mut screen, "Save routing");
    assert!(asked(&mut screen).is_empty());
    drop(screen);

    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Routing", night());
    snapshot_changed(&mut screen, 'c');
    answer_snapshot(&mut screen, 'c', DOCUMENT);
    gone(&mut screen);
    let sent = asked(&mut screen);
    assert_eq!(
        view_query(&sent).map(|(_, profile)| profile),
        Some(None),
        "a clean screen moves to the default profile"
    );
}

// Given: a Claude subscription whose sign-in is kept under the keychain account of its name
// When: it is edited, renamed and saved
// Then: the save keeps the account, so the stored sign-in stays with the provider
#[test]
fn renaming_an_existing_subscription_keeps_its_keychain_account() {
    let mut claude = provider("claude");
    claude.kind = ProviderKind::AnthropicSubscription;
    claude.credential = CredentialRef::Keyring {
        service: "evorch".into(),
        account: "claude".into(),
    };
    let mut screen = screen(Box::new(SettingsFeature::file_read()), None);
    let first = asked(&mut screen);
    answer(
        &mut screen,
        first[0].tag,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::Settings(Box::new(
            SettingsSnapshot {
                include_notices: Vec::new(),
                resident_sessions: None,
                revision: revision('a'),
                applied_revision: Some(revision('a')),
                apply_failure: None,
                document: DOCUMENT.into(),
                providers: vec![claude],
                problem: None,
                provider_templates: super::tests::provider_templates(),
            },
        ))))),
    );
    super::tests::open_modal(&mut screen, "Providers");
    type_into(&mut screen, "Name", "-work");
    click(&mut screen, "Save");
    let sent = asked(&mut screen);
    let ProviderInput::Subscription { name, account, .. } = provider_save(&sent[0]).provider else {
        panic!("a subscription input was expected");
    };
    assert_ne!(name, "claude");
    assert_eq!(account, "claude");
}

// Given: Model Settings open on Routing with nothing edited
// When: Esc is pressed
// Then: it closes at once, without asking
#[test]
fn escape_closes_a_clean_modal_at_once() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    assert!(settings(&mut screen).modal_tab().is_some());
    screen.key_press(egui::Key::Escape);
    screen.run();
    assert!(settings(&mut screen).modal_tab().is_none());
}

// Given: a Routing draft with an added route
// When: × is pressed, "Keep editing" is chosen, then Esc and "Discard and close"
// Then: the first request only asks and keeps the draft; discarding closes the modal and sends
//       nothing
#[test]
fn closing_a_dirty_modal_asks_first_and_discarding_sends_nothing() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    add_route(&mut screen, "slow");
    screen.get_by_label("● 1 route unsaved");

    screen.get_by_label("Close").click();
    screen.run();
    screen.get_by_label("Discard unsaved changes and close?");
    assert!(settings(&mut screen).modal_tab().is_some());
    screen.get_by_label("Keep editing").click();
    screen.run();
    assert!(
        screen
            .query_by_label("Discard unsaved changes and close?")
            .is_none()
    );
    screen.get_by_label("● 1 route unsaved");

    screen.key_press(egui::Key::Escape);
    screen.run();
    screen.get_by_label("Discard unsaved changes and close?");
    screen.get_by_label("Discard and close").click();
    screen.run();
    assert!(settings(&mut screen).modal_tab().is_none());
    assert!(asked(&mut screen).is_empty());
}

// Given: a screen that has not read the settings yet
// When: Model Settings is opened and the screen is drawn over several frames
// Then: the snapshot is asked for once (by maintain), not once per frame and not once per
//       surface that draws the feature
#[test]
fn the_snapshot_is_asked_for_by_maintain_once_while_the_modal_is_open() {
    let mut screen = screen(Box::new(SettingsFeature::file_read()), None);
    settings(&mut screen).open_modal(SettingsTab::Providers);
    screen.run_steps(6);
    let sent = asked(&mut screen);
    let snapshots = sent
        .iter()
        .filter(|action| {
            matches!(
                &action.request,
                FeatureRequest::Query(Query::Settings(SettingsQuery::GetSettingsSnapshot {}))
            )
        })
        .count();
    assert_eq!(snapshots, 1);
    // The core reads the providers again once, so the credential status follows the saved ones.
    let refreshes = sent
        .iter()
        .filter(|action| {
            matches!(
                &action.request,
                FeatureRequest::Command(Command::Auth(
                    workbench_protocol::namespaces::auth::AuthCommand::RefreshCredentials(_)
                ))
            )
        })
        .count();
    assert_eq!(refreshes, 1);
    screen.run_steps(6);
    assert!(
        asked(&mut screen).is_empty(),
        "nothing is asked again while it waits"
    );
}

fn disabled(screen: &Harness<'static, Screen>, label: &str) -> bool {
    screen.get_by_label(label).accesskit_node().is_disabled()
}

// Given: unsaved edits in two roles (Orchestrator, then Explorer)
// When: the Explorer is saved and its end seen
// Then: only the Explorer is sent, the Orchestrator is still unsaved and says so in the
//       footer, the profile control stays locked until it is discarded, and Discard of the
//       selected role leaves nothing else changed
#[test]
fn saving_one_role_leaves_the_other_edit_and_the_profile_waits_for_it() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Agent roles");
    edit_selected_role(&mut screen);
    pick_role(&mut screen, "Explorer");
    edit_selected_role(&mut screen);
    screen.get_by_label("● Unsaved changes: Explorer (+1 other role)");
    assert!(disabled(&screen, "Profile menu"));

    click(&mut screen, "Save role");
    let explorer = typed_save(&mut screen);
    let SettingsCommand::SaveRoleBinding(sent) = &explorer else {
        panic!("a role save was expected");
    };
    assert_eq!(sent.role, "explorer");
    assert_eq!(sent.binding.generation.temperature.as_deref(), Some("0"));
    assert_eq!(sent.binding.models[0].route, "fast");
    end(&mut screen, &explorer, OperationState::Ready);
    let mut written = bindings_view('e');
    written.roles[1].binding.generation.temperature = Some("0".into());
    answer_view(&mut screen, written);
    screen.get_by_label("● 1 other role unsaved");
    assert!(disabled(&screen, "Profile menu"));

    pick_role(&mut screen, "Orchestrator");
    click(&mut screen, "Discard");
    assert!(screen.query_by_label_contains("unsaved").is_none());
    assert!(!disabled(&screen, "Profile menu"));
    assert!(asked(&mut screen).is_empty());
}

// Given: the Agent roles of a file where only the Orchestrator and Explorer have routes
// When: the Compactor, the Image generator and the Planner are picked
// Then: the Compactor and the Image generator say what an empty chain means and are not
//       reported as having no route; the Planner is, and offers to create its route
#[test]
fn an_inheriting_compactor_and_an_image_generator_without_a_chain_are_not_errors() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Agent roles");
    pick_role(&mut screen, "Compactor");
    screen.get_by_label_contains("Not set (running role's chain)");
    assert!(
        screen
            .query_by_label_contains("Undefined (no route)")
            .is_none()
    );
    pick_role(&mut screen, "Image generator");
    screen.get_by_label_contains("Disabled (generate_image unavailable)");
    assert!(
        screen
            .query_by_label_contains("Undefined (no route)")
            .is_none()
    );
    assert!(screen.query_by_label("Create route").is_none());
    pick_role(&mut screen, "Planner");
    screen.get_by_label_contains("Undefined (no route)");
    screen.get_by_label("Create route");
}

// Given: Routing and Agent Roles at the smallest window the app supports
// When: a route is added (Routing) and a role is edited (Agent Roles)
// Then: the footer's Discard and Save, the pinned bar and the open card (or the table and
//       the pane) are all inside the window
#[test]
fn routing_and_roles_fit_the_smallest_window() {
    let mut screen = loaded_with(DOCUMENT, None);
    screen.set_size(egui::vec2(960.0, 600.0));
    let window = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(960.0, 600.0));
    open_modal(&mut screen, "Routing");
    click(&mut screen, "Add route");
    for label in ["Add route", "Save routing", "Discard", "Logical model name"] {
        let rect = screen.get_by_label(label).rect();
        assert!(window.contains_rect(rect), "{label} at {rect:?}");
    }
    screen.get_by_label("Discard").click();
    screen.run();
    super::tests::open_modal(&mut screen, "Agent roles");
    edit_selected_role(&mut screen);
    for label in ["Save role", "Discard", "Role route", "Temperature"] {
        let rect = screen.get_by_label(label).rect();
        assert!(window.contains_rect(rect), "{label} at {rect:?}");
    }
    for role in ["Orchestrator", "Explorer"] {
        let rect = screen.get_by_role_and_label(Role::Button, role).rect();
        assert!(window.contains_rect(rect), "{role} at {rect:?}");
    }
}

// Given: a route saved, and its save ended with the file `e`
// When: the view that arrives is of another revision, the file someone else wrote since, in which
//       the route has other candidates than the ones sent
// Then: the route is not taken as saved: it stays a draft and is shown as changed elsewhere, and
//       it is not saved over that file
#[test]
fn a_route_overwritten_before_its_view_arrived_is_not_taken_as_saved() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    add_route(&mut screen, "slow");
    click(&mut screen, "Save routing");
    let save = typed_save(&mut screen);
    end(&mut screen, &save, OperationState::Ready);
    let mut elsewhere = bindings_view('f');
    elsewhere.routes.push(view_route(
        "slow",
        vec![candidate("local", Some("m"), ModelKind::Chat)],
    ));
    answer_view(&mut screen, elsewhere);
    screen.get_by_label("● 1 route unsaved");
    let routing = settings(&mut screen)
        .modal
        .as_ref()
        .and_then(|modal| modal.routing.as_ref())
        .expect("seeded");
    assert!(
        routing
            .model
            .conflicted
            .iter()
            .any(|key| routing.model.shown_name(key) == "slow")
    );
    assert!(disabled(&screen, "Save routing"));
    assert!(settings(&mut screen).modal.as_ref().unwrap().dirty());
    screen.get_by_label(UNCONFIRMED);
}

#[test]
fn identical_candidates_at_another_revision_do_not_confirm_a_save() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    add_route(&mut screen, "new-route");
    click(&mut screen, "Save routing");
    let save = typed_save(&mut screen);
    end(&mut screen, &save, OperationState::Ready);
    let mut later = bindings_view('f');
    later.routes.push(view_route(
        "new-route",
        vec![candidate("local", None, ModelKind::Chat)],
    ));
    answer_view(&mut screen, later.clone());
    screen.get_by_label(UNCONFIRMED);
    screen.get_by_label("● 1 route unsaved");
    assert!(!disabled(&screen, "Discard"));

    later.revision = revision('b');
    later.routes[1] = view_route(
        "new-route",
        vec![candidate("local", Some("m"), ModelKind::Chat)],
    );
    reread_settings(&mut screen);
    answer_view(&mut screen, later);
    assert!(screen.query_by_label(UNCONFIRMED).is_none());
    screen.get_by_label("● 1 route unsaved");
    let model = &settings(&mut screen)
        .modal
        .as_ref()
        .unwrap()
        .routing
        .as_ref()
        .unwrap()
        .model;
    assert_eq!(model.routes["new-route"][0].model, None);
    assert_eq!(
        model.base_routes["new-route"][0].model.as_deref(),
        Some("m")
    );
    assert!(disabled(&screen, "Save routing"));
    click(&mut screen, "Discard");
    assert!(!disabled(&screen, "Profile menu"));
}

#[test]
fn losing_the_operation_on_reconnect_keeps_its_draft_unconfirmed() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Agent roles");
    pick_role(&mut screen, "Explorer");
    edit_selected_role(&mut screen);
    click(&mut screen, "Save role");
    let save = typed_save(&mut screen);
    screen.state_mut().feature.reset();
    let pending = asked(&mut screen);
    for action in pending {
        match query_of(&action) {
            Query::Settings(SettingsQuery::GetSettingsSnapshot {}) => {
                answer(&mut screen, action.tag, snapshot_reply('e', DOCUMENT, None));
            }
            Query::Settings(SettingsQuery::GetSettingsOperation { operation_id }) => {
                assert_eq!(operation_id, save.operation_id());
                answer(
                    &mut screen,
                    action.tag,
                    FeatureReply::Query(Err(
                        FeatureError::new("operation not found").with_code(ErrorCode::NotFound)
                    )),
                );
            }
            Query::Settings(SettingsQuery::GetFeatureSettings {}) => {
                answer(
                    &mut screen,
                    action.tag,
                    super::tests::feature_view('a', true),
                );
            }
            other => panic!("unexpected query {other:?}"),
        }
    }
    screen.get_by_label(UNCONFIRMED);
    screen.get_by_label("● Unsaved changes: Explorer");
    assert!(view_query(&asked(&mut screen)).is_none());
    reread_settings(&mut screen);
    let mut written = bindings_view('e');
    written.roles[1].binding.generation.temperature = Some("0".into());
    answer_view(&mut screen, written);
    assert!(screen.query_by_label(UNCONFIRMED).is_none());
    screen.get_by_label("● Unsaved changes: Explorer");
    assert!(!disabled(&screen, "Discard"));
    click(&mut screen, "Discard");
    assert!(screen.query_by_label_contains("Unsaved").is_none());
}

#[test]
fn unconfirmed_drafts_can_each_be_selected_and_discarded_if_the_profile_disappears() {
    for tab in ["Routing", "Agent roles"] {
        let mut screen = loaded_with(DOCUMENT, None);
        let mut night = bindings_view('a');
        night.profile = "night".into();
        night.profiles.push("night".into());
        open_with(&mut screen, tab, night);
        if tab == "Routing" {
            add_route(&mut screen, "first");
            add_route(&mut screen, "second");
            click(&mut screen, "Save routing");
        } else {
            pick_role(&mut screen, "Explorer");
            edit_selected_role(&mut screen);
            pick_role(&mut screen, "Orchestrator");
            edit_selected_role(&mut screen);
            click(&mut screen, "Save role");
        }
        let save = typed_save(&mut screen);
        end(&mut screen, &save, OperationState::Ready);
        let missing_profile = |screen: &mut Harness<'static, Screen>| {
            let (tag, profile) = view_query(&asked(screen)).unwrap();
            assert_eq!(profile.as_deref(), Some("night"));
            answer(
                screen,
                tag,
                FeatureReply::Query(Err(
                    FeatureError::new("no such profile").with_code(ErrorCode::NotFound)
                )),
            );
        };
        missing_profile(&mut screen);
        reread_settings(&mut screen);
        missing_profile(&mut screen);
        screen.get_by_label(UNCONFIRMED);
        assert!(disabled(
            &screen,
            if tab == "Routing" {
                "Add route"
            } else {
                "Role route"
            }
        ));

        click(&mut screen, "Discard");
        if tab == "Routing" {
            assert!(screen.query_by_label_contains("unsaved").is_none());
            assert!(screen.query_by_label("Route first").is_none());
        } else {
            pick_role(&mut screen, "Explorer");
            assert!(!disabled(&screen, "Discard"));
            click(&mut screen, "Discard");
        }
        assert!(screen.query_by_label_contains("Unsaved").is_none());

        reread_settings(&mut screen);
        missing_profile(&mut screen);
        let (tag, profile) = view_query(&asked(&mut screen)).unwrap();
        assert_eq!(profile, None);
        answer_view_at(&mut screen, tag, bindings_view('e'));
        assert!(screen.query_by_label(UNCONFIRMED).is_none());
        assert!(!disabled(&screen, "Profile menu"));
    }
}

#[test]
fn a_confirmation_timeout_consumes_its_tag_and_a_late_matching_view_is_ignored() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    add_route(&mut screen, "slow");
    click(&mut screen, "Save routing");
    let save = typed_save(&mut screen);
    end(&mut screen, &save, OperationState::Ready);
    let (tag, _) = view_query(&asked(&mut screen)).unwrap();
    answer(
        &mut screen,
        tag,
        FeatureReply::Query(Err(FeatureError::new(
            "The settings view request timed out.",
        ))),
    );
    let mut written = bindings_view('e');
    written.routes.push(slow_route());
    answer_view_at(&mut screen, tag, written);
    screen.get_by_label(UNCONFIRMED);
    screen.get_by_label("● 1 route unsaved");
    assert!(!disabled(&screen, "Re-read settings"));
}

#[test]
fn an_early_view_does_not_clean_the_role_even_if_the_next_writer_restores_the_base() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Agent roles");
    pick_role(&mut screen, "Explorer");
    edit_selected_role(&mut screen);
    snapshot_changed(&mut screen, 'c');
    answer_snapshot(&mut screen, 'c', DOCUMENT);
    let (early, _) = view_query(&asked(&mut screen)).expect("a read is already in flight");
    click(&mut screen, "Save role");
    let save = typed_save(&mut screen);
    let mut written = bindings_view('e');
    written.roles[1].binding.generation.temperature = Some("0".into());
    written.routes.push(slow_route());
    answer_view_at(&mut screen, early, written);
    assert!(settings(&mut screen).modal.as_ref().unwrap().dirty());
    end(&mut screen, &save, OperationState::Ready);
    answer_view(&mut screen, bindings_view('f'));
    screen.get_by_label(UNCONFIRMED);
    screen.get_by_label("● Unsaved changes: Explorer");
    assert!(disabled(&screen, "Save role"));
    reread_settings(&mut screen);
    answer_view(&mut screen, bindings_view('f'));
    assert!(screen.query_by_label(UNCONFIRMED).is_none());
    assert!(disabled(&screen, "Save role"), "the draft still conflicts");
    assert!(!disabled(&screen, "Discard"));
    click(&mut screen, "Discard");
    assert!(screen.query_by_label_contains("Unsaved").is_none());
}

#[test]
fn the_first_post_ready_reply_decides_even_if_a_snapshot_arrives_while_it_is_in_flight() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    add_route(&mut screen, "slow");
    snapshot_changed(&mut screen, 'c');
    answer_snapshot(&mut screen, 'c', DOCUMENT);
    let (early, _) = view_query(&asked(&mut screen)).expect("a read is already in flight");
    click(&mut screen, "Save routing");
    let save = typed_save(&mut screen);
    end(&mut screen, &save, OperationState::Ready);
    let mut written = bindings_view('e');
    written.routes.push(slow_route());
    answer_view_at(&mut screen, early, written.clone());
    screen.get_by_label("● 1 route unsaved");
    let sent = asked(&mut screen);
    let (after_ready, _) = view_query(&sent).expect("asked again after Ready");
    let snapshot = sent
        .iter()
        .find(|action| {
            matches!(
                query_of(action),
                Query::Settings(SettingsQuery::GetSettingsSnapshot {})
            )
        })
        .unwrap();
    answer(
        &mut screen,
        snapshot.tag,
        snapshot_reply('f', DOCUMENT, None),
    );
    answer_view_at(&mut screen, after_ready, written);
    screen.get_by_label("Route 'slow' saved. Applied to the running core.");
    assert!(screen.query_by_label_contains("Unsaved").is_none());
}

#[test]
fn recreating_the_old_name_does_not_confirm_a_rename_or_move_other_drafts() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Agent roles");
    {
        let modal = settings(&mut screen).modal.as_mut().unwrap();
        parts_mut(
            &mut modal.roles.as_mut().unwrap().model.agents,
            "orchestrator",
        )
        .0
        .models = vec![DraftChain::route("fast")];
        modal.select(SettingsTab::Routing);
    }
    screen.run();
    open_route(&mut screen, "fast");
    click(&mut screen, "Rename route fast");
    type_into(&mut screen, "Logical model name", "faster");
    click(&mut screen, "Accept name");
    click(&mut screen, "Save routing");
    let save = typed_save(&mut screen);
    end(&mut screen, &save, OperationState::Ready);
    let mut recreated = bindings_view('f');
    let mut renamed = recreated.routes[0].clone();
    renamed.name = "faster".into();
    recreated.routes.push(renamed);
    recreated.roles[1].binding.models[0].route = "faster".into();
    answer_view(&mut screen, recreated);
    screen.get_by_label(UNCONFIRMED);
    screen.get_by_label("● 1 route unsaved");
    let modal = settings(&mut screen).modal.as_mut().unwrap();
    let roles = modal.roles.as_mut().unwrap();
    let models = &parts_mut(&mut roles.model.agents, "orchestrator").0.models;
    assert_eq!(models[0].route, "fast");
}

#[test]
fn a_reread_does_not_allow_deleting_an_unconfirmed_route_draft() {
    for new in [false, true] {
        let mut screen = loaded_with(DOCUMENT, None);
        open_modal(&mut screen, "Routing");
        let key = if new {
            add_route(&mut screen, "faster");
            "new-route"
        } else {
            open_route(&mut screen, "fast");
            click(&mut screen, "Delete route fast");
            screen.get_by_label("Delete route");
            click(&mut screen, "Rename route fast");
            type_into(&mut screen, "Logical model name", "faster");
            click(&mut screen, "Accept name");
            "fast"
        };
        click(&mut screen, "Save routing");
        let save = typed_save(&mut screen);
        end(&mut screen, &save, OperationState::Ready);
        let (tag, _) = view_query(&asked(&mut screen)).unwrap();
        answer(
            &mut screen,
            tag,
            FeatureReply::Query(Err(FeatureError::new("the query failed"))),
        );
        reread_settings(&mut screen);
        answer_view(&mut screen, bindings_view('f'));
        assert!(screen.query_by_label(UNCONFIRMED).is_none());

        assert!(disabled(&screen, "Delete route faster"));
        assert!(screen.query_by_label("Delete route").is_none());
        assert!(asked(&mut screen).is_empty());

        let modal = settings(&mut screen).modal.as_mut().unwrap();
        assert!(modal.delete_route(key).is_none());
        assert_eq!(
            modal.routing.as_ref().unwrap().model.shown_name(key),
            "faster"
        );
        assert!(modal.dirty());

        click(&mut screen, "Discard");
        assert!(screen.query_by_label("Route faster").is_none());
        if new {
            add_route(&mut screen, "another");
            assert!(!disabled(&screen, "Delete route another"));
            click(&mut screen, "Delete route another");
            assert!(screen.query_by_label("Route another").is_none());
            assert!(asked(&mut screen).is_empty());
        } else {
            assert!(!disabled(&screen, "Delete route fast"));
            click(&mut screen, "Delete route fast");
            click(&mut screen, "Delete route");
            let SettingsCommand::DeleteRoute(delete) = typed_save(&mut screen) else {
                panic!("expected the intended delete after discarding the rename");
            };
            assert_eq!(delete.name, "fast");
            assert_eq!(delete.expected_revision, revision('f'));
        }
    }
}

#[test]
fn recreating_a_deleted_route_shows_the_route_and_an_unconfirmed_save() {
    let mut screen = loaded_with(DOCUMENT, None);
    let mut initial = bindings_view('a');
    initial.routes.push(slow_route());
    open_with(&mut screen, "Routing", initial.clone());
    open_route(&mut screen, "slow");
    click(&mut screen, "Delete route slow");
    click(&mut screen, "Delete route");
    let deletion = typed_save(&mut screen);
    end(&mut screen, &deletion, OperationState::Ready);
    initial.revision = revision('f');
    answer_view(&mut screen, initial);
    end(&mut screen, &deletion, OperationState::Ready);
    screen.get_by_label(UNCONFIRMED);
    screen.get_by_label("Route slow");
    assert!(screen.query_by_label_contains("'slow' deleted").is_none());
}

#[test]
fn a_failed_or_unreadable_post_ready_reply_ends_confirmation_without_dropping_drafts() {
    let problem = BindingSettingsView::unavailable(
        revision('e'),
        "default".into(),
        SettingsProblem::InvalidConfig,
    );
    for reply in [
        FeatureReply::Query(Err(FeatureError::new("the query failed"))),
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::BindingSettings(
            Box::new(problem),
        )))),
    ] {
        let mut screen = loaded_with(DOCUMENT, None);
        open_modal(&mut screen, "Routing");
        add_route(&mut screen, "slow");
        click(&mut screen, "Save routing");
        let save = typed_save(&mut screen);
        end(&mut screen, &save, OperationState::Ready);
        let (tag, _) = view_query(&asked(&mut screen)).unwrap();
        answer(&mut screen, tag, reply);
        screen.get_by_label(UNCONFIRMED);
        screen.get_by_label("● 1 route unsaved");
        assert!(!disabled(&screen, "Re-read settings"));
        assert!(
            asked(&mut screen).is_empty(),
            "no automatic confirmation retry"
        );

        // Re-reading the same revision leaves the route draft intact, even
        // though that revision would have confirmed the save on the first read.
        reread_settings(&mut screen);
        let mut written = bindings_view('e');
        written.routes.push(slow_route());
        answer_view(&mut screen, written);
        assert!(screen.query_by_label(UNCONFIRMED).is_none());
        assert!(disabled(&screen, "Save routing"));
        assert!(!disabled(&screen, "Discard"));
    }
}

fn reread_settings(screen: &mut Harness<'static, Screen>) {
    click(screen, "Re-read settings");
    let refresh = typed_save(screen);
    assert!(matches!(refresh, SettingsCommand::RefreshSettings(_)));
    end(screen, &refresh, OperationState::Ready);
}

// Given: a route saved on an unconfirmed save, then the unreadable post-save view
// When: Re-read is pressed and the refresh fails, is cancelled, or the view that follows it
//       times out or cannot be used
// Then: the footer says why, Re-read is offered again, and a re-read that works ends the warning
#[test]
fn a_failed_reread_says_why_and_can_be_tried_again() {
    enum Fail {
        Refresh(OperationState, &'static str),
        View(FeatureReply, &'static str),
    }
    let unusable = BindingSettingsView::unavailable(
        revision('e'),
        "default".into(),
        SettingsProblem::InvalidConfig,
    );
    let cases = [
        Fail::Refresh(
            OperationState::Failed {
                code: ErrorCode::StorageUnavailable,
            },
            "The settings file cannot be written.",
        ),
        Fail::Refresh(
            OperationState::Cancelled {
                reason: CancelReason::Restart,
            },
            "The operation did not run because of a restart or shutdown.",
        ),
        Fail::View(
            FeatureReply::Query(Err(FeatureError::new(
                "The settings view request timed out.",
            ))),
            "The settings view request timed out.",
        ),
        Fail::View(
            FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::BindingSettings(
                Box::new(unusable),
            )))),
            "The settings file is not a valid configuration.",
        ),
    ];
    for case in cases {
        let mut screen = loaded_with(DOCUMENT, None);
        open_modal(&mut screen, "Routing");
        add_route(&mut screen, "slow");
        click(&mut screen, "Save routing");
        let save = typed_save(&mut screen);
        end(&mut screen, &save, OperationState::Ready);
        let (tag, _) = view_query(&asked(&mut screen)).unwrap();
        answer(
            &mut screen,
            tag,
            FeatureReply::Query(Err(FeatureError::new("the query failed"))),
        );
        screen.get_by_label(UNCONFIRMED);

        click(&mut screen, "Re-read settings");
        let refresh = typed_save(&mut screen);
        let reason = match case {
            Fail::Refresh(state, reason) => {
                end(&mut screen, &refresh, state);
                reason
            }
            Fail::View(reply, reason) => {
                end(&mut screen, &refresh, OperationState::Ready);
                let (tag, _) = view_query(&asked(&mut screen)).expect("the view is read");
                answer(&mut screen, tag, reply);
                reason
            }
        };
        screen.run();
        screen.get_by_label_contains(reason);
        screen.get_by_label_contains(UNCONFIRMED);
        assert!(!disabled(&screen, "Re-read settings"));

        reread_settings(&mut screen);
        answer_view(&mut screen, bindings_view('f'));
        assert!(screen.query_by_label_contains("Re-read failed").is_none());
        assert!(screen.query_by_label_contains(UNCONFIRMED).is_none());
    }
}

// Given: a save whose operation the core no longer knows after a reconnect
// When: the draft is re-read
// Then: the draft stays a draft that cannot be deleted from its card, whether it is a route
//       that was added or one that was renamed
#[test]
fn a_reread_after_losing_the_operation_on_reconnect_does_not_allow_deleting_the_route_draft() {
    for new in [false, true] {
        let mut screen = loaded_with(DOCUMENT, None);
        open_modal(&mut screen, "Routing");
        if new {
            add_route(&mut screen, "faster");
        } else {
            open_route(&mut screen, "fast");
            click(&mut screen, "Rename route fast");
            type_into(&mut screen, "Logical model name", "faster");
            click(&mut screen, "Accept name");
        }
        click(&mut screen, "Save routing");
        let save = typed_save(&mut screen);
        screen.state_mut().feature.reset();
        for action in asked(&mut screen) {
            match query_of(&action) {
                Query::Settings(SettingsQuery::GetSettingsSnapshot {}) => {
                    answer(&mut screen, action.tag, snapshot_reply('e', DOCUMENT, None));
                }
                Query::Settings(SettingsQuery::GetSettingsOperation { operation_id }) => {
                    assert_eq!(operation_id, save.operation_id());
                    answer(
                        &mut screen,
                        action.tag,
                        FeatureReply::Query(Err(
                            FeatureError::new("operation not found").with_code(ErrorCode::NotFound)
                        )),
                    );
                }
                Query::Settings(SettingsQuery::GetFeatureSettings {}) => {
                    answer(
                        &mut screen,
                        action.tag,
                        super::tests::feature_view('a', true),
                    );
                }
                other => panic!("unexpected query {other:?}"),
            }
        }
        screen.get_by_label(UNCONFIRMED);
        assert!(disabled(&screen, "Delete route faster"));

        assert!(view_query(&asked(&mut screen)).is_none());
        reread_settings(&mut screen);
        answer_view(&mut screen, bindings_view('f'));
        assert!(screen.query_by_label(UNCONFIRMED).is_none());
        assert!(disabled(&screen, "Delete route faster"));
        assert!(screen.query_by_label("Delete route").is_none());
        assert!(asked(&mut screen).is_empty());
        let modal = settings(&mut screen).modal.as_mut().unwrap();
        assert!(
            modal
                .delete_route(if new { "new-route" } else { "fast" })
                .is_none()
        );
        assert!(modal.dirty());
    }
}

fn delete_prompt_in(screen: &mut Harness<'static, Screen>, key: &str) -> String {
    let model = &settings(screen)
        .modal
        .as_ref()
        .and_then(|modal| modal.routing.as_ref())
        .expect("seeded")
        .model;
    super::routing::delete_prompt_of(model, key)
}

// Given: routes that a role names explicitly in the settings file, that only a role's own name
//        reaches, and that nothing uses there
// When: the deletion of each is asked for
// Then: the confirmation says what the file shown here holds and that the core's refusal depends
//       on the effective settings (included files counted), never that it will or will not refuse
#[test]
fn the_delete_confirmation_does_not_claim_more_than_the_settings_file_shows() {
    let mut screen = loaded_with(DOCUMENT, None);
    let mut view = bindings_view('a');
    let mut planner = view_route("planner", vec![candidate("local", None, ModelKind::Chat)]);
    planner.implicit_users = vec!["roles.planner".into()];
    view.routes.push(planner);
    view.routes.push(slow_route());
    open_with(&mut screen, "Routing", view);
    for (route, said) in [
        (
            "fast",
            "Delete route fast? In the settings file, Explorer name it explicitly: if the effective settings (included files counted) still do, the core refuses to delete it (unknown route).",
        ),
        (
            "planner",
            "Delete route planner? In the settings file no role names it explicitly, but Planner reach it by their own name and will have no route. Included settings files are not checked here",
        ),
        (
            "slow",
            "Delete route slow? In the settings file nothing uses it. Included settings files are not checked here",
        ),
    ] {
        let prompt = delete_prompt_in(&mut screen, route);
        assert!(prompt.starts_with(said), "{prompt}");
        assert!(prompt.to_lowercase().contains("included"), "{prompt}");
        assert!(!prompt.contains("Nothing uses it"), "{prompt}");
        open_route(&mut screen, route);
        click(&mut screen, &format!("Delete route {route}"));
        screen.get_by_label("Delete route");
        click(&mut screen, "Cancel");
    }
}

// Given: a saved route renamed in the draft and not saved
// When: its deletion is asked for and confirmed
// Then: the confirmation names the saved route, which is what is sent and checked, and says the
//       typed name is not used
#[test]
fn the_delete_confirmation_names_the_saved_route_not_an_unsaved_rename() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    open_route(&mut screen, "fast");
    click(&mut screen, "Rename route fast");
    type_into(&mut screen, "Logical model name", "faster");
    click(&mut screen, "Accept name");
    let prompt = delete_prompt_in(&mut screen, "fast");
    assert!(
        prompt.starts_with("Delete route fast? (the unsaved name faster is not used)"),
        "{prompt}"
    );
    click(&mut screen, "Delete route faster");
    click(&mut screen, "Delete route");
    let SettingsCommand::DeleteRoute(sent) = typed_save(&mut screen) else {
        panic!("a route deletion was expected");
    };
    assert_eq!(sent.name, "fast");
}

// Given: a Re-read whose refresh was sent, and a reconnect before its end was seen
// When: asking the core about that operation is refused for a reason other than NotFound
// Then: the footer shows that reason, not only the general warning
#[test]
fn a_reread_whose_operation_cannot_be_asked_about_shows_the_core_error() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    add_route(&mut screen, "slow");
    click(&mut screen, "Save routing");
    let save = typed_save(&mut screen);
    end(&mut screen, &save, OperationState::Ready);
    let (tag, _) = view_query(&asked(&mut screen)).unwrap();
    answer(
        &mut screen,
        tag,
        FeatureReply::Query(Err(FeatureError::new("the query failed"))),
    );
    click(&mut screen, "Re-read settings");
    let refresh = typed_save(&mut screen);
    screen.state_mut().feature.reset();
    for action in asked(&mut screen) {
        match query_of(&action) {
            Query::Settings(SettingsQuery::GetSettingsSnapshot {}) => {
                answer(&mut screen, action.tag, snapshot_reply('e', DOCUMENT, None));
            }
            Query::Settings(SettingsQuery::GetSettingsOperation { operation_id }) => {
                assert_eq!(operation_id, refresh.operation_id());
                answer(
                    &mut screen,
                    action.tag,
                    FeatureReply::Query(Err(
                        FeatureError::new("the core is stopping").with_code(ErrorCode::Busy)
                    )),
                );
            }
            Query::Settings(SettingsQuery::GetFeatureSettings {}) => {
                answer(
                    &mut screen,
                    action.tag,
                    super::tests::feature_view('a', true),
                );
            }
            other => panic!("unexpected query {other:?}"),
        }
    }
    screen.get_by_label_contains("the core is stopping");
    screen.get_by_label_contains(UNCONFIRMED);
    assert!(!disabled(&screen, "Re-read settings"));
}

#[test]
fn losing_the_post_ready_read_ends_confirmation_without_retry() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    add_route(&mut screen, "slow");
    click(&mut screen, "Save routing");
    let save = typed_save(&mut screen);
    end(&mut screen, &save, OperationState::Ready);
    let (lost, _) = view_query(&asked(&mut screen)).unwrap();

    screen.state_mut().feature.reset();
    answer_snapshot(&mut screen, 'e', DOCUMENT);
    let mut written = bindings_view('e');
    written.routes.push(slow_route());
    answer_view_at(&mut screen, lost, written);
    screen.get_by_label(UNCONFIRMED);
    screen.get_by_label("● 1 route unsaved");
    assert!(asked(&mut screen).is_empty());
}

// Given: a modal whose view was asked for and not answered, closed and opened again
// When: the answer to the first ask arrives before the answer to the second
// Then: it is not adopted, as the profile it names is not the one the new modal asked for
#[test]
fn a_view_asked_by_a_closed_modal_does_not_seed_the_one_opened_next() {
    let mut screen = loaded_with(DOCUMENT, None);
    super::tests::open_modal(&mut screen, "Routing");
    let (old, _) = view_query(&asked(&mut screen)).expect("the view is asked for");
    screen.key_press(egui::Key::Escape);
    screen.run();
    assert!(settings(&mut screen).modal_tab().is_none());
    super::tests::open_modal(&mut screen, "Routing");
    let (new, _) = view_query(&asked(&mut screen)).expect("asked again");
    assert_ne!(old, new);
    let mut night = bindings_view('a');
    night.profile = "night".into();
    night.profiles = vec!["default".into(), "night".into()];
    answer(
        &mut screen,
        old,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::BindingSettings(
            Box::new(night),
        )))),
    );
    screen.run();
    assert!(
        settings(&mut screen)
            .modal
            .as_ref()
            .is_some_and(|modal| modal.routing.is_none()),
        "the closed modal's answer seeds nothing"
    );
    answer(
        &mut screen,
        new,
        FeatureReply::Query(Ok(QueryReply::Settings(SettingsReply::BindingSettings(
            Box::new(bindings_view('a')),
        )))),
    );
    screen.run();
    let routing = settings(&mut screen)
        .modal
        .as_ref()
        .and_then(|modal| modal.routing.as_ref())
        .expect("seeded by its own answer");
    assert_eq!(routing.bindings.profile(), "default");
}

// Given: a route save in flight when its modal is discarded and closed, and a new modal open
// When: the save's end arrives
// Then: the new modal is not made to wait for a view, as the save was not its
#[test]
fn the_end_of_a_save_of_a_closed_modal_does_not_hold_the_new_one() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    add_route(&mut screen, "slow");
    click(&mut screen, "Save routing");
    let save = typed_save(&mut screen);
    settings(&mut screen).close_modal();
    screen.run();
    open_modal(&mut screen, "Routing");
    end(&mut screen, &save, OperationState::Ready);
    assert!(!disabled(&screen, "Profile menu"));
    assert!(
        asked(&mut screen)
            .iter()
            .all(|action| view_query(std::slice::from_ref(action)).is_none())
    );
}

// Given: a role saved whose end is seen and whose view is not here yet
// When: Discard is pressed, by the button and by the handler the button calls
// Then: it is off and does nothing: what shows as unsaved is still the value the save wrote,
//       and the view that arrives makes it clean
#[test]
fn discard_is_off_while_the_view_of_a_save_is_awaited() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Agent roles");
    pick_role(&mut screen, "Explorer");
    edit_selected_role(&mut screen);
    click(&mut screen, "Save role");
    let save = typed_save(&mut screen);
    end(&mut screen, &save, OperationState::Ready);
    assert!(disabled(&screen, "Discard"));
    click(&mut screen, "Discard");
    settings(&mut screen)
        .modal
        .as_mut()
        .unwrap()
        .discard_edits();
    screen.run();
    screen.get_by_label("● Unsaved changes: Explorer");
    let mut written = bindings_view('e');
    written.roles[1].binding.generation.temperature = Some("0.5".into());
    answer_view(&mut screen, written);
    assert!(screen.query_by_label_contains("Unsaved").is_none());
    assert!(!disabled(&screen, "Profile menu"));
    let modal = settings(&mut screen).modal.as_ref().unwrap();
    let roles = &modal.roles.as_ref().unwrap().model;
    let (binding, _) = roles.role_wire(
        ROLES
            .iter()
            .find(|role| role.address == "explorer")
            .unwrap(),
    );
    assert_eq!(binding.generation.temperature.as_deref(), Some("0.5"));
}

/// [`bindings_view`] with `local` able to carry the fast tier (as the core judges an adapter
/// that sends `service_tier` without a catalog, and, for a Custom provider, one whose settings have
/// turned Fast on: `fast_not_enabled` is false) and `fast` holding `candidates`.
fn fast_capable(letter: char, candidates: Vec<RouteCandidateView>) -> BindingSettingsView {
    let mut view = bindings_view(letter);
    view.providers[0].attributes = workbench_protocol::model_attributes::AttributeReach {
        fast: true,
        catalog: false,
        fast_not_enabled: false,
    };
    view.routes[0].candidates = candidates;
    view
}

fn speed_of(screen: &Harness<'static, Screen>, row: usize, value: &str) -> (bool, bool) {
    let label = format!("fast candidate {row} speed {value}");
    let node = screen.get_by_label(&label);
    let node = node.accesskit_node();
    (
        node.toggled() == Some(egui::accesskit::Toggled::True),
        node.is_disabled(),
    )
}

// Given: the route `fast` with one candidate, on a profile whose adapter carries the fast tier
// When: the candidate is duplicated, the copy is set to Fast, and the route is saved; then the
//       view that holds the save arrives
// Then: the save sends the same model twice, standard then fast (two fallback members), and
//       nothing else; Daybreak and Ultrafast are not offered by this profile; after the view
//       the two rows show what was saved and nothing is unsaved
#[test]
fn the_same_model_in_two_rows_with_other_speeds_is_saved_and_shown_again() {
    use workbench_protocol::model_attributes::ModelSpeed;
    let mut screen = loaded_with(DOCUMENT, None);
    let one = vec![candidate("local", None, ModelKind::Chat)];
    open_with(&mut screen, "Routing", fast_capable('a', one));
    open_route(&mut screen, "fast");
    assert_eq!(speed_of(&screen, 1, "Standard"), (true, false));
    assert_eq!(speed_of(&screen, 1, "Fast"), (false, false));
    assert!(
        screen
            .query_by_label("fast candidate 1 speed Ultrafast")
            .is_none()
    );
    let blue = screen.query_by_label("fast candidate 1 Daybreak Blue");
    assert!(blue.is_none(), "no Daybreak on this adapter");

    click(&mut screen, "Duplicate candidate 1");
    click(&mut screen, "fast candidate 2 speed Fast");
    assert_eq!(speed_of(&screen, 1, "Fast"), (false, false));
    assert_eq!(speed_of(&screen, 2, "Fast"), (true, false));

    click(&mut screen, "Save routing");
    let save = typed_routing(&mut screen);
    assert_eq!(edited(&save), [(Some("fast"), "fast")]);
    let speeds: Vec<_> = save.edits[0]
        .candidates
        .iter()
        .map(|c| (c.provider_profile.as_str(), c.model.as_deref(), c.speed))
        .collect();
    assert_eq!(
        speeds,
        vec![
            ("local", None, ModelSpeed::Standard),
            ("local", None, ModelSpeed::Fast)
        ]
    );
    assert!(
        save.edits[0]
            .candidates
            .iter()
            .all(|c| c.daybreak.is_default())
    );

    end(
        &mut screen,
        &SettingsCommand::SaveRouting(save.clone()),
        OperationState::Ready,
    );
    let saved: Vec<RouteCandidateView> = save.edits[0]
        .candidates
        .iter()
        .map(|c| RouteCandidateView {
            speed: c.speed,
            ..candidate("local", None, ModelKind::Chat)
        })
        .collect();
    answer_view(&mut screen, fast_capable('e', saved));
    assert_eq!(speed_of(&screen, 1, "Standard"), (true, false));
    assert_eq!(speed_of(&screen, 2, "Fast"), (true, false));
    assert!(
        settings(&mut screen)
            .modal
            .as_ref()
            .and_then(|modal| modal.routing.as_ref())
            .is_some_and(|routing| routing.model.dirty_routes().is_empty()),
        "the save is confirmed"
    );
}

/// [`fast_capable`] for a Custom provider whose settings have not turned Fast on.
fn fast_not_enabled(letter: char, candidates: Vec<RouteCandidateView>) -> BindingSettingsView {
    let mut view = fast_capable(letter, candidates);
    view.providers[0].attributes.fast_not_enabled = true;
    view
}

// Given: a Custom provider that can send the tier but has not turned Fast on, and a route that
//        does not use Fast
// When: the route is opened
// Then: no speed choice is drawn at all, so Fast cannot be picked
#[test]
fn a_custom_provider_without_fast_enabled_offers_no_fast() {
    let mut screen = loaded_with(DOCUMENT, None);
    let one = vec![candidate("local", None, ModelKind::Chat)];
    open_with(&mut screen, "Routing", fast_not_enabled('a', one));
    open_route(&mut screen, "fast");
    assert!(
        screen
            .query_by_label("fast candidate 1 speed Fast")
            .is_none()
    );
    assert!(
        screen
            .query_by_label("fast candidate 1 speed Standard")
            .is_none()
    );
}

// Given: a saved Fast on a Custom provider that has not turned Fast on
// When: the route is opened, the Fast row is duplicated and the route is saved
// Then: the saved Fast stays selected, it is marked as not enabled, and the save sends it
//       unchanged
#[test]
fn a_saved_custom_fast_is_kept_with_a_not_enabled_mark() {
    use workbench_protocol::model_attributes::ModelSpeed;
    let mut screen = loaded_with(DOCUMENT, None);
    let rows = vec![
        candidate("local", None, ModelKind::Chat),
        RouteCandidateView {
            speed: ModelSpeed::Fast,
            ..candidate("local", None, ModelKind::Chat)
        },
    ];
    open_with(&mut screen, "Routing", fast_not_enabled('a', rows));
    open_route(&mut screen, "fast");
    assert_eq!(speed_of(&screen, 2, "Fast"), (true, false));
    screen.get_by_label_contains("Fast not enabled");

    click(&mut screen, "Duplicate candidate 2");
    click(&mut screen, "Save routing");
    let save = typed_routing(&mut screen);
    let speeds: Vec<_> = save.edits[0].candidates.iter().map(|c| c.speed).collect();
    assert_eq!(
        speeds,
        vec![ModelSpeed::Standard, ModelSpeed::Fast, ModelSpeed::Standard],
        "the saved Fast stays; the copy of it starts without the value it is not offered"
    );
}

fn worker_review_view(models: &[&str], review: &[&str]) -> BindingSettingsView {
    let mut view = bindings_view('a');
    let worker = view
        .roles
        .iter_mut()
        .find(|role| role.role == "worker")
        .expect("the worker role");
    worker.binding = view_role("worker", models).binding;
    worker.binding.review_models = view_role("worker", review).binding.models;
    view
}

// Given: a Worker whose final-review chain shares the route `fast` with its model chain
// When: the Worker is picked, edited and saved
// Then: the screen warns about the shared route without blocking anything, and the save sends
//       both chains exactly as they are
#[test]
fn a_review_route_shared_with_the_worker_chain_warns_without_blocking_the_save() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(
        &mut screen,
        "Agent roles",
        worker_review_view(&["fast"], &["fast"]),
    );
    pick_role(&mut screen, "Worker");
    screen.get_by_label_contains("is also in this Worker's model chain");
    assert!(
        screen
            .query_all_by_label_contains("Review route shared")
            .count()
            >= 1,
        "the shared route is flagged"
    );

    edit_selected_role(&mut screen);
    assert!(!disabled(&screen, "Save role"));
    click(&mut screen, "Save role");
    let SettingsCommand::SaveRoleBinding(sent) = typed_save(&mut screen) else {
        panic!("a role save was expected");
    };
    assert_eq!(sent.role, "worker");
    assert_eq!(sent.binding.models[0].route, "fast");
    assert_eq!(sent.binding.review_models[0].route, "fast");
}

// Given: a Worker whose final-review chain names another route than its model chain
// When: the Worker is picked
// Then: no shared-route warning is shown
#[test]
fn a_distinct_review_route_shows_no_warning() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(
        &mut screen,
        "Agent roles",
        worker_review_view(&["fast"], &["slow"]),
    );
    pick_role(&mut screen, "Worker");
    assert!(
        screen
            .query_by_label_contains("is also in this Worker's model chain")
            .is_none()
    );
    assert_eq!(
        screen
            .query_all_by_label_contains("Review route shared")
            .count(),
        0
    );
}

// Given: a provider delete that the core refused as stale, and a replacement of the cut under way
//        when the refusal arrives
// When: the passes run during the replacement, then after the install
// Then: no re-read of the file is asked meanwhile (it would be refused as a lost connection);
//       exactly one is asked after the install
#[test]
fn the_re_read_after_a_stale_refusal_waits_for_the_install_and_is_asked_once() {
    let mut screen = loaded_with(DOCUMENT, None);
    super::tests::open_modal(&mut screen, "Providers");
    screen.get_by_label("Delete provider").click();
    screen.run();
    click(&mut screen, "Delete");
    let sent = asked(&mut screen);
    let SettingsCommand::DeleteProvider(delete) = settings_command(&sent[0]).clone() else {
        panic!("a provider delete was expected");
    };
    let refreshes = |asked: &[crate::core_client::features::FeatureAction]| {
        asked
            .iter()
            .filter(|action| {
                matches!(
                    &action.request,
                    FeatureRequest::Command(Command::Settings(SettingsCommand::RefreshSettings(_)))
                )
            })
            .count()
    };
    screen.state_mut().reads_held = true;
    screen.state_mut().feature.event(&UiEvent::Settings(
        SettingsEvent::SettingsOperationCompleted {
            operation: view(
                &delete.operation_id,
                SettingsOperationKind::DeleteProvider,
                OperationState::Failed {
                    code: ErrorCode::StaleRevision,
                },
            ),
        },
    ));
    screen.run();
    for _ in 0..3 {
        let during = asked(&mut screen);
        assert_eq!(refreshes(&during), 0, "asked during the replacement");
    }

    screen.state_mut().reads_held = false;
    let after = asked(&mut screen);
    assert_eq!(refreshes(&after), 1);
    assert_eq!(refreshes(&asked(&mut screen)), 0, "asked twice");
}

// Given: an Explorer whose chain has two routes
// When: its stage choices are looked at, the first is set to move on, and the role is saved
// Then: every stage but the last offers Wait and Move, the last cannot move on and says runs wait
//       there, and the save carries the first stage's choice with the last left at its default
#[test]
fn each_stage_but_the_last_can_move_on_and_the_choice_is_saved() {
    let mut screen = loaded_with(DOCUMENT, None);
    let mut view = bindings_view('a');
    view.roles[1]
        .binding
        .models
        .push(workbench_protocol::namespaces::settings::ChainEntry {
            preset: None,
            route: "fast".into(),
            reasoning_effort: None,
            when_unavailable: Default::default(),
        });
    super::tests::open_modal(&mut screen, "Agent roles");
    answer_view(&mut screen, view);
    pick_role(&mut screen, "Explorer");
    assert_eq!(
        screen
            .query_all_by_label_contains("move to next pool")
            .count(),
        2
    );
    assert_eq!(
        screen
            .query_all_by_label("Last route: runs wait here.")
            .count(),
        1,
        "only the last stage says it waits"
    );
    let first = screen
        .query_all_by_label_contains("move to next pool")
        .next()
        .unwrap();
    first.scroll_to_me();
    screen.run();
    screen
        .query_all_by_label_contains("move to next pool")
        .next()
        .unwrap()
        .click();
    screen.run();
    click(&mut screen, "Save role");
    let SettingsCommand::SaveRoleBinding(roles) = typed_save(&mut screen) else {
        panic!("a role save was expected");
    };
    let stages: Vec<_> = roles
        .binding
        .models
        .iter()
        .map(|entry| entry.when_unavailable)
        .collect();
    assert_eq!(
        stages,
        [
            workbench_protocol::namespaces::settings::ChainWhenUnavailable::NextPool,
            workbench_protocol::namespaces::settings::ChainWhenUnavailable::Wait,
        ]
    );
}

// Given: a routing draft with an added route
// When: its save wrote the file but applying it to the running core failed, and the view that
//       holds the write arrives
// Then: the route is adopted as saved (nothing is unsaved, nothing is stale), and the notice says
//       the apply failed instead of calling it applied
#[test]
fn a_routing_save_whose_apply_failed_is_saved_but_never_called_applied() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    add_route(&mut screen, "slow");
    click(&mut screen, "Save routing");
    let command = SettingsCommand::SaveRouting(typed_routing(&mut screen));
    let mut ended = view(
        command.operation_id(),
        command.kind(),
        OperationState::Failed {
            code: ErrorCode::Internal,
        },
    );
    ended.revision = Some(revision('e'));
    ended.message = Some("the project did not load".into());
    screen.state_mut().feature.event(&UiEvent::Settings(
        SettingsEvent::SettingsOperationCompleted { operation: ended },
    ));
    screen.run();
    let mut written = bindings_view('e');
    written.routes.push(slow_route());
    answer_view(&mut screen, written);
    screen.run();

    assert!(
        screen
            .query_by_label_contains("Saved, but applying it to the running core failed")
            .is_some()
    );
    assert!(
        screen
            .query_by_label_contains("Applied to the running core.")
            .is_none()
    );
    assert!(screen.query_by_label(STALE_DRAFT).is_none());
    assert!(screen.query_by_label_contains("Unsaved").is_none());
}

// Given: a core that offers the learning categories, with the extraction model already saved
// When: the Agent roles tab is drawn, a review model is picked, and the role is saved
// Then: the self-improvement section shows both models, the save names the Reviewer with the
//       picked route, and the learning categories are not also listed as overrides
#[test]
fn the_self_improvement_section_shows_and_saves_both_learning_models() {
    let mut view = routes_view('a');
    for (address, category, chain) in [
        ("worker", "lesson", &["fast"][..]),
        ("reviewer", "lesson_review", &[][..]),
    ] {
        let role = view
            .roles
            .iter_mut()
            .find(|role| role.role == address)
            .unwrap();
        role.categories = vec![CategoryBinding {
            category: category.into(),
            binding: view_role(address, chain).binding,
        }];
    }
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Agent roles", view);
    for label in ["Lesson extraction route", "Lesson review route"] {
        screen.get_by_label(label).scroll_to_me();
        screen.run();
    }
    assert_eq!(
        screen
            .get_by_label("Lesson extraction route")
            .value()
            .as_deref(),
        Some("fast")
    );
    assert_eq!(
        screen
            .get_by_label("Lesson review route")
            .value()
            .as_deref(),
        Some("Default (Reviewer)")
    );
    assert!(
        screen
            .query_by_label("Add Lesson extraction route fallback")
            .is_none()
    );

    click(&mut screen, "Lesson review route");
    screen.get_by_label("slow").click();
    screen.run();
    assert!(
        screen
            .query_by_label("Edit category lesson_review")
            .is_none()
    );
    click(&mut screen, "Save role");
    let SettingsCommand::SaveRoleBinding(roles) = typed_save(&mut screen) else {
        panic!("a role save was expected");
    };
    assert_eq!(roles.role, "reviewer");
    let saved: Vec<_> = roles
        .categories
        .iter()
        .map(|c| (c.category.as_str(), c.binding.models[0].route.as_str()))
        .collect();
    assert_eq!(saved, [("lesson_review", "slow")]);
}

fn handle_at(screen: &mut Harness<'static, Screen>, name: &str) -> egui::Rect {
    screen.get_by_label(&format!("Reorder {name}")).rect()
}

/// Picks up the handle of `name` and holds it at `to`, without releasing.
fn hold(screen: &mut Harness<'static, Screen>, name: &str, to: egui::Pos2) {
    let from = handle_at(screen, name).center();
    screen.hover_at(from);
    screen.step();
    screen.drag_at(from);
    screen.step();
    screen.hover_at(to);
    screen.step();
}

fn drag_to(screen: &mut Harness<'static, Screen>, name: &str, to: egui::Pos2) {
    hold(screen, name, to);
    screen.drop_at(to);
    screen.step();
    screen.run();
}

/// Saves what is drawn when `EVORCH_GUI_CAPTURE_DIR` names a directory (for review).
fn capture(screen: &mut Harness<'static, Screen>, name: &str) {
    if let Ok(dir) = std::env::var("EVORCH_GUI_CAPTURE_DIR") {
        let path = std::path::Path::new(&dir).join(format!("{name}.png"));
        screen.render().unwrap().save(path).unwrap();
    }
}

fn route_models(screen: &mut Harness<'static, Screen>) -> Vec<String> {
    let modal = settings(screen).modal.as_ref().expect("the modal");
    let routing = modal.routing.as_ref().expect("the routing draft");
    routing.model.routes["fast"]
        .iter()
        .map(|candidate| candidate.model.clone().unwrap_or_default())
        .collect()
}

// Given: a route of three candidates
// When: their handles are dragged within the list, out of it, under Escape and by touch, then
//       moved by the keyboard, and the route is saved
// Then: a drop in the list inserts the candidate there and the others keep their order; a drop
//       outside or a cancelled drag changes nothing; the save carries the order shown
#[test]
fn candidates_are_reordered_by_their_handles() {
    let mut screen = loaded_with(DOCUMENT, None);
    screen.set_size(egui::vec2(1100.0, 800.0));
    let mut view = bindings_view('a');
    view.providers = vec![view_provider(
        "local",
        ProviderKind::OpenaiCompatible,
        "a",
        &[
            ("a", ModelKind::Chat),
            ("b", ModelKind::Chat),
            ("c", ModelKind::Chat),
        ],
        false,
    )];
    view.routes[0].candidates = ["a", "b", "c"]
        .map(|model| candidate("local", Some(model), ModelKind::Chat))
        .to_vec();
    open_with(&mut screen, "Routing", view);
    open_route(&mut screen, "fast");
    screen.get_by_label("Reorder candidate 3").scroll_to_me();
    screen.run();
    assert!(screen.query_by_label_contains("Move candidate").is_none());
    let top = |screen: &mut Harness<'static, Screen>| handle_at(screen, "candidate 1").center_top();
    let bottom =
        |screen: &mut Harness<'static, Screen>| handle_at(screen, "candidate 3").center_bottom();

    let outside = egui::pos2(5.0, 5.0);
    drag_to(&mut screen, "candidate 1", outside);
    assert_eq!(route_models(&mut screen), ["a", "b", "c"], "outside");

    let end = bottom(&mut screen);
    hold(&mut screen, "candidate 1", end);
    capture(&mut screen, "routing_reorder_mid_drag");
    screen.key_press(egui::Key::Escape);
    screen.step();
    screen.drop_at(end);
    screen.run();
    assert_eq!(route_models(&mut screen), ["a", "b", "c"], "cancelled");

    // A touch the system cancels sends no release, only `PointerGone`; a tap follows.
    hold(&mut screen, "candidate 1", end);
    screen.event(egui::Event::Touch {
        device_id: egui::TouchDeviceId(1),
        id: egui::TouchId(1),
        phase: egui::TouchPhase::Cancel,
        pos: end,
        force: None,
    });
    screen.event(egui::Event::PointerGone);
    screen.run();
    assert!(screen.ctx.dragged_id().is_none(), "the drag ended");
    screen.hover_at(end);
    screen.drag_at(end);
    screen.step();
    screen.drop_at(end);
    screen.run();
    assert_eq!(route_models(&mut screen), ["a", "b", "c"], "touch cancel");
    screen.get_by_label("Reorder candidate 1");
    capture(&mut screen, "routing_reorder_handles");

    drag_to(&mut screen, "candidate 1", end);
    assert_eq!(route_models(&mut screen), ["b", "c", "a"], "first to last");
    let start = top(&mut screen);
    drag_to(&mut screen, "candidate 3", start);
    assert_eq!(route_models(&mut screen), ["a", "b", "c"], "last to first");
    let above_third = handle_at(&mut screen, "candidate 3").center_top();
    drag_to(&mut screen, "candidate 1", above_third);
    assert_eq!(
        route_models(&mut screen),
        ["b", "a", "c"],
        "into the middle"
    );

    hold(&mut screen, "candidate 1", end);
    screen.drop_at(end);
    screen.remove_cursor();
    screen.step();
    screen.run();
    assert_eq!(route_models(&mut screen), ["a", "c", "b"], "touch release");

    screen.get_by_label("Reorder candidate 1").focus();
    screen.run();
    screen.key_press(egui::Key::ArrowDown);
    screen.run();
    assert_eq!(route_models(&mut screen), ["c", "a", "b"]);
    screen.key_press(egui::Key::ArrowDown);
    screen.run();
    assert_eq!(route_models(&mut screen), ["c", "b", "a"], "focus follows");

    click(&mut screen, "Save routing");
    let save = typed_routing(&mut screen);
    let sent: Vec<_> = save.edits[0]
        .candidates
        .iter()
        .map(|candidate| candidate.model.as_deref())
        .collect();
    assert_eq!(sent, [Some("c"), Some("b"), Some("a")]);
}

// Given: a Worker with a model chain of three routes and a final-review chain of two
// When: a fallback is dragged above the head, the head onto the other chain, and the role saved
// Then: the chain takes the new order, a drop on the other chain changes neither, and the save
//       carries the order shown
#[test]
fn role_fallbacks_are_reordered_by_their_handles() {
    let mut screen = loaded_with(DOCUMENT, None);
    screen.set_size(egui::vec2(1100.0, 1600.0));
    let mut view = worker_review_view(&["fast", "slow", "mid"], &["fast", "slow"]);
    view.routes.push(slow_route());
    view.routes.push(view_route(
        "mid",
        vec![candidate("local", None, ModelKind::Chat)],
    ));
    open_with(&mut screen, "Agent roles", view);
    pick_role(&mut screen, "Worker");
    // The middle entry is scrolled to, so that both ends of the chain are in view.
    screen
        .get_by_label("Reorder Role route fallback 1")
        .scroll_to_me();
    screen.run();
    assert!(screen.query_by_label("Move Role route up").is_none());

    let head = handle_at(&mut screen, "Role route").center_top();
    hold(&mut screen, "Role route fallback 2", head);
    capture(&mut screen, "roles_reorder_mid_drag");
    screen.drop_at(head);
    screen.step();
    screen.run();
    capture(&mut screen, "roles_reorder_handles");

    // With the wheel turned while an entry is held, the pane scrolls under it.
    let held = handle_at(&mut screen, "Role route fallback 2").center();
    hold(
        &mut screen,
        "Role route fallback 2",
        held + egui::vec2(0.0, 12.0),
    );
    screen.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        source: egui::MouseWheelSource::Wheel,
        delta: egui::vec2(0.0, -120.0),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
    });
    screen.run_steps(10);
    let scrolled = handle_at(&mut screen, "Role route fallback 2").center();
    assert!(scrolled.y < held.y - 60.0, "{held:?} {scrolled:?}");
    let other = handle_at(&mut screen, "Final-review route").center_bottom();
    screen.hover_at(other);
    screen.step();
    screen.drop_at(other);
    screen.run();

    click(&mut screen, "Save role");
    let SettingsCommand::SaveRoleBinding(sent) = typed_save(&mut screen) else {
        panic!("a role save was expected");
    };
    let routes = |chain: &[workbench_protocol::namespaces::settings::ChainEntry]| {
        chain
            .iter()
            .map(|entry| entry.route.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(routes(&sent.binding.models), ["mid", "fast", "slow"]);
    assert_eq!(routes(&sent.binding.review_models), ["fast", "slow"]);
}

const GENERATE: &str = "Generate from models.dev…";
const PROPOSED: &str = "maker/k3:standard";

fn generated_preview(prepare_id: &OperationId, saved: char) -> GeneratedRoutePreview {
    let route = |name: &str| GeneratedRoute {
        name: name.into(),
        candidates: vec![candidate("local", Some("k3"), ModelKind::Chat).candidate()],
    };
    GeneratedRoutePreview {
        prepare_id: prepare_id.clone(),
        revision: revision(saved),
        profile: None,
        catalog_fetched_at: None,
        proposals: vec![route(PROPOSED), route("maker/other:standard")],
        not_proposed: GeneratedRouteCounts {
            already_grouped: 2,
            several_models_match: 1,
            ..Default::default()
        },
    }
}

/// Answers the read of the preview with `preview`.
fn answer_preview(screen: &mut Harness<'static, Screen>, preview: GeneratedRoutePreview) {
    let sent = asked(screen);
    let tag = sent
        .iter()
        .find(|action| {
            matches!(
                query_of(action),
                Query::Settings(SettingsQuery::GetGeneratedRoutePreview { operation_id })
                    if operation_id == &preview.prepare_id
            )
        })
        .expect("the preview is asked for")
        .tag;
    answer(
        screen,
        tag,
        FeatureReply::Query(Ok(QueryReply::Settings(
            SettingsReply::GeneratedRoutePreview(Box::new(preview)),
        ))),
    );
    screen.run();
}

/// Clicks Generate and answers the preparation with a preview of the revision `saved`.
fn open_proposals(screen: &mut Harness<'static, Screen>, saved: char) -> OperationId {
    click(screen, GENERATE);
    let command = typed_save(screen);
    let SettingsCommand::PrepareGeneratedRoutes(prepare) = &command else {
        panic!("a preparation was expected: {command:?}");
    };
    assert_eq!(prepare.expected_revision, revision('a'));
    assert_eq!(prepare.profile, None);
    let id = prepare.operation_id.clone();
    end(screen, &command, OperationState::Ready);
    answer_preview(screen, generated_preview(&id, saved));
    id
}

// Given: the Routing section
// When: routes are generated, one proposal is selected and added
// Then: nothing is selected at first, only the selected name is sent with the preview it came
//       from, and the panel closes once the view that holds the write is in
#[test]
fn only_the_selected_generated_routes_are_sent_and_the_view_after_the_add_is_awaited() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    let prepare = open_proposals(&mut screen, 'a');
    assert_eq!(screen.query_all_by_label("local · k3").count(), 2);
    screen.get_by_label(
        "Not proposed: 2 already pooled by a route · 1 where a provider has several matching models",
    );
    assert!(disabled(&screen, "Add 0 routes"));

    click(&mut screen, PROPOSED);
    click(&mut screen, "Add 1 route");
    let command = typed_save(&mut screen);
    let SettingsCommand::AddGeneratedRoutes(add) = &command else {
        panic!("an add was expected: {command:?}");
    };
    assert_eq!(add.prepare_id, prepare);
    assert_eq!(add.expected_revision, revision('a'));
    assert_eq!(add.names, [PROPOSED]);

    end(&mut screen, &command, OperationState::Ready);
    let mut written = bindings_view('e');
    written.routes.push(slow_route());
    answer_view(&mut screen, written);

    screen.get_by_label("1 route added from models.dev. Applied to the running core.");
    screen.get_by_label(GENERATE);
    assert!(screen.query_by_label(PROPOSED).is_none());
}

// Given: the proposals, and an add the core refuses
// When: the refusal arrives
// Then: the selection is kept so it can be changed, and the reason is shown
#[test]
fn a_refused_add_keeps_the_selection() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    open_proposals(&mut screen, 'a');
    click(&mut screen, "Select all");
    click(&mut screen, "Add 2 routes");
    let command = typed_save(&mut screen);

    end_with(
        &mut screen,
        &command,
        OperationState::Failed {
            code: ErrorCode::InvalidRequest,
        },
        Some("The selected routes do not fit. Select fewer routes."),
    );

    assert!(
        screen
            .query_by_label_contains("Select fewer routes")
            .is_some()
    );
    assert!(!disabled(&screen, "Add 2 routes"));
}

// Given: an unsaved route
// When: the Routing bar is shown
// Then: routes cannot be generated until the draft is saved or discarded
#[test]
fn routes_are_not_generated_over_an_unsaved_draft() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    assert!(!disabled(&screen, GENERATE));

    add_route(&mut screen, "slow");

    assert!(disabled(&screen, GENERATE));
}

// Given: a preview made from another revision than the screen shows, or no preview at all
// When: it arrives
// Then: nothing can be added from it, and Try again prepares a new one
#[test]
fn an_outdated_or_failed_preparation_offers_only_another_try() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_modal(&mut screen, "Routing");
    open_proposals(&mut screen, 'b');
    screen.get_by_label("The settings changed. Generate the routes again.");
    assert!(screen.query_by_label(PROPOSED).is_none());

    click(&mut screen, "Try again");
    let command = typed_save(&mut screen);
    assert!(matches!(
        command,
        SettingsCommand::PrepareGeneratedRoutes(_)
    ));
    end_with(
        &mut screen,
        &command,
        OperationState::Failed {
            code: ErrorCode::NotFound,
        },
        Some("models.dev data is not available yet. Try again later."),
    );

    assert!(
        screen
            .query_by_label_contains("models.dev data is not available yet")
            .is_some()
    );
    click(&mut screen, "Back to routes");
    screen.get_by_label(GENERATE);
}

// ---- image input warnings ---------------------------------------------------

/// The check of the `default` profile with `fetched` and the given (route, candidate, status).
fn image_check(
    fetched: Option<u64>,
    looker: &[(u16, u16, ImageInputStatus)],
    visual: &[(u16, u16, ImageInputStatus)],
) -> ImageInputCheck {
    let warnings = |list: &[(u16, u16, ImageInputStatus)]| {
        list.iter()
            .map(|&(route, candidate, status)| ImageInputWarning {
                route,
                candidate,
                status,
            })
            .collect()
    };
    ImageInputCheck {
        catalog_fetched_at: fetched,
        multimodal_looker: warnings(looker),
        visual: warnings(visual),
    }
}

/// `bindings_view` with `visual` offered for the Worker, a route reaching an explicit, a default
/// and another provider's model, and a warning for each.
fn warned_view(letter: char, fetched: Option<u64>) -> BindingSettingsView {
    use ImageInputStatus::{ModelsDevNoImage, SettingFalse, Unknown};
    let mut view = bindings_view(letter);
    view.providers.push(view_provider(
        "api",
        ProviderKind::OpenaiCompatible,
        "gpt",
        &[("gpt", ModelKind::Chat)],
        false,
    ));
    view.routes[0].candidates = vec![
        candidate("local", None, ModelKind::Chat),
        candidate("local", Some("m2"), ModelKind::Chat),
        candidate("api", None, ModelKind::Chat),
    ];
    view.roles
        .iter_mut()
        .find(|role| role.role == "worker")
        .expect("the worker")
        .categories = vec![view_category("visual", &[])];
    view.image_input = Some(image_check(
        fetched,
        &[
            (0, 0, Unknown),
            (0, 1, ModelsDevNoImage),
            (0, 2, SettingFalse),
        ],
        &[(0, 1, Unknown)],
    ));
    view
}

const LOOKER_WARNINGS: [&str; 3] = [
    "local/m: image input unknown",
    "local/m2: models.dev lists no image input",
    "api/gpt: image_input = false in this file",
];
const VISUAL_WARNING: &str = "local/m2: image input unknown";
const IMAGE_CHECK_SOURCE: &str = "Image input check of role profile \"default\" in this file, \
     using models.dev data fetched 1970-01-01 00:00 UTC";

// Given: warnings for explicit, default and non-first candidates / When: Agent roles is shown and
// the Worker is picked, then the drafts are edited / Then: the looker row and the visual row show
// the fixed sentences with names from the saved view, whatever the drafts hold
#[test]
fn image_input_warnings_are_shown_under_the_looker_and_visual_rows() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Agent roles", warned_view('a', Some(0)));
    for warning in LOOKER_WARNINGS {
        screen.get_by_label(warning);
    }
    screen.get_by_label(IMAGE_CHECK_SOURCE);
    assert!(screen.query_by_label(VISUAL_WARNING).is_none());

    pick_role(&mut screen, "Worker");
    screen.get_by_label(VISUAL_WARNING);
    assert_eq!(screen.query_all_by_label(IMAGE_CHECK_SOURCE).count(), 2);

    let modal = settings(&mut screen).modal.as_mut().expect("the modal");
    let routing = modal.routing.as_mut().expect("the routing draft");
    let candidates = routing.model.routes.get_mut("fast").expect("the route");
    candidates[0].model = Some("drafted".into());
    let roles = modal.roles.as_mut().expect("the roles draft");
    parts_mut(&mut roles.model.agents, "roles.multimodal_looker")
        .0
        .models = vec![DraftChain::route("drafted")];
    screen.run();
    for warning in LOOKER_WARNINGS.into_iter().chain([VISUAL_WARNING]) {
        screen.get_by_label(warning);
    }
}

// Given: a check made without models.dev data / When: it is shown / Then: the source says so
#[test]
fn an_image_input_check_without_models_dev_data_says_so() {
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Agent roles", warned_view('a', None));
    screen.get_by_label(
        "Image input check of role profile \"default\" in this file; models.dev data not loaded",
    );
}

// Given: a view without warnings / When: the looker and the Worker are shown
// Then: nothing is said about image input
#[test]
fn a_view_without_warnings_says_nothing_about_image_input() {
    let mut view = warned_view('a', Some(0));
    view.image_input = None;
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Agent roles", view);
    pick_role(&mut screen, "Worker");
    screen.get_by_label("Category visual");
    assert!(screen.query_by_label_contains("image input").is_none());
    assert!(screen.query_by_label_contains("Image input").is_none());
}

// Given: as many warnings as one binding can have / When: Agent roles is shown
// Then: every one is shown
#[test]
fn every_image_input_warning_is_shown() {
    let mut view = bindings_view('a');
    view.routes = (0..16)
        .map(|route| {
            let candidates = (0..32)
                .map(|candidate_index| {
                    let model = format!("m{}", route * 32 + candidate_index);
                    candidate("local", Some(&model), ModelKind::Chat)
                })
                .collect();
            view_route(&format!("r{route}"), candidates)
        })
        .collect();
    let warnings: Vec<_> = (0..16)
        .flat_map(|route| (0..32).map(move |index| (route, index, ImageInputStatus::Unknown)))
        .collect();
    view.image_input = Some(image_check(None, &warnings, &[]));
    view.validate().expect("a view the core can send");
    let mut screen = loaded_with(DOCUMENT, None);
    open_with(&mut screen, "Agent roles", view);
    assert_eq!(
        screen
            .query_all_by_label_contains(": image input unknown")
            .count(),
        512
    );
    screen.get_by_label("local/m511: image input unknown");
}

// Given: a roles draft seeded from a view with warnings / When: a later view has none
// Then: the draft holds none
#[test]
fn a_later_view_replaces_the_image_input_warnings() {
    let mut model = Bindings::new(warned_view('a', None)).seed_roles();
    assert!(model.image_input.is_some());
    let mut later = warned_view('b', None);
    later.image_input = None;
    Bindings::new(later).adopt_roles(&mut model, &Default::default(), None);
    assert_eq!(model.image_input, None);
}
