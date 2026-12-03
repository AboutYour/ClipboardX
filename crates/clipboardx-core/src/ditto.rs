use std::collections::HashMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use clipboardx_model::{ClipKind, ClipboardPayload, ClipboardXError, GroupId, SmartSubtype};
use clipboardx_storage::db::NewClipRecord;
use clipboardx_storage::{HistoryStore, read_ditto_database, sha256_hex};
use serde_json::json;

use crate::inspector::inspect_text;
use crate::pinyin_index::build_pinyin_index;
use crate::service::format_bytes;

const INLINE_TEXT_LIMIT_BYTES: usize = 64 * 1024;
const PREVIEW_TRUNCATE_CHARS: usize = 240;

/// Summary statistics returned after importing a Ditto SQLite database.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DittoImportStats {
    pub imported_items: usize,
    pub skipped_duplicates: usize,
    pub groups_created: usize,
    pub skipped_unsupported: usize,
}

/// Imports groups, history entries, images, favorites, and aliases from a `Ditto.db` file
/// into ClipboardX's encrypted `HistoryStore` idempotently by SHA-256 content hash.
pub fn import_ditto_database(
    history: &HistoryStore,
    ditto_db_path: &Path,
) -> Result<DittoImportStats, ClipboardXError> {
    let export = read_ditto_database(ditto_db_path)?;
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);

    // 1. Reconcile Ditto groups with existing ClipboardX groups by name.
    let existing_groups = history.list_groups()?;
    let mut name_to_group: HashMap<String, GroupId> = existing_groups
        .into_iter()
        .map(|g| (g.name.to_lowercase(), g.id))
        .collect();
    let mut ditto_group_map: HashMap<i64, GroupId> = HashMap::new();
    let mut groups_created = 0usize;

    for g in &export.groups {
        let key = g.name.to_lowercase();
        let gid = if let Some(&existing_id) = name_to_group.get(&key) {
            existing_id
        } else {
            let ts = if g.created_at_ms > 0 {
                g.created_at_ms
            } else {
                now_ms
            };
            let new_id = history.create_group(&g.name, ts)?;
            name_to_group.insert(key, new_id);
            groups_created += 1;
            new_id
        };
        ditto_group_map.insert(g.id, gid);
    }

    // 2. Import each clip idempotently with full subtype detection, pinyin index, and thumbnails.
    let mut imported_items = 0usize;
    let mut skipped_duplicates = 0usize;
    let mut skipped_unsupported = export.skipped_unsupported;

    for clip in export.clips {
        let updated_ms = if clip.updated_at_ms > 0 {
            clip.updated_at_ms
        } else {
            now_ms
        };
        let created_ms = if clip.created_at_ms > 0 {
            clip.created_at_ms
        } else {
            updated_ms
        };
        let mapped_group = clip
            .parent_group_id
            .and_then(|old_gid| ditto_group_map.get(&old_gid).copied());

        let Some(mut record) = build_ditto_clip_record(history, clip.payload, updated_ms)? else {
            skipped_unsupported += 1;
            continue;
        };
        record.preview_text = record.preview_text.replace(['\r', '\n'], " ");

        let inserted = history.import_item_idempotent(
            &record,
            clip.is_favorite,
            mapped_group,
            &clip.alias,
            "",
            created_ms,
        )?;
        if inserted {
            imported_items += 1;
        } else {
            skipped_duplicates += 1;
        }
    }

    Ok(DittoImportStats {
        imported_items,
        skipped_duplicates,
        groups_created,
        skipped_unsupported,
    })
}

fn build_ditto_clip_record(
    history: &HistoryStore,
    payload: ClipboardPayload,
    timestamp_ms: i64,
) -> Result<Option<NewClipRecord>, ClipboardXError> {
    let source_app_name = Some("Ditto".to_owned());

    match payload {
        ClipboardPayload::Text { plain } => {
            if plain.trim().is_empty() {
                return Ok(None);
            }
            let byte_size = plain.len() as u64;
            let hash = sha256_hex(plain.as_bytes());
            let inspected = inspect_text(&plain);
            let preview = truncate_preview(&plain);
            let pinyin_idx = build_pinyin_index(&plain);

            let (payload_inline, blob_ref) = if plain.len() <= INLINE_TEXT_LIMIT_BYTES {
                (Some(plain.clone()), None)
            } else {
                let href = history.blobs().put_bytes(plain.as_bytes())?;
                (None, Some(href))
            };

            let meta = json!({
                "chars": plain.chars().count(),
                "lines": plain.lines().count().max(1),
                "color_hex": inspected.color_hex,
            });

            Ok(Some(NewClipRecord {
                content_hash: hash,
                kind: ClipKind::Text,
                subtype: inspected.subtype,
                detected_lang: inspected.detected_lang,
                preview_text: preview,
                search_text: plain,
                pinyin_index: pinyin_idx,
                payload_inline,
                blob_ref,
                thumb_ref: None,
                meta_json: meta.to_string(),
                source_app_name,
                source_app_id: None,
                byte_size,
                timestamp_ms,
            }))
        }
        ClipboardPayload::RichText { plain, html, rtf } => {
            if plain.trim().is_empty() {
                return Ok(None);
            }
            let serialized = serde_json::to_string(&json!({
                "plain": plain,
                "html": html,
                "rtf": rtf,
            }))
            .map_err(|err| ClipboardXError::Validation(err.to_string()))?;

            let byte_size = serialized.len() as u64;
            let hash = sha256_hex(plain.as_bytes());
            let inspected = inspect_text(&plain);
            let preview = truncate_preview(&plain);
            let pinyin_idx = build_pinyin_index(&plain);

            let (payload_inline, blob_ref) = if serialized.len() <= INLINE_TEXT_LIMIT_BYTES {
                (Some(serialized), None)
            } else {
                let href = history.blobs().put_bytes(serialized.as_bytes())?;
                (None, Some(href))
            };

            let meta = json!({
                "chars": plain.chars().count(),
                "lines": plain.lines().count().max(1),
                "has_html": html.is_some(),
                "has_rtf": rtf.is_some(),
            });

            Ok(Some(NewClipRecord {
                content_hash: hash,
                kind: ClipKind::RichText,
                subtype: inspected.subtype,
                detected_lang: inspected.detected_lang,
                preview_text: preview,
                search_text: plain,
                pinyin_index: pinyin_idx,
                payload_inline,
                blob_ref,
                thumb_ref: None,
                meta_json: meta.to_string(),
                source_app_name,
                source_app_id: None,
                byte_size,
                timestamp_ms,
            }))
        }
        ClipboardPayload::Image {
            png_bytes,
            width,
            height,
        } => {
            let byte_size = png_bytes.len() as u64;
            if byte_size == 0 {
                return Ok(None);
            }
            let hash = sha256_hex(&png_bytes);
            let blob_ref = history.blobs().put_bytes(&png_bytes)?;
            let thumb_ref = history.blobs().put_image_thumbnail(&png_bytes).ok();

            let preview = format!("截图 {width}×{height} · {}", format_bytes(byte_size));
            let meta = json!({ "width": width, "height": height, "format": "PNG" });

            Ok(Some(NewClipRecord {
                content_hash: hash,
                kind: ClipKind::Image,
                subtype: SmartSubtype::Plain,
                detected_lang: None,
                preview_text: preview,
                search_text: format!("image {width}x{height}"),
                pinyin_index: String::new(),
                payload_inline: None,
                blob_ref: Some(blob_ref),
                thumb_ref,
                meta_json: meta.to_string(),
                source_app_name,
                source_app_id: None,
                byte_size,
                timestamp_ms,
            }))
        }
        ClipboardPayload::Files { paths } => {
            if paths.is_empty() {
                return Ok(None);
            }
            let joined = paths.join("\n");
            let serialized = serde_json::to_string(&paths)
                .map_err(|err| ClipboardXError::Validation(err.to_string()))?;
            let hash = sha256_hex(serialized.as_bytes());
            let first_name = Path::new(&paths[0])
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&paths[0]);
            let preview = if paths.len() == 1 {
                first_name.to_owned()
            } else {
                format!("{} 个文件 · {first_name}", paths.len())
            };
            let pinyin_idx = build_pinyin_index(&joined);
            let meta = json!({ "file_count": paths.len(), "paths": paths });

            Ok(Some(NewClipRecord {
                content_hash: hash,
                kind: ClipKind::Files,
                subtype: SmartSubtype::Plain,
                detected_lang: None,
                preview_text: preview,
                search_text: joined,
                pinyin_index: pinyin_idx,
                payload_inline: Some(serialized),
                blob_ref: None,
                thumb_ref: None,
                meta_json: meta.to_string(),
                source_app_name,
                source_app_id: None,
                byte_size: 0,
                timestamp_ms,
            }))
        }
    }
}

fn truncate_preview(s: &str) -> String {
    let normalized = s.trim();
    if normalized.chars().count() <= PREVIEW_TRUNCATE_CHARS {
        return normalized.to_owned();
    }
    let mut out: String = normalized.chars().take(PREVIEW_TRUNCATE_CHARS).collect();
    out.push('…');
    out
}
