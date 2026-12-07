//! Listing a channel's pinned messages.
mod common;

use accordserver::db;
use common::{authenticated_json_request, authenticated_request, parse_body, TestServer};
use http::{Method, StatusCode};
use serde_json::json;
use tower::ServiceExt;

#[tokio::test]
async fn pinned_messages_are_listed() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let outsider = server.create_user_with_token("outsider").await;
    let space = server.create_space(&owner.user.id, "space").await;
    let channel = server.create_channel(&space, "general").await;

    let response = server
        .router()
        .oneshot(authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{channel}/messages"),
            &owner.auth_header(),
            &json!({ "content": "keep me", "title": "Pinned Title" }),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let message = parse_body(response).await["data"]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let response = server
        .router()
        .oneshot(authenticated_request(
            Method::PUT,
            &format!("/api/v1/channels/{channel}/pins/{message}"),
            &owner.auth_header(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let response = server
        .router()
        .oneshot(authenticated_request(
            Method::GET,
            &format!("/api/v1/channels/{channel}/pins"),
            &owner.auth_header(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = parse_body(response).await;
    let pins = body["data"].as_array().unwrap();
    assert_eq!(pins.len(), 1);
    assert_eq!(pins[0]["id"], message);
    assert_eq!(pins[0]["content"], "keep me");
    assert_eq!(pins[0]["title"], "Pinned Title");
    assert_eq!(pins[0]["pinned"], true);

    // Non-members cannot list pinned messages in the channel.
    let response = server
        .router()
        .oneshot(authenticated_request(
            Method::GET,
            &format!("/api/v1/channels/{channel}/pins"),
            &outsider.auth_header(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn pinned_remote_message_preserves_origin() {
    let server = TestServer::new().await;
    let member = server.create_user_with_token("member").await;
    let (space_id, channel_id) = server.mirror_remote_space("b.test").await;
    server.add_member(&space_id, &member.user.id).await;
    let role_id = server
        .create_role(&space_id, "viewer", &["view_channel"])
        .await;
    server
        .assign_role(&space_id, &member.user.id, &role_id)
        .await;

    let inserted = db::messages::insert_remote_message(
        server.pool(),
        &db::messages::RemoteMessageInsert {
            id: "msg1@b.test",
            channel_id: &channel_id,
            space_id: Some(&space_id),
            author_id: "owner@b.test",
            content: "federated pin",
            created_at: "2026-01-01 00:00:00",
            mention_everyone: false,
            mentions_json: "[]",
            embeds_json: "[]",
            reply_to: None,
            origin: "b.test",
        },
    )
    .await
    .unwrap();
    assert!(inserted.is_some());

    db::messages::pin_message(
        server.pool(),
        &channel_id,
        "msg1@b.test",
        server.state.db_is_postgres,
    )
    .await
    .unwrap();

    let rows = db::messages::list_pinned_messages(server.pool(), &channel_id)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, "msg1@b.test");
    assert_eq!(rows[0].origin.as_deref(), Some("b.test"));
    assert_eq!(rows[0].title, None);
    assert!(rows[0].pinned);

    let response = server
        .router()
        .oneshot(authenticated_request(
            Method::GET,
            &format!("/api/v1/channels/{channel_id}/pins"),
            &member.auth_header(),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = parse_body(response).await;
    assert_eq!(body["data"][0]["id"], "msg1@b.test");
}
