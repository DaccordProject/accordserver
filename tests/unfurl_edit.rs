//! Automatic previews preserve edit history. Explicit embed and content changes mark edits.

mod common;

use accordserver::db::messages::{attach_link_previews, create_message, update_message};
use accordserver::models::embed::Embed;
use accordserver::models::message::{CreateMessage, UpdateMessage};
use common::TestServer;
use serde_json::json;
use serial_test::serial;

async fn message_id(server: &TestServer) -> String {
    let owner = server.create_user_with_token("unfurl_owner").await;
    let space_id = server.create_space(&owner.user.id, "Unfurl").await;
    let channel_id = server.create_channel(&space_id, "general").await;

    let msg = create_message(
        server.pool(),
        &channel_id,
        &owner.user.id,
        Some(&space_id),
        &CreateMessage {
            content: "look https://example.com".into(),
            tts: None,
            embeds: None,
            reply_to: None,
            thread_id: None,
            title: None,
        },
        0,
    )
    .await
    .unwrap();

    msg.id
}

fn example_embed() -> Embed {
    serde_json::from_value(json!({
        "type": "link",
        "title": "Example Domain",
        "url": "https://example.com"
    }))
    .unwrap()
}

#[tokio::test]
#[serial]
async fn automatic_previews_preserve_edit_history() {
    let server = TestServer::new().await;
    let id = message_id(&server).await;
    let is_postgres = server.state.db_is_postgres;
    let unfurled = attach_link_previews(server.pool(), &id, vec![example_embed()], is_postgres)
        .await
        .unwrap();
    assert!(unfurled.edited_at.is_none());
    let stored: Vec<Embed> = serde_json::from_str(&unfurled.embeds).unwrap();
    assert_eq!(stored[0].url.as_deref(), Some("https://example.com"));

    let edited = update_message(
        server.pool(),
        &id,
        &UpdateMessage {
            content: Some("look again https://example.com".into()),
            embeds: None,
            title: None,
        },
        is_postgres,
    )
    .await
    .unwrap();
    assert!(edited.edited_at.is_some(), "a content edit sets edited_at");

    // A fixed earlier time catches overwrites even within the same second.
    let earlier = "2001-02-03 04:05:06";
    sqlx::query(&accordserver::db::q(
        "UPDATE messages SET edited_at = ? WHERE id = ?",
    ))
    .bind(earlier)
    .bind(&id)
    .execute(server.pool())
    .await
    .unwrap();
    let refreshed = attach_link_previews(server.pool(), &id, vec![example_embed()], is_postgres)
        .await
        .unwrap();
    assert_eq!(refreshed.edited_at.as_deref(), Some(earlier));
}

#[tokio::test]
#[serial]
async fn explicit_embeds_only_changes_mark_an_edit() {
    let server = TestServer::new().await;
    let id = message_id(&server).await;
    let edited = update_message(
        server.pool(),
        &id,
        &UpdateMessage {
            content: None,
            embeds: Some(vec![example_embed()]),
            title: None,
        },
        server.state.db_is_postgres,
    )
    .await
    .unwrap();
    assert!(
        edited.edited_at.is_some(),
        "an explicit embed edit sets edited_at"
    );
}
