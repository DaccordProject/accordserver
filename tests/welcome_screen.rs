//! Integration tests for space welcome screens (`GET`/`PATCH /spaces/{id}/welcome-screen`).
mod common;

use common::{authenticated_json_request, authenticated_request, json_request, TestServer};
use http::{Method, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

async fn call(
    server: &TestServer,
    request: http::Request<axum::body::Body>,
) -> (StatusCode, Value) {
    let response = server.router().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn managers_set_and_members_read_welcome_screen() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let member = server.create_user_with_token("member").await;
    let manager = server.create_user_with_token("manager").await;
    let space = server.create_space(&owner.user.id, "space").await;
    server.add_member(&space, &member.user.id).await;
    server.add_member(&space, &manager.user.id).await;
    let role = server
        .create_role(&space, "space_mgr", &["manage_space"])
        .await;
    server.assign_role(&space, &manager.user.id, &role).await;
    let general = server.create_channel(&space, "general").await;
    let uri = format!("/api/v1/spaces/{space}/welcome-screen");

    // Default unconfigured state
    let (status, empty) = call(
        &server,
        authenticated_request(Method::GET, &uri, &member.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty["data"]["enabled"], false);
    assert_eq!(empty["data"]["description"], Value::Null);
    assert_eq!(empty["data"]["channels"], json!([]));

    // Regular member without manage_space cannot PATCH
    let body = json!({
        "enabled": true,
        "description": "  Welcome!  ",
        "unknown_field": "ignored",
        "channels": [{
            "channel_id": general,
            "description": "  Say hi  ",
            "emoji": " 👋 ",
            "extra": 42
        }]
    });
    let (status, _) = call(
        &server,
        authenticated_json_request(Method::PATCH, &uri, &member.auth_header(), &body),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Subscribe to gateway events before PATCH
    let mut rx = server
        .state
        .gateway_tx
        .read()
        .await
        .as_ref()
        .unwrap()
        .subscribe();

    // Role with manage_space can PATCH
    let (status, saved) = call(
        &server,
        authenticated_json_request(Method::PATCH, &uri, &manager.auth_header(), &body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    assert_eq!(saved["data"]["enabled"], true);
    assert_eq!(saved["data"]["description"], "Welcome!");
    assert_eq!(saved["data"]["channels"][0]["channel_id"], general);
    assert_eq!(saved["data"]["channels"][0]["description"], "Say hi");
    assert_eq!(saved["data"]["channels"][0]["emoji"], "👋");

    // Verify gateway broadcast (audit_log.create + welcome_screen.update)
    let mut saw_welcome_event = false;
    while let Ok(msg) = rx.try_recv() {
        if msg.event["type"] == "welcome_screen.update" {
            assert_eq!(msg.space_id.as_deref(), Some(space.as_str()));
            assert_eq!(msg.intent, "spaces");
            assert_eq!(msg.event["data"]["space_id"], space);
            assert_eq!(msg.event["data"]["welcome_screen"]["enabled"], true);
            saw_welcome_event = true;
        }
    }
    assert!(
        saw_welcome_event,
        "expected welcome_screen.update gateway event"
    );

    // Verify audit log entry
    let entries = accordserver::db::audit_log::list_entries(
        server.pool(),
        &space,
        Some("welcome_screen_update"),
        None,
        None,
        10,
    )
    .await
    .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].user_id, manager.user.id);

    // Member reads updated screen
    let (status, read) = call(
        &server,
        authenticated_request(Method::GET, &uri, &member.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(read["data"]["description"], "Welcome!");
    assert_eq!(read["data"]["channels"][0]["emoji"], "👋");

    // Partial PATCH only updates provided fields
    let (status, partial) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &uri,
            &owner.auth_header(),
            &json!({"enabled": false}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(partial["data"]["enabled"], false);
    assert_eq!(partial["data"]["description"], "Welcome!");
    assert_eq!(partial["data"]["channels"].as_array().unwrap().len(), 1);

    // Explicit null clears description
    let (status, cleared) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &uri,
            &owner.auth_header(),
            &json!({"description": null}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cleared["data"]["description"], Value::Null);
}

#[tokio::test]
async fn channel_ownership_and_deletion_handling() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let friend = server.create_user_with_token("friend").await;
    let space = server.create_space(&owner.user.id, "space").await;
    let other_space = server.create_space(&owner.user.id, "other").await;
    let general = server.create_channel(&space, "general").await;
    let temp = server.create_channel(&space, "temp").await;
    let elsewhere = server.create_channel(&other_space, "elsewhere").await;
    let dm = server.create_dm(&owner.user.id, &friend.user.id).await;
    let uri = format!("/api/v1/spaces/{space}/welcome-screen");

    // Cross-space channel rejected
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &uri,
            &owner.auth_header(),
            &json!({"channels": [{"channel_id": elsewhere, "description": "Nope"}]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // DM channel rejected
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &uri,
            &owner.auth_header(),
            &json!({"channels": [{"channel_id": dm, "description": "DM"}]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Nonexistent channel rejected
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &uri,
            &owner.auth_header(),
            &json!({"channels": [{"channel_id": "missing-channel-id", "description": "Missing"}]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Valid channels save
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &uri,
            &owner.auth_header(),
            &json!({
                "enabled": true,
                "channels": [
                    {"channel_id": general, "description": "Main"},
                    {"channel_id": temp, "description": "Temporary"}
                ]
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Deleting a channel drops it from GET and allows subsequent partial PATCH
    accordserver::db::channels::delete_channel(server.pool(), &temp)
        .await
        .unwrap();

    let (status, after_delete) = call(
        &server,
        authenticated_request(Method::GET, &uri, &owner.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let chans = after_delete["data"]["channels"].as_array().unwrap();
    assert_eq!(chans.len(), 1);
    assert_eq!(chans[0]["channel_id"], general);

    let (status, after_patch) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &uri,
            &owner.auth_header(),
            &json!({"enabled": false}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after_patch["data"]["enabled"], false);
    assert_eq!(after_patch["data"]["channels"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn visibility_rules_for_private_public_and_nonexistent_spaces() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let outsider = server.create_user_with_token("outsider").await;
    let admin = server.create_admin_with_token("admin").await;
    let private_space = server.create_space(&owner.user.id, "private").await;
    let public_space = server.create_public_space(&owner.user.id, "public").await;

    let private_uri = format!("/api/v1/spaces/{private_space}/welcome-screen");
    let public_uri = format!("/api/v1/spaces/{public_space}/welcome-screen");

    // Configure public welcome screen
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &public_uri,
            &owner.auth_header(),
            &json!({"enabled": true, "description": "Public welcome"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Private space: unauthenticated -> 401, non-member -> 403
    let unauth_req = http::Request::builder()
        .method(Method::GET)
        .uri(&private_uri)
        .body(axum::body::Body::empty())
        .unwrap();
    assert_eq!(call(&server, unauth_req).await.0, StatusCode::UNAUTHORIZED);

    let (status, _) = call(
        &server,
        authenticated_request(Method::GET, &private_uri, &outsider.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &private_uri,
            &outsider.auth_header(),
            &json!({"enabled": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Public space: unauthenticated and non-member GET -> 200, non-member PATCH -> 403
    let unauth_public_req = http::Request::builder()
        .method(Method::GET)
        .uri(&public_uri)
        .body(axum::body::Body::empty())
        .unwrap();
    let (status, body) = call(&server, unauth_public_req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["description"], "Public welcome");

    let (status, body) = call(
        &server,
        authenticated_request(Method::GET, &public_uri, &outsider.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["description"], "Public welcome");

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &public_uri,
            &outsider.auth_header(),
            &json!({"enabled": false}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Nonexistent space -> 404 (including for instance admin on PATCH)
    let missing_uri = "/api/v1/spaces/does-not-exist/welcome-screen";
    assert_eq!(
        call(
            &server,
            authenticated_request(Method::GET, missing_uri, &owner.auth_header()),
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(
            &server,
            authenticated_json_request(
                Method::PATCH,
                missing_uri,
                &admin.auth_header(),
                &json!({"enabled": true}),
            ),
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn guest_and_bot_guards() {
    let server = TestServer::new().await;
    let (owner, bot) = server.create_bot_with_token("owner", "WelcomeBot").await;
    let space = server.create_space(&owner.user.id, "guest-space").await;
    let other_public = server
        .create_public_space(&owner.user.id, "other-pub")
        .await;

    // Enable guest access on space
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &format!("/api/v1/spaces/{space}"),
            &owner.auth_header(),
            &json!({"allow_guest_access": true}),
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
    .bind(&space)
    .bind(
        (chrono::Utc::now() + chrono::Duration::hours(1))
            .format("%Y-%m-%dT%H:%M:%S")
            .to_string(),
    )
    .execute(server.pool())
    .await
    .unwrap();
    let guest_auth = format!("Bearer {guest_token}");

    let space_uri = format!("/api/v1/spaces/{space}/welcome-screen");
    let other_uri = format!("/api/v1/spaces/{other_public}/welcome-screen");

    // Scoped guest can GET own space, cannot PATCH, cannot GET other space (even public)
    assert_eq!(
        call(
            &server,
            authenticated_request(Method::GET, &space_uri, &guest_auth),
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        call(
            &server,
            authenticated_json_request(
                Method::PATCH,
                &space_uri,
                &guest_auth,
                &json!({"enabled": true}),
            ),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &server,
            authenticated_request(Method::GET, &other_uri, &guest_auth),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // Disabling guest access revokes guest access
    assert_eq!(
        call(
            &server,
            authenticated_json_request(
                Method::PATCH,
                &format!("/api/v1/spaces/{space}"),
                &owner.auth_header(),
                &json!({"allow_guest_access": false}),
            ),
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        call(
            &server,
            authenticated_request(Method::GET, &space_uri, &guest_auth),
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );

    // Bot token with Bearer prefix is rejected
    assert_eq!(
        call(
            &server,
            authenticated_request(Method::GET, &space_uri, &format!("Bearer {}", bot.token),),
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );

    // Bot non-member cannot GET or PATCH private space
    assert_eq!(
        call(
            &server,
            authenticated_request(Method::GET, &space_uri, &bot.auth_header()),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(
            &server,
            authenticated_json_request(
                Method::PATCH,
                &space_uri,
                &bot.auth_header(),
                &json!({"enabled": true}),
            ),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // Bot member without manage_space can GET but cannot PATCH
    server.add_member(&space, &bot.user.id).await;
    assert_eq!(
        call(
            &server,
            authenticated_request(Method::GET, &space_uri, &bot.auth_header()),
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        call(
            &server,
            authenticated_json_request(
                Method::PATCH,
                &space_uri,
                &bot.auth_header(),
                &json!({"enabled": true}),
            ),
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );

    // Bot member with manage_space can PATCH
    let role = server
        .create_role(&space, "bot_mgr", &["manage_space"])
        .await;
    server.assign_role(&space, &bot.user.id, &role).await;
    assert_eq!(
        call(
            &server,
            authenticated_json_request(
                Method::PATCH,
                &space_uri,
                &bot.auth_header(),
                &json!({"enabled": true}),
            ),
        )
        .await
        .0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn input_validation_caps_and_malformed_payloads() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let space = server.create_space(&owner.user.id, "caps").await;
    let mut channels = Vec::new();
    for i in 0..6 {
        channels.push(server.create_channel(&space, &format!("c{i}")).await);
    }
    let uri = format!("/api/v1/spaces/{space}/welcome-screen");

    // Non-object JSON body
    let mut bad_req = json_request(Method::PATCH, &uri, &json!([1, 2, 3]));
    bad_req
        .headers_mut()
        .insert("Authorization", owner.auth_header().parse().unwrap());
    assert_eq!(call(&server, bad_req).await.0, StatusCode::BAD_REQUEST);

    let too_many_channels: Vec<Value> = channels
        .iter()
        .take(6)
        .map(|id| json!({"channel_id": id, "description": "ok"}))
        .collect();

    // Invalid types for enabled / description / channels
    for invalid in [
        json!({"enabled": "true"}),
        json!({"description": 123}),
        json!({"channels": null}),
        json!({"description": "x".repeat(141)}),
        json!({"channels": too_many_channels}),
        json!({"channels": [
            {"channel_id": channels[0], "description": "one"},
            {"channel_id": channels[0], "description": "two"}
        ]}),
        json!({"channels": [{"channel_id": channels[0], "description": "   "}]}),
        json!({"channels": [{"channel_id": channels[0], "description": "d".repeat(51)}]}),
        json!({
            "channels": [{"channel_id": channels[0], "description": "ok", "emoji": "e".repeat(33)}]
        }),
    ] {
        let (status, _) = call(
            &server,
            authenticated_json_request(Method::PATCH, &uri, &owner.auth_header(), &invalid),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "payload: {invalid}");
    }

    // Boundary values at exact limits (140 chars, 5 channels, 50 char line, 32 char emoji) succeed
    let max_channels: Vec<Value> = (0..5)
        .map(|i| {
            json!({
                "channel_id": channels[i],
                "description": "d".repeat(50),
                "emoji": "e".repeat(32)
            })
        })
        .collect();
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &uri,
            &owner.auth_header(),
            &json!({
                "enabled": true,
                "description": "x".repeat(140),
                "channels": max_channels
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}
