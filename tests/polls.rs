mod common;

use accordserver::db;
use accordserver::middleware::auth::{create_token_hash, generate_token};
use common::{authenticated_json_request, authenticated_request, parse_body, TestServer};
use http::{Method, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

async fn call(
    server: &TestServer,
    method: Method,
    uri: &str,
    auth: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let req = match body {
        Some(body) => authenticated_json_request(method, uri, auth, &body),
        None => authenticated_request(method, uri, auth),
    };
    let response = server.router().oneshot(req).await.unwrap();
    let status = response.status();
    (status, parse_body(response).await)
}

struct Setup {
    server: TestServer,
    space_id: String,
    owner: String,
    member: String,
    member_id: String,
    channel_id: String,
}

async fn setup() -> Setup {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("pollowner").await;
    let member = server.create_user_with_token("pollmember").await;
    let space_id = server.create_space(&owner.user.id, "Polls").await;
    server.add_member(&space_id, &member.user.id).await;
    let channel_id = server.create_channel(&space_id, "general").await;
    Setup {
        space_id,
        owner: owner.auth_header(),
        member: member.auth_header(),
        member_id: member.user.id.clone(),
        channel_id,
        server,
    }
}

fn votes(poll: &Value) -> Vec<i64> {
    poll["answers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["votes"].as_i64().unwrap())
        .collect()
}

fn mine(poll: &Value) -> Vec<bool> {
    poll["answers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["me"].as_bool().unwrap())
        .collect()
}

async fn create(s: &Setup, body: Value) -> (StatusCode, Value) {
    call(
        &s.server,
        Method::POST,
        &format!("/api/v1/channels/{}/polls", s.channel_id),
        &s.owner,
        Some(body),
    )
    .await
}

async fn issue_guest_token(server: &TestServer, space_id: &str) -> String {
    let token = generate_token();
    let token_hash = create_token_hash(&token);
    sqlx::query(&db::q(
        "INSERT INTO guest_tokens (token_hash, space_id, expires_at) \
         VALUES (?, ?, '2099-12-31T23:59:59+00:00')",
    ))
    .bind(&token_hash)
    .bind(space_id)
    .execute(server.pool())
    .await
    .unwrap();
    format!("Bearer {token}")
}

#[tokio::test]
async fn creates_a_poll_message_and_broadcasts_without_me() {
    let s = setup().await;
    let mut rx = s
        .server
        .state
        .gateway_tx
        .read()
        .await
        .as_ref()
        .unwrap()
        .subscribe();

    let (status, body) = create(
        &s,
        json!({
            "question": "Pizza or sushi?",
            "content": "Lunch vote",
            "duration_hours": 48,
            "answers": [
                {"text": "Pizza", "emoji": "   "},
                {"text": "Sushi", "emoji": "🍣"}
            ]
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["content"], "Lunch vote");
    let poll = &body["data"]["poll"];
    assert_eq!(poll["question"], "Pizza or sushi?");
    assert_eq!(poll["allow_multiselect"], false);
    assert_eq!(poll["closed"], false);
    assert_eq!(poll["total_votes"], 0);
    assert_eq!(votes(poll), vec![0, 0]);
    assert_eq!(mine(poll), vec![false, false]);
    assert_eq!(poll["answers"][0]["answer_id"], 1);
    assert!(poll["answers"][0]["emoji"].is_null());
    assert_eq!(poll["answers"][1]["emoji"], "🍣");

    let broadcast = rx.try_recv().unwrap();
    assert_eq!(broadcast.event["type"], "message.create");
    let broadcast_answers = broadcast.event["data"]["poll"]["answers"]
        .as_array()
        .unwrap();
    assert!(broadcast_answers.iter().all(|a| a.get("me").is_none()));

    // Normal messages omit "poll" for backward compatibility with existing clients.
    let (status, plain) = call(
        &s.server,
        Method::POST,
        &format!("/api/v1/channels/{}/messages", s.channel_id),
        &s.owner,
        Some(json!({"content": "regular message"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{plain}");
    let plain_id = plain["data"]["id"].as_str().unwrap();

    let (status, list) = call(
        &s.server,
        Method::GET,
        &format!("/api/v1/channels/{}/messages", s.channel_id),
        &s.owner,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let plain_msg = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == plain_id)
        .unwrap();
    assert!(plain_msg.get("poll").is_none());
}

#[tokio::test]
async fn rejects_invalid_polls_dms_and_federated_spaces() {
    let s = setup().await;
    let answers: Vec<Value> = (0..11).map(|i| json!({"text": format!("a{i}")})).collect();
    let (status, _) = create(&s, json!({"question": "too many", "answers": answers})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = create(&s, json!({"question": "none", "answers": []})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = create(&s, json!({"question": "", "answers": [{"text": "a"}]})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = create(
        &s,
        json!({"question": "short", "answers": [{"text": "a"}], "duration_hours": 0}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = create(
        &s,
        json!({"question": "long", "answers": [{"text": "a"}], "duration_hours": 769}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let peer_id = s.server.create_user_with_token("dmpeer").await.user.id;
    let dm = s.server.create_dm(&s.member_id, &peer_id).await;
    let (status, _) = call(
        &s.server,
        Method::POST,
        &format!("/api/v1/channels/{dm}/polls"),
        &s.member,
        Some(json!({"question": "q", "answers": [{"text": "a"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let admin = s.server.create_admin_with_token("fedadmin").await;
    let (_remote_space, remote_channel) = s.server.mirror_remote_space("remote.example").await;
    let (status, _) = call(
        &s.server,
        Method::POST,
        &format!("/api/v1/channels/{remote_channel}/polls"),
        &admin.auth_header(),
        Some(json!({"question": "q", "answers": [{"text": "a"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn single_choice_votes_replace_and_multiselect_votes_add() {
    let s = setup().await;
    let (_, body) = create(
        &s,
        json!({"question": "One?", "answers": [{"text": "A"}, {"text": "B"}]}),
    )
    .await;
    let message_id = body["data"]["id"].as_str().unwrap().to_string();
    let vote = |answer: i64| {
        format!(
            "/api/v1/channels/{}/polls/{message_id}/answers/{answer}/@me",
            s.channel_id
        )
    };

    let (status, body) = call(&s.server, Method::PUT, &vote(1), &s.member, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, body) = call(&s.server, Method::PUT, &vote(2), &s.member, None).await;
    assert_eq!(votes(&body["data"]["poll"]), vec![0, 1]);
    assert_eq!(mine(&body["data"]["poll"]), vec![false, true]);

    // Voting again for the same answer is idempotent.
    let (status, body) = call(&s.server, Method::PUT, &vote(2), &s.member, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(votes(&body["data"]["poll"]), vec![0, 1]);
    assert_eq!(body["data"]["poll"]["total_votes"], 1);

    // The owner sees the count, not the member's choice as their own.
    let (_, list) = call(
        &s.server,
        Method::GET,
        &format!("/api/v1/channels/{}/messages", s.channel_id),
        &s.owner,
        None,
    )
    .await;
    let poll = &list["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == message_id.as_str())
        .unwrap()["poll"];
    assert_eq!(votes(poll), vec![0, 1]);
    assert_eq!(mine(poll), vec![false, false]);

    let (_, body) = call(&s.server, Method::DELETE, &vote(2), &s.member, None).await;
    assert_eq!(votes(&body["data"]["poll"]), vec![0, 0]);
    assert_eq!(body["data"]["poll"]["total_votes"], 0);

    let (status, _) = call(&s.server, Method::PUT, &vote(9), &s.member, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(&s.server, Method::DELETE, &vote(9), &s.member, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Cross-channel poll lookup is rejected with 404.
    let other_channel = s.server.create_channel(&s.space_id, "other").await;
    let (status, _) = call(
        &s.server,
        Method::PUT,
        &format!("/api/v1/channels/{other_channel}/polls/{message_id}/answers/1/@me"),
        &s.member,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (_, body) = create(
        &s,
        json!({
            "question": "Many?",
            "answers": [{"text": "A"}, {"text": "B"}],
            "allow_multiselect": true
        }),
    )
    .await;
    let multi = body["data"]["id"].as_str().unwrap().to_string();
    let vote_multi = |answer: i64| {
        format!(
            "/api/v1/channels/{}/polls/{multi}/answers/{answer}/@me",
            s.channel_id
        )
    };
    call(&s.server, Method::PUT, &vote_multi(1), &s.member, None).await;
    let (_, body) = call(&s.server, Method::PUT, &vote_multi(2), &s.member, None).await;
    assert_eq!(votes(&body["data"]["poll"]), vec![1, 1]);
    assert_eq!(mine(&body["data"]["poll"]), vec![true, true]);
    assert_eq!(body["data"]["poll"]["total_votes"], 2);
}

#[tokio::test]
async fn vote_broadcast_omits_me_and_reactions() {
    let s = setup().await;
    let (_, body) = create(
        &s,
        json!({"question": "Live?", "answers": [{"text": "Yes"}]}),
    )
    .await;
    let message_id = body["data"]["id"].as_str().unwrap().to_string();

    let (status, _) = call(
        &s.server,
        Method::PUT,
        &format!(
            "/api/v1/channels/{}/messages/{message_id}/reactions/fire/@me",
            s.channel_id
        ),
        &s.owner,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let mut rx = s
        .server
        .state
        .gateway_tx
        .read()
        .await
        .as_ref()
        .unwrap()
        .subscribe();

    let (status, body) = call(
        &s.server,
        Method::PUT,
        &format!(
            "/api/v1/channels/{}/polls/{message_id}/answers/1/@me",
            s.channel_id
        ),
        &s.member,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(mine(&body["data"]["poll"]), vec![true]);
    assert!(body["data"]["reactions"].is_array());

    let broadcast = rx.try_recv().unwrap();
    assert_eq!(broadcast.event["type"], "message.update");
    assert_eq!(broadcast.event["data"]["id"], message_id);
    assert!(broadcast.event["data"].get("reactions").is_none());
    let answer = &broadcast.event["data"]["poll"]["answers"][0];
    assert_eq!(answer["votes"], 1);
    assert!(answer.get("me").is_none());
}

#[tokio::test]
async fn only_the_author_or_a_moderator_ends_a_poll_and_then_voting_stops() {
    let s = setup().await;
    let moderator = s.server.create_user_with_token("pollmod").await;
    s.server.add_member(&s.space_id, &moderator.user.id).await;
    let mod_role = s
        .server
        .create_role(&s.space_id, "Mod", &["manage_messages"])
        .await;
    s.server
        .assign_role(&s.space_id, &moderator.user.id, &mod_role)
        .await;

    let (_, body) = create(&s, json!({"question": "End?", "answers": [{"text": "A"}]})).await;
    let message_id = body["data"]["id"].as_str().unwrap().to_string();
    let expire = format!(
        "/api/v1/channels/{}/polls/{message_id}/expire",
        s.channel_id
    );
    let vote = format!(
        "/api/v1/channels/{}/polls/{message_id}/answers/1/@me",
        s.channel_id
    );

    call(&s.server, Method::PUT, &vote, &s.member, None).await;

    let (status, _) = call(&s.server, Method::POST, &expire, &s.member, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, body) = call(
        &s.server,
        Method::POST,
        &expire,
        &moderator.auth_header(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["poll"]["closed"], true);

    // Re-expiring is rejected with 400 for authorized users and 403 for unauthorized users.
    let (status, _) = call(&s.server, Method::POST, &expire, &s.owner, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(&s.server, Method::POST, &expire, &s.member, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Voting and withdrawing votes stop once the poll closes.
    let (status, _) = call(&s.server, Method::PUT, &vote, &s.member, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = call(&s.server, Method::DELETE, &vote, &s.member, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // The author can end their own poll without manage_messages.
    let (status, body) = call(
        &s.server,
        Method::POST,
        &format!("/api/v1/channels/{}/polls", s.channel_id),
        &s.member,
        Some(json!({"question": "Mine?", "answers": [{"text": "A"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let member_poll = body["data"]["id"].as_str().unwrap();
    let (status, body) = call(
        &s.server,
        Method::POST,
        &format!(
            "/api/v1/channels/{}/polls/{member_poll}/expire",
            s.channel_id
        ),
        &s.member,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["poll"]["closed"], true);
}

#[tokio::test]
async fn enforces_guest_non_member_and_timeout_guards() {
    let s = setup().await;
    let outsider = s.server.create_user_with_token("outsider").await;

    // Make the channel anonymously readable so guest view_channel succeeds.
    let (status, _) = call(
        &s.server,
        Method::PATCH,
        &format!("/api/v1/channels/{}", s.channel_id),
        &s.owner,
        Some(json!({"allow_anonymous_read": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let guest_auth = issue_guest_token(&s.server, &s.space_id).await;

    let (_, body) = create(
        &s,
        json!({"question": "Safe?", "answers": [{"text": "Yes"}]}),
    )
    .await;
    let message_id = body["data"]["id"].as_str().unwrap().to_string();
    let vote_uri = format!(
        "/api/v1/channels/{}/polls/{message_id}/answers/1/@me",
        s.channel_id
    );
    let expire_uri = format!(
        "/api/v1/channels/{}/polls/{message_id}/expire",
        s.channel_id
    );
    let create_uri = format!("/api/v1/channels/{}/polls", s.channel_id);

    // Non-member is blocked on every poll endpoint.
    let (status, _) = call(
        &s.server,
        Method::POST,
        &create_uri,
        &outsider.auth_header(),
        Some(json!({"question": "No", "answers": [{"text": "A"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(
        &s.server,
        Method::PUT,
        &vote_uri,
        &outsider.auth_header(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(
        &s.server,
        Method::DELETE,
        &vote_uri,
        &outsider.auth_header(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(
        &s.server,
        Method::POST,
        &expire_uri,
        &outsider.auth_header(),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Guest can read the poll in channel messages, but cannot create, vote, unvote, or expire.
    let (status, list) = call(
        &s.server,
        Method::GET,
        &format!("/api/v1/channels/{}/messages", s.channel_id),
        &guest_auth,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["data"][0]["poll"]["question"], "Safe?");

    let (status, _) = call(
        &s.server,
        Method::POST,
        &create_uri,
        &guest_auth,
        Some(json!({"question": "Guest?", "answers": [{"text": "A"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(&s.server, Method::PUT, &vote_uri, &guest_auth, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(&s.server, Method::DELETE, &vote_uri, &guest_auth, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(&s.server, Method::POST, &expire_uri, &guest_auth, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Timed-out member cannot create a poll, vote, or withdraw a vote.
    let (status, _) = call(&s.server, Method::PUT, &vote_uri, &s.member, None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &s.server,
        Method::PATCH,
        &format!("/api/v1/spaces/{}/members/{}", s.space_id, s.member_id),
        &s.owner,
        Some(json!({"communication_disabled_until": "2999-01-01T00:00:00Z"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = call(
        &s.server,
        Method::POST,
        &create_uri,
        &s.member,
        Some(json!({"question": "Muted?", "answers": [{"text": "A"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(&s.server, Method::PUT, &vote_uri, &s.member, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = call(&s.server, Method::DELETE, &vote_uri, &s.member, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn editing_preserves_poll_and_deleting_cascades() {
    let s = setup().await;
    let (_, body) = create(&s, json!({"question": "Gone?", "answers": [{"text": "A"}]})).await;
    let message_id = body["data"]["id"].as_str().unwrap().to_string();
    call(
        &s.server,
        Method::PUT,
        &format!(
            "/api/v1/channels/{}/polls/{message_id}/answers/1/@me",
            s.channel_id
        ),
        &s.member,
        None,
    )
    .await;

    let mut rx = s
        .server
        .state
        .gateway_tx
        .read()
        .await
        .as_ref()
        .unwrap()
        .subscribe();

    let (status, edited) = call(
        &s.server,
        Method::PATCH,
        &format!("/api/v1/channels/{}/messages/{message_id}", s.channel_id),
        &s.owner,
        Some(json!({"content": "Updated caption"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{edited}");
    assert_eq!(edited["data"]["content"], "Updated caption");
    assert_eq!(edited["data"]["poll"]["question"], "Gone?");
    assert_eq!(votes(&edited["data"]["poll"]), vec![1]);
    assert_eq!(mine(&edited["data"]["poll"]), vec![false]);

    let broadcast = rx.try_recv().unwrap();
    assert_eq!(broadcast.event["type"], "message.update");
    assert_eq!(broadcast.event["data"]["poll"]["question"], "Gone?");
    assert!(broadcast.event["data"]["poll"]["answers"][0]
        .get("me")
        .is_none());

    let (status, _) = call(
        &s.server,
        Method::DELETE,
        &format!("/api/v1/channels/{}/messages/{message_id}", s.channel_id),
        &s.owner,
        None,
    )
    .await;
    assert!(status.is_success(), "{status}");
    for table in ["polls", "poll_answers", "poll_votes"] {
        let left: i64 = sqlx::query_scalar(&db::q(&format!(
            "SELECT COUNT(*) FROM {table} WHERE message_id = ?"
        )))
        .bind(&message_id)
        .fetch_one(s.server.pool())
        .await
        .unwrap();
        assert_eq!(left, 0, "{table}");
    }
}
