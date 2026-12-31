use super::*;
use crate::Config;

fn added() -> RouteCandidateConfig {
    RouteCandidateConfig {
        profile: "new".into(),
        model: Some("m".into()),
        auto: true,
        ..Default::default()
    }
}

const NEW: &str = r#"{ profile = "new", model = "m", auto = true }"#;

/// The text with the candidate appended to the default scope's route `pool`, after checking that
/// it is one local insertion and that the candidates before it are read back unchanged.
fn append(text: &str) -> String {
    let after = append_route_candidate(text, DEFAULT_ROLE_PROFILE, "pool", &added())
        .expect("the route takes a candidate");
    assert!(is_single_insertion(text, &after), "{after}");
    let routes = |text: &str| {
        Config::load_standalone_text(text)
            .expect("loads")
            .routing
            .routes["pool"]
            .clone()
    };
    let mut expected = routes(text);
    expected.push(added());
    assert_eq!(routes(&after), expected, "{after}");
    after
}

#[test]
fn an_array_of_tables_takes_the_candidate_after_its_last_table() {
    let text = "version = 3\n\n\
        [[routing.routes.pool]]\nprofile = \"z\" # first\n\n\
        [[routing.routes.pool]]\nprofile = \"a\"\nauto = true\n\n\
        # about the next table\n[core]\n";
    let after = append(text);
    assert!(after.contains("profile = \"z\" # first\n"), "{after}");
    assert!(
        after.contains("\n# about the next table\n[core]\n"),
        "{after}"
    );
}

#[test]
fn a_one_line_array_keeps_its_order_and_spacing() {
    for (array, expected) in [
        (
            "[{ profile = \"z\" }, { profile = \"a\" }]",
            format!("[{{ profile = \"z\" }}, {{ profile = \"a\" }}, {NEW}]"),
        ),
        (
            "[ { profile = \"z\" } ]",
            format!("[ {{ profile = \"z\" }}, {NEW} ]"),
        ),
    ] {
        let text = format!("version = 3\n[routing.routes]\npool = {array}\n");
        assert!(append(&text).contains(&format!("pool = {expected}\n")));
    }
}

#[test]
fn the_comment_after_the_last_comma_stays_on_its_candidate() {
    let text = "version = 3\n\
        [routing.routes]\n\
        pool = [ # pool header\n\
        \x20   { profile = \"z\" }, # first\n\
        \x20   { profile = \"a\" }, # primary\n\
        \x20   # about the whole pool\n\
        ]\n";
    let after = append(text);
    assert!(
        after.contains(&format!(
            "    {{ profile = \"a\" }}, # primary\n    {NEW},\n    # about the whole pool\n]\n"
        )),
        "{after}"
    );
    assert_eq!(after.matches("# primary").count(), 1, "{after}");
    assert!(after.contains("{ profile = \"z\" }, # first\n"), "{after}");
    assert!(after.contains("pool = [ # pool header\n"), "{after}");
}

#[test]
fn a_multiline_array_without_a_last_comma_gets_one_before_the_candidate() {
    let text = "version = 3\n[routing.routes]\npool = [\n  { profile = \"z\" },\n  { profile = \"a\" }\n]\n";
    let after = append(text);
    assert!(
        after.contains(&format!("  {{ profile = \"a\" }},\n  {NEW}\n]\n")),
        "{after}"
    );
}

#[test]
fn a_comment_that_would_need_a_second_insertion_is_refused() {
    let text = "version = 3\n[routing.routes]\npool = [\n  { profile = \"z\" } # primary\n]\n";
    assert_eq!(
        append_route_candidate(text, DEFAULT_ROLE_PROFILE, "pool", &added()),
        None
    );
}

#[test]
fn a_named_profile_and_inline_parents_are_reached() {
    let text = "version = 3\n\
        [role_profiles.cheap]\n\
        routing = { routes = { pool = [{ profile = \"z\" }] } }\n";
    let after = append_route_candidate(text, "cheap", "pool", &added()).expect("appends");
    assert!(is_single_insertion(text, &after), "{after}");
    assert_eq!(
        Config::load_standalone_text(&after)
            .expect("loads")
            .role_profiles["cheap"]
            .routing
            .routes["pool"]
            .last(),
        Some(&added())
    );
    assert_eq!(
        append_route_candidate(text, DEFAULT_ROLE_PROFILE, "pool", &added()),
        None,
        "the default scope has no such route"
    );
}

#[test]
fn only_a_pure_insertion_counts_as_local() {
    assert!(is_single_insertion("ab", "aXb"));
    assert!(is_single_insertion("aa", "aaa"));
    assert!(!is_single_insertion("ab", "XaYb"));
    assert!(!is_single_insertion("ab", "aX"));
    assert!(!is_single_insertion("ab", "ab"));
}

#[test]
fn new_routes_follow_the_file_as_it_is_and_read_back_with_their_names() {
    let names = ["vendor/pool:standard", "with \"quote\" and \\ and space"];
    let routes: Vec<_> = names
        .iter()
        .map(|name| ((*name).to_owned(), vec![added(), added()]))
        .collect();
    for (scope, text) in [
        (
            DEFAULT_ROLE_PROFILE,
            "version = 3\n\n[routing.routes]\nkept = [{ profile = 'z' }] # kept",
        ),
        (
            "cheap",
            "version = 3\n\n[[role_profiles.cheap.routing.routes.kept]]\nprofile = 'z'\n",
        ),
    ] {
        let after = append_new_routes(text, scope, &routes).expect("the file takes the routes");

        assert!(after.starts_with(text), "{after}");
        let routing = Config::load_standalone_text(&after)
            .expect("loads")
            .role_profile_config(Some(scope))
            .expect("the profile")
            .routing;
        assert_eq!(routing.routes.len(), 3, "{after}");
        for name in names {
            assert_eq!(routing.routes[name], [added(), added()], "{after}");
        }
    }
}

#[test]
fn an_inline_routing_table_takes_no_new_route() {
    let routes = vec![("new:standard".to_owned(), vec![added()])];
    for text in [
        "version = 3\nrouting = { routes = {} }\n",
        "version = 3\n[routing]\nroutes = { kept = [{ profile = 'z' }] }\n",
    ] {
        assert_eq!(
            append_new_routes(text, DEFAULT_ROLE_PROFILE, &routes),
            None,
            "{text}"
        );
    }
}
