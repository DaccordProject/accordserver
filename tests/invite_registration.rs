mod common;

use std::sync::Arc;

use accordserver::{db, models::invite::CreateInvite};
use axum::body::Body;
use common::{authenticated_request, json_request, parse_body, TestServer};
use http::{Method, Request, StatusCode};
use serde_json::json;
use tower::ServiceExt;

async fn set_registration_policy(server: &TestServer, policy: &str) {
    sqlx::query(&db::q(
        "UPDATE server_settings SET registration_policy = ? WHERE id = 1",
    ))
    .bind(policy)
    .execute(server.pool())
    .await
    .unwrap();
    let settings = db::settings::get_settings(server.pool()).await.unwrap();
    server.state.settings.store(Arc::new(settings));
}

async fn user_exists(server: &TestServer, username: &str) -> bool {
    sqlx::query_scalar::<_, String>(&db::q("SELECT id FROM users WHERE username = ?"))
        .bind(username)
        .fetch_optional(server.pool())
        .await
        .unwrap()
        .is_some()
}

async fn is_member(server: &TestServer, space_id: &str, user_id: &str) -> bool {
    sqlx::query_scalar::<_, String>(&db::q(
        "SELECT user_id FROM members WHERE space_id = ? AND user_id = ?",
    ))
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(server.pool())
    .await
    .unwrap()
    .is_some()
}

#[tokio::test]
async fn invite_only_rejects_missing_unknown_expired_and_exhausted_codes() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let space = server.create_space(&owner.user.id, "Private").await;
    set_registration_policy(&server, "invite_only").await;

    // Expired invite (expires_at in the past)
    let expired = db::invites::create_invite(
        server.pool(),
        &space,
        None,
        &owner.user.id,
        &CreateInvite {
            max_uses: None,
            max_age: Some(60),
            temporary: None,
        },
    )
    .await
    .unwrap();
    sqlx::query(&db::q(
        "UPDATE invites SET expires_at = '2020-01-01T00:00:00+00:00' WHERE code = ?",
    ))
    .bind(&expired.code)
    .execute(server.pool())
    .await
    .unwrap();

    // Exhausted invite (uses == max_uses)
    let exhausted = db::invites::create_invite(
        server.pool(),
        &space,
        None,
        &owner.user.id,
        &CreateInvite {
            max_uses: Some(1),
            max_age: None,
            temporary: None,
        },
    )
    .await
    .unwrap();
    sqlx::query(&db::q("UPDATE invites SET uses = 1 WHERE code = ?"))
        .bind(&exhausted.code)
        .execute(server.pool())
        .await
        .unwrap();

    // Missing invite_code -> 403 ("registration requires an invitation")
    for (username, body) in [
        (
            "no_code",
            json!({"username": "no_code", "password": "securepassword123"}),
        ),
        (
            "blank_code",
            json!({"username": "blank_code", "password": "securepassword123", "invite_code": "   "}),
        ),
    ] {
        let resp = server
            .router()
            .oneshot(json_request(Method::POST, "/api/v1/auth/register", &body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let parsed = parse_body(resp).await;
        assert_eq!(
            parsed["error"]["message"],
            "registration requires an invitation"
        );
        assert!(!user_exists(&server, username).await);
    }

    // Unknown, expired, and exhausted all return uniform 403 and create 0 users.
    // Also pass an existing username ("owner") to confirm no username enumeration (403, not 409).
    for (username, code) in [
        ("unknown_u", "NOPE1234"),
        ("expired_u", expired.code.as_str()),
        ("exhausted_u", exhausted.code.as_str()),
        ("owner", "NOPE1234"),
    ] {
        let resp = server
            .router()
            .oneshot(json_request(
                Method::POST,
                "/api/v1/auth/register",
                &json!({
                    "username": username,
                    "password": "securepassword123",
                    "invite_code": code,
                }),
            ))
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "for {username}/{code}"
        );
        let parsed = parse_body(resp).await;
        assert_eq!(parsed["error"]["message"], "invalid or expired invitation");
        if username != "owner" {
            assert!(!user_exists(&server, username).await);
        }
    }
}

#[tokio::test]
async fn invite_only_valid_single_use_registration_audit_and_idempotent_accept() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let default_space = server.create_space(&owner.user.id, "Default Space").await;
    let private_space = server.create_space(&owner.user.id, "Private Space").await;
    set_registration_policy(&server, "invite_only").await;

    let invite = db::invites::create_invite(
        server.pool(),
        &private_space,
        None,
        &owner.user.id,
        &CreateInvite {
            max_uses: Some(1),
            max_age: None,
            temporary: None,
        },
    )
    .await
    .unwrap();

    // Register with valid invite (with surrounding whitespace to verify trimming)
    let resp = server
        .router()
        .oneshot(json_request(
            Method::POST,
            "/api/v1/auth/register",
            &json!({
                "username": "invited_user",
                "password": "securepassword123",
                "invite_code": format!("  {}  ", invite.code),
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = parse_body(resp).await;
    let user_id = body["data"]["user"]["id"].as_str().unwrap().to_string();
    let token = body["data"]["token"].as_str().unwrap().to_string();

    // User joined the invited space and did NOT auto-join the default space
    assert!(is_member(&server, &private_space, &user_id).await);
    assert!(
        !is_member(&server, &default_space, &user_id).await,
        "invited user must not be auto-joined to a different default space"
    );

    // Invite uses incremented to 1
    assert_eq!(
        db::invites::get_invite(server.pool(), &invite.code)
            .await
            .unwrap()
            .uses,
        1
    );

    // Audit log recorded invite_accept in the invited space
    let audit_resp = server
        .router()
        .oneshot(authenticated_request(
            Method::GET,
            &format!("/api/v1/spaces/{private_space}/audit-log"),
            &owner.auth_header(),
        ))
        .await
        .unwrap();
    assert_eq!(audit_resp.status(), StatusCode::OK);
    let audit_body = parse_body(audit_resp).await;
    let entries = audit_body["data"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| { e["action_type"] == "invite_accept" && e["user_id"] == user_id }),
        "expected invite_accept audit log entry, got: {entries:?}"
    );

    // Follow-up POST /invites/{code}/accept by the newly registered user is idempotent
    // and does NOT increment uses to 2 or fail on max_uses = 1.
    let accept_resp = server
        .router()
        .oneshot(authenticated_request(
            Method::POST,
            &format!("/api/v1/invites/{}/accept", invite.code),
            &format!("Bearer {token}"),
        ))
        .await
        .unwrap();
    assert_eq!(accept_resp.status(), StatusCode::OK);
    assert_eq!(
        db::invites::get_invite(server.pool(), &invite.code)
            .await
            .unwrap()
            .uses,
        1
    );

    // A second signup with the exhausted single-use invite fails with 403 and creates 0 users.
    let second_resp = server
        .router()
        .oneshot(json_request(
            Method::POST,
            "/api/v1/auth/register",
            &json!({
                "username": "second_user",
                "password": "securepassword123",
                "invite_code": invite.code,
            }),
        ))
        .await
        .unwrap();
    assert_eq!(second_resp.status(), StatusCode::FORBIDDEN);
    assert!(!user_exists(&server, "second_user").await);
}

#[tokio::test]
async fn invite_only_concurrent_single_use_race_creates_exactly_one_user() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let space = server.create_space(&owner.user.id, "Race Space").await;
    set_registration_policy(&server, "invite_only").await;

    let invite = db::invites::create_invite(
        server.pool(),
        &space,
        None,
        &owner.user.id,
        &CreateInvite {
            max_uses: Some(1),
            max_age: None,
            temporary: None,
        },
    )
    .await
    .unwrap();

    let req_a = json_request(
        Method::POST,
        "/api/v1/auth/register",
        &json!({
            "username": "race_a",
            "password": "securepassword123",
            "invite_code": invite.code,
        }),
    );
    let req_b = json_request(
        Method::POST,
        "/api/v1/auth/register",
        &json!({
            "username": "race_b",
            "password": "securepassword123",
            "invite_code": invite.code,
        }),
    );

    let (resp_a, resp_b) = tokio::join!(
        server.router().oneshot(req_a),
        server.router().oneshot(req_b),
    );
    let status_a = resp_a.unwrap().status();
    let status_b = resp_b.unwrap().status();

    let ok_count =
        usize::from(status_a == StatusCode::OK) + usize::from(status_b == StatusCode::OK);
    let forbidden_count = usize::from(status_a == StatusCode::FORBIDDEN)
        + usize::from(status_b == StatusCode::FORBIDDEN);
    assert_eq!(ok_count, 1, "expected 1 OK, got ({status_a}, {status_b})");
    assert_eq!(
        forbidden_count, 1,
        "expected 1 FORBIDDEN, got ({status_a}, {status_b})"
    );

    // Exactly one of race_a / race_b exists in users (no orphaned user left behind).
    let created = usize::from(user_exists(&server, "race_a").await)
        + usize::from(user_exists(&server, "race_b").await);
    assert_eq!(created, 1);

    assert_eq!(
        db::invites::get_invite(server.pool(), &invite.code)
            .await
            .unwrap()
            .uses,
        1
    );
}

#[tokio::test]
async fn open_and_closed_policies_with_invite_code() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let default_space = server.create_space(&owner.user.id, "Default").await;
    let private_space = server.create_space(&owner.user.id, "Private").await;

    let invite = db::invites::create_invite(
        server.pool(),
        &private_space,
        None,
        &owner.user.id,
        &CreateInvite {
            max_uses: None,
            max_age: None,
            temporary: None,
        },
    )
    .await
    .unwrap();

    // Under open without invite_code: succeeds and auto-joins default space.
    let resp = server
        .router()
        .oneshot(json_request(
            Method::POST,
            "/api/v1/auth/register",
            &json!({"username": "open_plain", "password": "securepassword123"}),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let plain_id = parse_body(resp).await["data"]["user"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(is_member(&server, &default_space, &plain_id).await);
    assert!(!is_member(&server, &private_space, &plain_id).await);

    // Under open with valid invite_code: redeems invite and does NOT auto-join default space.
    let resp = server
        .router()
        .oneshot(json_request(
            Method::POST,
            "/api/v1/auth/register",
            &json!({
                "username": "open_invited",
                "password": "securepassword123",
                "invite_code": invite.code,
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let invited_id = parse_body(resp).await["data"]["user"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(is_member(&server, &private_space, &invited_id).await);
    assert!(!is_member(&server, &default_space, &invited_id).await);

    // Under open with stale/invalid invite_code: still succeeds (best-effort).
    let resp = server
        .router()
        .oneshot(json_request(
            Method::POST,
            "/api/v1/auth/register",
            &json!({
                "username": "open_stale",
                "password": "securepassword123",
                "invite_code": "STALE999",
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Under closed even with a valid invite_code: always rejected with 403 and 0 users created.
    set_registration_policy(&server, "closed").await;
    let uses_before = db::invites::get_invite(server.pool(), &invite.code)
        .await
        .unwrap()
        .uses;
    let resp = server
        .router()
        .oneshot(json_request(
            Method::POST,
            "/api/v1/auth/register",
            &json!({
                "username": "closed_user",
                "password": "securepassword123",
                "invite_code": invite.code,
            }),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(!user_exists(&server, "closed_user").await);
    assert_eq!(
        db::invites::get_invite(server.pool(), &invite.code)
            .await
            .unwrap()
            .uses,
        uses_before
    );
}

#[tokio::test]
async fn version_endpoint_exposes_registration_policy_without_auth() {
    let server = TestServer::new().await;

    for policy in ["open", "invite_only", "closed"] {
        set_registration_policy(&server, policy).await;
        let resp = server
            .router()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1/version")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = parse_body(resp).await;
        assert_eq!(body["registration_policy"], policy);
    }
}
