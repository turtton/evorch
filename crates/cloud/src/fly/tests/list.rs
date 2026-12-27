//! Pagination returns the whole list or an error, and what a record says.

use serde_json::{Value, json};
use wiremock::matchers::any;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::super::ops::{MAX_PAGES, MAX_SPRITES};
use super::super::rest::FlyClient;
use super::support::*;
use crate::{EnvState, EnvironmentInfo, MachineCheck};

/// Page `n` is served for the continuation token `t<n>`, the first one without a token.
struct Pages(Vec<(u16, Value)>);

impl Respond for Pages {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let index = request
            .url
            .query_pairs()
            .find(|(key, _)| key == "continuation_token")
            .map_or(Some(0), |(_, token)| token.strip_prefix('t')?.parse().ok());
        match index.and_then(|index: usize| self.0.get(index)) {
            Some((status, body)) => reply(*status, body.to_string()),
            None => ResponseTemplate::new(599),
        }
    }
}

async fn list(pages: Vec<(u16, Value)>) -> (usize, Result<Vec<EnvironmentInfo>, String>) {
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(Pages(pages))
        .mount(&server)
        .await;
    let result = FlyClient::for_test(&server.uri()).list(&token()).await;
    let failed = outcome(&result);
    (request_count(&server).await, result.map_err(|_| failed))
}

const MALFORMED: &str = "Provider { op: List, status: None }";

fn page(names: &[String], next: Option<&str>) -> (u16, Value) {
    let sprites: Vec<_> = names.iter().map(|name| record(name)).collect();
    let body = match next {
        Some(next) => json!({
            "sprites": sprites, "has_more": true, "next_continuation_token": next
        }),
        None => json!({"sprites": sprites, "has_more": false}),
    };
    (200, body)
}

fn names(prefix: &str, count: usize) -> Vec<String> {
    (0..count).map(|index| format!("{prefix}{index}")).collect()
}

#[tokio::test]
async fn every_page_is_read() {
    let (requests, listed) = list(vec![
        page(&names("a", 2), Some("t1")),
        page(&names("b", 1), None),
    ])
    .await;
    assert_eq!(requests, 2);
    let listed: Vec<_> = listed
        .expect("list")
        .into_iter()
        .map(|info| info.id.to_string())
        .collect();
    assert_eq!(listed, ["a0", "a1", "b0"]);

    for body in [
        json!({"sprites": [], "has_more": false}),
        json!({"sprites": [], "has_more": false, "next_continuation_token": null}),
        json!({"sprites": [], "has_more": false, "next_continuation_token": ""}),
    ] {
        assert_eq!(list(vec![(200, body)]).await.1.map(|all| all.len()), Ok(0));
    }
}

#[tokio::test]
async fn a_page_without_a_required_field_or_contradicting_itself_fails() {
    for body in [
        json!({"has_more": false}),
        json!({"sprites": null, "has_more": false}),
        json!({"sprites": [{"status": "cold"}], "has_more": false}),
        json!({"sprites": [{"name": ""}], "has_more": false}),
        json!({"sprites": [["box"]], "has_more": false}),
        json!({"sprites": [record("box")]}),
        json!({"sprites": [record("box")], "has_more": "false"}),
        json!({"sprites": [record("box")], "has_more": false, "next_continuation_token": "t1"}),
        json!({"sprites": [record("box")], "has_more": true}),
        json!({"sprites": [record("box")], "has_more": true, "next_continuation_token": ""}),
        json!({"sprites": [record("box")], "has_more": true, "next_continuation_token": 1}),
        // Another pagination field does not stand in for the documented one.
        json!({"sprites": [record("box")], "has_more": true,
               "pagination": {"next_page_token": "t1"}}),
        json!({"sprites": [], "has_more": true, "next_continuation_token": "t1"}),
    ] {
        let (requests, listed) = list(vec![(200, body), page(&names("b", 1), None)]).await;
        assert_eq!(requests, 1);
        assert_eq!(listed, Err(MALFORMED.to_owned()));
    }
}

#[tokio::test]
async fn a_whitespace_only_name_returns_no_partial_list() {
    let (requests, listed) = list(vec![
        page(&names("a", 1), Some("t1")),
        page(&[" \t".to_owned()], None),
    ])
    .await;
    assert_eq!(requests, 2);
    assert_eq!(listed, Err(MALFORMED.to_owned()));
}

#[tokio::test]
async fn a_repeated_token_or_a_failed_page_returns_nothing_of_the_list() {
    let (requests, listed) = list(vec![
        page(&names("a", 1), Some("t1")),
        page(&names("b", 1), Some("t1")),
    ])
    .await;
    assert_eq!((requests, listed), (2, Err(MALFORMED.to_owned())));

    let (requests, listed) = list(vec![page(&names("a", 1), Some("t1")), (500, json!({}))]).await;
    assert_eq!(requests, 2);
    assert_eq!(
        listed,
        Err("Provider { op: List, status: Some(500) }".to_owned())
    );
}

#[tokio::test]
async fn the_page_and_sprite_limits_are_inclusive() {
    let pages = |count: usize| {
        (0..count)
            .map(|index| {
                let next = format!("t{}", index + 1);
                let last = index + 1 == count;
                page(&names(&format!("p{index}-"), 1), (!last).then_some(&*next))
            })
            .collect::<Vec<_>>()
    };
    let (requests, listed) = list(pages(MAX_PAGES)).await;
    assert_eq!(requests, MAX_PAGES);
    assert_eq!(listed.map(|all| all.len()), Ok(MAX_PAGES));
    let (requests, listed) = list(pages(MAX_PAGES + 1)).await;
    assert_eq!(requests, MAX_PAGES);
    assert_eq!(listed, Err(MALFORMED.to_owned()));

    let (_, listed) = list(vec![page(&names("a", MAX_SPRITES), None)]).await;
    assert_eq!(listed.map(|all| all.len()), Ok(MAX_SPRITES));
    let (_, listed) = list(vec![page(&names("a", MAX_SPRITES + 1), None)]).await;
    assert_eq!(listed, Err(MALFORMED.to_owned()));
}

async fn one(record: Value) -> EnvironmentInfo {
    let body = json!({"sprites": [record], "has_more": false});
    let (_, listed) = list(vec![(200, body)]).await;
    listed.expect("list").remove(0)
}

#[tokio::test]
async fn the_status_maps_to_the_state() {
    for (status, state) in [
        (json!("running"), EnvState::Awake),
        (json!("cold"), EnvState::Asleep),
        (json!("warm"), EnvState::Asleep),
        (json!("suspended"), EnvState::Asleep),
        (json!("deleting"), EnvState::Transitioning),
        (json!("error"), EnvState::Failed),
        (json!("new-status"), EnvState::Unknown),
        (json!(null), EnvState::Unknown),
    ] {
        let info = one(json!({"name": "box", "status": status})).await;
        assert_eq!(info.state, state, "{status}");
    }
}

#[tokio::test]
async fn the_machine_is_verified_only_when_both_settings_are_reported() {
    use MachineCheck::{Mismatch, NotReported, Verified};
    for (config, machine) in [
        (json!({"max_ram_gb": 32, "ephemeral_disk": false}), Verified),
        (json!({"max_ram_gb": 16, "ephemeral_disk": false}), Mismatch),
        (json!({"max_ram_gb": 32, "ephemeral_disk": true}), Mismatch),
        (
            json!({"max_ram_gb": "32", "ephemeral_disk": false}),
            Mismatch,
        ),
        (json!({"max_ram_gb": 16}), Mismatch),
        (json!({"max_ram_gb": 32}), NotReported),
        (json!({"ephemeral_disk": false}), NotReported),
        (
            json!({"max_ram_gb": null, "ephemeral_disk": false}),
            NotReported,
        ),
        (json!({}), NotReported),
        (json!(null), NotReported),
    ] {
        let info = one(json!({"name": "box", "config": config})).await;
        assert_eq!(info.machine, machine, "{config}");
    }
}
