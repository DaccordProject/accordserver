//! Profile extras (pronouns, theme colours) and private user notes.
mod common;

use accordserver::db;
use accordserver::middleware::auth::{create_token_hash, generate_token};
use common::{authenticated_json_request, authenticated_request, TestServer};
use http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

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

#[tokio::test]
async fn a_user_sets_pronouns_and_theme_others_see_them() {
    let server = TestServer::new().await;
    let ada = server.create_user_with_token("ada").await;
    let bob = server.create_user_with_token("bob").await;

    // Default profile for a user with no profile row is null-safe.
    let (status, empty_mine) = call(
        &server,
        authenticated_request(Method::GET, "/api/v1/users/@me/profile", &ada.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(empty_mine["data"]["user_id"], ada.user.id);
    assert!(empty_mine["data"]["pronouns"].is_null());
    assert!(empty_mine["data"]["theme_primary"].is_null());
    assert!(empty_mine["data"]["theme_accent"].is_null());
    assert!(empty_mine["data"].get("note").is_none());

    // Set pronouns + theme colours (ignoring unknown fields for backward compat).
    let (status, body) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            "/api/v1/users/@me/profile",
            &ada.auth_header(),
            &json!({
                "pronouns": "she/her",
                "theme_primary": 5_793_266,
                "theme_accent": 15_548_997,
                "future_field": "ignored"
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, mine) = call(
        &server,
        authenticated_request(Method::GET, "/api/v1/users/@me/profile", &ada.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(mine["data"]["pronouns"], "she/her");
    assert_eq!(mine["data"]["theme_primary"], 5_793_266);
    assert_eq!(mine["data"]["theme_accent"], 15_548_997);

    let (status, seen) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/users/{}/profile", ada.user.id),
            &bob.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(seen["data"]["pronouns"], "she/her");
    assert_eq!(seen["data"]["theme_primary"], 5_793_266);
    assert_eq!(seen["data"]["theme_accent"], 15_548_997);
    assert!(seen["data"].get("note").is_none());

    // Hex colour strings are accepted and normalised; omitted fields remain; null/"" clears.
    let (status, updated) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            "/api/v1/users/@me/profile",
            &ada.auth_header(),
            &json!({"pronouns": "", "theme_primary": "#112233", "theme_accent": null}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert!(updated["data"]["pronouns"].is_null());
    assert_eq!(updated["data"]["theme_primary"], 0x11_2233);
    assert!(updated["data"]["theme_accent"].is_null());

    // Existing /users/@me endpoint remains unchanged for official clients.
    let (status, legacy_user) = call(
        &server,
        authenticated_request(Method::GET, "/api/v1/users/@me", &ada.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(legacy_user["data"]["username"], "ada");
}

#[tokio::test]
async fn profile_validation_rejects_invalid_pronouns_and_colours() {
    let server = TestServer::new().await;
    let ada = server.create_user_with_token("ada").await;

    // Exactly 40 chars is allowed.
    let ok_pronouns = "a".repeat(40);
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            "/api/v1/users/@me/profile",
            &ada.auth_header(),
            &json!({"pronouns": ok_pronouns, "theme_primary": "0x00FF7F"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    for bad_payload in [
        json!({"pronouns": "x".repeat(41)}),
        json!({"pronouns": "bad\npronouns"}),
        json!({"pronouns": 42}),
        json!({"theme_primary": -1}),
        json!({"theme_accent": 0x100_0000}),
        json!({"theme_primary": 1.5}),
        json!({"theme_primary": "#123"}),
        json!({"theme_primary": "#GGGGGG"}),
        json!({"theme_accent": "red"}),
        json!({"theme_accent": "5865F2"}),
        json!({"theme_primary": true}),
        json!(["not", "an", "object"]),
    ] {
        let (status, _) = call(
            &server,
            authenticated_json_request(
                Method::PATCH,
                "/api/v1/users/@me/profile",
                &ada.auth_header(),
                &bad_payload,
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "expected 400 for payload {bad_payload}"
        );
    }
}

#[tokio::test]
async fn notes_are_private_to_their_author() {
    let server = TestServer::new().await;
    let ada = server.create_user_with_token("ada").await;
    let bob = server.create_user_with_token("bob").await;
    let carol = server.create_user_with_token("carol").await;

    let uri = format!("/api/v1/users/@me/notes/{}", bob.user.id);
    let (status, saved) = call(
        &server,
        authenticated_json_request(
            Method::PUT,
            &uri,
            &ada.auth_header(),
            &json!({"note": "  Met at the meetup  "}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["data"]["note"], "Met at the meetup");

    // Ada sees her own note on Bob's profile and in /users/@me/notes.
    let (_, profile_for_ada) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/users/{}/profile", bob.user.id),
            &ada.auth_header(),
        ),
    )
    .await;
    assert_eq!(profile_for_ada["data"]["note"], "Met at the meetup");

    let (_, ada_all) = call(
        &server,
        authenticated_request(Method::GET, "/api/v1/users/@me/notes", &ada.auth_header()),
    )
    .await;
    assert_eq!(ada_all["data"][bob.user.id.as_str()], "Met at the meetup");

    // Bob never sees Ada's note on his own profile or in his notes list.
    let (_, own) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/users/{}/profile", bob.user.id),
            &bob.auth_header(),
        ),
    )
    .await;
    assert!(own["data"].get("note").is_none());

    let (_, bob_all) = call(
        &server,
        authenticated_request(Method::GET, "/api/v1/users/@me/notes", &bob.auth_header()),
    )
    .await;
    assert!(bob_all["data"].as_object().unwrap().is_empty());

    // Carol never sees Ada's note about Bob, and can keep an independent note.
    let (_, carol_view) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/users/{}/profile", bob.user.id),
            &carol.auth_header(),
        ),
    )
    .await;
    assert!(carol_view["data"].get("note").is_none());

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PUT,
            &uri,
            &carol.auth_header(),
            &json!({"note": "Carol's private note"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, ada_still) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/users/{}/profile", bob.user.id),
            &ada.auth_header(),
        ),
    )
    .await;
    assert_eq!(ada_still["data"]["note"], "Met at the meetup");

    // Malformed note payloads must return 400 and must NOT delete Ada's note.
    for bad_note in [
        json!({"note": 123}),
        json!({}),
        json!({"note": "x".repeat(257)}),
        json!("str"),
    ] {
        let (status, _) = call(
            &server,
            authenticated_json_request(Method::PUT, &uri, &ada.auth_header(), &bad_note),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "expected 400 for {bad_note}"
        );
    }
    let (_, ada_preserved) = call(
        &server,
        authenticated_request(Method::GET, "/api/v1/users/@me/notes", &ada.auth_header()),
    )
    .await;
    assert_eq!(
        ada_preserved["data"][bob.user.id.as_str()],
        "Met at the meetup"
    );

    // Exactly 256 characters succeeds.
    let max_note = "n".repeat(256);
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PUT,
            &uri,
            &ada.auth_header(),
            &json!({"note": max_note}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Empty string clears the note.
    let (status, _) = call(
        &server,
        authenticated_json_request(Method::PUT, &uri, &ada.auth_header(), &json!({"note": ""})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, all) = call(
        &server,
        authenticated_request(Method::GET, "/api/v1/users/@me/notes", &ada.auth_header()),
    )
    .await;
    assert!(all["data"].as_object().unwrap().is_empty());

    // Null also clears Carol's note.
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PUT,
            &uri,
            &carol.auth_header(),
            &json!({"note": null}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, carol_all) = call(
        &server,
        authenticated_request(Method::GET, "/api/v1/users/@me/notes", &carol.auth_header()),
    )
    .await;
    assert!(carol_all["data"].as_object().unwrap().is_empty());

    // Self-note and unknown-target rejection.
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PUT,
            &format!("/api/v1/users/@me/notes/{}", ada.user.id),
            &ada.auth_header(),
            &json!({"note": "me"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PUT,
            "/api/v1/users/@me/notes/@me",
            &ada.auth_header(),
            &json!({"note": "me"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PUT,
            "/api/v1/users/@me/notes/999999999999999999",
            &ada.auth_header(),
            &json!({"note": "ghost"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn guest_and_unauthenticated_access_is_blocked_for_notes_and_profile_writes() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let target = server.create_user_with_token("target").await;

    // Owner keeps a private note about target and target sets pronouns.
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            "/api/v1/users/@me/profile",
            &target.auth_header(),
            &json!({"pronouns": "they/them", "theme_primary": 0x12_3456}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PUT,
            &format!("/api/v1/users/@me/notes/{}", target.user.id),
            &owner.auth_header(),
            &json!({"note": "top secret"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Unauthenticated requests are rejected with 401.
    for (method, uri) in [
        (Method::GET, "/api/v1/users/@me/profile".to_string()),
        (Method::PATCH, "/api/v1/users/@me/profile".to_string()),
        (Method::GET, "/api/v1/users/@me/notes".to_string()),
        (
            Method::PUT,
            format!("/api/v1/users/@me/notes/{}", target.user.id),
        ),
        (
            Method::GET,
            format!("/api/v1/users/{}/profile", target.user.id),
        ),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(&uri)
            .body(axum::body::Body::empty())
            .unwrap();
        let (status, _) = call(&server, req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // Create a guest token for a space with guest access enabled.
    let space = server.create_space(&owner.user.id, "guest-space").await;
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

    let guest_token = generate_token();
    sqlx::query(&db::q(
        "INSERT INTO guest_tokens (token_hash, space_id, expires_at) VALUES (?, ?, ?)",
    ))
    .bind(create_token_hash(&guest_token))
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

    // Guests cannot read/write @me/profile or any private notes endpoint.
    let (status, _) = call(
        &server,
        authenticated_request(Method::GET, "/api/v1/users/@me/profile", &guest_auth),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            "/api/v1/users/@me/profile",
            &guest_auth,
            &json!({"pronouns": "guest"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        &server,
        authenticated_request(Method::GET, "/api/v1/users/@me/notes", &guest_auth),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PUT,
            &format!("/api/v1/users/@me/notes/{}", target.user.id),
            &guest_auth,
            &json!({"note": "sneaky"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Guests viewing a user's public profile see pronouns/theme, never any note.
    let (status, guest_seen) = call(
        &server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/users/{}/profile", target.user.id),
            &guest_auth,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(guest_seen["data"]["pronouns"], "they/them");
    assert_eq!(guest_seen["data"]["theme_primary"], 0x12_3456);
    assert!(guest_seen["data"].get("note").is_none());
}

#[tokio::test]
async fn gateway_broadcasts_scope_profile_updates_and_keep_notes_private() {
    let server = TestServer::new().await;
    let ada = server.create_user_with_token("ada").await;
    let bob = server.create_user_with_token("bob").await;
    let space_id = server.create_space(&ada.user.id, "Shared").await;
    server.add_member(&space_id, &bob.user.id).await;

    let mut rx = server
        .state
        .gateway_tx
        .read()
        .await
        .as_ref()
        .unwrap()
        .subscribe();

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            "/api/v1/users/@me/profile",
            &ada.auth_header(),
            &json!({"pronouns": "she/her", "theme_primary": 0x5865F2}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let mut profile_events = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        if msg.event["type"] == "user.profile_update" {
            profile_events.push(msg);
        }
    }
    assert!(!profile_events.is_empty());
    for ev in &profile_events {
        assert!(ev.event["data"].get("note").is_none());
        assert_eq!(ev.event["data"]["pronouns"], "she/her");
    }

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PUT,
            &format!("/api/v1/users/@me/notes/{}", bob.user.id),
            &ada.auth_header(),
            &json!({"note": "private"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let mut note_events = Vec::new();
    while let Ok(msg) = rx.try_recv() {
        if msg.event["type"] == "user.note_update" {
            note_events.push(msg);
        }
    }
    assert_eq!(note_events.len(), 1);
    assert!(note_events[0].space_id.is_none());
    assert_eq!(
        note_events[0].target_user_ids.as_deref(),
        Some(&[ada.user.id.clone()][..])
    );
    assert_eq!(note_events[0].event["data"]["user_id"], bob.user.id);
    assert_eq!(note_events[0].event["data"]["note"], "private");
}

#[tokio::test]
async fn deleting_user_cascades_profile_and_notes() {
    let server = TestServer::new().await;
    let ada = server.create_user_with_token("ada").await;
    let bob = server.create_user_with_token("bob").await;

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PATCH,
            "/api/v1/users/@me/profile",
            &ada.auth_header(),
            &json!({"pronouns": "she/her"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PUT,
            &format!("/api/v1/users/@me/notes/{}", bob.user.id),
            &ada.auth_header(),
            &json!({"note": "ada about bob"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = call(
        &server,
        authenticated_json_request(
            Method::PUT,
            &format!("/api/v1/users/@me/notes/{}", ada.user.id),
            &bob.auth_header(),
            &json!({"note": "bob about ada"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    db::admin::delete_user(server.pool(), &ada.user.id)
        .await
        .expect("deleting user with profile and notes should succeed");

    let bob_notes = db::profiles::notes_of(server.pool(), &bob.user.id)
        .await
        .unwrap();
    assert!(bob_notes.is_empty());
}
