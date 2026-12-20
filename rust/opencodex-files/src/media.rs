use std::path::Path;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::{Failure, FileResult};

pub(super) enum Media {
    Image(&'static str),
    Pdf,
    Audio(&'static str),
}

impl Media {
    /// Projects bounded media into the existing read-only renderer snapshots.
    pub fn snapshot(&self, bytes: &[u8], revision: &str) -> Value {
        let length = bytes.len();
        let encoded = STANDARD.encode(bytes);
        match self {
            Self::Image(mime) | Self::Audio(mime) => {
                let kind = if matches!(self, Self::Image(_)) {
                    "image"
                } else {
                    "audio"
                };
                json!({"kind":kind,"mimeType":mime,"dataUrl":format!("data:{mime};base64,{encoded}"),
                    "byteLength":length,"revision":revision,"readOnly":true})
            }
            Self::Pdf => json!({"kind":"pdf","dataBase64":encoded,"byteLength":length,
                "revision":revision,"readOnly":true}),
        }
    }
}

/// Negotiates previews using media signatures and the existing renderer flags.
pub(super) fn detect(header: &[u8], path: &Path, request: &Value) -> FileResult<Option<Media>> {
    let extension = extension(path);
    if let Some(mime) = audio(header, &extension) {
        if request["previewAudio"] != true {
            return Err(Failure::new(
                "binary",
                "Audio files are read-only previews.",
            ));
        }
        return Ok(Some(Media::Audio(mime)));
    }
    if extension == "pdf" || header.starts_with(b"%PDF-") {
        if request["previewPdf"] != true {
            return Err(Failure::new(
                "binary",
                "PDF documents are read-only previews.",
            ));
        }
        return Ok(Some(Media::Pdf));
    }
    if request["previewImages"] == true {
        return Ok(image(header, &extension).map(Media::Image));
    }
    Ok(None)
}

/// Recognizes the same image formats as the desktop viewer.
fn image(header: &[u8], extension: &str) -> Option<&'static str> {
    let brand = header.get(8..12);
    Some(if header.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if header.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a") {
        "image/gif"
    } else if header.starts_with(b"RIFF") && brand == Some(b"WEBP") {
        "image/webp"
    } else if header.starts_with(b"BM") {
        "image/bmp"
    } else if header.starts_with(b"\0\0\x01\0") {
        "image/x-icon"
    } else if header.get(4..8) == Some(b"ftyp") && matches!(brand, Some(b"avif" | b"avis")) {
        "image/avif"
    } else if extension == "svg" && svg(header) {
        "image/svg+xml"
    } else {
        return None;
    })
}

/// Allows an XML declaration and comments before a recognizable SVG root.
fn svg(header: &[u8]) -> bool {
    let text = String::from_utf8_lossy(header);
    let mut remaining = text.trim_start_matches('\u{feff}').trim_start();
    loop {
        let end = if remaining.starts_with("<?xml") {
            "?>"
        } else if remaining.starts_with("<!--") {
            "-->"
        } else {
            break;
        };
        let Some((_, next)) = remaining.split_once(end) else {
            return false;
        };
        remaining = next.trim_start();
    }
    remaining
        .strip_prefix("<svg")
        .and_then(|tail| tail.chars().next())
        .is_some_and(|next| next == '>' || next.is_whitespace())
}

/// Confirms a supported audio container before selecting its extension-specific MIME type.
fn audio(header: &[u8], extension: &str) -> Option<&'static str> {
    let brand = header.get(8..12);
    let recognized = header.starts_with(b"ID3")
        || matches!(header, [0xff, second, ..] if second & 0xe0 == 0xe0)
        || (header.starts_with(b"RIFF") && brand == Some(b"WAVE"))
        || header.starts_with(b"OggS")
        || header.starts_with(b"fLaC")
        || header.get(4..8) == Some(b"ftyp")
        || header.starts_with(b"\x1a\x45\xdf\xa3")
        || (header.starts_with(b"FORM") && matches!(brand, Some(b"AIFF" | b"AIFC")));
    recognized.then(|| audio_mime(extension)).flatten()
}

/// Shares the audio formats supported by file reads and HTML assets.
fn audio_mime(extension: &str) -> Option<&'static str> {
    Some(match extension {
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "weba" | "webm" => "audio/webm",
        "aif" | "aiff" => "audio/aiff",
        _ => return None,
    })
}

/// Restricts HTML resource reads to recognized asset extensions.
pub(super) fn asset_mime(path: &Path) -> FileResult<&'static str> {
    let extension = extension(path);
    Ok(match extension.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        _ => audio_mime(&extension).ok_or_else(|| {
            Failure::new(
                "unsupported",
                "This file type cannot be served in an HTML preview.",
            )
        })?,
    })
}

/// Normalizes the extension without consulting the host's filename associations.
fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}
