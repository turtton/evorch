//! Quota stop rules through real runs: a profile whose applied rule stops it is passed by a new
//! run's first choice, and what a stage does when none of its candidates can take the run
//! (`when_unavailable`) decides whether the run waits, moves on, or fails with the reason.
//!
//! The verdicts are put into the registry directly, as the host does once it has judged a
//! reading, so no quota is fetched here. Like the capacity tests, every wait is event-driven.
use super::*;

const RULE: &str = "stop_at_quota_used_percent = 90";
const MOVE_ON: &str = "when_unavailable = \"next-pool\"";

/// Puts `names` in the stopped state, as the host does for the rules the core applied.
fn stop(world: &World, names: &[&str]) {
    let (version, _) = world.capacity.applied_stop_profiles();
    let stopped = names
        .iter()
        .map(|name| ((*name).to_owned(), "quota 92% ≥ 90%".to_owned()))
        .collect();
    assert!(world.capacity.replace_quota_stops(version, stopped));
}

fn pools(pool_of: &[usize]) -> Layout {
    Layout {
        pool_of: pool_of.to_vec(),
        ..Layout::separate_pools(pool_of.len())
    }
}

fn with_rule(mut layout: Layout, profiles: &[usize]) -> Layout {
    layout
        .profile_lines
        .extend(profiles.iter().map(|profile| (*profile, RULE.to_owned())));
    layout
}

fn moving(mut layout: Layout, pools: &[usize]) -> Layout {
    layout
        .entry_keys
        .extend(pools.iter().map(|pool| (*pool, MOVE_ON.to_owned())));
    layout
}

/// Reads the bus until the run's unavailable diagnostic, and returns its text.
async fn unavailable_detail(world: &mut World) -> String {
    let detail = std::cell::RefCell::new(None);
    world
        .until(|kind| match kind {
            EventKind::Diagnostic(event)
                if event.code == event_bus::event::diagnostic_codes::PROVIDER_UNAVAILABLE =>
            {
                *detail.borrow_mut() = Some(event.detail.clone());
                true
            }
            _ => false,
        })
        .await;
    detail.into_inner().unwrap()
}

// Given: one pool [a, b] with no request limit anywhere and a quota stop rule on a, which is
//        stopped.
// Then: a new run goes to b and a sees no request: the rule alone makes the first choice
//       look further.
#[tokio::test]
async fn a_stopped_head_hands_a_new_run_to_the_next_member_of_its_pool() {
    let mut world = world_laid_out(
        vec![vec![answer("a")], vec![answer("b")]],
        &[None, None],
        &[],
        &with_rule(pools(&[0, 0]), &[0]),
    );
    stop(&world, &["a"]);
    let run = world.start("first");
    assert_eq!(world.finished(run).await, AgentRunPhase::Done);
    assert_eq!(world.pin_position(run), Some(1));
    assert_eq!(world.chat_requests(0), 0);
    assert_eq!(world.chat_requests(1), 1);
}

// Given: a profile with a rule that is not stopped
// Then: nothing differs: the run goes to the head
#[tokio::test]
async fn a_rule_that_does_not_stop_the_profile_changes_nothing() {
    let mut world = world_laid_out(
        vec![vec![answer("a")], vec![answer("b")]],
        &[None, None],
        &[],
        &with_rule(pools(&[0, 0]), &[0]),
    );
    let run = world.start("first");
    assert_eq!(world.finished(run).await, AgentRunPhase::Done);
    assert_eq!(world.pin_position(run), Some(0));
    assert_eq!(world.chat_requests(1), 0);
}

// Given: two pools, the first one's only profile stopped, and the first stage waiting (the
//        default).
// Then: the run is pinned to that profile and waits, still running, with nothing sent anywhere:
//       the next pool is not a way out of a waiting stage. When the stop lifts, the run is
//       served by its pinned member, and nothing shows it as waiting any more.
#[tokio::test]
async fn a_waiting_stage_with_every_candidate_stopped_holds_the_run_until_the_stop_lifts() {
    let mut world = world_laid_out(
        vec![vec![answer("a")], vec![answer("b")]],
        &[None, None],
        &[],
        &with_rule(pools(&[0, 1]), &[0]),
    );
    stop(&world, &["a"]);
    let run = world.start("first");
    world.quota_waiting(run).await;
    assert_eq!(world.pin_position(run), Some(0));
    assert_eq!(world.capacity.quota_waiting().get("a"), Some(&1));
    let agents = world.runtime.list_agents();
    let shown = agents.iter().find(|agent| agent.run_id == run).unwrap();
    assert_eq!(shown.phase, AgentRunPhase::Running);
    // Reported as the existing provider wait, not as a new kind.
    assert_eq!(
        shown.waiting,
        Some(runtime::WaitingObservation::ProviderCapacity)
    );
    assert_eq!(world.chat_requests(0) + world.chat_requests(1), 0);

    stop(&world, &[]);
    assert_eq!(world.finished(run).await, AgentRunPhase::Done);
    assert_eq!(world.chat_requests(0), 1);
    assert_eq!(world.chat_requests(1), 0);
    assert!(world.capacity.quota_waiting().is_empty());
    assert!(!world.capacity.is_quota_waiting(&run.to_string()));
    let agents = world.runtime.list_agents();
    let shown = agents.iter().find(|agent| agent.run_id == run).unwrap();
    assert_eq!(shown.waiting, None);
}

// Given: a run held back by a quota stop
// When: it is stopped, or cancelled
// Then: it ends without ever sending, and nothing shows it as waiting
#[tokio::test]
async fn a_run_held_back_by_a_quota_stop_ends_on_stop_and_on_cancel() {
    let mut world = world_laid_out(
        vec![vec![answer("a")]],
        &[None],
        &[],
        &with_rule(pools(&[0]), &[0]),
    );
    stop(&world, &["a"]);
    let stopped = world.start("first");
    let cancelled = world.start("second");
    world.quota_waiting(stopped).await;
    world.quota_waiting(cancelled).await;
    assert_eq!(world.capacity.quota_waiting().get("a"), Some(&2));

    world
        .runtime
        .stop(stopped, runtime::StopScope::SelfOnly)
        .unwrap();
    assert_eq!(world.finished(stopped).await, AgentRunPhase::Stopped);
    assert!(!world.capacity.is_quota_waiting(&stopped.to_string()));
    assert_eq!(world.capacity.quota_waiting().get("a"), Some(&1));

    world.runtime.cancel(cancelled).unwrap();
    assert_eq!(world.finished(cancelled).await, AgentRunPhase::Error);
    assert!(world.capacity.quota_waiting().is_empty());
    assert_eq!(world.chat_requests(0), 0);
}

// Given: a run held back, and the rule itself removed by a configuration that is applied
// Then: the stop is gone with its rule: the run wakes and is served by its pinned member
#[tokio::test]
async fn removing_the_rule_releases_a_held_run() {
    let mut world = world_laid_out(
        vec![vec![answer("a")]],
        &[None],
        &[],
        &with_rule(pools(&[0]), &[0]),
    );
    stop(&world, &["a"]);
    let run = world.start("first");
    world.quota_waiting(run).await;
    world.capacity.apply_config(&config_with_rule(""));
    assert_eq!(world.finished(run).await, AgentRunPhase::Done);
    assert_eq!(world.chat_requests(0), 1);
}

// Given: a waiting stage [a, b] with both stopped, and a run held on a, the first
// When: b recovers first, then a
// Then: the run stays on a, whatever b does, and is served by a once a recovers
#[tokio::test]
async fn a_held_run_does_not_move_to_a_member_that_recovers_first() {
    let mut world = world_laid_out(
        vec![vec![answer("a")], vec![answer("b")]],
        &[None, None],
        &[],
        &with_rule(pools(&[0, 0]), &[0, 1]),
    );
    stop(&world, &["a", "b"]);
    let run = world.start("first");
    world.quota_waiting(run).await;
    assert_eq!(world.pin_position(run), Some(0));
    stop(&world, &["a"]);
    stop(&world, &[]);
    assert_eq!(world.finished(run).await, AgentRunPhase::Done);
    assert_eq!(world.chat_requests(0), 1);
    assert_eq!(world.chat_requests(1), 0);
}

// Given: a first stage that says move on whose only profile is stopped, and a next stage with
//        no eligible member (its model is not advertised)
// Then: nothing is open to move to, so the run waits on the first stopped member
#[tokio::test]
async fn a_moving_stage_with_nowhere_to_go_waits_on_its_first_stopped_member() {
    let mut world = world_laid_out(
        vec![vec![answer("a")], vec![answer("b")]],
        &[None, None],
        &[],
        &moving(
            with_rule(
                Layout {
                    pool_of: vec![0, 1],
                    unadvertised: vec![1],
                    ..Layout::separate_pools(0)
                },
                &[0],
            ),
            &[0],
        ),
    );
    stop(&world, &["a"]);
    let run = world.start("first");
    world.quota_waiting(run).await;
    assert_eq!(world.pin_position(run), Some(0));
    stop(&world, &[]);
    assert_eq!(world.finished(run).await, AgentRunPhase::Done);
    assert_eq!(world.chat_requests(0), 1);
    assert_eq!(world.chat_requests(1), 0);
}

// Given: the same pools with the first stage set to move on
// Then: the run is served by the next pool
#[tokio::test]
async fn a_moving_stage_with_every_candidate_stopped_hands_the_run_to_the_next_pool() {
    let mut world = world_laid_out(
        vec![vec![answer("a")], vec![answer("b")]],
        &[None, None],
        &[],
        &moving(with_rule(pools(&[0, 1]), &[0]), &[0]),
    );
    stop(&world, &["a"]);
    let run = world.start("first");
    assert_eq!(world.finished(run).await, AgentRunPhase::Done);
    assert_eq!(world.pin_position(run), Some(1));
    assert_eq!(world.chat_requests(0), 0);
    assert_eq!(world.chat_requests(1), 1);
}

// Given: a moving first stage whose only profile is full (limit 1, its slot held) and a free
//        second pool
// Then: the run goes to the next pool (a waiting stage waits instead, as the capacity tests show)
#[tokio::test]
async fn a_moving_stage_with_every_candidate_full_hands_the_run_to_the_next_pool() {
    let mut world = world_laid_out(
        vec![vec![answer("a")], vec![answer("b")]],
        &[Some(1), None],
        &[],
        &moving(pools(&[0, 1]), &[0]),
    );
    let _occupant = world.capacity.try_acquire("a").unwrap();
    let run = world.start("first");
    assert_eq!(world.finished(run).await, AgentRunPhase::Done);
    assert_eq!(world.pin_position(run), Some(1));
    assert_eq!(world.chat_requests(0), 0);
}

// Given: a waiting stage [a stopped, b full] and a free next pool c
// Then: the run waits on b, the full one, and is served by it when its slot frees; c never sees it
#[tokio::test]
async fn a_waiting_stage_with_a_full_and_a_stopped_candidate_waits_for_the_full_one() {
    let mut world = world_laid_out(
        vec![vec![answer("a")], vec![answer("b")], vec![answer("c")]],
        &[None, Some(1), None],
        &[],
        &with_rule(pools(&[0, 0, 1]), &[0]),
    );
    stop(&world, &["a"]);
    let occupant = world.capacity.try_acquire("b").unwrap();
    let run = world.start("first");
    world.waiting(run).await;
    assert_eq!(world.pin_position(run), Some(1));
    assert_eq!(world.chat_requests(2), 0);
    drop(occupant);
    assert_eq!(world.finished(run).await, AgentRunPhase::Done);
    assert_eq!(world.chat_requests(1), 1);
    assert_eq!(world.chat_requests(0) + world.chat_requests(2), 0);
}

// Given: the only (so last) stage says move on, and its profile is stopped
// Then: it waits like any last stage, instead of being sent to a: served once the stop lifts
#[tokio::test]
async fn a_last_stage_that_says_move_on_still_waits() {
    let mut world = world_laid_out(
        vec![vec![answer("a")]],
        &[None],
        &[],
        &moving(with_rule(pools(&[0]), &[0]), &[0]),
    );
    stop(&world, &["a"]);
    let run = world.start("first");
    world.quota_waiting(run).await;
    assert_eq!(world.chat_requests(0), 0);
    stop(&world, &[]);
    assert_eq!(world.finished(run).await, AgentRunPhase::Done);
    assert_eq!(world.chat_requests(0), 1);
}

// Given: a stopped profile
// Then: an explicit model selection is admitted and never moved by it
#[tokio::test]
async fn an_explicit_selection_ignores_a_stop() {
    let world = world_laid_out(
        vec![vec![], vec![]],
        &[None, None],
        &[],
        &with_rule(pools(&[0, 0]), &[0]),
    );
    stop(&world, &["a"]);
    let invocation = AgentInvocationContext {
        run_id: "explicit".into(),
        model_preference: Some(runtime::ModelPreference {
            profile: "a".into(),
            model: None,
            reasoning_effort: None,
            speed: Default::default(),
            daybreak: Default::default(),
        }),
        ..Default::default()
    };
    world.model.admit(&invocation, Role::Worker).await.unwrap();
    assert!(
        world
            .model
            .select_initial_provider(&invocation, Role::Worker, false)
            .await
            .unwrap()
            .is_none()
    );
}

// Given: a run that already chose its member, which is then stopped
// Then: its selection is not made again: it stays where it is
#[tokio::test]
async fn a_run_that_chose_keeps_its_member_when_it_is_stopped_later() {
    let world = world_laid_out(
        vec![vec![], vec![]],
        &[None, None],
        &[],
        &with_rule(pools(&[0, 0]), &[0]),
    );
    let invocation = AgentInvocationContext {
        run_id: "chose".into(),
        ..Default::default()
    };
    let first = world
        .model
        .select_initial_provider(&invocation, Role::Worker, false)
        .await
        .unwrap()
        .expect("a new run chooses");
    assert_eq!(world.model.route_pins("chose")[0].position, 0);
    drop(first);
    stop(&world, &["a"]);
    assert!(
        world
            .model
            .select_initial_provider(&invocation, Role::Worker, false)
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(world.model.route_pins("chose")[0].position, 0);
}

// Given: a pool [a, b] whose first profile fails its request (it cannot give the speed asked),
//        and a stop rule on b, which is stopped
// Then: the running run's fallback still reaches b: a stop only steers new runs' first choice
#[tokio::test]
async fn a_fallback_of_a_running_run_may_reach_a_stopped_profile() {
    let mut world = world_laid_out(
        vec![vec![], vec![answer("b")]],
        &[None, None],
        &[],
        &with_rule(
            Layout {
                pool_of: vec![0, 0],
                fast: vec![0],
                ..Layout::separate_pools(0)
            },
            &[1],
        ),
    );
    stop(&world, &["b"]);
    let run = world.start("first");
    assert_eq!(world.finished(run).await, AgentRunPhase::Done);
    assert_eq!(world.fallbacks, 1);
    assert_eq!(world.chat_requests(1), 1);
}

// Given: a stopped head that is also not advertised by its provider (it cannot be validated), and
//        a free member after it
// Then: the run is admitted and served by the member, and the head sees no request
#[tokio::test]
async fn a_stopped_head_that_fails_validation_does_not_refuse_a_run_with_somewhere_to_go() {
    let mut world = world_laid_out(
        vec![vec![answer("a")], vec![answer("b")]],
        &[None, None],
        &[],
        &with_rule(
            Layout {
                pool_of: vec![0, 0],
                unadvertised: vec![0],
                ..Layout::separate_pools(0)
            },
            &[0],
        ),
    );
    stop(&world, &["a"]);
    let run = world.start("first");
    assert_eq!(world.finished(run).await, AgentRunPhase::Done);
    assert_eq!(world.pin_position(run), Some(1));
    assert_eq!(world.chat_requests(0), 0);
    assert_eq!(world.chat_requests(1), 1);
}

// Given: a stopped head that is not advertised, and nothing else eligible (the only member)
// Then: the run ends with the validation error that admission held back, and no inference
//       request reaches any server
#[tokio::test]
async fn a_stopped_head_that_fails_validation_ends_the_run_with_that_error_when_nothing_else_is_eligible()
 {
    let mut world = world_laid_out(
        vec![vec![answer("a")]],
        &[None],
        &[],
        &with_rule(
            Layout {
                pool_of: vec![0],
                unadvertised: vec![0],
                ..Layout::separate_pools(0)
            },
            &[0],
        ),
    );
    stop(&world, &["a"]);
    let run = world.start("first");
    let detail = unavailable_detail(&mut world).await;
    assert_eq!(world.finished(run).await, AgentRunPhase::Error);
    assert!(
        detail.contains("model is not advertised by provider"),
        "{detail}"
    );
    assert_eq!(world.chat_requests(0), 0);
}

// Given: a run pinned to a member that was stopped when it was chosen, and a hold that has ended
// When: the member is stopped again before the request is sent
// Then: the request is refused with the reason, reported as unavailable, and an open member is
//       never refused
#[tokio::test]
async fn a_first_request_whose_member_is_stopped_again_is_refused_with_the_reason() {
    let mut world = world_laid_out(
        vec![vec![answer("a")]],
        &[None],
        &[],
        &with_rule(pools(&[0]), &[0]),
    );
    let invocation = AgentInvocationContext {
        run_id: "again".into(),
        ..Default::default()
    };
    stop(&world, &["a"]);
    assert!(
        world
            .model
            .select_initial_provider(&invocation, Role::Worker, false)
            .await
            .unwrap()
            .is_some()
    );
    stop(&world, &[]);
    assert!(
        world
            .model
            .initial_quota_refusal(&invocation, Role::Worker)
            .is_none()
    );
    stop(&world, &["a"]);
    let refusal = world
        .model
        .initial_quota_refusal(&invocation, Role::Worker)
        .expect("stopped again")
        .to_string();
    assert!(
        refusal.contains("stopped by its quota rule again"),
        "{refusal}"
    );
    assert!(refusal.contains("quota 92% ≥ 90%"), "{refusal}");
    let detail = unavailable_detail(&mut world).await;
    assert!(refusal.ends_with(&detail), "{refusal} / {detail}");
}

fn review_invocation(run: &str, route_count: usize, moving: &[usize]) -> AgentInvocationContext {
    AgentInvocationContext {
        run_id: run.into(),
        review_basis: Some(runtime::ReviewBasis {
            worker: RunId::new(1),
            models: (0..route_count)
                .map(|pool| config::ChainEntryConfig {
                    route: format!("pool{pool}"),
                    when_unavailable: if moving.contains(&pool) {
                        config::ChainWhenUnavailable::NextPool
                    } else {
                        config::ChainWhenUnavailable::Wait
                    },
                    ..Default::default()
                })
                .collect(),
        }),
        ..Default::default()
    }
}

// Given: a final-review chain [a stopped, b free] in one pool
// Then: a new Reviewer is pinned to b; with every member stopped (waiting stage) it is pinned to
//       the first of them and held back; with neither a rule nor a moving stage the head is
//       chosen as ever
#[tokio::test]
async fn a_new_reviewer_avoids_a_stopped_member_and_waits_when_every_one_is_stopped() {
    let world = world_laid_out(
        vec![vec![], vec![]],
        &[None, None],
        &[],
        &with_rule(pools(&[0, 0]), &[0, 1]),
    );
    stop(&world, &["a"]);
    let invocation = review_invocation("review-1", 1, &[]);
    world
        .model
        .admit(&invocation, Role::Reviewer)
        .await
        .unwrap();
    assert_eq!(world.model.route_pins("review-1")[0].position, 1);

    stop(&world, &["a", "b"]);
    let waiting = review_invocation("review-2", 1, &[]);
    world.model.admit(&waiting, Role::Reviewer).await.unwrap();
    assert_eq!(world.model.route_pins("review-2")[0].position, 0);
    let hold = world
        .model
        .initial_quota_hold(&waiting, Role::Reviewer)
        .expect("the pinned member is stopped");
    assert_eq!(hold.profile(), "a");

    let plain = world_laid_out(vec![vec![], vec![]], &[None, None], &[], &pools(&[0, 0]));
    plain
        .model
        .admit(&review_invocation("review-3", 1, &[]), Role::Reviewer)
        .await
        .unwrap();
    assert_eq!(plain.model.route_pins("review-3")[0].position, 0);
}

// Given: a final-review chain of two pools, the first set to move on
// Then: a Reviewer whose first pool is stopped is pinned into the second
#[tokio::test]
async fn a_moving_review_stage_hands_a_new_reviewer_to_the_next_pool() {
    let world = world_laid_out(
        vec![vec![], vec![]],
        &[None, None],
        &[],
        &with_rule(pools(&[0, 1]), &[0]),
    );
    stop(&world, &["a"]);
    world
        .model
        .admit(&review_invocation("review-4", 2, &[0]), Role::Reviewer)
        .await
        .unwrap();
    assert_eq!(world.model.route_pins("review-4")[0].position, 1);
}

// Given: a Reviewer that has been pinned (admitted once), whose member is stopped afterwards
// Then: admitting it again changes nothing: the pin stays, while a new Reviewer avoids the member
#[tokio::test]
async fn a_readmitted_reviewer_keeps_its_pin_whatever_a_quota_says() {
    let world = world_laid_out(
        vec![vec![], vec![]],
        &[None, None],
        &[],
        &with_rule(pools(&[0, 0]), &[0]),
    );
    let invocation = review_invocation("review-5", 1, &[]);
    world
        .model
        .admit(&invocation, Role::Reviewer)
        .await
        .unwrap();
    assert_eq!(world.model.route_pins("review-5")[0].position, 0);
    stop(&world, &["a"]);
    world
        .model
        .admit(&invocation, Role::Reviewer)
        .await
        .unwrap();
    assert_eq!(
        world.model.route_pins("review-5")[0].position,
        0,
        "the member the Reviewer already works on is not changed"
    );
    world
        .model
        .admit(&review_invocation("review-6", 1, &[]), Role::Reviewer)
        .await
        .unwrap();
    assert_eq!(world.model.route_pins("review-6")[0].position, 1);
}

// Given: a Reviewer run (a final-review basis) whose only member is stopped
// Then: it is held back with nothing sent, and once the stop lifts it sends exactly one request,
//       to the member it was pinned to
#[tokio::test]
async fn a_reviewer_run_waits_for_its_stopped_member_and_then_sends_once() {
    let mut world = world_laid_out(
        vec![vec![answer("a")]],
        &[None],
        &[],
        &with_rule(pools(&[0]), &[0]),
    );
    stop(&world, &["a"]);
    let basis = review_invocation("unused", 1, &[]).review_basis.unwrap();
    let run = world.runtime.delegate_background(
        Role::Reviewer,
        "review it".into(),
        RunConfig {
            review_basis: Some(basis),
            ..RunConfig::default()
        },
    );
    world.quota_waiting(run).await;
    assert_eq!(world.pin_position(run), Some(0));
    assert_eq!(world.chat_requests(0), 0);
    stop(&world, &[]);
    assert_eq!(world.finished(run).await, AgentRunPhase::Done);
    assert_eq!(world.chat_requests(0), 1);
}

fn config_with_rule(rule: &str) -> Config {
    let directory = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(directory.path().join(config::PROJECT_CONFIG_DIR)).unwrap();
    std::fs::write(
        config::project_main_config_path(directory.path()),
        format!(
            "version = 3\n[providers.a]\ntype = \"openai-compatible\"\nbase_url = \"http://127.0.0.1:1\"\napi_key_env = \"{KEY_ENV}\"\nmodels = [\"{MODEL}\"]\ndefault_model = \"{MODEL}\"\n{rule}"
        ),
    )
    .unwrap();
    Config::load(&LoadOptions {
        project_dir: Some(directory.path().into()),
        user_config_dir: Some(directory.path().join(config::PROJECT_CONFIG_DIR)),
        read_env: false,
        ..Default::default()
    })
    .unwrap()
}

// Given: a registry with an applied 90% rule whose profile is judged stopped
// When: the same rule is applied again, then a 95% rule, then a verdict made on the old rules arrives
// Then: the stop stays under an unchanged rule, goes with a changed one, and the late verdict is refused
#[test]
fn applying_a_changed_rule_drops_the_stop_and_refuses_a_verdict_of_the_old_rules() {
    let rule =
        |percent: u32| config_with_rule(&format!("stop_at_quota_used_percent = {percent}\n"));
    let capacity = ProviderCapacity::from_config(&rule(90));
    assert!(capacity.selects_initial_member());
    let (old, applied) = capacity.applied_stop_profiles();
    assert!(applied.contains_key("a"));
    assert!(capacity.replace_quota_stops(old, [("a".to_owned(), "quota 92%".to_owned())].into()));
    assert_eq!(capacity.quota_stop("a").as_deref(), Some("quota 92%"));

    capacity.apply_config(&rule(90));
    assert_eq!(
        capacity.quota_stop("a").as_deref(),
        Some("quota 92%"),
        "the same rule keeps its stop"
    );

    let late = capacity.applied_stop_profiles().0;
    capacity.apply_config(&rule(95));
    assert_eq!(capacity.quota_stop("a"), None, "a changed rule starts open");
    assert!(
        !capacity.replace_quota_stops(late, [("a".to_owned(), "quota 92%".to_owned())].into()),
        "a verdict judged on the old rules is refused"
    );
    assert_eq!(capacity.quota_stop("a"), None);
    let (current, _) = capacity.applied_stop_profiles();
    assert!(
        capacity.replace_quota_stops(current, [("gone".to_owned(), "x".to_owned())].into()),
        "a name without a rule is dropped, not kept"
    );
    assert_eq!(capacity.quota_stop("gone"), None);
}

// Given: a registry with a rule / When: the config no longer has it
// Then: nothing is stopped and a new run no longer chooses among members for the rule's sake
#[test]
fn a_registry_without_rules_or_limits_does_not_choose() {
    let capacity = ProviderCapacity::from_config(&config_with_rule("stop_below_balance_usd = 5\n"));
    assert!(capacity.selects_initial_member());
    capacity.apply_config(&config_with_rule(""));
    assert!(!capacity.selects_initial_member());
    assert!(capacity.applied_stop_profiles().1.is_empty());
}

// Given: a stopped head that cannot be validated, the pin of a run that has already chosen it (the
//        state a re-admission finds), and a new run in the same state
// Then: the run that has chosen is refused as ever, since its pin is not moved by a quota or held
//       back; the new run is admitted (its validation error is held for its first selection)
#[tokio::test]
async fn a_re_admission_is_not_relaxed_for_a_stopped_pinned_member() {
    let world = world_laid_out(
        vec![vec![], vec![]],
        &[None, None],
        &[],
        &with_rule(
            Layout {
                pool_of: vec![0, 0],
                unadvertised: vec![0],
                ..Layout::separate_pools(0)
            },
            &[0],
        ),
    );
    stop(&world, &["a"]);
    world.model.restore_route_pins(
        "sent",
        &[runtime::RoutePinRecord {
            chain: "worker".into(),
            position: 0,
            profile: "a".into(),
            model: MODEL.into(),
            attributes: Default::default(),
        }],
    );
    let admit = |run: &str| {
        let invocation = AgentInvocationContext {
            run_id: run.into(),
            ..Default::default()
        };
        let model = world.model.clone();
        async move { model.admit(&invocation, Role::Worker).await }
    };
    let refused = admit("sent").await.unwrap_err().to_string();
    assert!(refused.contains("not advertised"), "{refused}");
    assert_eq!(world.model.route_pins("sent")[0].position, 0);
    admit("new").await.unwrap();
}
