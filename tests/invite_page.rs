mod common;

use accordserver::{db, models::invite::CreateInvite};
use common::TestServer;
use http::StatusCode;
use tower::ServiceExt;

fn permanent_invite() -> CreateInvite {
    CreateInvite {
        max_uses: None,
        max_age: None,
        temporary: None,
    }
}

#[tokio::test]
async fn invite_page_includes_open_in_web_link_for_space() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let space_id = server
        .create_space(&owner.user.id, "Daccord Community")
        .await;
    let space = db::spaces::get_space_row(server.pool(), &space_id)
        .await
        .unwrap();
    let invite = db::invites::create_invite(
        server.pool(),
        &space_id,
        None,
        &owner.user.id,
        &permanent_invite(),
    )
    .await
    .unwrap();

    let req = http::Request::builder()
        .uri(format!("/invite/{}", invite.code))
        .header("Host", "chat.daccord.gg")
        .header("User-Agent", "Mozilla/5.0")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = server.router().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = axum::body::to_bytes(response.into_body(), 100_000)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&html);

    let expected_web_href = format!(
        r#"id="open-web-btn" class="btn btn-secondary" href="https://daccord.gg/chat/?connect=chat.daccord.gg/{}&amp;invite={}">Open in web</a>"#,
        space.slug, invite.code
    );
    assert!(
        html.contains(&expected_web_href),
        "expected Open in web link {expected_web_href:?} in HTML:\n{html}"
    );
    assert!(html.contains(&format!(
        r#"href="daccord://invite/{}@chat.daccord.gg""#,
        invite.code
    )));
}

#[tokio::test]
async fn invite_page_includes_channel_param_for_channel_invite() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let space_id = server.create_space(&owner.user.id, "Dev Space").await;
    let space = db::spaces::get_space_row(server.pool(), &space_id)
        .await
        .unwrap();
    let channel_id = server.create_channel(&space_id, "release notes").await;
    let invite = db::invites::create_invite(
        server.pool(),
        &space_id,
        Some(&channel_id),
        &owner.user.id,
        &permanent_invite(),
    )
    .await
    .unwrap();

    let req = http::Request::builder()
        .uri(format!("/invite/{}", invite.code))
        .header("Host", "chat.example.com:8443")
        .header("User-Agent", "Mozilla/5.0")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = server.router().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = axum::body::to_bytes(response.into_body(), 100_000)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&html);

    let expected_web_href = format!(
        r#"href="https://daccord.gg/chat/?connect=chat.example.com:8443/{}&amp;invite={}&amp;channel=release%20notes""#,
        space.slug, invite.code
    );
    assert!(
        html.contains(&expected_web_href),
        "expected channel-aware Open in web link {expected_web_href:?} in HTML:\n{html}"
    );
}

#[tokio::test]
async fn invite_page_keeps_minimal_og_html_for_crawlers() {
    let server = TestServer::new().await;
    let owner = server.create_user_with_token("owner").await;
    let space_id = server.create_space(&owner.user.id, "Crawler Space").await;
    let invite = db::invites::create_invite(
        server.pool(),
        &space_id,
        None,
        &owner.user.id,
        &permanent_invite(),
    )
    .await
    .unwrap();

    let req = http::Request::builder()
        .uri(format!("/invite/{}", invite.code))
        .header("Host", "chat.daccord.gg")
        .header("User-Agent", "Googlebot")
        .body(axum::body::Body::empty())
        .unwrap();
    let response = server.router().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let html = axum::body::to_bytes(response.into_body(), 100_000)
        .await
        .unwrap();
    let html = String::from_utf8_lossy(&html);

    assert!(html.contains(r#"property="og:title" content="Join Crawler Space""#));
    assert!(!html.contains("open-web-btn"));
}
