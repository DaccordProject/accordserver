//! Super reactions are counted apart from plain reactions, capped per message,
//! gated by permissions/timeouts/guest guards, and broadcast under `message_reactions`.
mod common;

use accordserver::db;
use accordserver::db::super_reactions::MAX_SUPER_REACTIONS_PER_MESSAGE;
use accordserver::middleware::auth::{create_token_hash, generate_token};
use accordserver::models::permission::PermissionOverwrite;
use common::{authenticated_json_request, authenticated_request, parse_body, TestServer, TestUser};
use futures_util::{SinkExt, StreamExt};
use http::{Method, StatusCode};
use serde_json::{json, Value};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tower::ServiceExt;

async fn call(
    server: &TestServer,
    request: http::Request<axum::body::Body>,
) -> (StatusCode, Value) {
    let response = server.router().oneshot(request).await.unwrap();
    let status = response.status();
    (status, parse_body(response).await)
}

async fn post_message(
    server: &TestServer,
    channel_id: &str,
    user: &TestUser,
    content: &str,
) -> String {
    let (status, body) = call(
        server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{channel_id}/messages"),
            &user.auth_header(),
            &json!({ "content": content }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["id"].as_str().unwrap().to_string()
}

async fn connect_ws_with_intents(
    ws_url: &str,
    token: &str,
    intents: &[&str],
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let (mut ws, _) = connect_async(format!("{ws_url}/ws")).await.unwrap();

    let hello_raw = ws.next().await.unwrap().unwrap();
    let hello: Value = serde_json::from_str(&hello_raw.into_text().unwrap()).unwrap();
    assert_eq!(hello["op"], 5);

    let identify = json!({
        "op": 2,
        "data": {
            "token": token,
            "intents": intents,
        }
    });
    ws.send(WsMessage::Text(identify.to_string().into()))
        .await
        .unwrap();

    let ready_raw = ws.next().await.unwrap().unwrap();
    let ready: Value = serde_json::from_str(&ready_raw.into_text().unwrap()).unwrap();
    assert_eq!(ready["op"], 0);
    assert_eq!(ready["type"], "ready");

    ws
}

async fn recv_matching_event(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    event_type: &str,
) -> Option<Value> {
    for _ in 0..8 {
        let next = tokio::time::timeout(std::time::Duration::from_millis(400), ws.next()).await;
        match next {
            Ok(Some(Ok(msg))) => {
                if let Ok(text) = msg.into_text() {
                    if let Ok(val) = serde_json::from_str::<Value>(&text) {
                        if val.get("type").and_then(|t| t.as_str()) == Some(event_type) {
                            return Some(val);
                        }
                    }
                }
            }
            _ => break,
        }
    }
    None
}

#[tokio::test]
async fn super_reactions_are_counted_apart_and_backward_compatible() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let member = server.create_user_with_token("member").await;
    let space = server.create_space(&owner.user.id, "space").await;
    server.add_member(&space, &member.user.id).await;
    let channel = server.create_channel(&space, "general").await;
    let message = post_message(&server, &channel, &owner, "hello").await;

    // Absent when a message has no super reactions.
    let (status, body) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/channels/{channel}/messages/{message}"),
            &member.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body["data"].get("super_reactions").is_none());

    let super_uri =
        format!("/api/v1/channels/{channel}/messages/{message}/super-reactions/%F0%9F%94%A5");
    for user in [&owner, &member] {
        let (status, _) = call(
            &server,
            authenticated_request(Method::PUT, &super_uri, &user.auth_header()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    // Idempotent duplicate PUT changes nothing.
    let (status, _) = call(
        &server,
        authenticated_request(Method::PUT, &super_uri, &member.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Adding a plain reaction does not affect super_reactions and vice versa.
    let plain_uri =
        format!("/api/v1/channels/{channel}/messages/{message}/reactions/%F0%9F%91%8D/@me");
    let (status, _) = call(
        &server,
        authenticated_request(Method::PUT, &plain_uri, &member.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, body) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/channels/{channel}/messages/{message}"),
            &member.auth_header(),
        ),
    )
    .await;
    assert_eq!(
        body["data"]["super_reactions"],
        json!([{ "emoji": "🔥", "count": 2, "me": true }])
    );
    assert_eq!(
        body["data"]["reactions"],
        json!([{ "emoji": { "id": null, "name": "👍" }, "count": 1, "me": true }])
    );

    // Listing super reactors returns both user IDs.
    let (status, list_body) = call(
        &server,
        authenticated_request(Method::GET, &super_uri, &member.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let reactors = list_body["data"].as_array().unwrap();
    assert_eq!(reactors.len(), 2);
    assert!(reactors.iter().any(|v| v.as_str() == Some(&owner.user.id)));
    assert!(reactors.iter().any(|v| v.as_str() == Some(&member.user.id)));

    // Member removes own super reaction -> count drops to 1, me = false.
    let (status, _) = call(
        &server,
        authenticated_request(Method::DELETE, &super_uri, &member.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/channels/{channel}/messages/{message}"),
            &member.auth_header(),
        ),
    )
    .await;
    assert_eq!(
        body["data"]["super_reactions"],
        json!([{ "emoji": "🔥", "count": 1, "me": false }])
    );

    // Owner removes last super reaction -> `super_reactions` is absent again.
    let (status, _) = call(
        &server,
        authenticated_request(Method::DELETE, &super_uri, &owner.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/channels/{channel}/messages/{message}"),
            &owner.auth_header(),
        ),
    )
    .await;
    assert!(body["data"].get("super_reactions").is_none());
}

#[tokio::test]
async fn permissions_timeouts_and_outsider_checks() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let member = server.create_user_with_token("member").await;
    let outsider = server.create_user_with_token("outsider").await;
    let space = server.create_space(&owner.user.id, "space").await;
    server.add_member(&space, &member.user.id).await;
    let channel = server.create_channel(&space, "general").await;
    let message = post_message(&server, &channel, &owner, "hello").await;
    let uri = format!("/api/v1/channels/{channel}/messages/{message}/super-reactions/%F0%9F%94%A5");

    // Non-members cannot add, remove, or list super reactions.
    for method in [Method::PUT, Method::DELETE, Method::GET] {
        let (status, _) = call(
            &server,
            authenticated_request(method, &uri, &outsider.auth_header()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    // Member adds a super reaction while allowed.
    let (status, _) = call(
        &server,
        authenticated_request(Method::PUT, &uri, &member.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Timeout blocks adding a new super reaction, but still allows removing own.
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &format!("/api/v1/spaces/{space}/members/{}", member.user.id),
            &owner.auth_header(),
            &json!({ "communication_disabled_until": "2099-12-31T23:59:59Z" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let second_uri =
        format!("/api/v1/channels/{channel}/messages/{message}/super-reactions/%F0%9F%8E%89");
    let (status, _) = call(
        &server,
        authenticated_request(Method::PUT, &second_uri, &member.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        &server,
        authenticated_request(Method::DELETE, &uri, &member.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Clear timeout, then deny `add_reactions` via channel overwrite.
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &format!("/api/v1/spaces/{space}/members/{}", member.user.id),
            &owner.auth_header(),
            &json!({ "communication_disabled_until": Value::Null }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    db::permission_overwrites::upsert_overwrite(
        server.pool(),
        &channel,
        &PermissionOverwrite {
            id: member.user.id.clone(),
            overwrite_type: "member".to_string(),
            allow: vec![],
            deny: vec!["add_reactions".to_string()],
        },
    )
    .await
    .unwrap();

    let (status, _) = call(
        &server,
        authenticated_request(Method::PUT, &uri, &member.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn moderator_manage_messages_controls() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let mod_user = server.create_user_with_token("moduser").await;
    let member = server.create_user_with_token("member").await;
    let space = server.create_space(&owner.user.id, "space").await;
    server.add_member(&space, &mod_user.user.id).await;
    server.add_member(&space, &member.user.id).await;
    let mod_role = server
        .create_role(&space, "mod", &["manage_messages"])
        .await;
    server
        .assign_role(&space, &mod_user.user.id, &mod_role)
        .await;

    let channel = server.create_channel(&space, "general").await;
    let message = post_message(&server, &channel, &owner, "hello").await;

    for emoji in ["%F0%9F%94%A5", "%E2%AD%90"] {
        let (status, _) = call(
            &server,
            authenticated_request(
                Method::PUT,
                &format!("/api/v1/channels/{channel}/messages/{message}/super-reactions/{emoji}"),
                &member.auth_header(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    // Regular member without `manage_messages` cannot remove owner's or clear all.
    let (status, _) = call(
        &server,
        authenticated_request(
            Method::DELETE,
            &format!(
                "/api/v1/channels/{channel}/messages/{message}/super-reactions/%F0%9F%94%A5/{}",
                member.user.id
            ),
            &member.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        &server,
        authenticated_request(
            Method::DELETE,
            &format!("/api/v1/channels/{channel}/messages/{message}/super-reactions"),
            &member.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Moderator can remove member's specific super reaction.
    let (status, _) = call(
        &server,
        authenticated_request(
            Method::DELETE,
            &format!(
                "/api/v1/channels/{channel}/messages/{message}/super-reactions/%F0%9F%94%A5/{}",
                member.user.id
            ),
            &mod_user.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, body) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/channels/{channel}/messages/{message}"),
            &owner.auth_header(),
        ),
    )
    .await;
    assert_eq!(
        body["data"]["super_reactions"],
        json!([{ "emoji": "⭐", "count": 1, "me": false }])
    );

    // Moderator can clear all remaining super reactions on the message.
    let (status, _) = call(
        &server,
        authenticated_request(
            Method::DELETE,
            &format!("/api/v1/channels/{channel}/messages/{message}/super-reactions"),
            &mod_user.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, body) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/channels/{channel}/messages/{message}"),
            &owner.auth_header(),
        ),
    )
    .await;
    assert!(body["data"].get("super_reactions").is_none());
}

#[tokio::test]
async fn guest_tokens_are_rejected_for_super_reactions() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let space = server.create_space(&owner.user.id, "guestspace").await;
    let channel = server.create_channel(&space, "public").await;

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &format!("/api/v1/spaces/{space}"),
            &owner.auth_header(),
            &json!({ "allow_guest_access": true }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &format!("/api/v1/channels/{channel}"),
            &owner.auth_header(),
            &json!({ "allow_anonymous_read": true }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let message = post_message(&server, &channel, &owner, "public post").await;

    let raw_token = generate_token();
    sqlx::query(&db::q(
        "INSERT INTO guest_tokens (token_hash, space_id, expires_at) VALUES (?, ?, ?)",
    ))
    .bind(create_token_hash(&raw_token))
    .bind(&space)
    .bind("2099-12-31T23:59:59")
    .execute(server.pool())
    .await
    .unwrap();
    let guest_auth = format!("Bearer {raw_token}");

    let emoji_uri =
        format!("/api/v1/channels/{channel}/messages/{message}/super-reactions/%F0%9F%94%A5");
    for (method, uri) in [
        (Method::PUT, emoji_uri.as_str()),
        (Method::DELETE, emoji_uri.as_str()),
        (Method::GET, emoji_uri.as_str()),
    ] {
        let (status, _) = call(&server, authenticated_request(method, uri, &guest_auth)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
}

#[tokio::test]
async fn per_message_super_reaction_cap_is_enforced() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let member = server.create_user_with_token("member").await;
    let space = server.create_space(&owner.user.id, "space").await;
    server.add_member(&space, &member.user.id).await;
    let channel = server.create_channel(&space, "general").await;
    let message = post_message(&server, &channel, &owner, "cap test").await;

    for i in 0..MAX_SUPER_REACTIONS_PER_MESSAGE {
        let (status, body) = call(
            &server,
            authenticated_request(
                Method::PUT,
                &format!("/api/v1/channels/{channel}/messages/{message}/super-reactions/e{i}"),
                &owner.auth_header(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "emoji e{i}: {body}");
    }

    // 21st distinct emoji is rejected.
    let (status, _) = call(
        &server,
        authenticated_request(
            Method::PUT,
            &format!("/api/v1/channels/{channel}/messages/{message}/super-reactions/extra"),
            &owner.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Idempotent re-PUT of an existing emoji by the same user at cap succeeds.
    let (status, _) = call(
        &server,
        authenticated_request(
            Method::PUT,
            &format!("/api/v1/channels/{channel}/messages/{message}/super-reactions/e0"),
            &owner.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // A second user adding one of the existing 20 emojis also succeeds.
    let (status, _) = call(
        &server,
        authenticated_request(
            Method::PUT,
            &format!("/api/v1/channels/{channel}/messages/{message}/super-reactions/e0"),
            &member.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn dm_super_reactions_and_restrictions() {
    let server = TestServer::new().await;
    let alice = server.create_user_with_token("alice").await;
    let bob = server.create_user_with_token("bob").await;
    let carol = server.create_user_with_token("carol").await;
    let dm = server.create_dm(&alice.user.id, &bob.user.id).await;
    let message = "dm-msg-1";
    sqlx::query(&db::q(
        "INSERT INTO messages (id, channel_id, space_id, author_id, content) VALUES (?, ?, NULL, ?, ?)",
    ))
    .bind(message)
    .bind(&dm)
    .bind(&alice.user.id)
    .bind("dm hello")
    .execute(server.pool())
    .await
    .unwrap();
    let uri = format!("/api/v1/channels/{dm}/messages/{message}/super-reactions/%F0%9F%94%A5");

    let (status, _) = call(
        &server,
        authenticated_request(Method::PUT, &uri, &bob.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Non-participant is forbidden.
    let (status, _) = call(
        &server,
        authenticated_request(Method::PUT, &uri, &carol.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // DM participant cannot remove the other user's super reaction or clear all.
    let (status, _) = call(
        &server,
        authenticated_request(
            Method::DELETE,
            &format!(
                "/api/v1/channels/{dm}/messages/{message}/super-reactions/%F0%9F%94%A5/{}",
                bob.user.id
            ),
            &alice.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        &server,
        authenticated_request(
            Method::DELETE,
            &format!("/api/v1/channels/{dm}/messages/{message}/super-reactions"),
            &alice.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        &server,
        authenticated_request(Method::DELETE, &uri, &bob.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn emoji_validation_cross_channel_and_remote_space_rejected() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let space = server.create_space(&owner.user.id, "space").await;
    let ch1 = server.create_channel(&space, "ch1").await;
    let ch2 = server.create_channel(&space, "ch2").await;
    let msg1 = post_message(&server, &ch1, &owner, "in ch1").await;

    // Cross-channel message_id -> 404.
    let (status, _) = call(
        &server,
        authenticated_request(
            Method::PUT,
            &format!("/api/v1/channels/{ch2}/messages/{msg1}/super-reactions/%F0%9F%94%A5"),
            &owner.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Invalid emojis: whitespace-only, control char, oversized.
    let too_long = "a".repeat(101);
    for bad in ["%20", "%0A", &too_long] {
        let (status, _) = call(
            &server,
            authenticated_request(
                Method::PUT,
                &format!("/api/v1/channels/{ch1}/messages/{msg1}/super-reactions/{bad}"),
                &owner.auth_header(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "emoji {bad}");
    }

    // Remote-homed space rejects super reactions.
    let (remote_space, remote_channel) = server.mirror_remote_space("remote.example").await;
    let remote_msg = "remote1@remote.example";
    sqlx::query(&db::q(
        "INSERT INTO messages (id, channel_id, space_id, author_id, content, origin) VALUES (?, ?, ?, ?, ?, ?)",
    ))
    .bind(remote_msg)
    .bind(&remote_channel)
    .bind(&remote_space)
    .bind("owner@remote.example")
    .bind("remote msg")
    .bind("remote.example")
    .execute(server.pool())
    .await
    .unwrap();
    server.add_member(&remote_space, &owner.user.id).await;
    let remote_role = server
        .create_role(&remote_space, "react", &["view_channel", "add_reactions"])
        .await;
    server
        .assign_role(&remote_space, &owner.user.id, &remote_role)
        .await;

    let (status, _) = call(
        &server,
        authenticated_request(
            Method::PUT,
            &format!(
                "/api/v1/channels/{remote_channel}/messages/{remote_msg}/super-reactions/%F0%9F%94%A5"
            ),
            &owner.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn gateway_events_respect_message_reactions_intent() {
    let server = TestServer::new().await;
    let url = server.spawn().await;
    let ws_url = url.replace("http://", "ws://");

    let owner = server.create_user_with_token("owner").await;
    let watcher = server.create_user_with_token("watcher").await;
    let no_intent = server.create_user_with_token("nointent").await;
    let space = server.create_space(&owner.user.id, "space").await;
    server.add_member(&space, &watcher.user.id).await;
    server.add_member(&space, &no_intent.user.id).await;
    let channel = server.create_channel(&space, "general").await;
    let message = post_message(&server, &channel, &owner, "gw test").await;

    let mut ws_with_intent =
        connect_ws_with_intents(&ws_url, &watcher.gateway_token(), &["message_reactions"]).await;
    let mut ws_without_intent =
        connect_ws_with_intents(&ws_url, &no_intent.gateway_token(), &["messages"]).await;

    let uri = format!("/api/v1/channels/{channel}/messages/{message}/super-reactions/%F0%9F%94%A5");
    let (status, _) = call(
        &server,
        authenticated_request(Method::PUT, &uri, &owner.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let add_ev = recv_matching_event(&mut ws_with_intent, "super_reaction.add")
        .await
        .expect("expected super_reaction.add");
    assert_eq!(add_ev["data"]["channel_id"], channel);
    assert_eq!(add_ev["data"]["message_id"], message);
    assert_eq!(add_ev["data"]["user_id"], owner.user.id);
    assert_eq!(add_ev["data"]["emoji"], "🔥");
    assert!(
        recv_matching_event(&mut ws_without_intent, "super_reaction.add")
            .await
            .is_none()
    );

    let (status, _) = call(
        &server,
        authenticated_request(Method::DELETE, &uri, &owner.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let rem_ev = recv_matching_event(&mut ws_with_intent, "super_reaction.remove")
        .await
        .expect("expected super_reaction.remove");
    assert_eq!(rem_ev["data"]["emoji"], "🔥");
    assert!(
        recv_matching_event(&mut ws_without_intent, "super_reaction.remove")
            .await
            .is_none()
    );
}

#[tokio::test]
async fn super_reaction_endpoints_are_rate_limited() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let space = server.create_space(&owner.user.id, "space").await;
    let channel = server.create_channel(&space, "general").await;
    let message = post_message(&server, &channel, &owner, "rate limit").await;
    let uri = format!("/api/v1/channels/{channel}/messages/{message}/super-reactions/%F0%9F%94%A5");

    let mut saw_429 = false;
    for _ in 0..80 {
        let resp = server
            .router()
            .oneshot(authenticated_request(
                Method::PUT,
                &uri,
                &owner.auth_header(),
            ))
            .await
            .unwrap();
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            assert!(resp.headers().get("Retry-After").is_some());
            saw_429 = true;
            break;
        }
    }
    assert!(saw_429, "expected 429 Too Many Requests after burst");
}
