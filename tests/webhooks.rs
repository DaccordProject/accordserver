//! Incoming webhooks: management behind `manage_webhooks`, execution by secret
//! URL with the payload chat-service integrations already send.
mod common;

use accordserver::models::permission::PermissionOverwrite;
use base64::Engine;
use common::{authenticated_json_request, authenticated_request, TestServer};
use http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

async fn call_raw(
    server: &TestServer,
    request: Request<axum::body::Body>,
) -> (StatusCode, http::HeaderMap, Value) {
    let response = server.router().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, headers, body)
}

async fn call(server: &TestServer, request: Request<axum::body::Body>) -> (StatusCode, Value) {
    let (status, _, body) = call_raw(server, request).await;
    (status, body)
}

/// An unauthenticated JSON request, as an integration sends it.
fn anonymous(method: Method, uri: &str, body: &Value) -> Request<axum::body::Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(axum::body::Body::from(serde_json::to_vec(body).unwrap()))
        .unwrap()
}

fn test_png_data_uri() -> String {
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x00, 0x02, 0x00, 0x01, 0xE2, 0x21, 0xBC, 0x33, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let b64 = base64::engine::general_purpose::STANDARD.encode(PNG_1X1);
    format!("data:image/png;base64,{b64}")
}

struct Setup {
    server: TestServer,
    owner: common::TestUser,
    space: String,
    channel: String,
}

async fn setup() -> Setup {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let space = server.create_space(&owner.user.id, "space").await;
    let channel = server.create_channel(&space, "alerts").await;
    Setup {
        server,
        owner,
        space,
        channel,
    }
}

async fn create_webhook(s: &Setup, name: &str) -> Value {
    let (status, body) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{}/webhooks", s.channel),
            &s.owner.auth_header(),
            &json!({ "name": name }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"].clone()
}

fn execute_uri(hook: &Value) -> String {
    format!(
        "/api/v1/webhooks/{}/{}",
        hook["id"].as_str().unwrap(),
        hook["token"].as_str().unwrap()
    )
}

#[tokio::test]
async fn creating_a_webhook_needs_manage_webhooks() {
    let s = setup().await;
    let member = s.server.create_user_with_token("member").await;
    s.server.add_member(&s.space, &member.user.id).await;
    let outsider = s.server.create_user_with_token("outsider").await;

    for user in [&member, &outsider] {
        let (status, _) = call(
            &s.server,
            authenticated_json_request(
                Method::POST,
                &format!("/api/v1/channels/{}/webhooks", s.channel),
                &user.auth_header(),
                &json!({ "name": "Sonarr" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    let mut rx = s
        .server
        .state
        .gateway_tx
        .read()
        .await
        .as_ref()
        .unwrap()
        .subscribe();

    let hook = create_webhook(&s, "  Sonarr  ").await;
    assert_eq!(hook["name"], "Sonarr");
    assert_eq!(hook["channel_id"], s.channel.as_str());
    assert!(hook["token"].as_str().is_some_and(|t| t.len() == 68));

    // Audit log and permission-gated gateway event are emitted.
    let mut saw_webhooks_update = false;
    while let Ok(ev) = rx.try_recv() {
        if ev.event["type"] == "webhooks.update" {
            assert_eq!(ev.required_permission, Some("manage_webhooks"));
            assert_eq!(ev.event["data"]["channel_id"], s.channel.as_str());
            saw_webhooks_update = true;
        }
    }
    assert!(saw_webhooks_update, "expected webhooks.update broadcast");

    let (_, audit) = call(
        &s.server,
        authenticated_request(
            Method::GET,
            &format!(
                "/api/v1/spaces/{}/audit-log?action_type=webhook_create",
                s.space
            ),
            &s.owner.auth_header(),
        ),
    )
    .await;
    assert_eq!(audit["data"].as_array().unwrap().len(), 1);
    assert_eq!(audit["data"][0]["target_id"], hook["id"]);

    // Non-manager member cannot read, update, or delete the webhook.
    let id = hook["id"].as_str().unwrap();
    for (method, uri, body) in [
        (
            Method::GET,
            format!("/api/v1/channels/{}/webhooks", s.channel),
            None,
        ),
        (
            Method::GET,
            format!("/api/v1/spaces/{}/webhooks", s.space),
            None,
        ),
        (Method::GET, format!("/api/v1/webhooks/{id}"), None),
        (
            Method::PATCH,
            format!("/api/v1/webhooks/{id}"),
            Some(json!({"name": "Hijacked"})),
        ),
        (Method::DELETE, format!("/api/v1/webhooks/{id}"), None),
    ] {
        let req = match body {
            Some(b) => authenticated_json_request(method, &uri, &member.auth_header(), &b),
            None => authenticated_request(method, &uri, &member.auth_header()),
        };
        let (status, _) = call(&s.server, req).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "expected 403 for {uri}");
    }

    // Granting a role with manage_webhooks allows managing it.
    let role = s
        .server
        .create_role(&s.space, "Integrator", &["manage_webhooks"])
        .await;
    s.server.assign_role(&s.space, &member.user.id, &role).await;
    let (status, fetched) = call(
        &s.server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/webhooks/{id}"),
            &member.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["data"]["token"], hook["token"]);
}

#[tokio::test]
async fn guest_and_bot_guards_are_enforced() {
    let s = setup().await;
    let hook = create_webhook(&s, "Hook").await;
    let hook_id = hook["id"].as_str().unwrap();

    // Enable guest access on the space and issue a guest token.
    let (status, _) = call(
        &s.server,
        authenticated_json_request(
            Method::PATCH,
            &format!("/api/v1/spaces/{}", s.space),
            &s.owner.auth_header(),
            &json!({ "allow_guest_access": true }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let guest_token = accordserver::middleware::auth::generate_token();
    sqlx::query(&accordserver::db::q(
        "INSERT INTO guest_tokens (token_hash, space_id, expires_at) VALUES (?, ?, ?)",
    ))
    .bind(accordserver::middleware::auth::create_token_hash(
        &guest_token,
    ))
    .bind(&s.space)
    .bind(
        (chrono::Utc::now() + chrono::Duration::hours(1))
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string(),
    )
    .execute(s.server.pool())
    .await
    .unwrap();
    let guest_auth = format!("Bearer {guest_token}");

    // Guests get 403 on every management route, including non-existent webhook IDs (no oracle).
    for (method, uri, body) in [
        (
            Method::POST,
            format!("/api/v1/channels/{}/webhooks", s.channel),
            Some(json!({ "name": "GuestHook" })),
        ),
        (
            Method::GET,
            format!("/api/v1/channels/{}/webhooks", s.channel),
            None,
        ),
        (
            Method::GET,
            format!("/api/v1/spaces/{}/webhooks", s.space),
            None,
        ),
        (Method::GET, format!("/api/v1/webhooks/{hook_id}"), None),
        (
            Method::GET,
            "/api/v1/webhooks/nonexistent-id".to_string(),
            None,
        ),
        (
            Method::PATCH,
            format!("/api/v1/webhooks/{hook_id}"),
            Some(json!({ "name": "Nope" })),
        ),
        (Method::DELETE, format!("/api/v1/webhooks/{hook_id}"), None),
    ] {
        let req = match body {
            Some(b) => authenticated_json_request(method, &uri, &guest_auth, &b),
            None => authenticated_request(method, &uri, &guest_auth),
        };
        let (status, _) = call(&s.server, req).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "guest should get 403 on {uri}"
        );
    }

    // Bots without membership or manage_webhooks are rejected with 403.
    let (_bot_owner, bot) = s.server.create_bot_with_token("botowner", "ci-bot").await;
    let (status, _) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{}/webhooks", s.channel),
            &bot.auth_header(),
            &json!({ "name": "BotHook" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    s.server.add_member(&s.space, &bot.user.id).await;
    let (status, _) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{}/webhooks", s.channel),
            &bot.auth_header(),
            &json!({ "name": "BotHook" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A bot explicitly granted manage_webhooks can create a webhook.
    let role = s
        .server
        .create_role(&s.space, "BotManager", &["manage_webhooks"])
        .await;
    s.server.assign_role(&s.space, &bot.user.id, &role).await;
    let (status, created) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{}/webhooks", s.channel),
            &bot.auth_header(),
            &json!({ "name": "BotHook" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["data"]["name"], "BotHook");
}

#[tokio::test]
async fn webhooks_only_post_in_space_text_channels_and_respect_cap() {
    let s = setup().await;
    let voice = s.server.create_voice_channel(&s.space, "voice").await;
    let (status, _) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{voice}/webhooks"),
            &s.owner.auth_header(),
            &json!({ "name": "x" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let friend = s.server.create_user_with_token("friend").await;
    let dm = s.server.create_dm(&s.owner.user.id, &friend.user.id).await;
    let (status, _) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{dm}/webhooks"),
            &s.owner.auth_header(),
            &json!({ "name": "x" }),
        ),
    )
    .await;
    assert!(status.is_client_error(), "got {status}");

    // Federated (remote-origin) spaces reject webhooks.
    let (_remote_space, remote_channel) = s.server.mirror_remote_space("remote.example").await;
    let admin = s.server.create_admin_with_token("instadmin").await;
    let (status, _) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{remote_channel}/webhooks"),
            &admin.auth_header(),
            &json!({ "name": "FedHook" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Channel webhook limit (15) applies to both creation and moves.
    for i in 0..15 {
        create_webhook(&s, &format!("Hook {i}")).await;
    }
    let (status, _) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{}/webhooks", s.channel),
            &s.owner.auth_header(),
            &json!({ "name": "Hook 16" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let other_channel = s.server.create_channel(&s.space, "other").await;
    let (status, other_hook) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{other_channel}/webhooks"),
            &s.owner.auth_header(),
            &json!({ "name": "Movable" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let other_id = other_hook["data"]["id"].as_str().unwrap();
    let (status, _) = call(
        &s.server,
        authenticated_json_request(
            Method::PATCH,
            &format!("/api/v1/webhooks/{other_id}"),
            &s.owner.auth_header(),
            &json!({ "channel_id": s.channel }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn list_space_webhooks_respects_channel_overwrites() {
    let s = setup().await;
    let secret_channel = s.server.create_channel(&s.space, "secret-ops").await;
    let public_hook = create_webhook(&s, "PublicHook").await;

    let (status, secret_hook) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{secret_channel}/webhooks"),
            &s.owner.auth_header(),
            &json!({ "name": "SecretHook" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{secret_hook}");

    let manager = s.server.create_user_with_token("manager").await;
    s.server.add_member(&s.space, &manager.user.id).await;
    let role = s
        .server
        .create_role(&s.space, "HookMgr", &["manage_webhooks"])
        .await;
    s.server
        .assign_role(&s.space, &manager.user.id, &role)
        .await;

    // Deny manage_webhooks for this manager on secret_channel.
    accordserver::db::permission_overwrites::upsert_overwrite(
        s.server.pool(),
        &secret_channel,
        &PermissionOverwrite {
            id: manager.user.id.clone(),
            overwrite_type: "member".into(),
            allow: vec![],
            deny: vec!["manage_webhooks".into()],
        },
    )
    .await
    .unwrap();

    let (status, listed) = call(
        &s.server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/spaces/{}/webhooks", s.space),
            &manager.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let hooks = listed["data"].as_array().unwrap();
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0]["id"], public_hook["id"]);
}

#[tokio::test]
async fn executing_posts_a_message_as_the_webhook() {
    let s = setup().await;
    let hook = create_webhook(&s, "Uptime").await;
    let mut rx = s
        .server
        .state
        .gateway_tx
        .read()
        .await
        .as_ref()
        .unwrap()
        .subscribe();

    // No wait: an empty 204, like the services expect.
    let (status, body) = call(
        &s.server,
        anonymous(
            Method::POST,
            &execute_uri(&hook),
            &json!({ "content": "Website is down" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(body, Value::Null);
    let event = rx.try_recv().unwrap();
    assert_eq!(event.event["type"], "message.create");
    assert_eq!(event.event["data"]["webhook_id"], hook["id"]);
    assert_eq!(event.event["data"]["author_id"], hook["user_id"]);

    // wait=true answers with the message, and a per-message name shows.
    let (status, message) = call(
        &s.server,
        anonymous(
            Method::POST,
            &format!("{}?wait=true", execute_uri(&hook)),
            &json!({
                "content": "Back up",
                "username": "Uptime Kuma",
                "avatar_url": "https://example.test/a.png",
                "embeds": [{"title": "Monitor up", "color": 3066993, "footer": {}}]
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{message}");
    assert_eq!(message["content"], "Back up");
    assert_eq!(message["webhook_author"]["name"], "Uptime Kuma");
    assert!(message["webhook_author"].get("avatar_url").is_none());
    assert_eq!(message["embeds"][0]["title"], "Monitor up");
    assert!(message["embeds"][0]["footer"].is_null());

    // The name override survives a reload of the channel.
    let (_, listed) = call(
        &s.server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/channels/{}/messages", s.channel),
            &s.owner.auth_header(),
        ),
    )
    .await;
    let names: Vec<&Value> = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| &m["webhook_author"]["name"])
        .collect();
    assert!(names.contains(&&json!("Uptime Kuma")));
}

#[tokio::test]
async fn a_wrong_token_or_invalid_payload_is_refused() {
    let s = setup().await;
    let hook = create_webhook(&s, "Hook").await;
    let wrong = format!(
        "/api/v1/webhooks/{}/{}",
        hook["id"].as_str().unwrap(),
        "x".repeat(68)
    );
    let (status, _) = call(
        &s.server,
        anonymous(Method::POST, &wrong, &json!({"content": "hi"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(
        &s.server,
        anonymous(
            Method::POST,
            "/api/v1/webhooks/123/abc",
            &json!({"content": "hi"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(
        &s.server,
        anonymous(
            Method::POST,
            &execute_uri(&hook),
            &json!({"content": "   "}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(
        &s.server,
        anonymous(
            Method::POST,
            &execute_uri(&hook),
            &json!({"content": "x".repeat(4001)}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let too_many_embeds: Vec<Value> = (0..11).map(|i| json!({"title": format!("e{i}")})).collect();
    let (status, _) = call(
        &s.server,
        anonymous(
            Method::POST,
            &execute_uri(&hook),
            &json!({"embeds": too_many_embeds}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // GET on the URL lets an integration check it, without the secret.
    let (status, info) = call(
        &s.server,
        anonymous(Method::GET, &execute_uri(&hook), &Value::Null),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(info["name"], "Hook");
    assert!(info.get("token").is_none());
}

#[tokio::test]
async fn avatar_url_ssrf_and_scheme_validation() {
    let s = setup().await;
    let hook = create_webhook(&s, "Hook").await;
    let uri = execute_uri(&hook);

    for bad_url in [
        "javascript:alert(1)",
        "file:///etc/passwd",
        "data:image/png;base64,AAAA",
        "http://localhost/secret",
        "http://127.0.0.1:8080/internal",
        "http://169.254.169.254/latest/meta-data/",
        "http://10.0.0.5/avatar.png",
        "http://[::1]/avatar.png",
        "http://[::ffff:127.0.0.1]/avatar.png",
        "https://user:pass@example.test/avatar.png",
    ] {
        let (status, body) = call(
            &s.server,
            anonymous(
                Method::POST,
                &uri,
                &json!({ "content": "hi", "avatar_url": bad_url }),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "expected 400 for avatar_url {bad_url}, got {body}"
        );
    }

    // Empty avatar_url and valid public https URL are accepted.
    for ok_url in ["", "https://example.test/icon.png"] {
        let (status, body) = call(
            &s.server,
            anonymous(
                Method::POST,
                &uri,
                &json!({ "content": "hi", "avatar_url": ok_url }),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "expected 204 for avatar_url {ok_url:?}, got {body}"
        );
    }

    // Management endpoint rejects remote http(s) avatar URLs without leaving orphan bot users.
    let users_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(s.server.pool())
        .await
        .unwrap();
    let (status, _) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{}/webhooks", s.channel),
            &s.owner.auth_header(),
            &json!({ "name": "BadAvatar", "avatar": "https://example.test/a.png" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let users_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(s.server.pool())
        .await
        .unwrap();
    assert_eq!(users_before, users_after);
}

#[tokio::test]
async fn everyone_pings_and_allowed_mentions_are_enforced() {
    let s = setup().await;
    let member = s.server.create_user_with_token("alice").await;
    s.server.add_member(&s.space, &member.user.id).await;
    let hook = create_webhook(&s, "Hook").await;
    let uri = format!("{}?wait=true", execute_uri(&hook));

    let (_, quiet) = call(
        &s.server,
        anonymous(Method::POST, &uri, &json!({"content": "@everyone @alice"})),
    )
    .await;
    assert_eq!(quiet["mention_everyone"], false);
    assert_eq!(quiet["mentions"], json!([member.user.id]));

    let (_, suppressed) = call(
        &s.server,
        anonymous(
            Method::POST,
            &uri,
            &json!({"content": "@everyone @alice", "allowed_mentions": {"parse": []}}),
        ),
    )
    .await;
    assert_eq!(suppressed["mention_everyone"], false);
    assert_eq!(suppressed["mentions"], json!([]));

    let (_, loud) = call(
        &s.server,
        anonymous(
            Method::POST,
            &uri,
            &json!({"content": "@everyone hi", "allowed_mentions": {"parse": ["everyone"]}}),
        ),
    )
    .await;
    assert_eq!(loud["mention_everyone"], true);
}

#[tokio::test]
async fn a_webhook_edits_and_deletes_only_its_own_messages() {
    let s = setup().await;
    let hook = create_webhook(&s, "Hook").await;
    let other_hook = create_webhook(&s, "OtherHook").await;
    let (_, message) = call(
        &s.server,
        anonymous(
            Method::POST,
            &format!("{}?wait=true", execute_uri(&hook)),
            &json!({"content": "first", "username": "CustomBot"}),
        ),
    )
    .await;
    let msg_id = message["id"].as_str().unwrap();
    let message_uri = format!("{}/messages/{msg_id}", execute_uri(&hook));

    // Edit that would make the message empty is refused.
    let (status, _) = call(
        &s.server,
        anonymous(Method::PATCH, &message_uri, &json!({"content": "   "})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, edited) = call(
        &s.server,
        anonymous(Method::PATCH, &message_uri, &json!({"content": "edited"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(edited["content"], "edited");
    assert_eq!(edited["webhook_author"]["name"], "CustomBot");

    // Another webhook cannot edit or delete this webhook's message.
    let cross_uri = format!("{}/messages/{msg_id}", execute_uri(&other_hook));
    let (status, _) = call(
        &s.server,
        anonymous(Method::PATCH, &cross_uri, &json!({"content": "stolen"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(
        &s.server,
        anonymous(Method::DELETE, &cross_uri, &Value::Null),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // A member's message is out of reach.
    let (_, posted) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{}/messages", s.channel),
            &s.owner.auth_header(),
            &json!({"content": "mine"}),
        ),
    )
    .await;
    let other_uri = format!(
        "{}/messages/{}",
        execute_uri(&hook),
        posted["data"]["id"].as_str().unwrap()
    );
    let (status, _) = call(
        &s.server,
        anonymous(Method::DELETE, &other_uri, &Value::Null),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = call(
        &s.server,
        anonymous(Method::DELETE, &message_uri, &Value::Null),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(
        &s.server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/channels/{}/messages/{msg_id}", s.channel),
            &s.owner.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn managers_list_rename_move_avatar_and_delete_webhooks() {
    let s = setup().await;
    let hook = create_webhook(&s, "Hook").await;
    let other = s.server.create_channel(&s.space, "general").await;
    let other_space = s.server.create_space(&s.owner.user.id, "other-space").await;
    let foreign_channel = s.server.create_channel(&other_space, "foreign").await;
    let id = hook["id"].as_str().unwrap();

    let (_, listed) = call(
        &s.server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/spaces/{}/webhooks", s.space),
            &s.owner.auth_header(),
        ),
    )
    .await;
    assert_eq!(listed["data"].as_array().unwrap().len(), 1);

    // Moving a webhook across spaces is rejected.
    let (status, _) = call(
        &s.server,
        authenticated_json_request(
            Method::PATCH,
            &format!("/api/v1/webhooks/{id}"),
            &s.owner.auth_header(),
            &json!({"channel_id": foreign_channel}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Rename, move within space, and set a data: URI avatar.
    let (status, updated) = call(
        &s.server,
        authenticated_json_request(
            Method::PATCH,
            &format!("/api/v1/webhooks/{id}"),
            &s.owner.auth_header(),
            &json!({
                "name": "Renamed",
                "channel_id": other,
                "avatar": test_png_data_uri(),
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["name"], "Renamed");
    assert_eq!(updated["data"]["channel_id"], other.as_str());
    assert!(updated["data"]["avatar"]
        .as_str()
        .is_some_and(|a| a.starts_with("/cdn/avatars/")));

    // Clearing avatar with "" removes it.
    let (status, cleared) = call(
        &s.server,
        authenticated_json_request(
            Method::PATCH,
            &format!("/api/v1/webhooks/{id}"),
            &s.owner.auth_header(),
            &json!({"avatar": ""}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cleared}");
    assert!(cleared["data"]["avatar"].is_null());

    // Its bot user carries the new name.
    let user =
        accordserver::db::users::get_user(s.server.pool(), hook["user_id"].as_str().unwrap())
            .await
            .unwrap();
    assert_eq!(user.display_name.as_deref(), Some("Renamed"));
    assert!(user.bot);

    // Posts now land in the new channel.
    let (_, message) = call(
        &s.server,
        anonymous(
            Method::POST,
            &format!("{}?wait=true", execute_uri(&hook)),
            &json!({"content": "moved"}),
        ),
    )
    .await;
    assert_eq!(message["channel_id"], other.as_str());

    let (status, _) = call(
        &s.server,
        authenticated_request(
            Method::DELETE,
            &format!("/api/v1/webhooks/{id}"),
            &s.owner.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &s.server,
        anonymous(
            Method::POST,
            &execute_uri(&hook),
            &json!({"content": "gone"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Past messages keep their author.
    assert!(
        accordserver::db::users::get_user(s.server.pool(), hook["user_id"].as_str().unwrap())
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn webhook_execution_is_rate_limited_per_webhook() {
    let s = setup().await;
    let hook1 = create_webhook(&s, "Hook1").await;
    let hook2 = create_webhook(&s, "Hook2").await;

    // Invalid token calls must not consume the valid webhook's per-webhook quota.
    let wrong_uri = format!(
        "/api/v1/webhooks/{}/{}",
        hook1["id"].as_str().unwrap(),
        "z".repeat(68)
    );
    for _ in 0..3 {
        let (status, _) = call(
            &s.server,
            anonymous(Method::POST, &wrong_uri, &json!({"content": "probe"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    // 30 valid requests exhaust hook1's per-webhook bucket (IP bucket capacity is 70).
    let uri1 = execute_uri(&hook1);
    for i in 0..30 {
        let (status, body) = call(
            &s.server,
            anonymous(Method::POST, &uri1, &json!({"content": format!("msg {i}")})),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT, "call {i} failed: {body}");
    }

    // The 31st request is rate-limited with 429 and Retry-After.
    let (status, headers, body) = call_raw(
        &s.server,
        anonymous(Method::POST, &uri1, &json!({"content": "over limit"})),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(headers.contains_key("retry-after"));

    // A separate webhook has its own independent per-webhook bucket.
    let (status, body) = call(
        &s.server,
        anonymous(
            Method::POST,
            &execute_uri(&hook2),
            &json!({"content": "independent"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
}
