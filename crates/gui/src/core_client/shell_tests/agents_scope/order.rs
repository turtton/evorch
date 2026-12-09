//! The order of the Agents list: newest first on every filter, whichever lane or thread a run
//! is in, with the runs' ids in the form the runtime allocates.
use super::*;

const B: &str = "run-01k0000000000000000000000b";
const C: &str = "run-01k0000000000000000000000c";
const D: &str = "run-01k0000000000000000000000d";
const E: &str = "run-01k0000000000000000000000e";

/// Two lanes whose threads sort alpha before beta, and four subagents that ended: created in the
/// order b (beta), c (alpha), d (the lead's own) and e (beta).
fn world() -> (Vec<Lane>, [Sub; 4]) {
    (
        vec![ALPHA, BETA],
        [
            sub(B, "thr-ag-b", "lr-b", "beta older", "done"),
            sub(C, "thr-ag-a", "lr-a", "alpha middle", "done"),
            sub(D, "thr-1", "run-1", "local middle", "done"),
            sub(E, "thr-ag-b", "lr-b", "beta newest", "done"),
        ],
    )
}

fn ordered_screen() -> (Screen, Vec<Lane>) {
    let (lanes, subs) = world();
    let mut screen = world_screen(vec2(1440.0, 900.0), &lanes, &subs);
    LOCAL_CHILDREN.with_borrow_mut(|local| {
        *local = vec![child(D, "thr-1", "run-1", "local middle", "done")];
    });
    screen.settle_agents(&lanes);
    (screen, lanes)
}

/// The names of the list's rows, top to bottom.
fn rows(screen: &Screen) -> Vec<&'static str> {
    let names = ["beta newest", "local middle", "alpha middle", "beta older"];
    let mut found: Vec<(f32, &'static str)> = names
        .into_iter()
        .filter_map(|name| {
            screen
                .harness
                .query_by_label(name)
                .map(|node| (node.rect().min.y, name))
        })
        .collect();
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    found.into_iter().map(|(_, name)| name).collect()
}

// Given: two lanes and the lead, whose subagents were created alternately, the lanes' threads
//        sorting opposite to the age of their runs
// When: the Agents tab is on All, then Lanes, then This thread
// Then: All lists the newest lane run first, the lead's own run among them by age and the
//       other lane's older run last; Lanes lists the lanes' runs the same way without the
//       lead's; This thread lists the lead's only
#[test]
fn the_list_is_newest_first_on_every_filter() {
    let (mut screen, lanes) = ordered_screen();
    screen.harness.get_by_label("Agents scope: All");
    assert_eq!(
        rows(&screen),
        ["beta newest", "local middle", "alpha middle", "beta older"]
    );
    screen.capture("agents-all-newest-first");

    screen.pick_scope("Lanes");
    screen.settle_agents(&lanes);
    assert_eq!(rows(&screen), ["beta newest", "alpha middle", "beta older"]);
    screen.capture("agents-lanes-newest-first");

    screen.pick_scope("This thread");
    screen.settle_agents(&lanes);
    assert_eq!(rows(&screen), ["local middle"]);

    screen.pick_scope("All");
    screen.settle_agents(&lanes);
    assert_eq!(
        rows(&screen),
        ["beta newest", "local middle", "alpha middle", "beta older"]
    );
}

// Given: the same world
// When: the Finished band is opened
// Then: its runs are offered newest first, lanes and the lead's own together
#[test]
fn the_finished_band_offers_the_newest_first() {
    let (mut screen, _) = ordered_screen();
    screen.harness.get_by_label(&band_label(4, 4)).click();
    screen.harness.run_steps(3);
    let hint = phase_hint(ThreadRunPhase::Done);
    let mut found: Vec<(f32, &str)> = ["beta newest", "local middle", "alpha middle", "beta older"]
        .into_iter()
        .filter_map(|name| {
            [true, false].into_iter().find_map(|unread| {
                screen
                    .harness
                    .query_by_label(&format!(
                        "{name}, {hint}{}",
                        if unread { ", unread" } else { "" }
                    ))
                    .map(|node| (node.rect().min.y, name))
            })
        })
        .collect();
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    screen.capture("agents-finished-newest-first");
    assert_eq!(
        found.into_iter().map(|(_, name)| name).collect::<Vec<_>>(),
        ["beta newest", "local middle", "alpha middle", "beta older"]
    );
}
