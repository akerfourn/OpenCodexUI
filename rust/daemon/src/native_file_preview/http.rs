use std::io::{self, Write};
use std::ops::Range;
use std::sync::Arc;

pub(super) const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;

pub(super) struct Asset {
    pub data: Arc<[u8]>,
    pub mime_type: String,
}

pub(super) struct Request<'a> {
    pub id: &'a str,
    pub path: String,
    pub head: bool,
    pub range: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Status {
    BadRequest,
    Forbidden,
    NotFound,
    MethodNotAllowed,
    TooLarge,
    WrongHost,
    Busy,
    Failed,
}

impl Status {
    /// Writes an empty, non-cacheable response without disclosing source details.
    pub fn write(self, mut writer: impl Write) -> io::Result<()> {
        let line = match self {
            Self::BadRequest => "400 Bad Request",
            Self::Forbidden => "403 Forbidden",
            Self::NotFound => "404 Not Found",
            Self::MethodNotAllowed => "405 Method Not Allowed",
            Self::TooLarge => "413 Content Too Large",
            Self::WrongHost => "421 Misdirected Request",
            Self::Busy => "429 Too Many Requests",
            Self::Failed => "500 Internal Server Error",
        };
        write!(
            writer,
            "HTTP/1.1 {line}\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    }
}

impl From<io::Error> for Status {
    fn from(_: io::Error) -> Self {
        Self::Failed
    }
}

/// Accepts one origin-form request with the exact loopback Host and no body.
pub(super) fn parse<'a>(input: &'a [u8], host: &str) -> Result<Request<'a>, Status> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut request = httparse::Request::new(&mut headers);
    if request.parse(input) != Ok(httparse::Status::Complete(input.len())) {
        return Err(Status::BadRequest);
    }
    let supplied_host = header(request.headers, "Host")?;
    if supplied_host != Some(host.as_bytes()) {
        return Err(Status::WrongHost);
    }
    let head = match request.method {
        Some("GET") => false,
        Some("HEAD") => true,
        _ => return Err(Status::MethodNotAllowed),
    };
    if header(request.headers, "Transfer-Encoding")?.is_some()
        || header(request.headers, "Content-Length")?.is_some_and(|value| value != b"0")
    {
        return Err(Status::BadRequest);
    }
    let range = header(request.headers, "Range")?
        .map(|value| std::str::from_utf8(value).map_err(|_| Status::BadRequest))
        .transpose()?;
    let (id, path) = parse_target(request.path.ok_or(Status::BadRequest)?)?;
    Ok(Request {
        id,
        path,
        head,
        range,
    })
}

/// Rejects ambiguous duplicate headers even when their values match.
fn header<'a>(headers: &[httparse::Header<'a>], name: &str) -> Result<Option<&'a [u8]>, Status> {
    let mut values = headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case(name));
    let first = values.next().map(|header| header.value);
    if values.next().is_some() {
        return Err(Status::BadRequest);
    }
    Ok(first)
}

/// Separates the capability and decodes each relative path segment once.
fn parse_target(target: &str) -> Result<(&str, String), Status> {
    let path = target.split('?').next().unwrap();
    let (id, path) = path
        .strip_prefix('/')
        .and_then(|path| path.split_once('/'))
        .ok_or(Status::BadRequest)?;
    if id.is_empty() || path.contains('#') {
        return Err(Status::BadRequest);
    }
    if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Status::NotFound);
    }
    let path = path
        .split('/')
        .map(decode_segment)
        .collect::<Option<Vec<_>>>()
        .ok_or(Status::BadRequest)?
        .join("/");
    Ok((id, path))
}

/// Rejects encoded separators and dot segments before accessing the filesystem.
fn decode_segment(segment: &str) -> Option<String> {
    let mut bytes = segment.bytes();
    let mut decoded = Vec::with_capacity(segment.len());
    while let Some(byte) = bytes.next() {
        let decoded_byte = if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)? as u8;
            let low = char::from(bytes.next()?).to_digit(16)? as u8;
            high * 16 + low
        } else {
            byte
        };
        decoded.push(decoded_byte);
    }
    let decoded = String::from_utf8(decoded).ok()?;
    valid_segment(&decoded).then_some(decoded)
}

/// Keeps the browser's relative URL base aligned with the workspace path.
pub(super) fn encode_path(path: &str) -> Option<String> {
    if !path.split('/').all(valid_segment) {
        return None;
    }
    let mut encoded = String::new();
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(encoded, "%{byte:02X}").unwrap();
        }
    }
    Some(encoded)
}

/// Accepts one nonempty literal name without cross-platform path prefixes.
fn valid_segment(segment: &str) -> bool {
    !matches!(segment, "" | "." | "..")
        && !segment.contains(['/', '\\', ':'])
        && !segment.chars().any(char::is_control)
}

/// Restricts untrusted asset MIME values to media types used by the file contract.
pub(super) fn valid_mime_type(value: &str) -> bool {
    let bare = value.strip_suffix("; charset=utf-8").unwrap_or(value);
    bare.split_once('/').is_some_and(|(kind, subtype)| {
        !kind.is_empty()
            && kind.bytes().all(|byte| byte.is_ascii_alphabetic())
            && !subtype.is_empty()
            && subtype
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".+-".contains(&byte))
    })
}

/// Writes an isolated asset response, serving media ranges directly from the snapshot.
pub(super) fn write_asset(
    mut writer: impl Write,
    origin: &str,
    request: &Request<'_>,
    asset: &Asset,
) -> io::Result<()> {
    let size = asset.data.len();
    let range = request.range.and_then(|range| byte_range(range, size));
    let (status, body) = match &range {
        Some(range) => ("206 Partial Content", &asset.data[range.clone()]),
        None if request.range.is_none() => ("200 OK", &asset.data[..]),
        None => ("416 Range Not Satisfiable", &[][..]),
    };
    let scope = format!("{origin}/{}/", request.id);
    write!(
        writer,
        "HTTP/1.1 {status}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
         Access-Control-Allow-Origin: null\r\nCross-Origin-Resource-Policy: cross-origin\r\nAccept-Ranges: bytes\r\n\
         Content-Security-Policy: sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline' {scope}; \
         style-src 'unsafe-inline' {scope}; img-src data: blob: {scope}; media-src data: blob: {scope}; \
         font-src data: {scope}; connect-src {scope}; frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'\r\n",
        asset.mime_type,
        body.len()
    )?;
    if let Some(range) = range {
        write!(
            writer,
            "Content-Range: bytes {}-{}/{size}\r\n",
            range.start,
            range.end - 1
        )?;
    } else if request.range.is_some() {
        write!(writer, "Content-Range: bytes */{size}\r\n")?;
    }
    writer.write_all(b"Connection: close\r\n\r\n")?;
    if !request.head {
        writer.write_all(body)?;
    }
    Ok(())
}

/// Supports one precise byte interval, including open-ended and suffix requests.
fn byte_range(value: &str, size: usize) -> Option<Range<usize>> {
    let (first, last) = value.strip_prefix("bytes=")?.split_once('-')?;
    let last_byte = size.checked_sub(1)?;
    let (start, end) = if first.is_empty() {
        (size.saturating_sub(decimal(last)?), last_byte)
    } else if last.is_empty() {
        (decimal(first)?, last_byte)
    } else {
        (decimal(first)?, decimal(last)?.min(last_byte))
    };
    (start <= end).then_some(start..end + 1)
}

/// Refuses signs, whitespace and overflows in HTTP byte positions.
fn decimal(value: &str) -> Option<usize> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_preview_should_encode_names_and_reject_ambiguous_request_paths() {
        let id = "a".repeat(64);
        let encoded = encode_path("pages/été #1.html").unwrap();
        assert_eq!(encoded, "pages/%C3%A9t%C3%A9%20%231.html");
        let url = format!("/{id}/{encoded}?ignored");
        assert_eq!(
            parse_target(&url),
            Ok((id.as_str(), "pages/été #1.html".into()))
        );
        for path in [
            "../other",
            "%2e%2e/other",
            "a%2fb",
            "a%5Cb",
            "a%3Ab",
            "a%00b",
            "a%G1",
            "a%FF",
        ] {
            assert_eq!(
                parse_target(&format!("/{id}/{path}")),
                Err(Status::BadRequest),
                "{path}"
            );
        }
        assert_eq!(
            parse_target(&format!("http://example.test/{id}/a")),
            Err(Status::BadRequest)
        );
    }

    #[test]
    fn test_preview_should_require_one_loopback_host_and_reject_request_bodies() {
        let id = "a".repeat(64);
        let host = "127.0.0.1:1234";
        let request = |headers: &str| format!("GET /{id}/index.html HTTP/1.1\r\n{headers}\r\n");
        assert!(parse(request(&format!("Host: {host}\r\n")).as_bytes(), host).is_ok());
        for (headers, status) in [
            ("Host: example.test\r\n", Status::WrongHost),
            (
                "Host: 127.0.0.1:1234\r\nHost: 127.0.0.1:1234\r\n",
                Status::BadRequest,
            ),
            (
                "Host: 127.0.0.1:1234\r\nContent-Length: 1\r\n",
                Status::BadRequest,
            ),
            (
                "Host: 127.0.0.1:1234\r\nTransfer-Encoding: chunked\r\n",
                Status::BadRequest,
            ),
        ] {
            assert_eq!(parse(request(headers).as_bytes(), host).err(), Some(status));
        }
    }

    #[test]
    fn test_preview_should_resolve_only_single_satisfiable_byte_ranges() {
        for (value, expected) in [
            ("bytes=0-2", Some(0..3)),
            ("bytes=2-90", Some(2..5)),
            ("bytes=2-", Some(2..5)),
            ("bytes=-2", Some(3..5)),
            ("bytes=-20", Some(0..5)),
            ("bytes=-", None),
            ("bytes=-0", None),
            ("bytes=5-", None),
            ("bytes=1-0", None),
            ("bytes=0-1,2-3", None),
            ("bytes=18446744073709551616-", None),
        ] {
            assert_eq!(byte_range(value, 5), expected, "{value}");
        }
        assert_eq!(byte_range("bytes=0-", 0), None);
    }
}
