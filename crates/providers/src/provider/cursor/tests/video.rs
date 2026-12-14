use super::*;

// Given: a request that declares native video reading
// When: it is sent to Cursor, which cannot carry it
// Then: it is refused before the session, the token or any request is touched
#[tokio::test]
async fn a_declared_request_is_refused_before_anything_leaves() {
    let server = MockServer::start().await;
    let client = client(&server);
    let mut declared = request();
    declared.tools.push(crate::message::video::declaration());
    let expected = ProviderError::Request("video_read: declaration_unsupported".into());
    assert_eq!(
        client
            .send(&ProviderAuth::new(""), &declared)
            .await
            .unwrap_err(),
        expected
    );
    assert_eq!(
        client.stream(&ProviderAuth::new(""), &declared).await.err(),
        Some(expected)
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 0);
}
