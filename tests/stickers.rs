//! Stickers: managed with `manage_emojis`, magic-byte validated, sent one per
//! message, usable in another space the sender can access with external sticker
//! permission, with CDN cleanup and guest/bot/timeout/remote-space guards.
mod common;

use std::sync::Arc;

use accordserver::db::stickers::{create_within_limit, NewSticker};
use accordserver::middleware::auth::create_token_hash;
use base64::Engine;
use common::{authenticated_json_request, authenticated_request, TestServer, TestUser};
use http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

fn png_bytes() -> Vec<u8> {
    vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x00, 0x02, 0x00, 0x01, 0xE2, 0x21, 0xBC, 0x33, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ]
}

fn gif_bytes() -> Vec<u8> {
    let mut b = b"GIF89a".to_vec();
    b.extend_from_slice(&[0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x3B]);
    b
}

fn webp_bytes() -> Vec<u8> {
    let mut b = b"RIFF".to_vec();
    b.extend_from_slice(&[0x12, 0x00, 0x00, 0x00]);
    b.extend_from_slice(b"WEBP");
    b.extend_from_slice(b"VP8L");
    b.extend_from_slice(&[0x06, 0x00, 0x00, 0x00, 0x2F, 0x00, 0x00, 0x00, 0x00, 0x00]);
    b
}

fn data_uri(mime: &str, bytes: &[u8]) -> String {
    format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

fn png() -> String {
    data_uri("image/png", &png_bytes())
}

async fn call(server: &TestServer, request: Request<axum::body::Body>) -> (StatusCode, Value) {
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

async fn upload_image(
    server: &TestServer,
    space: &str,
    who: &TestUser,
    name: &str,
    image: &str,
) -> (StatusCode, Value) {
    call(
        server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/spaces/{space}/stickers"),
            &who.auth_header(),
            &json!({"name": name, "description": "A party", "tags": "🎉", "image": image}),
        ),
    )
    .await
}

async fn upload(
    server: &TestServer,
    space: &str,
    who: &TestUser,
    name: &str,
) -> (StatusCode, Value) {
    upload_image(server, space, who, name, &png()).await
}

#[tokio::test]
async fn managers_upload_get_update_and_delete_stickers_with_cdn_cleanup() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let member = server.create_user_with_token("member").await;
    let outsider = server.create_user_with_token("outsider").await;
    let space = server.create_space(&owner.user.id, "space").await;
    let other_space = server.create_space(&owner.user.id, "other").await;
    server.add_member(&space, &member.user.id).await;

    // Unauthenticated -> 401; non-member -> 403; regular member cannot upload -> 403.
    let (status, _) = call(
        &server,
        Request::builder()
            .method(Method::GET)
            .uri(format!("/api/v1/spaces/{space}/stickers"))
            .body(axum::body::Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/spaces/{space}/stickers"),
            &outsider.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = upload(&server, &space, &member, "Party").await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Owner uploads PNG, GIF, and WebP stickers.
    let (status, created) = upload(&server, &space, &owner, "Party").await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let sticker = created["data"].clone();
    assert_eq!(sticker["format"], "png");
    let image_url = sticker["image"].as_str().unwrap();
    let expected_prefix = format!("/cdn/emojis/{space}/sticker-");
    assert!(image_url.starts_with(&expected_prefix));
    let disk_path = server
        .state
        .storage_path
        .join(image_url.strip_prefix("/cdn/").unwrap());
    assert!(disk_path.exists(), "uploaded sticker should exist on disk");

    let (status, gif_res) = upload_image(
        &server,
        &space,
        &owner,
        "Dance",
        &data_uri("image/gif", &gif_bytes()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{gif_res}");
    assert_eq!(gif_res["data"]["format"], "gif");

    let (status, webp_res) = upload_image(
        &server,
        &space,
        &owner,
        "Wave",
        &data_uri("image/webp", &webp_bytes()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{webp_res}");
    assert_eq!(webp_res["data"]["format"], "webp");

    // Member can list and fetch a single sticker.
    let (status, listed) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/spaces/{space}/stickers"),
            &member.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["data"].as_array().unwrap().len(), 3);

    let sticker_id = sticker["id"].as_str().unwrap();
    let (status, fetched) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/spaces/{space}/stickers/{sticker_id}"),
            &member.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["data"]["name"], "Party");

    // Cross-space lookup/mutation must return 404.
    let wrong_uri = format!("/api/v1/spaces/{other_space}/stickers/{sticker_id}");
    let (status, _) = call(
        &server,
        authenticated_request(Method::GET, &wrong_uri, &owner.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(
        &server,
        authenticated_request(Method::DELETE, &wrong_uri, &owner.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Granting a role with `manage_emojis` lets member update & delete stickers.
    let role_id = server
        .create_role(&space, "StickerManager", &["manage_emojis"])
        .await;
    server.assign_role(&space, &member.user.id, &role_id).await;

    let uri = format!("/api/v1/spaces/{space}/stickers/{sticker_id}");
    let (status, renamed) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &uri,
            &member.auth_header(),
            &json!({"name": "Fiesta"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    assert_eq!(renamed["data"]["name"], "Fiesta");
    assert_eq!(renamed["data"]["description"], "A party");

    // Empty description clears it.
    let (status, cleared) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &uri,
            &member.auth_header(),
            &json!({"description": ""}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(cleared["data"]["description"].is_null());

    // Delete removes DB row AND cleans up the CDN file on disk.
    let (status, _) = call(
        &server,
        authenticated_request(Method::DELETE, &uri, &member.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !disk_path.exists(),
        "deleted sticker file should be removed from storage"
    );

    // Audit log recorded create, update, and delete entries.
    let (status, audit) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/spaces/{space}/audit-log"),
            &owner.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let actions: Vec<&str> = audit["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["action_type"].as_str())
        .collect();
    assert!(actions.contains(&"sticker_create"));
    assert!(actions.contains(&"sticker_update"));
    assert!(actions.contains(&"sticker_delete"));
}

#[tokio::test]
async fn rejects_invalid_and_spoofed_media_and_enforces_size_and_count_caps() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let admin = server.create_admin_with_token("admin").await;
    let space = server.create_space(&owner.user.id, "space").await;

    // Spoofed MIME: HTML/script pretending to be PNG -> 400.
    let html_as_png = data_uri("image/png", b"<html><script>alert(1)</script></html>");
    let (status, _) = upload_image(&server, &space, &owner, "Spoofed", &html_as_png).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Mismatched MIME: GIF magic bytes declared as image/png -> 400.
    let gif_as_png = data_uri("image/png", &gif_bytes());
    let (status, _) = upload_image(&server, &space, &owner, "Mismatch", &gif_as_png).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Unsupported type (JPEG) -> 400.
    let jpeg = data_uri("image/jpeg", &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]);
    let (status, _) = upload_image(&server, &space, &owner, "Jpeg", &jpeg).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Empty payload -> 400.
    let empty = "data:image/png;base64,";
    let (status, _) = upload_image(&server, &space, &owner, "Empty", empty).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Invalid names (too short, control characters) -> 400.
    let (status, _) = upload(&server, &space, &owner, "a").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = upload(&server, &space, &owner, "bad\nname").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Enforce ServerSettings.max_emoji_size -> 413 Payload Too Large.
    let mut small_settings = (*server.state.settings.load_full()).clone();
    small_settings.max_emoji_size = 32;
    server.state.settings.store(Arc::new(small_settings));
    let (status, _) = upload(&server, &space, &owner, "TooBig").await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    // Restore normal max_emoji_size.
    let mut normal_settings = (*server.state.settings.load_full()).clone();
    normal_settings.max_emoji_size = 256 * 1024;
    server.state.settings.store(Arc::new(normal_settings));

    // Automod blocked hash must also block sticker upload -> 400.
    let digest = accordserver::automod::hash(&png_bytes());
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PUT,
            &format!("/api/v1/automod/*/hashes/{digest}"),
            &admin.auth_header(),
            &json!({"reason": "blocked"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = upload(&server, &space, &owner, "Blocked").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Per-space cap of 60 stickers: seed 60 rows, 61st upload must fail with 400.
    let space2 = server.create_space(&owner.user.id, "capped").await;
    for i in 0..60 {
        let id = format!("stk-{i}");
        let name = format!("Sticker {i}");
        let img = format!("/cdn/emojis/{space2}/sticker-{id}.gif");
        create_within_limit(
            server.pool(),
            &NewSticker {
                id: &id,
                space_id: &space2,
                creator_id: &owner.user.id,
                name: &name,
                description: None,
                tags: None,
                image: &img,
                format: "gif",
            },
            60,
        )
        .await
        .unwrap();
    }
    let gif_uri = data_uri("image/gif", &gif_bytes());
    let (status, _) = upload_image(&server, &space2, &owner, "SixtyFirst", &gif_uri).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_sticker_is_sent_as_a_message_and_survives_sticker_deletion() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let peer = server.create_user_with_token("peer").await;
    let space = server.create_space(&owner.user.id, "space").await;
    let channel = server.create_channel(&space, "general").await;
    let other_channel = server.create_channel(&space, "other").await;
    let dm_channel = server.create_dm(&owner.user.id, &peer.user.id).await;

    let (_, created) = upload(&server, &space, &owner, "Party").await;
    let sticker_id = created["data"]["id"].as_str().unwrap().to_string();

    // Sending a sticker in a DM channel is rejected -> 400.
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{dm_channel}/stickers/{sticker_id}"),
            &owner.auth_header(),
            &json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Send sticker in space channel -> 200 with stickers array.
    let (status, sent) = call(
        &server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{channel}/stickers/{sticker_id}"),
            &owner.auth_header(),
            &json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{sent}");
    let msg_id = sent["data"]["id"].as_str().unwrap().to_string();
    assert_eq!(sent["data"]["stickers"][0]["id"], sticker_id.as_str());
    assert_eq!(sent["data"]["stickers"][0]["name"], "Party");
    assert_eq!(sent["data"]["stickers"][0]["format"], "png");

    // Replying to a message in the same channel succeeds; cross-channel reply_to fails.
    let (status, reply_sent) = call(
        &server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{channel}/stickers/{sticker_id}"),
            &owner.auth_header(),
            &json!({"reply_to": msg_id}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply_sent}");
    assert_eq!(reply_sent["data"]["reply_to"], msg_id.as_str());

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{other_channel}/stickers/{sticker_id}"),
            &owner.auth_header(),
            &json!({"reply_to": msg_id}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Message history and single-message GET carry the sticker.
    let (status, history) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/channels/{channel}/messages"),
            &owner.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(history["data"][0]["stickers"][0]["format"], "png");

    // Delete the sticker; history still preserves a fallback stub.
    let (status, _) = call(
        &server,
        authenticated_request(
            Method::DELETE,
            &format!("/api/v1/spaces/{space}/stickers/{sticker_id}"),
            &owner.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, after_delete) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/channels/{channel}/messages/{msg_id}"),
            &owner.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        after_delete["data"]["stickers"][0]["id"],
        sticker_id.as_str()
    );
    assert_eq!(
        after_delete["data"]["stickers"][0]["name"],
        "Deleted sticker"
    );
    assert!(after_delete["data"]["stickers"][0]["image"].is_null());
}

#[tokio::test]
async fn external_stickers_require_source_membership_and_channel_permission() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let friend = server.create_user_with_token("friend").await;
    let home = server.create_space(&owner.user.id, "home").await;
    let other = server.create_space(&owner.user.id, "other").await;
    server.add_member(&home, &friend.user.id).await;
    let channel = server.create_channel(&home, "general").await;
    let (_, created) = upload(&server, &other, &owner, "Elsewhere").await;
    let uri = format!(
        "/api/v1/channels/{channel}/stickers/{}",
        created["data"]["id"].as_str().unwrap()
    );

    // Owner belongs to both spaces -> 200.
    let (status, _) = call(
        &server,
        authenticated_json_request(Method::POST, &uri, &owner.auth_header(), &json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Friend does not belong to `other` -> 403.
    let (status, _) = call(
        &server,
        authenticated_json_request(Method::POST, &uri, &friend.auth_header(), &json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Friend joins `other`, but channel overwrite denies external stickers & emojis -> 403.
    server.add_member(&other, &friend.user.id).await;
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PUT,
            &format!("/api/v1/channels/{channel}/permissions/{}", friend.user.id),
            &owner.auth_header(),
            &json!({
                "type": "member",
                "allow": [],
                "deny": ["use_external_stickers", "use_external_emojis"]
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = call(
        &server,
        authenticated_json_request(Method::POST, &uri, &friend.auth_header(), &json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Granting `use_external_stickers` allows sending the external sticker -> 200.
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PUT,
            &format!("/api/v1/channels/{channel}/permissions/{}", friend.user.id),
            &owner.auth_header(),
            &json!({
                "type": "member",
                "allow": ["use_external_stickers"],
                "deny": ["use_external_emojis"]
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = call(
        &server,
        authenticated_json_request(Method::POST, &uri, &friend.auth_header(), &json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn guest_and_bot_guards_are_enforced() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let (_bot_owner, bot) = server
        .create_bot_with_token("bot_owner", "sticker_bot")
        .await;
    let space_a = server.create_space(&owner.user.id, "space_a").await;
    let space_b = server.create_space(&owner.user.id, "space_b").await;
    let chan_a = server.create_channel(&space_a, "public").await;

    // Enable guest access on space_a and anonymous read on chan_a.
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &format!("/api/v1/spaces/{space_a}"),
            &owner.auth_header(),
            &json!({"allow_guest_access": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &format!("/api/v1/channels/{chan_a}"),
            &owner.auth_header(),
            &json!({"allow_anonymous_read": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, created_a) = upload(&server, &space_a, &owner, "Welcome").await;
    let sticker_a = created_a["data"]["id"].as_str().unwrap().to_string();
    let (_, created_b) = upload(&server, &space_b, &owner, "Secret").await;
    let sticker_b = created_b["data"]["id"].as_str().unwrap().to_string();

    // Insert a guest token scoped to space_a.
    let guest_token = "sticker-guest-token";
    let guest_hash = create_token_hash(guest_token);
    sqlx::query(&accordserver::db::q(
        "INSERT INTO guest_tokens (token_hash, space_id, expires_at) VALUES (?, ?, ?)",
    ))
    .bind(&guest_hash)
    .bind(&space_a)
    .bind("2099-12-31T23:59:59+00:00")
    .execute(server.pool())
    .await
    .unwrap();
    let guest_auth = format!("Bearer {guest_token}");

    // Guest can read stickers in scoped space_a, cannot read space_b.
    let (status, listed) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/spaces/{space_a}/stickers"),
            &guest_auth,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed["data"].as_array().unwrap().len(), 1);

    let (status, _) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/spaces/{space_b}/stickers"),
            &guest_auth,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Guest cannot create, update, delete, or send stickers.
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/spaces/{space_a}/stickers"),
            &guest_auth,
            &json!({"name": "Guest", "image": png()}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &format!("/api/v1/spaces/{space_a}/stickers/{sticker_a}"),
            &guest_auth,
            &json!({"name": "Nope"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        &server,
        authenticated_request(
            Method::DELETE,
            &format!("/api/v1/spaces/{space_a}/stickers/{sticker_a}"),
            &guest_auth,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{chan_a}/stickers/{sticker_a}"),
            &guest_auth,
            &json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Non-member bot cannot list, create, or send stickers -> 403.
    let (status, _) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/spaces/{space_a}/stickers"),
            &bot.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{chan_a}/stickers/{sticker_a}"),
            &bot.auth_header(),
            &json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Member bot without manage_emojis can list & send space_a sticker, cannot
    // upload or use space_b's sticker.
    server.add_member(&space_a, &bot.user.id).await;
    let (status, _) = upload(&server, &space_a, &bot, "BotUpload").await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{chan_a}/stickers/{sticker_a}"),
            &bot.auth_header(),
            &json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{chan_a}/stickers/{sticker_b}"),
            &bot.auth_header(),
            &json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Member bot with manage_emojis role can upload and delete stickers.
    let bot_role = server
        .create_role(&space_a, "BotStickerMgr", &["manage_emojis"])
        .await;
    server.assign_role(&space_a, &bot.user.id, &bot_role).await;
    let (status, bot_created) = upload(&server, &space_a, &bot, "BotOk").await;
    assert_eq!(status, StatusCode::OK, "{bot_created}");
    let bot_sticker_id = bot_created["data"]["id"].as_str().unwrap();
    let (status, _) = call(
        &server,
        authenticated_request(
            Method::DELETE,
            &format!("/api/v1/spaces/{space_a}/stickers/{bot_sticker_id}"),
            &bot.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn timed_out_member_and_remote_space_are_blocked() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let member = server.create_user_with_token("member").await;
    let admin = server.create_admin_with_token("admin").await;
    let space = server.create_space(&owner.user.id, "space").await;
    let channel = server.create_channel(&space, "general").await;
    server.add_member(&space, &member.user.id).await;

    let (_, created) = upload(&server, &space, &owner, "Party").await;
    let sticker_id = created["data"]["id"].as_str().unwrap();

    // Timeout member until far future -> cannot send sticker (403).
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            &format!("/api/v1/spaces/{space}/members/{}", member.user.id),
            &owner.auth_header(),
            &json!({"communication_disabled_until": "2099-01-01T00:00:00Z"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/channels/{channel}/stickers/{sticker_id}"),
            &member.auth_header(),
            &json!({}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Remote-homed (mirrored) space rejects sticker creation even for an admin -> 403.
    let (remote_space, _remote_chan) = server.mirror_remote_space("remote.test").await;
    let (status, _) = upload(&server, &remote_space, &admin, "Remote").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
