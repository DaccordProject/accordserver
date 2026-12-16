use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::AppError;
use crate::state::AppState;

pub const MAX_EMOJI_SIZE: usize = 256 * 1024; // 256 KB
pub const MAX_AVATAR_SIZE: usize = 2 * 1024 * 1024; // 2 MB
pub const MAX_SOUND_SIZE: usize = 2 * 1024 * 1024; // 2 MB
pub const MAX_ATTACHMENT_SIZE: usize = 25 * 1024 * 1024; // 25 MB

pub const ALLOWED_IMAGE_TYPES: &[&str] = &["image/png", "image/gif", "image/webp"];
pub const ALLOWED_AUDIO_TYPES: &[&str] = &["audio/ogg", "audio/mpeg", "audio/wav"];

/// Canonical lowercase SHA-256 hex digest used for every stored file. Hash
/// denylist entries, `attachments.content_hash` and automod uploads must all
/// agree on this format, so it lives in one place.
pub fn content_hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Parse a `data:<mime>;base64,<data>` URI for images with a custom size limit.
/// Returns `(decoded_bytes, content_type, is_animated)`.
pub fn validate_image_data_uri_with_limit(
    data: &str,
    max_size: usize,
) -> Result<(Vec<u8>, String, bool), AppError> {
    let rest = data
        .strip_prefix("data:")
        .ok_or_else(|| AppError::BadRequest("image must be a data URI".to_string()))?;
    let (mime, b64) = rest
        .split_once(";base64,")
        .ok_or_else(|| AppError::BadRequest("image must be a base64 data URI".to_string()))?;

    if !ALLOWED_IMAGE_TYPES.contains(&mime) {
        return Err(AppError::BadRequest(format!(
            "unsupported image type: {mime}. allowed: png, gif, webp"
        )));
    }

    let bytes = base64_decode(b64)?;
    if bytes.len() > max_size {
        if max_size >= 1024 * 1024 {
            return Err(AppError::PayloadTooLarge(format!(
                "image exceeds maximum size of {} MB",
                max_size / (1024 * 1024)
            )));
        }
        return Err(AppError::PayloadTooLarge(format!(
            "image exceeds maximum size of {} KB",
            max_size / 1024
        )));
    }

    let is_animated = mime == "image/gif";
    Ok((bytes, mime.to_string(), is_animated))
}

/// Parse a `data:<mime>;base64,<data>` URI for images.
/// Returns `(decoded_bytes, content_type, is_animated)`.
pub fn validate_image_data_uri(data: &str) -> Result<(Vec<u8>, String, bool), AppError> {
    validate_image_data_uri_with_limit(data, MAX_EMOJI_SIZE)
}

/// Parse a `data:<mime>;base64,<data>` URI for audio.
/// Returns `(decoded_bytes, content_type)`.
pub fn validate_audio_data_uri(data: &str, max_size: usize) -> Result<(Vec<u8>, String), AppError> {
    let rest = data
        .strip_prefix("data:")
        .ok_or_else(|| AppError::BadRequest("audio must be a data URI".to_string()))?;
    let (mime, b64) = rest
        .split_once(";base64,")
        .ok_or_else(|| AppError::BadRequest("audio must be a base64 data URI".to_string()))?;

    if !ALLOWED_AUDIO_TYPES.contains(&mime) {
        return Err(AppError::BadRequest(format!(
            "unsupported audio type: {mime}. allowed: ogg, mpeg, wav"
        )));
    }

    let bytes = base64_decode(b64)?;
    if bytes.len() > max_size {
        return Err(AppError::PayloadTooLarge(format!(
            "audio exceeds maximum size of {} MB",
            max_size / (1024 * 1024)
        )));
    }

    Ok((bytes, mime.to_string()))
}

/// Save a base64-encoded image to disk.
///
/// Every direct upload is admitted through [`crate::automod::admit_direct_upload`]
/// so the per-user upload budget and the hash denylist apply here exactly as
/// they do to message attachments. Returns `(relative_url, content_type, file_size, is_animated)`.
pub async fn save_base64_image(
    state: &AppState,
    uploader: &str,
    space_id: &str,
    file_id: &str,
    data: &str,
    max_size: usize,
) -> Result<(String, String, usize, bool), AppError> {
    let (bytes, content_type, is_animated) = validate_image_data_uri_with_limit(data, max_size)?;
    crate::automod::admit_direct_upload(state, uploader, Some(space_id), &bytes).await?;
    let ext = mime_to_ext(&content_type);
    let size = bytes.len();

    let dir = state.storage_path.join("emojis").join(space_id);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| AppError::Internal(format!("failed to create emoji directory: {e}")))?;

    let filename = format!("{file_id}.{ext}");
    let file_path = dir.join(&filename);
    tokio::fs::write(&file_path, &bytes)
        .await
        .map_err(|e| AppError::Internal(format!("failed to write emoji file: {e}")))?;

    let relative_url = format!("/cdn/emojis/{space_id}/{filename}");
    Ok((relative_url, content_type, size, is_animated))
}

fn is_safe_path_segment(segment: &str) -> bool {
    !segment.is_empty()
        && !segment.contains('/')
        && !segment.contains('\\')
        && !segment.contains('\0')
        && segment != "."
        && segment != ".."
        && Path::new(segment)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

fn payload_too_large_image(max_size: usize) -> AppError {
    if max_size >= 1024 * 1024 {
        AppError::PayloadTooLarge(format!(
            "image exceeds maximum size of {} MB",
            max_size / (1024 * 1024)
        ))
    } else if max_size >= 1024 {
        AppError::PayloadTooLarge(format!(
            "image exceeds maximum size of {} KB",
            max_size / 1024
        ))
    } else {
        AppError::PayloadTooLarge(format!("image exceeds maximum size of {max_size} bytes"))
    }
}

/// Sniff image format from raw magic bytes (PNG, GIF, WebP only).
/// Never trusts a client-supplied Content-Type or data-URI MIME prefix.
/// Returns `(canonical_mime, format_extension)`.
pub fn sniff_sticker_image(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    // PNG: 8-byte signature followed by IHDR chunk (length + "IHDR" at offset 12..16)
    if bytes.len() >= 24
        && bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A])
        && &bytes[12..16] == b"IHDR"
    {
        return Some(("image/png", "png"));
    }
    // GIF: GIF87a or GIF89a header + 7-byte logical screen descriptor
    if bytes.len() >= 13 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Some(("image/gif", "gif"));
    }
    // WebP: RIFF container ("RIFF" + 4-byte size + "WEBP" + VP8/VP8L/VP8X chunk)
    if bytes.len() >= 16
        && &bytes[0..4] == b"RIFF"
        && &bytes[8..12] == b"WEBP"
        && matches!(&bytes[12..16], b"VP8 " | b"VP8L" | b"VP8X")
    {
        return Some(("image/webp", "webp"));
    }
    None
}

/// Parse and strictly validate a sticker `data:<mime>;base64,<data>` URI:
/// checks declared MIME allowlist, size limit, non-empty payload, and magic-byte
/// signature matching the declared MIME type.
/// Returns `(decoded_bytes, canonical_mime, format_extension)`.
pub fn validate_sticker_image_data_uri(
    data: &str,
    max_size: usize,
) -> Result<(Vec<u8>, &'static str, &'static str), AppError> {
    let rest = data
        .strip_prefix("data:")
        .ok_or_else(|| AppError::BadRequest("image must be a data URI".to_string()))?;
    let (declared_mime, b64) = rest
        .split_once(";base64,")
        .ok_or_else(|| AppError::BadRequest("image must be a base64 data URI".to_string()))?;

    if !ALLOWED_IMAGE_TYPES.contains(&declared_mime) {
        return Err(AppError::BadRequest(format!(
            "unsupported image type: {declared_mime}. allowed: png, gif, webp"
        )));
    }

    let encoded_len = b64
        .bytes()
        .filter(|&b| b != b'=' && b != b'\n' && b != b'\r' && b != b' ')
        .count();
    if (encoded_len / 4).saturating_mul(3) > max_size {
        return Err(payload_too_large_image(max_size));
    }

    let bytes = base64_decode(b64)?;
    if bytes.is_empty() {
        return Err(AppError::BadRequest(
            "sticker image must not be empty".to_string(),
        ));
    }
    if bytes.len() > max_size {
        return Err(payload_too_large_image(max_size));
    }

    let Some((detected_mime, format)) = sniff_sticker_image(&bytes) else {
        return Err(AppError::BadRequest(
            "invalid sticker image: content must be a valid PNG, GIF, or WebP".to_string(),
        ));
    };
    if declared_mime != detected_mime {
        return Err(AppError::BadRequest(format!(
            "sticker image content ({detected_mime}) does not match declared type ({declared_mime})"
        )));
    }

    Ok((bytes, detected_mime, format))
}

/// Save a base64-encoded sticker image to disk after magic-byte validation and
/// automod/upload-budget admission.
/// Returns `(relative_url, format, file_size)`.
pub async fn save_base64_sticker(
    state: &AppState,
    uploader: &str,
    space_id: &str,
    sticker_id: &str,
    data: &str,
    max_size: usize,
) -> Result<(String, &'static str, usize), AppError> {
    if !is_safe_path_segment(space_id) || !is_safe_path_segment(sticker_id) {
        return Err(AppError::BadRequest("invalid storage identifier".into()));
    }
    let (bytes, _content_type, format) = validate_sticker_image_data_uri(data, max_size)?;
    crate::automod::admit_direct_upload(state, uploader, Some(space_id), &bytes).await?;
    let size = bytes.len();

    let dir = state.storage_path.join("emojis").join(space_id);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| AppError::Internal(format!("failed to create sticker directory: {e}")))?;

    let filename = format!("sticker-{sticker_id}.{format}");
    let file_path = dir.join(&filename);
    tokio::fs::write(&file_path, &bytes)
        .await
        .map_err(|e| AppError::Internal(format!("failed to write sticker file: {e}")))?;

    let relative_url = format!("/cdn/emojis/{space_id}/{filename}");
    Ok((relative_url, format, size))
}

/// Delete a sticker image file scoped strictly to `/cdn/emojis/{space_id}/`.
/// Rejects path traversal, symlinks, remote URLs, and paths outside the space's
/// emoji/sticker directory.
pub async fn delete_space_sticker_file(
    storage_path: &Path,
    space_id: &str,
    relative_path: &str,
) -> Result<(), AppError> {
    if !is_safe_path_segment(space_id) {
        return Err(AppError::BadRequest("invalid space identifier".into()));
    }
    let expected_prefix = format!("/cdn/emojis/{space_id}/");
    let Some(filename) = relative_path.strip_prefix(&expected_prefix) else {
        return Err(AppError::BadRequest("invalid sticker file path".into()));
    };
    if !is_safe_path_segment(filename) || !filename.starts_with("sticker-") {
        return Err(AppError::BadRequest("invalid sticker file path".into()));
    }

    let space_dir = storage_path.join("emojis").join(space_id);
    let file_path = space_dir.join(filename);

    let meta = match tokio::fs::symlink_metadata(&file_path).await {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(AppError::Internal(format!(
                "failed to inspect sticker file for deletion: {err}"
            )))
        }
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(AppError::BadRequest("invalid sticker file path".into()));
    }

    let canonical_storage = tokio::fs::canonicalize(storage_path)
        .await
        .map_err(|err| AppError::Internal(format!("failed to inspect storage: {err}")))?;
    let canonical_dir = match tokio::fs::canonicalize(&space_dir).await {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(AppError::Internal(format!(
                "failed to inspect sticker directory: {err}"
            )))
        }
    };
    let canonical_file = match tokio::fs::canonicalize(&file_path).await {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(AppError::Internal(format!(
                "failed to inspect sticker file for deletion: {err}"
            )))
        }
    };
    if !canonical_dir.starts_with(&canonical_storage) || !canonical_file.starts_with(&canonical_dir)
    {
        return Err(AppError::BadRequest("invalid sticker file path".into()));
    }
    match tokio::fs::remove_file(canonical_file).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(AppError::Internal(format!(
            "failed to delete sticker file: {err}"
        ))),
    }
}

/// Save a base64-encoded audio file to disk. See [`save_base64_image`] for
/// the admission rules. Returns `(relative_url, content_type, file_size)`.
pub async fn save_base64_audio(
    state: &AppState,
    uploader: &str,
    space_id: &str,
    file_id: &str,
    data: &str,
    max_size: usize,
) -> Result<(String, String, usize), AppError> {
    let (bytes, content_type) = validate_audio_data_uri(data, max_size)?;
    crate::automod::admit_direct_upload(state, uploader, Some(space_id), &bytes).await?;
    let ext = mime_to_ext(&content_type);
    let size = bytes.len();

    let dir = state.storage_path.join("sounds").join(space_id);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| AppError::Internal(format!("failed to create sounds directory: {e}")))?;

    let filename = format!("{file_id}.{ext}");
    let file_path = dir.join(&filename);
    tokio::fs::write(&file_path, &bytes)
        .await
        .map_err(|e| AppError::Internal(format!("failed to write sound file: {e}")))?;

    let relative_url = format!("/cdn/sounds/{space_id}/{filename}");
    Ok((relative_url, content_type, size))
}

/// Save a base64-encoded avatar/icon/banner image to disk.
/// `category` should be `"avatars"`, `"icons"`, or `"banners"`. `space_id` is
/// the space whose hash denylist applies (`None` for account-level images,
/// which are still checked against instance-wide blocks). See
/// [`save_base64_image`] for the admission rules.
/// Returns `(relative_url, content_type, file_size, is_animated)`.
#[allow(clippy::too_many_arguments)]
pub async fn save_avatar_image(
    state: &AppState,
    uploader: &str,
    space_id: Option<&str>,
    category: &str,
    entity_id: &str,
    data: &str,
    max_size: usize,
) -> Result<(String, String, usize, bool), AppError> {
    let (bytes, content_type, is_animated) = validate_image_data_uri_with_limit(data, max_size)?;
    crate::automod::admit_direct_upload(state, uploader, space_id, &bytes).await?;
    let ext = mime_to_ext(&content_type);
    let size = bytes.len();
    let storage_path = state.storage_path.as_path();

    let dir = storage_path.join(category);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| AppError::Internal(format!("failed to create {category} directory: {e}")))?;

    // Delete any existing files for this entity (handles extension changes on re-upload)
    delete_avatar(storage_path, category, entity_id).await?;

    let filename = format!("{entity_id}.{ext}");
    let file_path = dir.join(&filename);
    tokio::fs::write(&file_path, &bytes)
        .await
        .map_err(|e| AppError::Internal(format!("failed to write {category} file: {e}")))?;

    let relative_url = format!("/cdn/{category}/{filename}");
    Ok((relative_url, content_type, size, is_animated))
}

/// Delete all files matching `entity_id.*` in the category directory.
/// Handles extension changes on re-upload.
pub async fn delete_avatar(
    storage_path: &Path,
    category: &str,
    entity_id: &str,
) -> Result<(), AppError> {
    let dir = storage_path.join(category);
    if !dir.exists() {
        return Ok(());
    }
    let mut entries = tokio::fs::read_dir(&dir)
        .await
        .map_err(|e| AppError::Internal(format!("failed to read {category} directory: {e}")))?;
    let prefix = format!("{entity_id}.");
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|e| AppError::Internal(format!("failed to read directory entry: {e}")))?
    {
        if let Some(name) = entry.file_name().to_str() {
            if name.starts_with(&prefix) {
                let _ = tokio::fs::remove_file(entry.path()).await;
            }
        }
    }
    Ok(())
}

/// Save an uploaded attachment file to disk.
///
/// Files are organized by `attachment_id` (a stable, unique ID generated for
/// each upload) rather than `message_id`, so the on-disk location does not
/// depend on the message ID the client thinks the attachment belongs to.
/// This makes the URL the single source of truth and avoids 404s if a client
/// reconstructs URLs from a stale or mismatched message ID.
///
/// Returns `(relative_url, file_size)`. Callers already hold the content
/// digest (it is computed while the upload is read), so it is not recomputed here.
pub async fn save_attachment(
    storage_path: &Path,
    channel_id: &str,
    attachment_id: &str,
    filename: &str,
    bytes: &[u8],
    max_size: usize,
) -> Result<(String, usize), AppError> {
    if bytes.len() > max_size {
        return Err(AppError::PayloadTooLarge(format!(
            "attachment exceeds maximum size of {} MB",
            max_size / (1024 * 1024)
        )));
    }

    let dir = storage_path
        .join("attachments")
        .join(channel_id)
        .join(attachment_id);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| AppError::Internal(format!("failed to create attachment directory: {e}")))?;

    let safe_filename = sanitize_filename(filename);
    let file_path = dir.join(&safe_filename);
    let size = bytes.len();
    tokio::fs::write(&file_path, bytes)
        .await
        .map_err(|e| AppError::Internal(format!("failed to write attachment file: {e}")))?;

    let relative_url = format!("/cdn/attachments/{channel_id}/{attachment_id}/{safe_filename}");
    Ok((relative_url, size))
}

/// Sanitize a filename to prevent directory traversal and other issues.
/// Only allows alphanumeric characters, hyphens, underscores, and a single dot for extension.
fn sanitize_filename(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    // Remove leading dots (hidden files / path traversal)
    let name = name.trim_start_matches('.');
    // Collapse consecutive dots to prevent path tricks
    let mut result = String::new();
    let mut last_was_dot = false;
    for c in name.chars() {
        if c == '.' {
            if !last_was_dot {
                result.push(c);
            }
            last_was_dot = true;
        } else {
            last_was_dot = false;
            result.push(c);
        }
    }
    if result.is_empty() {
        "attachment".to_string()
    } else {
        result
    }
}

/// Delete a file given its relative path (e.g. `/cdn/emojis/123/456.png`).
pub async fn delete_file(storage_path: &Path, relative_path: &str) -> Result<(), AppError> {
    // Strip the leading `/cdn/` to get the path relative to storage_path
    let rel = relative_path.strip_prefix("/cdn/").unwrap_or(relative_path);
    let file_path = storage_path.join(rel);

    // Canonicalize both paths to prevent directory traversal. Only absence is success.
    let canonical_file = match tokio::fs::canonicalize(&file_path).await {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(AppError::Internal(format!(
                "failed to inspect file for deletion: {err}"
            )))
        }
    };
    let canonical_storage = tokio::fs::canonicalize(storage_path)
        .await
        .map_err(|err| AppError::Internal(format!("failed to inspect storage: {err}")))?;
    if !canonical_file.starts_with(&canonical_storage) {
        return Err(AppError::BadRequest("invalid file path".into()));
    }
    match tokio::fs::remove_file(canonical_file).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(AppError::Internal(format!("failed to delete file: {err}"))),
    }
}

fn mime_to_ext(content_type: &str) -> &'static str {
    match content_type {
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/jpeg" => "jpg",
        "audio/ogg" => "ogg",
        "audio/mpeg" => "mp3",
        "audio/wav" => "wav",
        _ => "bin",
    }
}

fn base64_decode(input: &str) -> Result<Vec<u8>, AppError> {
    // Simple base64 decoder using a lookup table
    const DECODE_TABLE: [u8; 256] = {
        let mut table = [255u8; 256];
        let mut i = 0u8;
        // A-Z
        while i < 26 {
            table[(b'A' + i) as usize] = i;
            i += 1;
        }
        // a-z
        i = 0;
        while i < 26 {
            table[(b'a' + i) as usize] = 26 + i;
            i += 1;
        }
        // 0-9
        i = 0;
        while i < 10 {
            table[(b'0' + i) as usize] = 52 + i;
            i += 1;
        }
        table[b'+' as usize] = 62;
        table[b'/' as usize] = 63;
        table
    };

    // Filter out whitespace and padding
    let clean: Vec<u8> = input
        .bytes()
        .filter(|&b| b != b'=' && b != b'\n' && b != b'\r' && b != b' ')
        .collect();

    let mut output = Vec::with_capacity(clean.len() * 3 / 4);
    let chunks = clean.chunks(4);

    for chunk in chunks {
        let mut buf = [0u8; 4];
        for (i, &b) in chunk.iter().enumerate() {
            let val = DECODE_TABLE[b as usize];
            if val == 255 {
                return Err(AppError::BadRequest("invalid base64 data".to_string()));
            }
            buf[i] = val;
        }

        match chunk.len() {
            4 => {
                output.push((buf[0] << 2) | (buf[1] >> 4));
                output.push((buf[1] << 4) | (buf[2] >> 2));
                output.push((buf[2] << 6) | buf[3]);
            }
            3 => {
                output.push((buf[0] << 2) | (buf[1] >> 4));
                output.push((buf[1] << 4) | (buf[2] >> 2));
            }
            2 => {
                output.push((buf[0] << 2) | (buf[1] >> 4));
            }
            _ => {
                return Err(AppError::BadRequest("invalid base64 data".to_string()));
            }
        }
    }

    Ok(output)
}

/// Resolve a storage path to a canonical PathBuf for tests.
///
/// Mirrors the production layout (`data/cdn`) by placing the storage root under
/// a unique per-call parent directory. This keeps sibling state derived from
/// `storage_path.parent()` — notably `federation_key` — isolated per test
/// instead of colliding on a single shared `<tmp>/federation_key`.
pub fn temp_storage_path() -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!("accord-test-{}", uuid::Uuid::new_v4()));
    path.push("cdn");
    path
}

/// Retry durable deletions; a failed unlink stays queued across restarts.
pub async fn drain_attachment_deletions(state: &AppState) -> Result<(), AppError> {
    // The mutation middleware calls this after every write. Do not touch the
    // publication lock unless there is actually something queued.
    let (queued,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM attachment_deletions")
        .fetch_one(&state.db)
        .await?;
    if queued == 0 {
        return Ok(());
    }
    // Release may reuse an attachment ID after a moderator withdraws it. Do
    // not unlink a newly released copy using a stale deletion queue entry.
    let _automod_guard = state.automod.publication.lock().await;
    let rows: Vec<(String,)> = sqlx::query_as("SELECT url FROM attachment_deletions LIMIT 100")
        .fetch_all(&state.db)
        .await?;
    if rows.is_empty() {
        return Ok(());
    }
    // Federation can attach remote URLs; these have no local file to unlink.
    let local: Vec<&str> = rows
        .iter()
        .map(|(url,)| url.as_str())
        .filter(|url| url.starts_with("/cdn/attachments/"))
        .collect();
    let mut live = std::collections::HashSet::new();
    if !local.is_empty() {
        let placeholders = vec!["?"; local.len()].join(",");
        let sql = crate::db::q(&format!(
            "SELECT url FROM attachments WHERE url IN ({placeholders})"
        ));
        let mut query = sqlx::query_as::<_, (String,)>(&sql);
        for url in &local {
            query = query.bind(*url);
        }
        live.extend(query.fetch_all(&state.db).await?.into_iter().map(|r| r.0));
    }
    for (url,) in &rows {
        if url.starts_with("/cdn/attachments/") && !live.contains(url) {
            delete_file(&state.storage_path, url).await?;
        }
        sqlx::query(&crate::db::q(
            "DELETE FROM attachment_deletions WHERE url = ?",
        ))
        .bind(url)
        .execute(&state.db)
        .await?;
    }
    Ok(())
}

/// Gate downloads against live metadata even when filesystem cleanup is delayed.
pub async fn serve_attachment(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::extract::Path(path): axum::extract::Path<String>,
    req: axum::extract::Request,
) -> Result<axum::response::Response, AppError> {
    use tower::ServiceExt;
    if Path::new(&path)
        .components()
        .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(AppError::NotFound("attachment not found".into()));
    }
    let url = format!("/cdn/attachments/{path}");
    let exists: (i64,) = sqlx::query_as(&crate::db::q(
        "SELECT COUNT(*) FROM attachments a WHERE url = ? AND NOT EXISTS (SELECT 1 FROM automod_uploads u WHERE u.id=a.id AND u.status <> 'published')",
    ))
    .bind(&url)
    .fetch_one(&state.db)
    .await?;
    if exists.0 == 0 {
        return Err(AppError::NotFound("attachment not found".into()));
    }
    let root = tokio::fs::canonicalize(state.storage_path.join("attachments"))
        .await
        .map_err(|_| AppError::NotFound("attachment not found".into()))?;
    let file_path = tokio::fs::canonicalize(root.join(&path))
        .await
        .map_err(|_| AppError::NotFound("attachment not found".into()))?;
    if !file_path.starts_with(&root) {
        return Err(AppError::NotFound("attachment not found".into()));
    }
    // Serve through ServeFile for the content type, range support and revalidation
    // headers a hand-rolled stream cannot provide. Active content stays inert: the
    // /cdn/ layer still applies nosniff, a sandbox CSP and Content-Disposition.
    let mut response = tower_http::services::ServeFile::new(&file_path)
        .oneshot(req)
        .await
        .map_err(|err| AppError::Internal(format!("attachment read failed: {err}")))?
        .map(axum::body::Body::new);
    // Moderation can withdraw an attachment after publication. Require a fresh
    // server check on every download, including Range/conditional requests.
    response
        .headers_mut()
        .insert("Cache-Control", "private, no-cache".parse().unwrap());
    Ok(response)
}

/// Remove pre-upgrade orphans. The grace period protects uploads before their DB commit.
pub async fn reconcile_attachment_orphans(state: &AppState) -> Result<(), AppError> {
    let root = state.storage_path.join("attachments");
    let mut pending = vec![root.clone()];
    while let Some(dir) = pending.pop() {
        let mut entries = match tokio::fs::read_dir(&dir).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(AppError::Internal(format!("orphan scan failed: {err}"))),
        };
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|err| AppError::Internal(err.to_string()))?
        {
            let kind = entry
                .file_type()
                .await
                .map_err(|err| AppError::Internal(err.to_string()))?;
            if kind.is_dir() {
                pending.push(entry.path());
                continue;
            }
            if !kind.is_file() {
                continue;
            } // Never follow symlinks.
            let metadata = entry
                .metadata()
                .await
                .map_err(|err| AppError::Internal(err.to_string()))?;
            if !metadata
                .modified()
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age.as_secs() >= 3600)
            {
                continue;
            }
            let path = entry.path();
            let relative = path
                .strip_prefix(&state.storage_path)
                .map_err(|_| AppError::Internal("invalid orphan path".into()))?;
            let url = format!("/cdn/{}", relative.to_string_lossy());
            let exists: (i64,) = sqlx::query_as(&crate::db::q(
                "SELECT COUNT(*) FROM attachments WHERE url = ?",
            ))
            .bind(&url)
            .fetch_one(&state.db)
            .await?;
            if exists.0 == 0 {
                delete_file(&state.storage_path, &url).await?;
            }
        }
    }
    Ok(())
}

/// Stream a legacy local attachment's digest; never fetch a remote URL.
pub async fn hash_local_attachment(storage_path: &Path, url: &str) -> Result<String, AppError> {
    use tokio::io::AsyncReadExt;
    let relative = url
        .strip_prefix("/cdn/attachments/")
        .ok_or_else(|| AppError::BadRequest("only local attachments can be hashed".into()))?;
    let root = tokio::fs::canonicalize(storage_path.join("attachments"))
        .await
        .map_err(|_| AppError::NotFound("attachment file missing".into()))?;
    let path = tokio::fs::canonicalize(root.join(relative))
        .await
        .map_err(|_| AppError::NotFound("attachment file missing".into()))?;
    if !path.starts_with(&root) {
        return Err(AppError::BadRequest("invalid attachment path".into()));
    }
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| AppError::Internal(format!("cannot hash attachment: {e}")))?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|e| AppError::Internal(format!("cannot hash attachment: {e}")))?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    fn sample_png() -> Vec<u8> {
        vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00,
            0x00, 0x90, 0x77, 0x53, 0xDE,
        ]
    }

    fn sample_gif() -> Vec<u8> {
        let mut b = b"GIF89a".to_vec();
        b.extend_from_slice(&[0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x3B]);
        b
    }

    fn sample_webp() -> Vec<u8> {
        let mut b = b"RIFF".to_vec();
        b.extend_from_slice(&[0x12, 0x00, 0x00, 0x00]);
        b.extend_from_slice(b"WEBP");
        b.extend_from_slice(b"VP8L");
        b.extend_from_slice(&[0x06, 0x00, 0x00, 0x00, 0x2F, 0x00, 0x00, 0x00, 0x00, 0x00]);
        b
    }

    #[test]
    fn sniffs_only_valid_sticker_magic_bytes() {
        assert_eq!(
            sniff_sticker_image(&sample_png()),
            Some(("image/png", "png"))
        );
        assert_eq!(
            sniff_sticker_image(&sample_gif()),
            Some(("image/gif", "gif"))
        );
        assert_eq!(
            sniff_sticker_image(&sample_webp()),
            Some(("image/webp", "webp"))
        );
        assert_eq!(sniff_sticker_image(b"<svg></svg>"), None);
        assert_eq!(
            sniff_sticker_image(b"<html><script>alert(1)</script></html>"),
            None
        );
        assert_eq!(
            sniff_sticker_image(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]),
            None
        );
        assert_eq!(sniff_sticker_image(&[]), None);
    }

    #[test]
    fn validates_sticker_data_uri_and_rejects_spoofed_mime() {
        let encode = |mime: &str, bytes: &[u8]| {
            format!(
                "data:{mime};base64,{}",
                base64::engine::general_purpose::STANDARD.encode(bytes)
            )
        };
        let png = encode("image/png", &sample_png());
        let gif = encode("image/gif", &sample_gif());
        let webp = encode("image/webp", &sample_webp());
        let html_as_png = encode("image/png", b"<html><script>alert(1)</script></html>");
        let gif_as_png = encode("image/png", &sample_gif());

        assert!(validate_sticker_image_data_uri(&png, 1024).is_ok());
        assert!(validate_sticker_image_data_uri(&gif, 1024).is_ok());
        assert!(validate_sticker_image_data_uri(&webp, 1024).is_ok());
        // Spoofed MIME: HTML pretending to be PNG
        assert!(validate_sticker_image_data_uri(&html_as_png, 1024).is_err());
        // Mismatched MIME: GIF bytes declared as PNG
        assert!(validate_sticker_image_data_uri(&gif_as_png, 1024).is_err());
        // Oversized payload
        assert!(matches!(
            validate_sticker_image_data_uri(&png, 16),
            Err(AppError::PayloadTooLarge(_))
        ));
    }

    #[tokio::test]
    async fn delete_space_sticker_file_blocks_traversal_and_foreign_paths() {
        let root = temp_storage_path();
        let space_dir = root.join("emojis").join("space1");
        let other_dir = root.join("emojis").join("space2");
        tokio::fs::create_dir_all(&space_dir).await.unwrap();
        tokio::fs::create_dir_all(&other_dir).await.unwrap();
        let own_sticker = space_dir.join("sticker-123.png");
        let other_sticker = other_dir.join("sticker-456.png");
        let outside = root.parent().unwrap().join("outside.txt");
        tokio::fs::write(&own_sticker, b"own").await.unwrap();
        tokio::fs::write(&other_sticker, b"other").await.unwrap();
        tokio::fs::write(&outside, b"secret").await.unwrap();

        // Reject traversal, foreign space, non-sticker file, and remote URL
        assert!(delete_space_sticker_file(
            &root,
            "space1",
            "/cdn/emojis/space1/../../../outside.txt"
        )
        .await
        .is_err());
        assert!(
            delete_space_sticker_file(&root, "space1", "/cdn/emojis/space2/sticker-456.png")
                .await
                .is_err()
        );
        assert!(
            delete_space_sticker_file(&root, "space1", "/cdn/emojis/space1/emoji-123.png")
                .await
                .is_err()
        );
        assert!(
            delete_space_sticker_file(&root, "space1", "https://example.com/sticker-123.png")
                .await
                .is_err()
        );
        assert!(outside.exists());
        assert!(other_sticker.exists());

        // Valid deletion removes only the target sticker
        delete_space_sticker_file(&root, "space1", "/cdn/emojis/space1/sticker-123.png")
            .await
            .unwrap();
        assert!(!own_sticker.exists());
        assert!(other_sticker.exists());

        let _ = tokio::fs::remove_dir_all(root.parent().unwrap()).await;
    }
}
