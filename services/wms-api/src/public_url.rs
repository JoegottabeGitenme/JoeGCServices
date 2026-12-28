//! Public base URL of this service, for the endpoint URLs advertised in
//! capabilities documents (WMS `OnlineResource` / `DCPType`, WMTS `ows:Get` /
//! `ResourceURL`).
//!
//! Capabilities-driven clients (QGIS, ArcGIS, GDAL) take the GetMap / GetTile
//! URL from the document, so it must be the address clients reach the service
//! at, not the address the process listens on.
//!
//! Resolution order:
//! 1. `PUBLIC_BASE_URL` (e.g. `https://weather.example.org` or
//!    `https://example.org/weather`), if set and valid;
//! 2. the request: RFC 7239 `Forwarded` (`proto=` / `host=`), then
//!    `X-Forwarded-Proto` / `X-Forwarded-Host`, then `Host`;
//! 3. `http://localhost:8080`.
//!
//! The result never ends with `/`; append `/wms`, `/wmts`, ... to it.
//!
//! Request headers are client-controlled. Values are therefore validated
//! (scheme `http`/`https`, host limited to hostname characters) and a document
//! built from them must never be cached for other clients: cache the document
//! with [`BASE_URL_PLACEHOLDER`] and call [`fill_base_url`] per request.
//!
//! `wave2:` `handlers/wmts.rs` still hard-codes `http://localhost:8080` in its
//! capabilities (`ows:Get xlink:href` and `ResourceURL template`). It must use
//! this same helper: take `HeaderMap` in the capabilities handlers, build the
//! document with [`BASE_URL_PLACEHOLDER`] before `set_wmts`, and return
//! `fill_base_url(&xml, &public_base_url(&headers))`.

use axum::http::HeaderMap;
use std::borrow::Cow;

/// Environment variable holding the public base URL.
pub const PUBLIC_BASE_URL_ENV: &str = "PUBLIC_BASE_URL";

/// Last-resort base URL (local development).
pub const DEFAULT_BASE_URL: &str = "http://localhost:8080";

/// Stand-in for the base URL inside a cached capabilities document.
///
/// It contains U+0001, which [`wms_protocol::xml_escape`] never lets through, so
/// no config, catalog or request text written into a document can collide with it.
pub const BASE_URL_PLACEHOLDER: &str = "\u{1}PUBLIC_BASE_URL\u{1}";

/// Longest accepted configured URL / forwarded host.
const MAX_LEN: usize = 255;

/// Public base URL for this request (see the module docs for the order).
pub fn public_base_url(headers: &HeaderMap) -> String {
    let configured = std::env::var(PUBLIC_BASE_URL_ENV).ok();
    resolve_public_base_url(configured.as_deref(), headers)
}

/// [`public_base_url`] with the configured value passed in (pure; testable).
pub fn resolve_public_base_url(configured: Option<&str>, headers: &HeaderMap) -> String {
    if let Some(url) = configured.and_then(normalize_configured) {
        return url;
    }
    if let Some(url) = from_headers(headers) {
        return url;
    }
    DEFAULT_BASE_URL.to_string()
}

/// Replace [`BASE_URL_PLACEHOLDER`] in a cached document with the (escaped)
/// base URL for the current request.
pub fn fill_base_url(xml: &str, base_url: &str) -> String {
    xml.replace(
        BASE_URL_PLACEHOLDER,
        wms_protocol::xml_escape(base_url).as_ref(),
    )
}

/// Validate and normalise a configured base URL: `http(s)://authority[/path]`,
/// no query/fragment/whitespace/markup, trailing slashes removed.
fn normalize_configured(raw: &str) -> Option<String> {
    let url = raw.trim().trim_end_matches('/');
    if url.is_empty() || url.len() > MAX_LEN {
        return None;
    }
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    if !is_valid_host(authority) {
        return None;
    }
    let path_ok = path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b'%'));
    if !path_ok {
        return None;
    }
    Some(url.to_string())
}

/// `host[:port]` made only of hostname characters (also covers `[v6]:port`).
fn is_valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= MAX_LEN
        && host.bytes().any(|b| b.is_ascii_alphanumeric())
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
}

fn valid_proto(proto: &str) -> Option<&'static str> {
    if proto.eq_ignore_ascii_case("https") {
        Some("https")
    } else if proto.eq_ignore_ascii_case("http") {
        Some("http")
    } else {
        None
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// First element of a comma-separated header value (the hop nearest the client).
fn first_element(value: &str) -> &str {
    value.split(',').next().unwrap_or("").trim()
}

/// `proto` and `host` of the first element of an RFC 7239 `Forwarded` header.
fn parse_forwarded(value: &str) -> (Option<Cow<'_, str>>, Option<Cow<'_, str>>) {
    let mut proto = None;
    let mut host = None;
    for pair in first_element(value).split(';') {
        let Some((key, val)) = pair.split_once('=') else {
            continue;
        };
        let val = val.trim().trim_matches('"');
        match key.trim().to_ascii_lowercase().as_str() {
            "proto" => proto = Some(Cow::Borrowed(val)),
            "host" => host = Some(Cow::Borrowed(val)),
            _ => {}
        }
    }
    (proto, host)
}

fn from_headers(headers: &HeaderMap) -> Option<String> {
    let (fwd_proto, fwd_host) = header_str(headers, "forwarded")
        .map(parse_forwarded)
        .unwrap_or((None, None));

    let host = fwd_host
        .as_deref()
        .or_else(|| header_str(headers, "x-forwarded-host").map(first_element))
        .or_else(|| header_str(headers, "host"))
        .filter(|h| is_valid_host(h))?;

    let proto = fwd_proto
        .as_deref()
        .and_then(valid_proto)
        .or_else(|| {
            header_str(headers, "x-forwarded-proto")
                .map(first_element)
                .and_then(valid_proto)
        })
        .unwrap_or("http");

    Some(format!("{}://{}", proto, host))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn configured_url_wins_and_is_normalised() {
        let h = headers(&[("host", "internal:8080"), ("x-forwarded-proto", "http")]);
        assert_eq!(
            resolve_public_base_url(Some("https://weather.example.org/"), &h),
            "https://weather.example.org"
        );
        assert_eq!(
            resolve_public_base_url(Some("  https://example.org/weather/api// "), &h),
            "https://example.org/weather/api"
        );
        assert_eq!(
            resolve_public_base_url(Some("http://10.0.0.5:8080"), &h),
            "http://10.0.0.5:8080"
        );
    }

    #[test]
    fn invalid_configured_url_falls_through_to_the_request() {
        let h = headers(&[("host", "example.org")]);
        for bad in [
            "",
            "   ",
            "example.org",
            "ftp://example.org",
            "https://",
            "https://exa mple.org",
            "https://example.org/?x=1",
            "https://example.org/\"><script>",
            "javascript:alert(1)",
        ] {
            assert_eq!(
                resolve_public_base_url(Some(bad), &h),
                "http://example.org",
                "{bad:?}"
            );
        }
    }

    #[test]
    fn forwarded_header_is_preferred_over_x_forwarded_and_host() {
        let h = headers(&[
            (
                "forwarded",
                "for=1.2.3.4;proto=https;host=\"a.example.org\", for=5.6.7.8;host=b",
            ),
            ("x-forwarded-proto", "http"),
            ("x-forwarded-host", "c.example.org"),
            ("host", "internal:8080"),
        ]);
        assert_eq!(resolve_public_base_url(None, &h), "https://a.example.org");
    }

    #[test]
    fn x_forwarded_headers_then_host() {
        let h = headers(&[
            ("x-forwarded-proto", "https, http"),
            ("x-forwarded-host", "weather.example.org, proxy.internal"),
            ("host", "internal:8080"),
        ]);
        assert_eq!(
            resolve_public_base_url(None, &h),
            "https://weather.example.org"
        );
        // proto from the proxy, host from Host
        let h = headers(&[("x-forwarded-proto", "HTTPS"), ("host", "example.org:8443")]);
        assert_eq!(
            resolve_public_base_url(None, &h),
            "https://example.org:8443"
        );
        // Host only: plain http
        let h = headers(&[("host", "example.org")]);
        assert_eq!(resolve_public_base_url(None, &h), "http://example.org");
        let h = headers(&[("host", "[::1]:8080")]);
        assert_eq!(resolve_public_base_url(None, &h), "http://[::1]:8080");
    }

    #[test]
    fn nothing_usable_falls_back_to_localhost() {
        assert_eq!(
            resolve_public_base_url(None, &HeaderMap::new()),
            DEFAULT_BASE_URL
        );
        // hostile header values are rejected, not reflected
        for bad_host in [
            "evil.example/\"><script>",
            "a b",
            "host?x=1",
            "user@host",
            "...",
            "",
        ] {
            let h = headers(&[("host", bad_host)]);
            assert_eq!(
                resolve_public_base_url(None, &h),
                DEFAULT_BASE_URL,
                "{bad_host:?}"
            );
        }
        // an unknown scheme is ignored (http assumed), never copied
        let h = headers(&[("x-forwarded-proto", "javascript"), ("host", "example.org")]);
        assert_eq!(resolve_public_base_url(None, &h), "http://example.org");
    }

    #[test]
    fn placeholder_is_filled_per_request_and_cannot_be_forged() {
        let cached = format!(
            r#"<a href="{0}/wms"/><b href="{0}/wms?"/>"#,
            BASE_URL_PLACEHOLDER
        );
        assert_eq!(
            fill_base_url(&cached, "https://example.org"),
            r#"<a href="https://example.org/wms"/><b href="https://example.org/wms?"/>"#
        );
        // text that went through xml_escape can never contain the placeholder
        let forged = wms_protocol::xml_escape(BASE_URL_PLACEHOLDER).into_owned();
        assert!(!forged.contains(BASE_URL_PLACEHOLDER));
        // the substituted value is escaped
        assert_eq!(
            fill_base_url(BASE_URL_PLACEHOLDER, "http://a/?x=1&y=2"),
            "http://a/?x=1&amp;y=2"
        );
    }
}
