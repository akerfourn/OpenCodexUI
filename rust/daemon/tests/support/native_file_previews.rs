use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use serde_json::{Value, json};

use super::{Fixture, link_directory, until_reply};

#[test]
fn test_native_preview_should_serve_unsaved_html_and_sandboxed_relative_media() {
    let mut fixture = Fixture::open();
    let directory = fixture.path.join("pages");
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("été #1.html"), "Saved").unwrap();
    fs::write(directory.join("sample.mp3"), b"0123456789").unwrap();

    let html = "<audio src='sample.mp3' controls></audio>";
    let preview = open(&mut fixture, "pages/été #1.html", html);
    let url = preview["url"].as_str().unwrap();
    assert!(url.ends_with("/pages/%C3%A9t%C3%A9%20%231.html"), "{url}");
    let (host, document) = split_url(url);
    let scope = format!("{}/", preview["id"].as_str().unwrap());
    let response = get(host, &document, "GET", "");
    response.expect("200 OK", html.as_bytes());
    assert!(
        response
            .headers
            .contains("Content-Type: text/html; charset=utf-8")
    );
    assert!(
        response
            .headers
            .contains("sandbox allow-scripts; default-src 'none'")
    );
    assert!(
        response
            .headers
            .contains(&format!("connect-src http://{host}/{scope}"))
    );
    assert!(
        response
            .headers
            .contains("Access-Control-Allow-Origin: null")
    );
    assert_eq!(
        fs::read_to_string(directory.join("été #1.html")).unwrap(),
        "Saved"
    );

    let media = format!("/{scope}pages/sample.mp3");
    let partial = get(host, &media, "GET", "Range: bytes=2-5\r\n");
    partial.expect("206 Partial Content", b"2345");
    assert!(partial.headers.contains("Content-Range: bytes 2-5/10"));
    assert!(partial.headers.contains("Content-Type: audio/mpeg"));
    let head = get(host, &media, "HEAD", "Range: bytes=-2\r\n");
    head.expect("206 Partial Content", b"");
    assert!(head.headers.contains("Content-Length: 2"));
    let impossible = get(host, &media, "GET", "Range: bytes=20-\r\n");
    impossible.expect("416 Range Not Satisfiable", b"");
    assert!(impossible.headers.contains("Content-Range: bytes */10"));

    let invalid = format!("/{scope}pages/%2e%2e/sample.mp3");
    get(host, &invalid, "GET", "").expect("400 Bad Request", b"");
    raw(
        host,
        &format!("GET {document} HTTP/1.1\r\nHost: elsewhere.invalid\r\n\r\n"),
    )
    .expect("421 Misdirected Request", b"");
    get(host, &document, "POST", "").expect("405 Method Not Allowed", b"");
    fixture.app.expect_clean_shutdown();
}

#[test]
fn test_native_preview_should_recheck_cached_link_grants_and_revoke_capabilities() {
    let mut fixture = Fixture::open();
    let outside = fixture.profile.0.join("external-preview");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("style.css"), b"body { color: red }").unwrap();
    link_directory(&fixture.path.join("external"), &outside);
    fs::write(fixture.path.join("index.html"), "Saved").unwrap();

    let preview = open(
        &mut fixture,
        "index.html",
        "<link rel=stylesheet href=external/style.css>",
    );
    let (host, document) = split_url(preview["url"].as_str().unwrap());
    let asset = format!("/{}/external/style.css", preview["id"].as_str().unwrap());
    get(host, &asset, "GET", "").expect("403 Forbidden", b"");
    let target = fixture.target("external");
    let link = fixture.file("workspaceFiles.linkAccess", &target);
    let granted = fixture.request(json!({
        "type":"workspaceFiles.setLinkAccess","target":target,
        "destination":link["value"]["destination"],"access":"readOnly"
    }));
    assert_eq!(granted["ok"], true, "{granted}");
    get(host, &asset, "GET", "").expect("200 OK", b"body { color: red }");
    let revoked = fixture.request(json!({
        "type":"workspaceFiles.setLinkAccess","target":target,
        "destination":link["value"]["destination"],"access":"denied"
    }));
    assert_eq!(revoked["ok"], true, "{revoked}");
    get(host, &asset, "GET", "").expect("403 Forbidden", b"");

    let closed = fixture.request(json!({"type":"filePreview.close","id":preview["id"]}));
    assert_eq!(closed, json!({"ok":true}));
    get(host, &document, "GET", "").expect("404 Not Found", b"");
    let preview = open(&mut fixture, "index.html", "New renderer");
    let (_, document) = split_url(preview["url"].as_str().unwrap());
    get(host, &document, "GET", "").expect("200 OK", b"New renderer");
    fixture.request_id += 1;
    fixture
        .app
        .call(fixture.request_id, "renderer.reset", Value::Null);
    let (reply, _) = until_reply(&fixture.app, fixture.request_id);
    assert_eq!(reply["ok"], true, "{reply}");
    get(host, &document, "GET", "").expect("404 Not Found", b"");

    // An incomplete header must not hold the daemon open after its desktop connection closes.
    let mut incomplete = TcpStream::connect(host).unwrap();
    incomplete.write_all(b"GET / HTTP/1.1\r\n").unwrap();
    fixture.app.expect_clean_shutdown();
    assert!(TcpStream::connect(host).is_err());
}

/// Opens the native preview through the ordinary desktop request envelope.
fn open(fixture: &mut Fixture, path: &str, content: &str) -> Value {
    fixture.request(json!({
        "type":"filePreview.open","target":fixture.target(path),"content":content
    }))
}

/// Keeps the test client on the exact address and origin-form path issued by the daemon.
fn split_url(url: &str) -> (&str, String) {
    let (host, path) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap();
    assert!(host.starts_with("127.0.0.1:"));
    (host, format!("/{path}"))
}

/// Requests the preview without a network service, proxy, or browser dependency.
fn get(host: &str, path: &str, method: &str, headers: &str) -> Response {
    raw(
        host,
        &format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n{headers}\r\n"),
    )
}

/// Reads complete loopback headers and body with a bounded wait.
fn raw(host: &str, request: &str) -> Response {
    let mut stream = TcpStream::connect(host).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap();
    let end = bytes
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    Response {
        headers: String::from_utf8(bytes[..end].to_vec()).unwrap(),
        body: bytes[end + 4..].to_vec(),
    }
}

struct Response {
    headers: String,
    body: Vec<u8>,
}

impl Response {
    /// Verifies the returned status and body together.
    fn expect(&self, status: &str, body: &[u8]) {
        assert!(
            self.headers.starts_with(&format!("HTTP/1.1 {status}\r\n")),
            "{}",
            self.headers
        );
        assert_eq!(self.body, body);
    }
}
