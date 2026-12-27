//! What is rejected before anything is sent, and the URL built from what is accepted.

use std::time::{Duration, UNIX_EPOCH};

use super::super::ids::rfc3339_utc;
use super::support::*;
use crate::{CloudError, EnvironmentId, UsageQuery};

const INVALID_ENVIRONMENT: &str = "InvalidInput { what: \"environment id\" }";

#[tokio::test]
async fn an_invalid_environment_id_is_never_sent() {
    let (server, client) = answering(reply(200, "{}")).await;
    let long = "a".repeat(64);
    for id in [
        "", "A", "a/b", "..", "a?x", "a#x", "a%2F", "a b", &long, "é", "1a", "-a",
    ] {
        let id = EnvironmentId::new(id);
        let token = token();
        let results = [
            outcome(&client.checkpoint(&token, &id, None).await),
            outcome(&client.sleep(&token, &id).await),
            outcome(&client.wake(&token, &id).await),
            outcome(&client.destroy(&token, &id).await),
            outcome(&client.spend_limit(&token, &id).await),
            outcome(
                &client
                    .usage(
                        &token,
                        &UsageQuery {
                            environment: Some(id.clone()),
                            start: UNIX_EPOCH,
                        },
                    )
                    .await,
            ),
            outcome(
                &client
                    .fork(&token, &checkpoint_ref(id.as_str(), "v1"), &spec("copy"))
                    .await,
            ),
        ];
        assert!(
            results.iter().all(|result| result == INVALID_ENVIRONMENT),
            "{:?}",
            id.as_str()
        );
    }
    assert_eq!(request_count(&server).await, 0);
}

#[tokio::test]
async fn an_invalid_checkpoint_id_is_never_sent() {
    let (server, client) = answering(reply(200, "{}")).await;
    let long = "v".repeat(129);
    for id in ["", "-a", ".a", &long, "v/1", "v 1", "vé"] {
        let result = client
            .fork(&token(), &checkpoint_ref("box", id), &spec("copy"))
            .await;
        assert_eq!(
            outcome(&result),
            "InvalidInput { what: \"checkpoint id\" }",
            "{id:?}"
        );
    }
    assert_eq!(request_count(&server).await, 0);
}

#[tokio::test]
async fn an_accepted_name_is_one_path_segment_under_the_origin() {
    let name = format!("a{}-9", "b".repeat(60));
    let (server, client) = answering(reply(204, "")).await;
    let result = client.destroy(&token(), &env(&name)).await;
    assert_eq!(outcome(&result), "NotConfirmed { op: Destroy }");
    let received = server.received_requests().await.expect("recording");
    assert!(received[0].url.path() == format!("/v1/sprites/{name}"));
    let url = client.url(&["v1", "sprites", &name, "stop"]).expect("url");
    assert_eq!(url.origin(), client.origin.origin());
    assert_eq!(url.path(), format!("/v1/sprites/{name}/stop"));
}

#[test]
fn the_start_of_a_usage_query_is_formatted_in_utc_to_the_second() {
    let at = |seconds| rfc3339_utc(UNIX_EPOCH + Duration::from_secs(seconds)).ok();
    for (seconds, text) in [
        (0, "1970-01-01T00:00:00Z"),
        (86_399, "1970-01-01T23:59:59Z"),
        (951_782_400, "2000-02-29T00:00:00Z"),
        (1_709_251_199, "2024-02-29T23:59:59Z"),
        (4_107_542_400, "2100-03-01T00:00:00Z"),
    ] {
        assert_eq!(at(seconds).as_deref(), Some(text));
    }
    // A fraction of a second is dropped.
    let fraction = rfc3339_utc(UNIX_EPOCH + Duration::from_millis(1_999));
    assert_eq!(fraction.ok().as_deref(), Some("1970-01-01T00:00:01Z"));
    let before = rfc3339_utc(UNIX_EPOCH - Duration::from_secs(1));
    assert!(matches!(before, Err(CloudError::InvalidInput { .. })));
}
