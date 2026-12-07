//! Stage channels: audience suppression enforced in LiveKit, raised hands,
//! stage moderators (`mute_members`), role hierarchy, guest/bot guards, and
//! clean LiveKit permission transitions across promote/demote/leave/move.
mod common;

use base64::Engine;
use common::{authenticated_json_request, authenticated_request, parse_body, TestServer};
use http::{Method, StatusCode};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;

/// Recorded LiveKit calls: (Twirp method, raw protobuf body).
type Calls = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// Minimal mock of LiveKit's Twirp RoomService that records every request.
struct LiveKitMock {
    calls: Calls,
    task: tokio::task::JoinHandle<()>,
}

impl LiveKitMock {
    async fn start() -> (Self, String) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let app = axum::Router::new().fallback(move |uri: http::Uri, body: axum::body::Bytes| {
            let recorded = recorded.clone();
            async move {
                let method = uri.path().rsplit('/').next().unwrap_or("").to_string();
                recorded.lock().unwrap().push((method, body.to_vec()));
                (StatusCode::OK, Vec::new())
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (Self { calls, task }, url)
    }

    /// How many `method` calls named both this channel's room and this user.
    fn count(&self, method: &str, channel_id: &str, user_id: &str) -> usize {
        let room = format!("channel_{channel_id}");
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, body)| {
                m == method && contains(body, room.as_bytes()) && contains(body, user_id.as_bytes())
            })
            .count()
    }
}

impl Drop for LiveKitMock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

async fn server_with_livekit(url: &str) -> TestServer {
    let mut server = TestServer::new().await;
    server.state.test_mode = false;
    server.state.livekit_client = Some(accordserver::voice::livekit::LiveKitClient::new(
        url,
        url,
        "test",
        "mock-secret",
    ));
    server
}

async fn send(
    server: &TestServer,
    method: Method,
    uri: &str,
    auth: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = server
        .router()
        .oneshot(authenticated_json_request(method, uri, auth, &body))
        .await
        .unwrap();
    let status = response.status();
    (status, parse_body(response).await)
}

async fn send_empty(
    server: &TestServer,
    method: Method,
    uri: &str,
    auth: &str,
) -> (StatusCode, Value) {
    let response = server
        .router()
        .oneshot(authenticated_request(method, uri, auth))
        .await
        .unwrap();
    let status = response.status();
    (status, parse_body(response).await)
}

async fn create_stage(server: &TestServer, space: &str, auth: &str) -> String {
    let (status, body) = send(
        server,
        Method::POST,
        &format!("/api/v1/spaces/{space}/channels"),
        auth,
        json!({ "name": "stage", "type": "stage", "topic": "Town hall" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["type"], "stage");
    assert_eq!(body["data"]["topic"], "Town hall");
    body["data"]["id"].as_str().unwrap().to_string()
}

async fn join(server: &TestServer, channel: &str, auth: &str) -> Value {
    let (status, body) = send(
        server,
        Method::POST,
        &format!("/api/v1/channels/{channel}/voice/join"),
        auth,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"].clone()
}

async fn stage_update(
    server: &TestServer,
    space: &str,
    user: &str,
    auth: &str,
    body: Value,
) -> (StatusCode, Value) {
    send(
        server,
        Method::PATCH,
        &format!("/api/v1/spaces/{space}/voice-states/{user}"),
        auth,
        body,
    )
    .await
}

fn video_grants(token: &str) -> Value {
    let payload = token.split('.').nth(1).unwrap();
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .unwrap();
    serde_json::from_slice::<Value>(&bytes).unwrap()["video"].clone()
}

fn can_publish(token: &str) -> bool {
    video_grants(token)["canPublish"] == true
}

fn voice_state(server: &TestServer, user_id: &str) -> accordserver::models::voice::VoiceState {
    server.state.voice_states.get(user_id).unwrap().clone()
}

#[tokio::test]
async fn everyone_joins_a_stage_in_the_audience() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let member = server.create_user_with_token("member").await;
    let space = server.create_space(&owner.user.id, "space").await;
    server.add_member(&space, &member.user.id).await;
    let stage = create_stage(&server, &space, &owner.auth_header()).await;

    for auth in [member.auth_header(), owner.auth_header()] {
        let joined = join(&server, &stage, &auth).await;
        assert_eq!(joined["voice_state"]["suppress"], true);
        assert!(joined["voice_state"]
            .get("request_to_speak_timestamp")
            .is_none());
        let grants = video_grants(joined["token"].as_str().unwrap());
        assert_eq!(grants["canPublish"], false);
        assert_eq!(grants["canSubscribe"], true);
    }

    // A plain voice channel is not a stage.
    let voice = server.create_voice_channel(&space, "voice").await;
    join(&server, &voice, &member.auth_header()).await;
    let (status, _) = stage_update(
        &server,
        &space,
        "@me",
        &member.auth_header(),
        json!({ "request_to_speak": true }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_raised_hand_waits_for_a_moderator() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let member = server.create_user_with_token("member").await;
    let other = server.create_user_with_token("other").await;
    let muted_member = server.create_user_with_token("muted_member").await;
    let space = server.create_space(&owner.user.id, "space").await;
    server.add_member(&space, &member.user.id).await;
    server.add_member(&space, &other.user.id).await;
    server.add_member(&space, &muted_member.user.id).await;
    let stage = create_stage(&server, &space, &owner.auth_header()).await;

    // Deny `speak` to `muted_member` on this stage channel.
    accordserver::db::permission_overwrites::upsert_overwrite(
        server.pool(),
        &stage,
        &accordserver::models::permission::PermissionOverwrite {
            id: muted_member.user.id.clone(),
            overwrite_type: "member".into(),
            allow: vec![],
            deny: vec!["speak".into()],
        },
    )
    .await
    .unwrap();

    join(&server, &stage, &member.auth_header()).await;
    join(&server, &stage, &other.auth_header()).await;
    join(&server, &stage, &muted_member.auth_header()).await;

    // Members cannot step up on their own, nor move anyone else.
    let (status, _) = stage_update(
        &server,
        &space,
        "@me",
        &member.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = stage_update(
        &server,
        &space,
        &member.user.id,
        &other.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Moderator cannot raise a hand on someone else's behalf.
    let (status, _) = stage_update(
        &server,
        &space,
        &member.user.id,
        &owner.auth_header(),
        json!({ "request_to_speak": true }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Member lacking `speak` cannot raise their hand.
    let (status, _) = stage_update(
        &server,
        &space,
        "@me",
        &muted_member.auth_header(),
        json!({ "request_to_speak": true }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Raising a hand sets an RFC3339 timestamp and stays idempotent on repeat.
    let (status, body) = stage_update(
        &server,
        &space,
        "@me",
        &member.auth_header(),
        json!({ "request_to_speak": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let ts = body["data"]["request_to_speak_timestamp"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(chrono::DateTime::parse_from_rfc3339(&ts).is_ok());
    assert!(voice_state(&server, &member.user.id).suppress);

    let (status, repeat) = stage_update(
        &server,
        &space,
        "@me",
        &member.auth_header(),
        json!({ "request_to_speak": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(repeat["data"]["request_to_speak_timestamp"], ts);

    // The moderator brings them up: the hand goes down.
    let (status, body) = stage_update(
        &server,
        &space,
        &member.user.id,
        &owner.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["suppress"], false);
    assert!(body["data"].get("request_to_speak_timestamp").is_none());

    // A speaker may return themselves to the audience.
    let (status, body) = stage_update(
        &server,
        &space,
        "@me",
        &member.auth_header(),
        json!({ "suppress": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["suppress"], true);
    assert!(voice_state(&server, &member.user.id).suppress);

    // Moderator brings them back up, then sends them back to the audience.
    let (status, _) = stage_update(
        &server,
        &space,
        &member.user.id,
        &owner.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!voice_state(&server, &member.user.id).suppress);

    let (status, _) = stage_update(
        &server,
        &space,
        &member.user.id,
        &owner.auth_header(),
        json!({ "suppress": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(voice_state(&server, &member.user.id).suppress);

    // Anyone may lower their own hand.
    stage_update(
        &server,
        &space,
        "@me",
        &other.auth_header(),
        json!({ "request_to_speak": true }),
    )
    .await;
    let (status, _) = stage_update(
        &server,
        &space,
        "@me",
        &other.auth_header(),
        json!({ "request_to_speak": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(voice_state(&server, &other.user.id)
        .request_to_speak_timestamp
        .is_none());
}

#[tokio::test]
async fn livekit_permissions_transition_cleanly_on_promote_demote_and_leave() {
    let (mock, url) = LiveKitMock::start().await;
    let server = server_with_livekit(&url).await;
    let owner = server.create_user_with_token("owner").await;
    let member = server.create_user_with_token("member").await;
    let space = server.create_space(&owner.user.id, "space").await;
    server.add_member(&space, &member.user.id).await;
    let stage = create_stage(&server, &space, &owner.auth_header()).await;

    // Joining places member in audience with publishing disabled.
    let joined = join(&server, &stage, &member.auth_header()).await;
    let session_id = joined["voice_state"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!can_publish(joined["token"].as_str().unwrap()));
    assert!(!server
        .state
        .security
        .voice_media
        .get(&session_id)
        .unwrap()
        .can_publish());

    // Promoting to speaker pushes LiveKit UpdateParticipant and enables publish.
    let (status, body) = stage_update(
        &server,
        &space,
        &member.user.id,
        &owner.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["suppress"], false);
    assert_eq!(mock.count("UpdateParticipant", &stage, &member.user.id), 1);
    assert!(server.state.security.stage_speakers.contains(&session_id));
    let speaker_policy = *server.state.security.voice_media.get(&session_id).unwrap();
    assert!(speaker_policy.can_publish() && speaker_policy.can_speak() && speaker_policy.stream);

    // Speaker turns on video/stream, then steps back to audience: LiveKit
    // revokes publish and local camera/screen flags are cleared.
    accordserver::voice::state::update_voice_state(
        &server.state,
        &member.user.id,
        false,
        false,
        true,
        true,
    );
    let (status, body) = stage_update(
        &server,
        &space,
        "@me",
        &member.auth_header(),
        json!({ "suppress": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["suppress"], true);
    assert_eq!(body["data"]["self_video"], false);
    assert_eq!(body["data"]["self_stream"], false);
    assert_eq!(mock.count("UpdateParticipant", &stage, &member.user.id), 2);
    assert!(!server.state.security.stage_speakers.contains(&session_id));
    let audience_policy = *server.state.security.voice_media.get(&session_id).unwrap();
    assert!(!audience_policy.can_publish() && audience_policy.suppress && !audience_policy.stream);

    // Promote again, then leave the stage: LiveKit removes participant and
    // server clears speaker/media tracking immediately.
    let (status, _) = stage_update(
        &server,
        &space,
        &member.user.id,
        &owner.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(mock.count("UpdateParticipant", &stage, &member.user.id), 3);
    assert!(server.state.security.stage_speakers.contains(&session_id));

    let (status, _) = send_empty(
        &server,
        Method::DELETE,
        &format!("/api/v1/channels/{stage}/voice/leave"),
        &member.auth_header(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!server.state.security.stage_speakers.contains(&session_id));
    assert!(!server.state.security.voice_media.contains_key(&session_id));
    assert_eq!(mock.count("RemoveParticipant", &stage, &member.user.id), 1);

    // Rejoining starts back in the audience.
    let rejoined = join(&server, &stage, &member.auth_header()).await;
    assert_eq!(rejoined["voice_state"]["suppress"], true);
    assert!(!can_publish(rejoined["token"].as_str().unwrap()));
}

#[tokio::test]
async fn moderators_may_step_up_and_rejoining_starts_in_the_audience() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let space = server.create_space(&owner.user.id, "space").await;
    let stage_a = create_stage(&server, &space, &owner.auth_header()).await;
    let stage_b = create_stage(&server, &space, &owner.auth_header()).await;
    let first = join(&server, &stage_a, &owner.auth_header()).await;
    let first_session = first["voice_state"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let (status, body) = stage_update(
        &server,
        &space,
        "@me",
        &owner.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["suppress"], false);
    assert!(server
        .state
        .security
        .stage_speakers
        .contains(&first_session));

    // Rejoining via REST starts in the audience and forgets old speaker state.
    let rejoined = join(&server, &stage_a, &owner.auth_header()).await;
    assert_eq!(rejoined["voice_state"]["suppress"], true);
    assert!(!server
        .state
        .security
        .stage_speakers
        .contains(&first_session));

    // Gateway sessions reuse their own `session_id` across channel moves:
    // moving from stage_a (as speaker) to stage_b must still start suppressed.
    let shared_ws_session = "ws-session-owner";
    let (vs, _) = accordserver::voice::state::join_voice_channel(
        &server.state,
        &owner.user.id,
        Some(&space),
        &stage_a,
        shared_ws_session,
        false,
        false,
        false,
        false,
    );
    let policy = accordserver::voice::moderation::policy_for_join(
        &server.state,
        Some(&space),
        &stage_a,
        &owner.user.id,
    )
    .await;
    accordserver::voice::moderation::record_join(&server.state, vs, policy);

    let (status, _) = stage_update(
        &server,
        &space,
        "@me",
        &owner.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(server
        .state
        .security
        .stage_speakers
        .contains(shared_ws_session));

    // Move to stage_b reusing `shared_ws_session`.
    let (vs_b, _) = accordserver::voice::state::join_voice_channel(
        &server.state,
        &owner.user.id,
        Some(&space),
        &stage_b,
        shared_ws_session,
        false,
        false,
        false,
        false,
    );
    let policy_b = accordserver::voice::moderation::policy_for_join(
        &server.state,
        Some(&space),
        &stage_b,
        &owner.user.id,
    )
    .await;
    let vs_b = accordserver::voice::moderation::record_join(&server.state, vs_b, policy_b);
    assert!(vs_b.suppress);
    assert!(!server
        .state
        .security
        .stage_speakers
        .contains(shared_ws_session));

    // Reconciliation must keep them suppressed in stage_b.
    accordserver::security::reconcile_voice_access(&server.state).await;
    assert!(voice_state(&server, &owner.user.id).suppress);
}

#[tokio::test]
async fn stage_moderation_enforces_role_hierarchy() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let admin = server.create_admin_with_token("instance_admin").await;
    let mod_a = server.create_user_with_token("mod_a").await;
    let mod_b = server.create_user_with_token("mod_b").await;
    let member = server.create_user_with_token("member").await;
    let space = server.create_space(&owner.user.id, "space").await;
    server.add_member(&space, &mod_a.user.id).await;
    server.add_member(&space, &mod_b.user.id).await;
    server.add_member(&space, &member.user.id).await;

    let mod_role = server
        .create_role(
            &space,
            "stage_mod",
            &["mute_members", "connect", "speak", "view_channel"],
        )
        .await;
    server.assign_role(&space, &mod_a.user.id, &mod_role).await;
    server.assign_role(&space, &mod_b.user.id, &mod_role).await;

    let stage = create_stage(&server, &space, &owner.auth_header()).await;
    join(&server, &stage, &owner.auth_header()).await;
    join(&server, &stage, &mod_a.auth_header()).await;
    join(&server, &stage, &mod_b.auth_header()).await;
    join(&server, &stage, &member.auth_header()).await;

    // Owner and mod_b step up themselves.
    let (status, _) = stage_update(
        &server,
        &space,
        "@me",
        &owner.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = stage_update(
        &server,
        &space,
        "@me",
        &mod_b.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Moderator can promote and demote a lower-ranked regular member.
    let (status, _) = stage_update(
        &server,
        &space,
        &member.user.id,
        &mod_a.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = stage_update(
        &server,
        &space,
        &member.user.id,
        &mod_a.auth_header(),
        json!({ "suppress": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Moderator cannot demote or promote the space owner or a peer moderator.
    for target in [&owner.user.id, &mod_b.user.id] {
        for suppress in [true, false] {
            let (status, _) = stage_update(
                &server,
                &space,
                target,
                &mod_a.auth_header(),
                json!({ "suppress": suppress }),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
    }
    assert!(!voice_state(&server, &owner.user.id).suppress);
    assert!(!voice_state(&server, &mod_b.user.id).suppress);

    // Owner can demote mod_b, and instance admin bypasses hierarchy on owner.
    let (status, _) = stage_update(
        &server,
        &space,
        &mod_b.user.id,
        &owner.auth_header(),
        json!({ "suppress": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(voice_state(&server, &mod_b.user.id).suppress);

    let (status, _) = stage_update(
        &server,
        &space,
        &owner.user.id,
        &admin.auth_header(),
        json!({ "suppress": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(voice_state(&server, &owner.user.id).suppress);
}

#[tokio::test]
async fn guest_non_member_and_private_stage_anti_enumeration() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let member = server.create_user_with_token("member").await;
    let restricted = server.create_user_with_token("restricted").await;
    let outsider = server.create_user_with_token("outsider").await;
    let space = server.create_space(&owner.user.id, "space").await;
    server.add_member(&space, &member.user.id).await;
    server.add_member(&space, &restricted.user.id).await;

    // Enable guest access and issue a guest token for this space.
    let (status, _) = send(
        &server,
        Method::PATCH,
        &format!("/api/v1/spaces/{space}"),
        &owner.auth_header(),
        json!({ "allow_guest_access": true }),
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

    let stage = create_stage(&server, &space, &owner.auth_header()).await;
    let voice = server.create_voice_channel(&space, "voice").await;

    // Hide the stage from `restricted`.
    accordserver::db::permission_overwrites::upsert_overwrite(
        server.pool(),
        &stage,
        &accordserver::models::permission::PermissionOverwrite {
            id: restricted.user.id.clone(),
            overwrite_type: "member".into(),
            allow: vec![],
            deny: vec!["view_channel".into()],
        },
    )
    .await
    .unwrap();

    join(&server, &stage, &member.auth_header()).await;

    // Guests cannot join a stage or call stage voice-state updates.
    let (status, _) = send(
        &server,
        Method::POST,
        &format!("/api/v1/channels/{stage}/voice/join"),
        &guest_auth,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for target in ["@me", member.user.id.as_str(), "not-in-voice"] {
        let (status, _) = stage_update(
            &server,
            &space,
            target,
            &guest_auth,
            json!({ "suppress": false }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    // Outsider (non-member) always receives 403 regardless of whether target
    // is in a stage, in plain voice, or disconnected (no presence oracle).
    for target in [member.user.id.as_str(), owner.user.id.as_str()] {
        let (status, _) = stage_update(
            &server,
            &space,
            target,
            &outsider.auth_header(),
            json!({ "suppress": false }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    join(&server, &voice, &owner.auth_header()).await;
    let (status, _) = stage_update(
        &server,
        &space,
        &owner.user.id,
        &outsider.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A space member without `view_channel` on a private stage receives 404
    // rather than 403, preventing private channel presence enumeration.
    let (status, _) = stage_update(
        &server,
        &space,
        &member.user.id,
        &restricted.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn bot_stage_moderation_respects_permissions_and_hierarchy() {
    let server = TestServer::new().await;
    let (owner, bot) = server.create_bot_with_token("owner", "stagebot").await;
    let member = server.create_user_with_token("member").await;
    let space = server.create_space(&owner.user.id, "space").await;
    server.add_member(&space, &bot.user.id).await;
    server.add_member(&space, &member.user.id).await;
    let stage = create_stage(&server, &space, &owner.auth_header()).await;

    join(&server, &stage, &owner.auth_header()).await;
    join(&server, &stage, &member.auth_header()).await;

    // Without `mute_members`, bot cannot promote or demote anyone.
    let (status, _) = stage_update(
        &server,
        &space,
        &member.user.id,
        &bot.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Grant the bot a moderator role above `@everyone`.
    let mod_role = server
        .create_role(
            &space,
            "bot_stage_mod",
            &["mute_members", "connect", "view_channel"],
        )
        .await;
    server.assign_role(&space, &bot.user.id, &mod_role).await;

    // Bot can promote and demote a regular member, but cannot act on the owner.
    let (status, _) = stage_update(
        &server,
        &space,
        &member.user.id,
        &bot.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!voice_state(&server, &member.user.id).suppress);

    let (status, _) = stage_update(
        &server,
        &space,
        &owner.user.id,
        &bot.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn timed_out_members_cannot_raise_hand_or_speak_but_may_step_down() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let member = server.create_user_with_token("member").await;
    let speaker = server.create_user_with_token("speaker").await;
    let space = server.create_space(&owner.user.id, "space").await;
    server.add_member(&space, &member.user.id).await;
    server.add_member(&space, &speaker.user.id).await;
    let stage = create_stage(&server, &space, &owner.auth_header()).await;

    join(&server, &stage, &member.auth_header()).await;
    join(&server, &stage, &speaker.auth_header()).await;

    // Promote `speaker` before applying timeout.
    let (status, _) = stage_update(
        &server,
        &space,
        &speaker.user.id,
        &owner.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let future = (chrono::Utc::now() + chrono::Duration::hours(1))
        .format("%Y-%m-%dT%H:%M:%S+00:00")
        .to_string();
    for target in [&member.user.id, &speaker.user.id] {
        let (status, _) = send(
            &server,
            Method::PATCH,
            &format!("/api/v1/spaces/{space}/members/{target}"),
            &owner.auth_header(),
            json!({ "communication_disabled_until": future }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    // Timed-out audience member cannot raise hand or be invited to speak.
    let (status, _) = stage_update(
        &server,
        &space,
        "@me",
        &member.auth_header(),
        json!({ "request_to_speak": true }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _) = stage_update(
        &server,
        &space,
        &member.user.id,
        &owner.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Timed-out speaker may still step down to the audience.
    let (status, body) = stage_update(
        &server,
        &space,
        "@me",
        &speaker.auth_header(),
        json!({ "suppress": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["suppress"], true);
}

#[tokio::test]
async fn moving_members_into_or_out_of_stage_resets_speaker_status() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let member = server.create_user_with_token("member").await;
    let space = server.create_space(&owner.user.id, "space").await;
    server.add_member(&space, &member.user.id).await;
    let voice = server.create_voice_channel(&space, "lounge").await;
    let stage_a = create_stage(&server, &space, &owner.auth_header()).await;
    let stage_b = create_stage(&server, &space, &owner.auth_header()).await;

    // Join plain voice (unsuppressed), then get moved into stage_a -> suppressed.
    join(&server, &voice, &member.auth_header()).await;
    assert!(!voice_state(&server, &member.user.id).suppress);

    let (status, _) = send(
        &server,
        Method::PATCH,
        &format!("/api/v1/spaces/{space}/members/{}", member.user.id),
        &owner.auth_header(),
        json!({ "channel_id": stage_a }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let vs_a = voice_state(&server, &member.user.id);
    assert_eq!(vs_a.channel_id.as_deref(), Some(stage_a.as_str()));
    assert!(vs_a.suppress);

    // Promote to speaker in stage_a, then move to stage_b: speaker status clears.
    let (status, _) = stage_update(
        &server,
        &space,
        &member.user.id,
        &owner.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(server
        .state
        .security
        .stage_speakers
        .contains(&vs_a.session_id));

    let (status, _) = send(
        &server,
        Method::PATCH,
        &format!("/api/v1/spaces/{space}/members/{}", member.user.id),
        &owner.auth_header(),
        json!({ "channel_id": stage_b }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let vs_b = voice_state(&server, &member.user.id);
    assert_eq!(vs_b.channel_id.as_deref(), Some(stage_b.as_str()));
    assert!(vs_b.suppress);
    assert!(!server
        .state
        .security
        .stage_speakers
        .contains(&vs_a.session_id));

    // Promote in stage_b, then disconnect via `channel_id: null`: cleaned up immediately.
    let (status, _) = stage_update(
        &server,
        &space,
        &member.user.id,
        &owner.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(server
        .state
        .security
        .stage_speakers
        .contains(&vs_b.session_id));

    let (status, _) = send(
        &server,
        Method::PATCH,
        &format!("/api/v1/spaces/{space}/members/{}", member.user.id),
        &owner.auth_header(),
        json!({ "channel_id": null }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(server.state.voice_states.get(&member.user.id).is_none());
    assert!(!server
        .state
        .security
        .stage_speakers
        .contains(&vs_b.session_id));
    assert!(!server
        .state
        .security
        .voice_media
        .contains_key(&vs_b.session_id));
}

#[tokio::test]
async fn stage_reconciliation_preserves_active_speakers_and_prunes_stale_entries() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let speaker = server.create_user_with_token("speaker").await;
    let listener = server.create_user_with_token("listener").await;
    let space = server.create_space(&owner.user.id, "space").await;
    server.add_member(&space, &speaker.user.id).await;
    server.add_member(&space, &listener.user.id).await;

    // Create a capped stage channel (user_limit = 2) and verify limit enforcement.
    let (status, body) = send(
        &server,
        Method::POST,
        &format!("/api/v1/spaces/{space}/channels"),
        &owner.auth_header(),
        json!({ "name": "capped-stage", "type": "stage", "user_limit": 2 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let stage = body["data"]["id"].as_str().unwrap().to_string();

    let speaker_join = join(&server, &stage, &speaker.auth_header()).await;
    let speaker_session = speaker_join["voice_state"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    join(&server, &stage, &listener.auth_header()).await;

    // A third regular member is blocked by user_limit, while owner bypasses it.
    let extra = server.create_user_with_token("extra").await;
    server.add_member(&space, &extra.user.id).await;
    let (status, _) = send(
        &server,
        Method::POST,
        &format!("/api/v1/channels/{stage}/voice/join"),
        &extra.auth_header(),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    join(&server, &stage, &owner.auth_header()).await;

    // Promote speaker and inject a stale session id into stage_speakers.
    let (status, _) = stage_update(
        &server,
        &space,
        &speaker.user.id,
        &owner.auth_header(),
        json!({ "suppress": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    server
        .state
        .security
        .stage_speakers
        .insert("stale-session-id".to_string());

    accordserver::security::reconcile_voice_access(&server.state).await;

    assert!(!voice_state(&server, &speaker.user.id).suppress);
    assert!(voice_state(&server, &listener.user.id).suppress);
    assert!(server
        .state
        .security
        .stage_speakers
        .contains(&speaker_session));
    assert!(!server
        .state
        .security
        .stage_speakers
        .contains("stale-session-id"));
}
