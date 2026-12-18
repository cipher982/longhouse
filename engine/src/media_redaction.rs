//! Redact oversized inline image data URLs from source-line payloads.
//!
//! Provider logs sometimes store pasted screenshots as
//! `data:image/...;base64,...` strings. Those bytes are media evidence, but
//! they should not travel through the source-line ingest path as megabyte-scale
//! JSON strings. This module replaces large inline image URLs with a stable
//! content-addressed placeholder while preserving enough metadata to reconcile
//! the original bytes through the media lane.
//!
//! Only raster images (PNG, JPEG, WebP, GIF) become media. The Runtime Host
//! stores nothing else and serves media from its own origin, so an image type
//! that can carry markup or script (SVG) stays in the line as text.

use base64::{engine::general_purpose, Engine as _};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

/// Inline image data URLs longer than this become a deterministic,
/// content-addressed placeholder before provider-specific logic runs.
///
/// Pixels are durable media objects and transcript events carry small
/// references: images are synced and backed up, never hidden or dropped. The
/// placeholder keeps the original line reconstructable (redacted line, original
/// line hash, media sha256, exact bytes, source path, offset, provider) without
/// megabytes in the hot row. The reason it exists: two Codex rows of about 1 MB
/// of pasted screenshot (1.3-1.8 million data-URL chars) spent 20-35 s per
/// attempt in archive repair over a link that should move them in under 100 ms,
/// and one row committed on the host while the client timed out before the ack
/// and kept retrying the megabytes. A 1.5 MB pasted screenshot must never
/// produce a transcript or source-line ingest body over 100 KB. Browser harness
/// and Computer Use screenshots are tool output inside a Codex or Claude
/// session and go through that provider's extractor, not a provider of their own.
pub const INLINE_IMAGE_DATA_URL_REDACT_THRESHOLD_CHARS: usize = 512;

const DATA_IMAGE_PREFIX: &str = "data:image/";

// Imported history shrinks its images; live work never does (see
// `import_history`). The parser reaches `media_redaction` through many
// call sites, so the decision rides a thread-local scope, as the parser's
// fallback clock does, rather than a parameter on every one of them.
thread_local! {
    static SHRINK_IMPORTED_IMAGES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While alive, images redacted on this thread are downscaled and recompressed.
/// Never hold one across an `.await`.
pub struct ImageShrinkScope {
    previous: bool,
}

impl ImageShrinkScope {
    pub fn enter(enabled: bool) -> Self {
        Self {
            previous: SHRINK_IMPORTED_IMAGES.with(|cell| cell.replace(enabled)),
        }
    }
}

impl Drop for ImageShrinkScope {
    fn drop(&mut self) {
        SHRINK_IMPORTED_IMAGES.with(|cell| cell.set(self.previous));
    }
}

/// Whether this thread is currently preparing imported history.
pub fn shrinking_imported_images() -> bool {
    SHRINK_IMPORTED_IMAGES.with(|cell| cell.get())
}

/// Smaller images are already cheap to store.
pub const SHRINK_MIN_BYTES: usize = 150 * 1024;
/// Longest edge kept. Measured on 383 unique images from real Claude sessions:
/// 1280 px at JPEG quality 75 left 45% of the bytes of JPEG sources and 28% of
/// PNG sources; Claude's own vision input tops out near 1568 px.
pub const SHRINK_MAX_EDGE: u32 = 1280;
/// PNG becomes JPEG because PNG re-saved as PNG at 1280 px kept 77% of the
/// bytes, against 28% as JPEG. Other points measured: 1568 px at quality 80
/// kept 44% overall, 1024 px at quality 70 kept 22%; 1280 px at 75 (31%) was
/// the pick. GIFs and images that do not decode are kept as they are.
pub const SHRINK_JPEG_QUALITY: u8 = 75;
/// A result is kept only when it saves at least a tenth.
const SHRINK_KEEP_PERCENT: usize = 90;

/// A decode ceiling. An image bomb is small on disk and gigabytes in memory, so
/// the bound has to be on pixels and allocation, not on the encoded size.
const MAX_DECODE_EDGE: u32 = 20_000;
const MAX_DECODE_ALLOC_BYTES: u64 = 256 * 1024 * 1024;

pub(crate) fn decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_EDGE);
    limits.max_image_height = Some(MAX_DECODE_EDGE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    limits
}

/// Composite onto white before dropping alpha.
///
/// Most of what users paste is a screenshot with transparency, and `to_rgb8`
/// discards alpha by ignoring it, which renders those as black smears.
pub(crate) fn flatten_onto_white(image: &image::DynamicImage) -> image::RgbImage {
    let rgba = image.to_rgba8();
    let mut rgb = image::RgbImage::new(rgba.width(), rgba.height());
    for (x, y, pixel) in rgba.enumerate_pixels() {
        let [red, green, blue, alpha] = pixel.0;
        let alpha = u32::from(alpha);
        let blend = |channel: u8| ((u32::from(channel) * alpha + 255 * (255 - alpha)) / 255) as u8;
        rgb.put_pixel(x, y, image::Rgb([blend(red), blend(green), blend(blue)]));
    }
    rgb
}

/// A smaller JPEG standing in for a large image, or the original when it cannot
/// be made smaller. GIFs are left alone (they may be animated). Transparency is
/// flattened onto white, as the timeline previews do. Anything that does not
/// decode within the bounds `media_upload` applies to previews is kept as is.
pub fn shrink_imported_image(bytes: Vec<u8>, mime_type: &'static str) -> (Vec<u8>, &'static str) {
    use image::codecs::jpeg::JpegEncoder;
    use image::ImageEncoder;
    if bytes.len() < SHRINK_MIN_BYTES || mime_type == "image/gif" {
        return (bytes, mime_type);
    }
    let shrunk = (|| {
        let mut reader = image::ImageReader::new(std::io::Cursor::new(&bytes))
            .with_guessed_format()
            .ok()?;
        reader.limits(decode_limits());
        let decoded = reader.decode().ok()?;
        let resized = if decoded.width().max(decoded.height()) > SHRINK_MAX_EDGE {
            decoded.resize(
                SHRINK_MAX_EDGE,
                SHRINK_MAX_EDGE,
                image::imageops::FilterType::Triangle,
            )
        } else {
            decoded
        };
        let flat = flatten_onto_white(&resized);
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, SHRINK_JPEG_QUALITY)
            .write_image(
                flat.as_raw(),
                flat.width(),
                flat.height(),
                image::ExtendedColorType::Rgb8,
            )
            .ok()?;
        (out.len() * 100 < bytes.len() * SHRINK_KEEP_PERCENT).then_some(out)
    })();
    match shrunk {
        Some(out) => (out, "image/jpeg"),
        None => (bytes, mime_type),
    }
}
const BASE64_MARKER: &str = ";base64,";
/// Pi and OMP reference a pasted image by content digest instead of inlining it.
const PI_BLOB_PREFIX: &str = "blob:sha256:";
const SHA256_HEX_CHARS: usize = 64;
/// The negotiated media ceiling the shipper enforces. Reading a larger blob
/// only to have the uploader drop it would cost the parse the whole file, so a
/// blob above this is refused before it is read.
const MAX_BLOB_MEDIA_BYTES: u64 = 32 * 1024 * 1024;
const SESSIONS_DIR_NAME: &str = "sessions";
const BLOBS_DIR_NAME: &str = "blobs";
const BLOB_EXTENSION_ALLOWLIST: [&str; 5] = ["png", "jpeg", "jpg", "webp", "gif"];

/// The canonical media type for a declared image type the Runtime Host
/// accepts, or nothing. Parameters and case are ignored; `image/jpg`, which
/// some tools write, is JPEG.
pub fn media_mime_type(declared: &str) -> Option<&'static str> {
    let essence = declared.split(';').next().unwrap_or("").trim();
    if essence.eq_ignore_ascii_case("image/png") {
        Some("image/png")
    } else if essence.eq_ignore_ascii_case("image/jpeg")
        || essence.eq_ignore_ascii_case("image/jpg")
    {
        Some("image/jpeg")
    } else if essence.eq_ignore_ascii_case("image/webp") {
        Some("image/webp")
    } else if essence.eq_ignore_ascii_case("image/gif") {
        Some("image/gif")
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineImageRedaction {
    pub placeholder: String,
    pub mime_type: String,
    pub sha256: String,
    pub byte_size: usize,
    pub original_chars: usize,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedactedJsonLine {
    pub raw_line: String,
    pub media: Vec<InlineImageRedaction>,
    pub original_line_sha256: String,
}

pub fn redact_inline_image_data_url(value: &str) -> Option<InlineImageRedaction> {
    if value.len() <= INLINE_IMAGE_DATA_URL_REDACT_THRESHOLD_CHARS {
        return None;
    }
    if !value.starts_with(DATA_IMAGE_PREFIX) {
        return None;
    }
    let (mime_prefix, data) = value.split_once(BASE64_MARKER)?;
    let mime_type = mime_prefix.strip_prefix("data:").unwrap_or(mime_prefix);
    image_redaction(data, mime_type, value.len())
}

fn image_redaction(
    data: &str,
    mime_type: &str,
    original_chars: usize,
) -> Option<InlineImageRedaction> {
    let mime_type = media_mime_type(mime_type)?;
    let bytes = general_purpose::STANDARD.decode(data).ok()?;
    Some(media_redaction(bytes, mime_type, original_chars))
}

/// One media object with the placeholder that stands in for its bytes.
///
/// Both lanes end here: an inline data URL the line carried, and a provider
/// blob the line only pointed at. The placeholder is what a raw archive can be
/// reconstructed from, so it must name the exact content digest. `mime_type`
/// is a canonical type from [`media_mime_type`].
fn media_redaction(
    bytes: Vec<u8>,
    mime_type: &'static str,
    original_chars: usize,
) -> InlineImageRedaction {
    let (bytes, mime_type) = if shrinking_imported_images() {
        shrink_imported_image(bytes, mime_type)
    } else {
        (bytes, mime_type)
    };
    let sha256 = format!("{:x}", Sha256::digest(&bytes));
    let placeholder = format!(
        "longhouse_media_ref:sha256={sha256};mime={mime_type};bytes={};original_chars={original_chars}",
        bytes.len()
    );
    InlineImageRedaction {
        placeholder,
        mime_type: mime_type.to_string(),
        sha256,
        byte_size: bytes.len(),
        original_chars,
        bytes,
    }
}

/// The content-addressed blob store the provider keeps beside its transcripts.
///
/// Pi and OMP write a pasted image to `blobs/<sha256>` and reference it from the
/// transcript as `blob:sha256:<hash>`. The store is a sibling of the `sessions`
/// directory the transcript lives under; a transcript with no such ancestor has
/// no store to read, and a reference to it stays a reference.
pub fn provider_blob_root(transcript: &Path) -> Option<PathBuf> {
    let sessions = transcript.ancestors().find(|dir| {
        dir.file_name()
            .is_some_and(|name| name == SESSIONS_DIR_NAME)
    })?;
    Some(sessions.parent()?.join(BLOBS_DIR_NAME))
}

/// Resolves a `blob:sha256:` reference to its bytes: the provider's blob store
/// on a laptop, shipped content-addressed media on a host.
pub type BlobLookup<'a> = &'a dyn Fn(&str, &str) -> Option<Vec<u8>>;

/// The bytes a `blob:sha256:` reference names, or nothing.
///
/// The digest is a filename the provider wrote, so the bytes are hashed and
/// compared before they are trusted: a store that disagrees with its own name
/// yields no media rather than bytes of unknown provenance. Symlinks, paths
/// that leave the store, and oversized blobs are all refused.
pub fn provider_blob_bytes(blob_root: &Path, reference: &str, mime_type: &str) -> Option<Vec<u8>> {
    blob_media_bytes(blob_root, reference, mime_type)
}

fn blob_media_bytes(blob_root: &Path, reference: &str, mime_type: &str) -> Option<Vec<u8>> {
    let digest = reference.strip_prefix(PI_BLOB_PREFIX)?;
    if digest.len() != SHA256_HEX_CHARS || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let expected = digest.to_ascii_lowercase();
    let mut candidates = vec![blob_root.join(&expected)];
    if let Some(subtype) = mime_type.strip_prefix("image/") {
        // Only an exact, allowlisted extension: a store that names bytes after
        // the mime type is tolerated, a caller-supplied path fragment is not.
        if BLOB_EXTENSION_ALLOWLIST.contains(&subtype) {
            candidates.push(blob_root.join(format!("{expected}.{subtype}")));
        }
    }
    for candidate in candidates {
        let Ok(metadata) = std::fs::symlink_metadata(&candidate) else {
            continue;
        };
        if !metadata.file_type().is_file() || metadata.len() > MAX_BLOB_MEDIA_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&candidate) else {
            continue;
        };
        if format!("{:x}", Sha256::digest(&bytes)) == expected {
            return Some(bytes);
        }
    }
    None
}

/// The image bytes an Antigravity transcript line points at, or nothing.
///
/// Antigravity records a tool result's screenshot, and a user's pasted image,
/// as a local file under the conversation's own `brain/<id>/` directory and
/// names it by URI in the line's `media` array. The URI is data the provider
/// (and so, indirectly, whatever the agent ran) wrote, so it is never trusted
/// to name an arbitrary file: it must resolve, after symlinks, to a regular
/// file inside the conversation directory the transcript itself lives in, be
/// no larger than the media ceiling, and start with the magic bytes of a
/// raster image. Anything else yields no media.
pub fn antigravity_media_bytes(transcript: &Path, uri: &str) -> Option<Vec<u8>> {
    let brain_conversation = transcript.ancestors().find(|dir| {
        dir.parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "brain")
    })?;
    let root = std::fs::canonicalize(brain_conversation).ok()?;
    let raw_path = uri.strip_prefix("file://").unwrap_or(uri);
    if !raw_path.starts_with('/') {
        return None;
    }
    let resolved = std::fs::canonicalize(raw_path).ok()?;
    if !resolved.starts_with(&root) {
        return None;
    }
    let metadata = std::fs::metadata(&resolved).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_BLOB_MEDIA_BYTES {
        return None;
    }
    let bytes = std::fs::read(&resolved).ok()?;
    sniff_image_mime(&bytes)?;
    Some(bytes)
}

/// The MIME type of a raster image the Runtime Host accepts as media, from
/// its leading bytes.
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

#[derive(Deserialize)]
struct PiImageEnvelope<'a> {
    #[serde(borrow)]
    message: Option<PiImageContent<'a>>,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct PiImageContent<'a> {
    #[serde(borrow)]
    content: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct PiImageBlock<'a> {
    #[serde(borrow)]
    r#type: &'a str,
    #[serde(borrow, rename = "mimeType")]
    mime_type: &'a str,
    #[serde(borrow)]
    data: &'a RawValue,
}

fn pi_image_redactions(
    raw: &str,
    blob: Option<BlobLookup<'_>>,
) -> Vec<(usize, usize, String, InlineImageRedaction)> {
    if !raw.contains("\"mimeType\"") {
        return Vec::new();
    }
    // A transcript that references a provider blob is the only shape that can
    // produce one, and most lines carry no image at all.
    let blob = blob.filter(|_| raw.contains(PI_BLOB_PREFIX));
    let Ok(envelope) = serde_json::from_str::<PiImageEnvelope<'_>>(raw) else {
        return Vec::new();
    };
    let content = envelope
        .message
        .and_then(|message| message.content)
        .or(envelope.content);
    let Some(content) = content else {
        return Vec::new();
    };
    let Ok(blocks) = serde_json::from_str::<Vec<&RawValue>>(content.get()) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for block in blocks {
        let Ok(image) = serde_json::from_str::<PiImageBlock<'_>>(block.get()) else {
            continue;
        };
        if image.r#type != "image" {
            continue;
        }
        let Some(mime_type) = media_mime_type(image.mime_type) else {
            continue;
        };
        let encoded = image.data.get();
        let Some(data) = encoded
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
        else {
            continue;
        };
        let decoded_string;
        let data = if data.contains('\\') {
            let Ok(value) = serde_json::from_str::<String>(encoded) else {
                continue;
            };
            decoded_string = value;
            decoded_string.as_str()
        } else {
            data
        };
        // The provider kept the bytes in its own store, so the line carries a
        // pointer instead of the image; only a digest that matches the bytes on
        // disk becomes media, and an unresolvable one stays a pointer.
        let redaction = match blob {
            Some(lookup) => lookup(data, image.mime_type)
                .map(|bytes| media_redaction(bytes, mime_type, data.len())),
            None => image_redaction(data, mime_type, data.len()),
        };
        let Some(redaction) = redaction else {
            continue;
        };
        let start = encoded.as_ptr() as usize - raw.as_ptr() as usize;
        let replacement =
            serde_json::to_string(&redaction.placeholder).expect("media reference is JSON");
        result.push((start, start + encoded.len(), replacement, redaction));
    }
    result
}

/// Claude nests a pasted image under `source`, one level deeper than the Pi
/// family, and writes plain base64 with no `data:` URL - the shape a data-URL
/// scan cannot see. The marker makes that cheap to rule out per line.
const CLAUDE_IMAGE_MARKER: &str = "\"media_type\":\"image/";

/// Every base64 image a Claude record wraps, wherever it sits.
///
/// One record can hold the same picture several times: a tool's screenshot is
/// nested inside its result block and mirrored again under `toolUseResult`, and
/// an attachment record keeps its own copy under `prompt`. Walking only the
/// first would under-report what the terminal showed; the content digest is what
/// makes the repeats one fact.
fn collect_claude_images(node: &Value, found: &mut Vec<(String, String)>) {
    match node {
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("image") {
                if let Some(source) = map.get("source").and_then(Value::as_object) {
                    let is_base64 = source.get("type").and_then(Value::as_str) == Some("base64");
                    let media_type = source
                        .get("media_type")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if let (true, Some(data)) =
                        (is_base64, source.get("data").and_then(Value::as_str))
                    {
                        if media_type.starts_with("image/") && !data.is_empty() {
                            found.push((data.to_string(), media_type.to_string()));
                        }
                    }
                }
            }
            for value in map.values() {
                collect_claude_images(value, found);
            }
        }
        Value::Array(items) => {
            for value in items {
                collect_claude_images(value, found);
            }
        }
        _ => {}
    }
}

fn claude_image_redactions(raw: &str) -> Vec<(usize, usize, String, InlineImageRedaction)> {
    if !raw.contains(CLAUDE_IMAGE_MARKER) {
        return Vec::new();
    }
    let Ok(document) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    collect_claude_images(&document, &mut found);
    let mut result = Vec::new();
    let mut spans: HashSet<usize> = HashSet::new();
    for (encoded, media_type) in found {
        let Some(redaction) = image_redaction(&encoded, &media_type, encoded.len()) else {
            continue;
        };
        // The encoded value is long and unique, so locating it in the source
        // text is unambiguous; every occurrence is replaced even though the
        // same bytes count once as media.
        let Ok(needle) = serde_json::to_string(&encoded) else {
            continue;
        };
        let mut search_from = 0usize;
        while let Some(offset) = raw[search_from..].find(&needle) {
            let start = search_from + offset;
            search_from = start + needle.len();
            if !spans.insert(start) {
                continue;
            }
            let replacement =
                serde_json::to_string(&redaction.placeholder).expect("media reference is JSON");
            result.push((start, start + needle.len(), replacement, redaction.clone()));
        }
    }
    result
}

pub fn redact_source_line_with_media(raw: &str, blob: Option<BlobLookup<'_>>) -> RedactedJsonLine {
    let original_line_sha256 = format!("{:x}", Sha256::digest(raw.as_bytes()));
    let mut replacements = pi_image_redactions(raw, blob);
    replacements.extend(claude_image_redactions(raw));
    if replacements.is_empty() && !raw.contains(DATA_IMAGE_PREFIX) {
        return RedactedJsonLine {
            raw_line: raw.to_string(),
            media: Vec::new(),
            original_line_sha256,
        };
    }

    let mut search_cursor = 0usize;

    while let Some(rel_start) = raw[search_cursor..].find(DATA_IMAGE_PREFIX) {
        let start = search_cursor + rel_start;
        let Some(end) = find_json_string_end(raw, start) else {
            break;
        };
        let candidate = &raw[start..end];
        search_cursor = end;
        if let Some(redaction) = redact_inline_image_data_url(candidate) {
            replacements.push((start, end, redaction.placeholder.clone(), redaction));
        }
    }
    if replacements.is_empty() {
        return RedactedJsonLine {
            raw_line: raw.to_string(),
            media: Vec::new(),
            original_line_sha256,
        };
    }
    replacements.sort_unstable_by_key(|replacement| replacement.0);
    let mut out = String::with_capacity(raw.len().min(4096));
    let mut media = Vec::with_capacity(replacements.len());
    let mut seen_media: HashSet<String> = HashSet::new();
    let mut cursor = 0;
    for (start, end, replacement, redaction) in replacements {
        out.push_str(&raw[cursor..start]);
        out.push_str(&replacement);
        cursor = end;
        // Two placements of one image are two lines to redact and one image.
        if seen_media.insert(redaction.sha256.clone()) {
            media.push(redaction);
        }
    }
    out.push_str(&raw[cursor..]);
    RedactedJsonLine {
        raw_line: out,
        media,
        original_line_sha256,
    }
}

fn find_json_string_end(raw: &str, start: usize) -> Option<usize> {
    let bytes = raw.as_bytes();
    let mut idx = start;
    let mut escaped = false;
    while idx < bytes.len() {
        let byte = bytes[idx];
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            return Some(idx);
        }
        idx += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageEncoder;

    #[test]
    fn redacts_large_data_image_url_with_sha_placeholder() {
        let data = general_purpose::STANDARD.encode([7u8; 600]);
        let url = format!("data:image/png;base64,{data}");
        let redaction = redact_inline_image_data_url(&url).expect("redacts image url");

        assert_eq!(redaction.mime_type, "image/png");
        assert_eq!(redaction.byte_size, 600);
        assert_eq!(redaction.bytes, vec![7u8; 600]);
        assert_eq!(redaction.original_chars, url.len());
        assert!(redaction
            .placeholder
            .contains("longhouse_media_ref:sha256="));
        assert!(redaction.placeholder.contains(";mime=image/png;"));
        assert!(redaction.placeholder.contains(";bytes=600;"));
        assert!(redaction
            .placeholder
            .contains(&format!(";original_chars={}", url.len())));
        assert!(!redaction.placeholder.contains(&data));
    }

    /// A noisy 2400x1600 PNG: large enough to shrink, and incompressible enough
    /// that the PNG is far bigger than any JPEG of it.
    fn big_png() -> Vec<u8> {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let image = image::RgbImage::from_fn(2400, 1600, |x, y| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let noise = (state & 0x1f) as u8;
            image::Rgb([
                ((x / 8) as u8).wrapping_add(noise),
                ((y / 8) as u8).wrapping_add(noise),
                noise,
            ])
        });
        let mut out = Vec::new();
        image::codecs::png::PngEncoder::new(&mut out)
            .write_image(image.as_raw(), 2400, 1600, image::ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    #[test]
    fn imported_history_shrinks_large_images_and_live_work_does_not() {
        let png = big_png();
        assert!(png.len() > SHRINK_MIN_BYTES);
        let url = format!(
            "data:image/png;base64,{}",
            general_purpose::STANDARD.encode(&png)
        );

        let live = redact_inline_image_data_url(&url).unwrap();
        assert_eq!(live.bytes, png, "live work keeps every byte");
        assert_eq!(live.mime_type, "image/png");

        let shrunk = {
            let _scope = ImageShrinkScope::enter(true);
            redact_inline_image_data_url(&url).unwrap()
        };
        assert_eq!(shrunk.mime_type, "image/jpeg");
        assert!(
            shrunk.bytes.len() * 4 < png.len(),
            "{} vs {}",
            shrunk.bytes.len(),
            png.len()
        );
        assert_eq!(shrunk.byte_size, shrunk.bytes.len());
        assert_eq!(
            shrunk.sha256,
            format!("{:x}", Sha256::digest(&shrunk.bytes))
        );
        assert!(shrunk.placeholder.contains(";mime=image/jpeg;"));
        assert_eq!(
            shrunk.original_chars,
            url.len(),
            "the line records what the source held"
        );
        let decoded = image::load_from_memory(&shrunk.bytes).unwrap();
        assert_eq!(decoded.width().max(decoded.height()), SHRINK_MAX_EDGE);

        let again = redact_inline_image_data_url(&url).unwrap();
        assert_eq!(again.bytes, png, "the scope ends with its guard");
    }

    #[test]
    fn shrink_keeps_what_it_cannot_improve() {
        let _scope = ImageShrinkScope::enter(true);
        let small = vec![9u8; 4096];
        assert_eq!(
            shrink_imported_image(small.clone(), "image/png"),
            (small, "image/png")
        );
        let garbage = vec![0xffu8; SHRINK_MIN_BYTES + 1];
        assert_eq!(
            shrink_imported_image(garbage.clone(), "image/jpeg"),
            (garbage.clone(), "image/jpeg"),
            "undecodable bytes stay as they are"
        );
        assert_eq!(
            shrink_imported_image(garbage.clone(), "image/gif").1,
            "image/gif"
        );
    }

    #[test]
    fn leaves_small_data_image_url_alone() {
        assert!(redact_inline_image_data_url("data:image/png;base64,abc123").is_none());
    }

    #[test]
    fn redacts_data_url_inside_json_line_without_reordering_json() {
        let data = general_purpose::STANDARD.encode([3u8; 600]);
        let raw = format!(r#"{{"b":1,"image_url":"data:image/png;base64,{data}","a":2}}"#);
        let redacted = redact_source_line_with_media(&raw, None);

        assert_eq!(redacted.media.len(), 1);
        assert_eq!(redacted.media[0].bytes, vec![3u8; 600]);
        assert!(redacted.raw_line.starts_with(r#"{"b":1,"image_url":"#));
        assert!(redacted.raw_line.ends_with(r#"","a":2}"#));
        assert!(redacted.raw_line.contains("longhouse_media_ref:sha256="));
        assert!(!redacted.raw_line.contains(&data));
        assert_eq!(
            redacted.original_line_sha256,
            format!("{:x}", Sha256::digest(raw.as_bytes()))
        );
    }

    #[test]
    fn pi_native_images_preserve_bytes_without_copying_them_into_render_lines() {
        let data = general_purpose::STANDARD.encode([9u8; 600]);
        let raw = format!(
            r#"{{"type":"message","id":"tool-a","message":{{"role":"toolResult","content":[{{"type":"text","text":"image follows"}},{{"type":"image","data":"{data}","mimeType":"image/png"}}]}}}}"#
        );
        let redacted = redact_source_line_with_media(&raw, None);
        assert_eq!(redacted.media[0].bytes, vec![9u8; 600]);
        let rendered: serde_json::Value = serde_json::from_str(&redacted.raw_line).unwrap();
        assert_eq!(rendered["message"]["content"][0]["text"], "image follows");
        assert_eq!(
            rendered["message"]["content"][1]["data"],
            redacted.media[0].placeholder
        );
        assert!(!redacted.raw_line.contains(&data));
        assert_eq!(
            redacted.original_line_sha256,
            format!("{:x}", Sha256::digest(raw.as_bytes()))
        );
    }

    #[test]
    fn only_raster_types_are_media() {
        assert_eq!(media_mime_type("image/png"), Some("image/png"));
        assert_eq!(media_mime_type("IMAGE/JPEG"), Some("image/jpeg"));
        assert_eq!(media_mime_type("image/jpg"), Some("image/jpeg"));
        assert_eq!(media_mime_type("image/webp; q=1"), Some("image/webp"));
        assert_eq!(media_mime_type(" image/gif "), Some("image/gif"));
        for declared in [
            "image/svg+xml",
            "image/svg",
            "image/bmp",
            "image/png+xml",
            "image/",
            "text/html",
            "",
        ] {
            assert_eq!(media_mime_type(declared), None, "{declared}");
        }
    }

    #[test]
    fn raster_data_urls_are_redacted_under_their_canonical_type() {
        let data = general_purpose::STANDARD.encode([5u8; 600]);
        for (declared, canonical) in [
            ("image/png", "image/png"),
            ("image/jpeg", "image/jpeg"),
            ("image/jpg", "image/jpeg"),
            ("image/webp", "image/webp"),
            ("image/gif", "image/gif"),
            ("image/png;name=shot.png", "image/png"),
        ] {
            let url = format!("data:{declared};base64,{data}");
            let redaction =
                redact_inline_image_data_url(&url).unwrap_or_else(|| panic!("{declared} is media"));
            assert_eq!(redaction.mime_type, canonical);
            assert!(redaction
                .placeholder
                .contains(&format!(";mime={canonical};")));
        }
    }

    #[test]
    fn svg_data_url_stays_text() {
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg"><script>/*{}*/</script></svg>"#,
            "x".repeat(600)
        );
        let data = general_purpose::STANDARD.encode(svg.as_bytes());
        let url = format!("data:image/svg+xml;base64,{data}");
        assert!(redact_inline_image_data_url(&url).is_none());

        let raw = format!(r#"{{"type":"tool_result","content":"{url}"}}"#);
        let redacted = redact_source_line_with_media(&raw, None);
        assert!(redacted.media.is_empty());
        assert_eq!(redacted.raw_line, raw);
    }

    #[test]
    fn svg_beside_a_raster_image_leaves_only_the_raster_as_media() {
        let png = general_purpose::STANDARD.encode([1u8; 600]);
        let svg = general_purpose::STANDARD.encode([2u8; 600]);
        let raw = format!(
            r#"{{"a":"data:image/svg+xml;base64,{svg}","b":"data:image/png;base64,{png}"}}"#
        );
        let redacted = redact_source_line_with_media(&raw, None);
        assert_eq!(redacted.media.len(), 1);
        assert_eq!(redacted.media[0].mime_type, "image/png");
        assert!(redacted.raw_line.contains(&svg));
        assert!(!redacted.raw_line.contains(&png));
    }

    #[test]
    fn pi_and_claude_svg_images_stay_text() {
        let data = general_purpose::STANDARD.encode([4u8; 600]);
        let pi = format!(
            r#"{{"type":"message","message":{{"role":"toolResult","content":[{{"type":"image","data":"{data}","mimeType":"image/svg+xml"}}]}}}}"#
        );
        let redacted = redact_source_line_with_media(&pi, None);
        assert!(redacted.media.is_empty());
        assert_eq!(redacted.raw_line, pi);

        let claude = format!(
            r#"{{"type":"user","message":{{"content":[{{"type":"image","source":{{"type":"base64","media_type":"image/svg+xml","data":"{data}"}}}}]}}}}"#
        );
        let redacted = redact_source_line_with_media(&claude, None);
        assert!(redacted.media.is_empty());
        assert_eq!(redacted.raw_line, claude);

        let claude_png = claude.replace("image/svg+xml", "image/png");
        let redacted = redact_source_line_with_media(&claude_png, None);
        assert_eq!(redacted.media.len(), 1);
        assert_eq!(redacted.media[0].mime_type, "image/png");
    }

    #[test]
    fn sniffing_recognizes_only_accepted_raster_types() {
        assert_eq!(
            sniff_image_mime(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(sniff_image_mime(b"\xff\xd8\xffrest"), Some("image/jpeg"));
        assert_eq!(sniff_image_mime(b"GIF89arest"), Some("image/gif"));
        assert_eq!(
            sniff_image_mime(b"RIFF\0\0\0\0WEBPrest"),
            Some("image/webp")
        );
        assert_eq!(sniff_image_mime(b"BMrest"), None);
        assert_eq!(
            sniff_image_mime(b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"),
            None
        );
    }
}
