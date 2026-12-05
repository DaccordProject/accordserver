use std::fmt::Write as _;

use axum::extract::{Path, State};
use axum::http::{header, HeaderMap};
use axum::response::{Html, IntoResponse, Response};

use crate::db;
use crate::error::AppError;
use crate::state::AppState;

use super::seo::{escape_html, is_crawler};

const WEB_CLIENT_BASE_URL: &str = "https://daccord.gg/chat/";

/// Extract the host from the Host header (or fallback to "localhost").
fn extract_host(headers: &HeaderMap) -> String {
    headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost")
        .to_string()
}

/// Percent-encode a query parameter value (RFC 3986 unreserved set kept).
fn encode_query_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// Percent-encode a `host[:port]` authority for the `connect` query parameter,
/// keeping `:` readable while encoding path/query-breaking characters.
fn encode_authority(host: &str) -> String {
    let mut out = String::with_capacity(host.len());
    for b in host.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b':' => {
                out.push(b as char);
            }
            _ => {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// Build the web client entry URL (`https://daccord.gg/chat/?connect=...`) that
/// opens directly into the invited space (and optional channel) using the invite.
fn build_web_client_url(
    host: &str,
    space_slug: &str,
    space_id: &str,
    invite_code: &str,
    channel_name: Option<&str>,
) -> String {
    let target_space = if space_slug.is_empty() {
        space_id
    } else {
        space_slug
    };
    let mut url = format!(
        "{WEB_CLIENT_BASE_URL}?connect={}/{}&invite={}",
        encode_authority(host),
        encode_query_value(target_space),
        encode_query_value(invite_code),
    );
    if let Some(channel) = channel_name.map(str::trim).filter(|c| !c.is_empty()) {
        url.push_str("&channel=");
        url.push_str(&encode_query_value(channel));
    }
    url
}

/// GET /invite/{code}
///
/// Serves an HTML landing page for invite links shared via HTTP.
/// - For browsers: attempts a `daccord://` protocol redirect, with a fallback
///   landing page offering desktop, web client, and download links.
/// - For crawlers: serves OG-tagged HTML with the space name and description.
pub async fn invite_page(
    State(state): State<AppState>,
    Path(code): Path<String>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let nonce = crate::middleware::auth::generate_token();
    let host = extract_host(&headers);
    // Validate invite code: alphanumeric only
    if !code.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(AppError::NotFound("invalid invite code".to_string()));
    }

    // Look up the invite — 404 if expired/missing
    let invite = db::invites::get_invite(&state.db, &code).await?;
    let space = db::spaces::get_space_row(&state.db, &invite.space_id).await?;
    let channel_name = match invite.channel_id.as_deref() {
        Some(channel_id) => db::channels::get_channel_row(&state.db, channel_id)
            .await
            .ok()
            .and_then(|c| c.name)
            .filter(|name| !name.trim().is_empty()),
        None => None,
    };

    // Strip port from host for the daccord:// URI if it's the default
    let daccord_uri = format!(
        "daccord://invite/{}@{}",
        escape_html(&code),
        escape_html(&host)
    );
    let web_url = escape_html(&build_web_client_url(
        &host,
        &space.slug,
        &space.id,
        &code,
        channel_name.as_deref(),
    ));
    let http_url = format!(
        "https://{}/invite/{}",
        escape_html(&host),
        escape_html(&code)
    );

    let space_name = escape_html(&space.name);
    let description = space
        .description
        .as_deref()
        .map(escape_html)
        .unwrap_or_else(|| format!("You've been invited to join {space_name}"));

    let icon_meta = space
        .icon
        .as_ref()
        .map(|icon| {
            format!(
                r#"    <meta property="og:image" content="https://{}/cdn/icons/{}">"#,
                escape_html(&host),
                escape_html(icon)
            )
        })
        .unwrap_or_default();

    if is_crawler(&headers) {
        // Minimal OG-tagged HTML for link previews
        let html = format!(
            r#"<!DOCTYPE html>
<html lang="en">
  <head>
    <meta charset="utf-8">
    <title>Join {space_name} on daccord</title>
    <meta property="og:title" content="Join {space_name}">
    <meta property="og:description" content="{description}">
    <meta property="og:type" content="website">
    <meta property="og:url" content="{http_url}">
    <meta property="og:site_name" content="daccord">
{icon_meta}
    <meta name="twitter:card" content="summary">
    <meta name="twitter:title" content="Join {space_name}">
    <meta name="twitter:description" content="{description}">
  </head>
  <body>
    <h1>Join {space_name}</h1>
    <p>{description}</p>
  </body>
</html>"#
        );
        return Ok(secure_html(html, &nonce));
    }

    // For humans: try protocol redirect with JS, show fallback landing page
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
  <head>
    <meta charset="utf-8">
    <meta name="viewport" content="width=device-width, initial-scale=1">
    <title>Join {space_name} on daccord</title>
    <meta property="og:title" content="Join {space_name}">
    <meta property="og:description" content="{description}">
    <meta property="og:type" content="website">
    <meta property="og:url" content="{http_url}">
    <meta property="og:site_name" content="daccord">
{icon_meta}
    <meta name="twitter:card" content="summary">
    <meta name="twitter:title" content="Join {space_name}">
    <meta name="twitter:description" content="{description}">
    <style>
      * {{ margin: 0; padding: 0; box-sizing: border-box; }}
      body {{
        font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
        background: #1a1a2e; color: #e0e0e0;
        display: flex; align-items: center; justify-content: center;
        min-height: 100vh; padding: 20px;
      }}
      .card {{
        background: #25253e; border-radius: 12px; padding: 40px;
        max-width: 440px; width: 100%; text-align: center;
        box-shadow: 0 8px 32px rgba(0,0,0,0.3);
      }}
      h1 {{ font-size: 1.5rem; margin-bottom: 8px; color: #fff; }}
      .desc {{ color: #a0a0b8; margin-bottom: 24px; line-height: 1.5; }}
      .invite-code {{
        font-family: monospace; font-size: 1.1rem;
        background: #1a1a2e; padding: 8px 16px; border-radius: 6px;
        display: inline-block; margin-bottom: 24px; color: #7c7cf0;
        user-select: all;
      }}
      .btn {{
        display: inline-block; padding: 12px 32px; border-radius: 8px;
        font-size: 1rem; font-weight: 600; text-decoration: none;
        transition: opacity 0.2s;
      }}
      .btn:hover {{ opacity: 0.85; }}
      .btn-primary {{ background: #5b5bf0; color: #fff; }}
      .btn-secondary {{
        background: transparent; color: #7c7cf0;
        border: 1px solid #7c7cf0; margin-top: 12px;
      }}
      .btn-tertiary {{
        background: transparent; color: #a0a0b8;
        margin-top: 8px; font-size: 0.9rem;
      }}
      .actions {{ display: flex; flex-direction: column; align-items: center; gap: 4px; }}
      .status {{ font-size: 0.85rem; color: #a0a0b8; margin-top: 16px; }}
      .status a {{ color: #7c7cf0; }}
    </style>
  </head>
  <body>
    <div class="card">
      <h1>Join {space_name}</h1>
      <p class="desc">{description}</p>
      <div class="invite-code">{code_escaped}</div>
      <div class="actions">
        <a id="open-btn" class="btn btn-primary" href="{daccord_uri}">Open in daccord</a>
        <a id="open-web-btn" class="btn btn-secondary" href="{web_url}">Open in web</a>
        <a class="btn btn-tertiary" href="https://www.daccord.gg">Get daccord</a>
      </div>
      <p id="status" class="status"></p>
    </div>
    <script nonce="{nonce}">
      // Attempt protocol handler redirect
      var uri = document.getElementById("open-btn").getAttribute("href");
      var opened = false;
      window.addEventListener("blur", function() {{ opened = true; }});
      setTimeout(function() {{
        window.location.href = uri;
      }}, 100);
      setTimeout(function() {{
        if (!opened) {{
          var status = document.getElementById("status");
          status.textContent = "daccord not detected. ";
          var webLink = document.createElement("a");
          webLink.href = document.getElementById("open-web-btn").getAttribute("href");
          webLink.textContent = "Open in web";
          status.appendChild(webLink);
          status.appendChild(document.createTextNode(", "));
          var downloadLink = document.createElement("a");
          downloadLink.href = "https://www.daccord.gg";
          downloadLink.textContent = "download it";
          status.appendChild(downloadLink);
          status.appendChild(document.createTextNode(", or copy the invite code above."));
        }}
      }}, 2000);
    </script>
  </body>
</html>"#,
        space_name = space_name,
        description = description,
        http_url = http_url,
        icon_meta = icon_meta,
        daccord_uri = daccord_uri,
        web_url = web_url,
        code_escaped = escape_html(&code),
    );

    Ok(secure_html(html, &nonce))
}

fn secure_html(html: String, nonce: &str) -> Response {
    let mut response = Html(html).into_response();
    response.headers_mut().insert("Content-Security-Policy", format!("default-src 'none'; script-src 'nonce-{nonce}'; style-src 'unsafe-inline'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'").parse().unwrap());
    response
        .headers_mut()
        .insert("X-Content-Type-Options", "nosniff".parse().unwrap());
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_client_url_targets_host_space_slug_and_invite() {
        assert_eq!(
            build_web_client_url("chat.daccord.gg", "my-space", "42", "XX756g4H", None),
            "https://daccord.gg/chat/?connect=chat.daccord.gg/my-space&invite=XX756g4H"
        );
    }

    #[test]
    fn web_client_url_preserves_port_and_encodes_channel_name() {
        assert_eq!(
            build_web_client_url(
                "chat.example.com:8443",
                "my-space",
                "42",
                "abc123",
                Some("release notes"),
            ),
            "https://daccord.gg/chat/?connect=chat.example.com:8443/my-space&invite=abc123&channel=release%20notes"
        );
    }

    #[test]
    fn web_client_url_falls_back_to_space_id_when_slug_empty() {
        assert_eq!(
            build_web_client_url("chat.daccord.gg", "", "12345", "XX756g4H", None),
            "https://daccord.gg/chat/?connect=chat.daccord.gg/12345&invite=XX756g4H"
        );
    }

    #[test]
    fn web_client_url_ignores_blank_channel_name() {
        assert_eq!(
            build_web_client_url("chat.daccord.gg", "my-space", "42", "abc123", Some("   ")),
            "https://daccord.gg/chat/?connect=chat.daccord.gg/my-space&invite=abc123"
        );
    }

    #[test]
    fn web_client_url_encodes_hostile_host_characters() {
        let url = build_web_client_url(
            "evil.example/x&embed=1\"onclick=1",
            "my-space",
            "42",
            "abc123",
            None,
        );
        assert_eq!(
            url,
            "https://daccord.gg/chat/?connect=evil.example%2Fx%26embed%3D1%22onclick%3D1/my-space&invite=abc123"
        );
    }
}
