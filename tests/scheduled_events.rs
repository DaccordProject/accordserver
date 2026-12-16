//! Scheduled events: planning behind `manage_events`, stage hosting, cover
//! images, RSVP interest, guest/bot guards, and the background scheduler's
//! atomic concurrency and graceful shutdown.
mod common;

use base64::Engine;
use common::{authenticated_json_request, authenticated_request, TestServer, TestUser};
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

struct Setup {
    server: TestServer,
    owner: TestUser,
    member: TestUser,
    space: String,
    voice: String,
}

async fn setup() -> Setup {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let member = server.create_user_with_token("member").await;
    let space = server.create_space(&owner.user.id, "space").await;
    server.add_member(&space, &member.user.id).await;
    let voice = server.create_voice_channel(&space, "Lounge").await;
    Setup {
        server,
        owner,
        member,
        space,
        voice,
    }
}

fn in_hours(hours: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::hours(hours)).to_rfc3339()
}

fn test_png_data_uri() -> String {
    let png_bytes: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xCF, 0xC0, 0x00, 0x00, 0x00, 0x02, 0x00, 0x01, 0xE2, 0x21, 0xBC, 0x33, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let b64 = base64::engine::general_purpose::STANDARD.encode(png_bytes);
    format!("data:image/png;base64,{b64}")
}

async fn create(s: &Setup, body: Value) -> (StatusCode, Value) {
    call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/spaces/{}/events", s.space),
            &s.owner.auth_header(),
            &body,
        ),
    )
    .await
}

async fn movie_night(s: &Setup) -> Value {
    let (status, body) = create(
        s,
        json!({
            "name": "Movie night",
            "entity_type": "voice",
            "channel_id": s.voice,
            "start_time": in_hours(2),
            "description": "Popcorn"
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"].clone()
}

#[tokio::test]
async fn managers_plan_events_members_see_them() {
    let s = setup().await;
    let event = movie_night(&s).await;
    assert_eq!(event["status"], "scheduled");
    assert_eq!(event["user_count"], 1, "the creator is interested");
    assert_eq!(event["interested"], true);

    // Regular member cannot create events.
    let (status, _) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/spaces/{}/events", s.space),
            &s.member.auth_header(),
            &json!({
                "name": "x",
                "entity_type": "voice",
                "channel_id": s.voice,
                "start_time": in_hours(1)
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Member granted `manage_events` via a role can plan events.
    let planner = s.server.create_user_with_token("planner").await;
    s.server.add_member(&s.space, &planner.user.id).await;
    let role_id = s
        .server
        .create_role(&s.space, "Event Host", &["manage_events"])
        .await;
    s.server
        .assign_role(&s.space, &planner.user.id, &role_id)
        .await;
    let (status, earlier) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/spaces/{}/events", s.space),
            &planner.auth_header(),
            &json!({
                "name": "Warmup",
                "entity_type": "voice",
                "channel_id": s.voice,
                "start_time": in_hours(1)
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{earlier}");

    // Non-member cannot list, inspect, or RSVP.
    let outsider = s.server.create_user_with_token("outsider").await;
    for (method, path) in [
        (Method::GET, format!("/api/v1/spaces/{}/events", s.space)),
        (
            Method::GET,
            format!(
                "/api/v1/spaces/{}/events/{}",
                s.space,
                event["id"].as_str().unwrap()
            ),
        ),
        (
            Method::PUT,
            format!(
                "/api/v1/spaces/{}/events/{}/users/@me",
                s.space,
                event["id"].as_str().unwrap()
            ),
        ),
    ] {
        let (status, _) = call(
            &s.server,
            authenticated_request(method, &path, &outsider.auth_header()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    // Regular member lists events soonest-first.
    let (status, listed) = call(
        &s.server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/spaces/{}/events", s.space),
            &s.member.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = listed["data"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["name"], "Warmup");
    assert_eq!(items[1]["name"], "Movie night");
    assert_eq!(items[1]["interested"], false);
}

#[tokio::test]
async fn bad_events_are_refused_and_channel_ownership_enforced() {
    let s = setup().await;
    let text = s.server.create_channel(&s.space, "general").await;
    for body in [
        json!({"name": "", "entity_type": "voice", "channel_id": s.voice, "start_time": in_hours(1)}),
        json!({"name": "a", "entity_type": "voice", "channel_id": text, "start_time": in_hours(1)}),
        json!({"name": "a", "entity_type": "voice", "channel_id": s.voice, "start_time": in_hours(-2)}),
        json!({"name": "a", "entity_type": "external", "location": "Park", "start_time": in_hours(1)}),
        json!({"name": "a", "entity_type": "external", "location": "Park", "start_time": in_hours(2), "end_time": in_hours(1)}),
        json!({"name": "a", "entity_type": "unknown", "start_time": in_hours(1)}),
    ] {
        let (status, resp) = create(&s, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
    }

    // Cross-space voice channel must return the exact same error as an unknown channel ID.
    let other_owner = s.server.create_user_with_token("other_owner").await;
    let other_space = s.server.create_space(&other_owner.user.id, "other").await;
    let other_voice = s
        .server
        .create_voice_channel(&other_space, "Secret Voice")
        .await;
    let (status_cross, body_cross) = create(
        &s,
        json!({
            "name": "Cross-space",
            "entity_type": "voice",
            "channel_id": other_voice,
            "start_time": in_hours(1)
        }),
    )
    .await;
    let (status_missing, body_missing) = create(
        &s,
        json!({
            "name": "Missing",
            "entity_type": "voice",
            "channel_id": "nonexistent-channel-id",
            "start_time": in_hours(1)
        }),
    )
    .await;
    assert_eq!(status_cross, StatusCode::BAD_REQUEST);
    assert_eq!(status_missing, StatusCode::BAD_REQUEST);
    assert_eq!(
        body_cross["error"]["message"],
        body_missing["error"]["message"]
    );

    // Valid external event succeeds.
    let (status, body) = create(
        &s,
        json!({
            "name": "Picnic",
            "entity_type": "external",
            "location": "Park",
            "start_time": in_hours(1),
            "end_time": in_hours(3)
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["location"], "Park");
    assert!(body["data"]["channel_id"].is_null());
}

#[tokio::test]
async fn a_stage_can_host_an_event() {
    let s = setup().await;
    let (status, body) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/spaces/{}/channels", s.space),
            &s.owner.auth_header(),
            &json!({ "name": "Talks", "type": "stage" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stage = body["data"]["id"].as_str().unwrap().to_string();

    // `entity_type: "voice"` hosted on a stage channel succeeds (fork 16a91ae).
    let (status, body) = create(
        &s,
        json!({
            "name": "AMA",
            "entity_type": "voice",
            "channel_id": stage,
            "start_time": in_hours(1)
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // `entity_type: "stage"` hosted on a stage channel succeeds.
    let (status, body) = create(
        &s,
        json!({
            "name": "Keynote",
            "entity_type": "stage",
            "channel_id": stage,
            "start_time": in_hours(2)
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["entity_type"], "stage");

    // `entity_type: "stage"` rejects a regular voice channel.
    let (status, body) = create(
        &s,
        json!({
            "name": "Wrong channel",
            "entity_type": "stage",
            "channel_id": s.voice,
            "start_time": in_hours(2)
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn cover_image_upload_update_and_removal() {
    let s = setup().await;
    let (status, created) = create(
        &s,
        json!({
            "name": "Poster night",
            "entity_type": "voice",
            "channel_id": s.voice,
            "start_time": in_hours(2),
            "image": test_png_data_uri()
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let id = created["data"]["id"].as_str().unwrap();
    let image = created["data"]["image"].as_str().unwrap();
    assert!(image.starts_with(&format!("/cdn/banners/event-{id}.")));

    let uri = format!("/api/v1/spaces/{}/events/{id}", s.space);
    // Invalid image rejects the whole PATCH without mutating `name`.
    let (status, _) = call(
        &s.server,
        authenticated_json_request(
            Method::PATCH,
            &uri,
            &s.owner.auth_header(),
            &json!({"name": "Should not stick", "image": "https://example.com/bad.png"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, fetched) = call(
        &s.server,
        authenticated_request(Method::GET, &uri, &s.owner.auth_header()),
    )
    .await;
    assert_eq!(fetched["data"]["name"], "Poster night");

    // Empty string removes cover image.
    let (status, cleared) = call(
        &s.server,
        authenticated_json_request(
            Method::PATCH,
            &uri,
            &s.owner.auth_header(),
            &json!({"image": ""}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cleared}");
    assert!(cleared["data"]["image"].is_null());
}

#[tokio::test]
async fn members_mark_and_unmark_interest() {
    let s = setup().await;
    let event = movie_night(&s).await;
    let event_id = event["id"].as_str().unwrap();
    let uri = format!("/api/v1/spaces/{}/events/{event_id}/users/@me", s.space);
    let mut rx = s
        .server
        .state
        .gateway_tx
        .read()
        .await
        .as_ref()
        .unwrap()
        .subscribe();

    let (status, added) = call(
        &s.server,
        authenticated_request(Method::PUT, &uri, &s.member.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(added["data"]["user_count"], 2);
    assert_eq!(added["data"]["interested"], true);
    let event_type = rx.try_recv().unwrap().event["type"].clone();
    assert_eq!(event_type, "scheduled_event.user_add");

    // Idempotent duplicate PUT emits no second broadcast.
    let (status, again) = call(
        &s.server,
        authenticated_request(Method::PUT, &uri, &s.member.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again["data"]["user_count"], 2);
    assert!(rx.try_recv().is_err());

    let (_, users) = call(
        &s.server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/spaces/{}/events/{event_id}/users", s.space),
            &s.member.auth_header(),
        ),
    )
    .await;
    assert_eq!(users["data"].as_array().unwrap().len(), 2);

    let (_, removed) = call(
        &s.server,
        authenticated_request(Method::DELETE, &uri, &s.member.auth_header()),
    )
    .await;
    assert_eq!(removed["data"]["user_count"], 1);
    assert_eq!(removed["data"]["interested"], false);
    assert_eq!(
        rx.try_recv().unwrap().event["type"],
        "scheduled_event.user_remove"
    );

    // Idempotent duplicate DELETE emits no second broadcast.
    let (status, _) = call(
        &s.server,
        authenticated_request(Method::DELETE, &uri, &s.member.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn managers_edit_start_end_and_cancel() {
    let s = setup().await;
    let event = movie_night(&s).await;
    let event_id = event["id"].as_str().unwrap();
    let uri = format!("/api/v1/spaces/{}/events/{event_id}", s.space);
    let patch = |body: Value| {
        authenticated_json_request(Method::PATCH, &uri, &s.owner.auth_header(), &body)
    };

    let (status, edited) = call(&s.server, patch(json!({"name": "Film night"}))).await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["data"]["name"], "Film night");
    assert_eq!(edited["data"]["description"], "Popcorn");

    // Combined edit + invalid status transition must not partially mutate `name`.
    let (status, _) = call(
        &s.server,
        patch(json!({"name": "Should not apply", "status": "completed"})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "can't end what hasn't started"
    );
    let (_, unchanged) = call(
        &s.server,
        authenticated_request(Method::GET, &uri, &s.owner.auth_header()),
    )
    .await;
    assert_eq!(unchanged["data"]["name"], "Film night");

    // Cannot reschedule into the past.
    let (status, _) = call(&s.server, patch(json!({"start_time": in_hours(-2)}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (_, started) = call(&s.server, patch(json!({"status": "active"}))).await;
    assert_eq!(started["data"]["status"], "active");
    let (status, _) = call(&s.server, patch(json!({"start_time": in_hours(5)}))).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "no rescheduling once under way"
    );
    let (_, ended) = call(&s.server, patch(json!({"status": "completed"}))).await;
    assert_eq!(ended["data"]["status"], "completed");

    // Finished events cannot be edited, re-imaged, or joined.
    let (status, _) = call(&s.server, patch(json!({"image": test_png_data_uri()}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(
        &s.server,
        authenticated_request(
            Method::PUT,
            &format!("{uri}/users/@me"),
            &s.member.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Finished events leave the open list.
    let (_, listed) = call(
        &s.server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/spaces/{}/events", s.space),
            &s.member.auth_header(),
        ),
    )
    .await;
    assert!(listed["data"].as_array().unwrap().is_empty());

    // Cross-space event access returns 404 (anti-enumeration).
    let other_space = s.server.create_space(&s.owner.user.id, "other").await;
    let (status, _) = call(
        &s.server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/spaces/{other_space}/events/{event_id}"),
            &s.owner.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let other = movie_night(&s).await;
    let other_uri = format!(
        "/api/v1/spaces/{}/events/{}",
        s.space,
        other["id"].as_str().unwrap()
    );
    let (_, canceled) = call(
        &s.server,
        authenticated_json_request(
            Method::PATCH,
            &other_uri,
            &s.owner.auth_header(),
            &json!({"status": "canceled"}),
        ),
    )
    .await;
    assert_eq!(canceled["data"]["status"], "canceled");
    let (status, _) = call(
        &s.server,
        authenticated_request(Method::DELETE, &other_uri, &s.owner.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &s.server,
        authenticated_request(Method::GET, &other_uri, &s.owner.auth_header()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn guest_and_bot_guards() {
    let s = setup().await;
    let other_space = s.server.create_space(&s.owner.user.id, "other").await;
    for space_id in [&s.space, &other_space] {
        let (status, body) = call(
            &s.server,
            authenticated_json_request(
                Method::PATCH,
                &format!("/api/v1/spaces/{space_id}"),
                &s.owner.auth_header(),
                &json!({"allow_guest_access": true}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    let event = movie_night(&s).await;
    let event_id = event["id"].as_str().unwrap();

    // Provision a guest token scoped to `s.space`.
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

    // Guest can read events in their scoped space.
    let (status, listed) = call(
        &s.server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/spaces/{}/events", s.space),
            &guest_auth,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["data"][0]["interested"], false);

    // Guest cannot read events in another space.
    let (status, _) = call(
        &s.server,
        authenticated_request(
            Method::GET,
            &format!("/api/v1/spaces/{other_space}/events"),
            &guest_auth,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Guest cannot create, update, delete, or RSVP to events.
    let (status, _) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/spaces/{}/events", s.space),
            &guest_auth,
            &json!({
                "name": "Guest event",
                "entity_type": "voice",
                "channel_id": s.voice,
                "start_time": in_hours(1)
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = call(
        &s.server,
        authenticated_json_request(
            Method::PATCH,
            &format!("/api/v1/spaces/{}/events/{event_id}", s.space),
            &guest_auth,
            &json!({"name": "Hijacked"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    for (method, path) in [
        (
            Method::DELETE,
            format!("/api/v1/spaces/{}/events/{event_id}", s.space),
        ),
        (
            Method::PUT,
            format!("/api/v1/spaces/{}/events/{event_id}/users/@me", s.space),
        ),
        (
            Method::DELETE,
            format!("/api/v1/spaces/{}/events/{event_id}/users/@me", s.space),
        ),
    ] {
        let (status, _) = call(&s.server, authenticated_request(method, &path, &guest_auth)).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    // Bot token requires `manage_events` permission like any member.
    let (_bot_owner, bot) = s.server.create_bot_with_token("botowner", "EventBot").await;
    s.server.add_member(&s.space, &bot.user.id).await;
    let bot_create = json!({
        "name": "Bot event",
        "entity_type": "voice",
        "channel_id": s.voice,
        "start_time": in_hours(1)
    });
    let (status, _) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/spaces/{}/events", s.space),
            &bot.auth_header(),
            &bot_create,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let bot_role = s
        .server
        .create_role(&s.space, "Bot Planner", &["manage_events"])
        .await;
    s.server
        .assign_role(&s.space, &bot.user.id, &bot_role)
        .await;
    let (status, created) = call(
        &s.server,
        authenticated_json_request(
            Method::POST,
            &format!("/api/v1/spaces/{}/events", s.space),
            &bot.auth_header(),
            &bot_create,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let bot_event_id = created["data"]["id"].as_str().unwrap();
    let (status, _) = call(
        &s.server,
        authenticated_request(
            Method::DELETE,
            &format!("/api/v1/spaces/{}/events/{bot_event_id}", s.space),
            &bot.auth_header(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn the_scheduler_starts_ends_and_handles_concurrency_and_shutdown() {
    let s = setup().await;
    let event = movie_night(&s).await;
    let id = event["id"].as_str().unwrap();

    // Pretend the start time came and went.
    sqlx::query(&accordserver::db::q(
        "UPDATE scheduled_events SET start_time = ?, end_time = ? WHERE id = ?",
    ))
    .bind(
        (chrono::Utc::now() - chrono::Duration::minutes(1))
            .format("%Y-%m-%dT%H:%M:%S+00:00")
            .to_string(),
    )
    .bind(
        (chrono::Utc::now() + chrono::Duration::hours(1))
            .format("%Y-%m-%dT%H:%M:%S+00:00")
            .to_string(),
    )
    .bind(id)
    .execute(s.server.pool())
    .await
    .unwrap();

    let mut rx = s
        .server
        .state
        .gateway_tx
        .read()
        .await
        .as_ref()
        .unwrap()
        .subscribe();

    // Simulate two concurrent server instances ticking at the exact same time:
    // atomic conditional UPDATE guarantees only one broadcast fires.
    tokio::join!(
        accordserver::routes::scheduled_events::tick(&s.server.state),
        accordserver::routes::scheduled_events::tick(&s.server.state),
    );
    let update = rx.try_recv().unwrap();
    assert_eq!(update.event["type"], "scheduled_event.update");
    assert_eq!(update.event["data"]["status"], "active");
    assert_eq!(update.intent, "scheduled_events");
    assert!(
        rx.try_recv().is_err(),
        "concurrent tickers must not double-fire scheduled_event.update"
    );

    // Move end_time into the past and verify concurrent auto-completion fires once.
    sqlx::query(&accordserver::db::q(
        "UPDATE scheduled_events SET end_time = ? WHERE id = ?",
    ))
    .bind(
        (chrono::Utc::now() - chrono::Duration::seconds(1))
            .format("%Y-%m-%dT%H:%M:%S+00:00")
            .to_string(),
    )
    .bind(id)
    .execute(s.server.pool())
    .await
    .unwrap();
    tokio::join!(
        accordserver::routes::scheduled_events::tick(&s.server.state),
        accordserver::routes::scheduled_events::tick(&s.server.state),
    );
    let done = accordserver::db::scheduled_events::get(s.server.pool(), id)
        .await
        .unwrap();
    assert_eq!(done.status, "completed");
    let end_update = rx.try_recv().unwrap();
    assert_eq!(end_update.event["data"]["status"], "completed");
    assert!(
        rx.try_recv().is_err(),
        "concurrent tickers must not double-fire completion"
    );

    // Open-ended active event (no end_time) completes after OPEN_ENDED_HOURS (12h).
    let open = movie_night(&s).await;
    let open_id = open["id"].as_str().unwrap();
    sqlx::query(&accordserver::db::q(
        "UPDATE scheduled_events SET status = 'active', start_time = ?, end_time = NULL WHERE id = ?",
    ))
    .bind(
        (chrono::Utc::now() - chrono::Duration::hours(13))
            .format("%Y-%m-%dT%H:%M:%S+00:00")
            .to_string(),
    )
    .bind(open_id)
    .execute(s.server.pool())
    .await
    .unwrap();
    accordserver::routes::scheduled_events::tick(&s.server.state).await;
    let open_done = accordserver::db::scheduled_events::get(s.server.pool(), open_id)
        .await
        .unwrap();
    assert_eq!(open_done.status, "completed");

    // Background ticker exits cleanly on graceful shutdown signal.
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let handle =
        accordserver::routes::scheduled_events::spawn_ticker(s.server.state.clone(), shutdown_rx);
    let _ = shutdown_tx.send(true);
    tokio::time::timeout(std::time::Duration::from_secs(2), handle)
        .await
        .expect("ticker should stop promptly on shutdown")
        .expect("ticker task should exit without panicking");
}
