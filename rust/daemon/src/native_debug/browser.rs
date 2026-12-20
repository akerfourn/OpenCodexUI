use std::io;
use std::time::Duration;

use serde_json::Value;

use crate::application_wire::invalid;

/// Requires exactly one matching Chrome page over the explicit loopback port.
pub(super) fn check(port: u16, url_filter: &str) -> io::Result<()> {
    let agent = ureq::Agent::config_builder()
        .proxy(None)
        .timeout_global(Some(Duration::from_secs(5)))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .new_agent();
    let mut response = agent
        .get(format!("http://127.0.0.1:{port}/json/list"))
        .call()
        .map_err(io::Error::other)?;
    if response.status() != 200 {
        return Err(invalid(&format!(
            "Browser discovery failed (HTTP {}).",
            response.status().as_u16()
        )));
    }
    let body = response
        .body_mut()
        .with_config()
        .limit(1024 * 1024)
        .read_to_vec()
        .map_err(io::Error::other)?;
    let list: Value = serde_json::from_slice(&body).map_err(io::Error::other)?;
    let list = list
        .as_array()
        .ok_or_else(|| invalid("Invalid browser target list."))?;
    let count = list
        .iter()
        .filter(|page| {
            page["type"] == "page"
                && page["url"]
                    .as_str()
                    .is_some_and(|url| matches(url_filter, url))
        })
        .count();
    if count != 1 {
        return Err(invalid(&format!(
            "The browser URL filter matches {count} pages; identify exactly one target."
        )));
    }
    Ok(())
}

/// Matches the complete URL with literal components and the supported asterisk wildcard.
fn matches(filter: &str, address: &str) -> bool {
    let Some((head, patterns)) = filter.split_once('*') else {
        return filter == address;
    };
    let Some(mut tail) = address.strip_prefix(head) else {
        return false;
    };
    let mut parts = patterns.split('*').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return tail.ends_with(part);
        }
        let Some((_, rest)) = tail.split_once(part) else {
            return false;
        };
        tail = rest;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_browser_filter_should_match_literal_url_segments_with_wildcards() {
        assert!(matches(
            "http://127.0.0.1:*/docs?id=*",
            "http://127.0.0.1:8020/docs?id=123"
        ));
        assert!(matches(
            "http://localhost/**/done",
            "http://localhost/site/done"
        ));
        assert!(!matches(
            "http://127.0.0.1:*/docs?id=*",
            "http://example.invalid:8020/docs?id=123"
        ));
        assert!(!matches(
            "http://localhost/*/done",
            "http://localhost/site/done#partial"
        ));
    }
}
