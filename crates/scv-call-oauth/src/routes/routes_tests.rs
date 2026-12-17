//! Regression tests for issue #65 finding 3: forwarding headers on the
//! consent page must only be trusted from a loopback peer (the relay
//! tunnel / local proxy path); a direct client must not be able to spoof
//! the displayed IP.

use std::net::SocketAddr;

use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderValue};

use super::{build_redirect_url, client_ip, redirect_origin};

#[test]
fn redirect_appends_parameters_after_path_or_query_punctuation() {
    for (base, expected) in [
        ("https://example.org/cb&", "https://example.org/cb&?code=x"),
        (
            "https://example.org/cb?to=?",
            "https://example.org/cb?to=?&code=x",
        ),
        ("https://example.org/cb?", "https://example.org/cb?code=x"),
        (
            "https://example.org/cb?a=1&",
            "https://example.org/cb?a=1&code=x",
        ),
    ] {
        assert_eq!(build_redirect_url(base, &[("code", "x")]), expected);
    }
}

fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        headers.insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            HeaderValue::from_str(value).unwrap(),
        );
    }
    headers
}

fn peer(address: &str) -> ConnectInfo<SocketAddr> {
    ConnectInfo(address.parse().unwrap())
}

#[test]
fn client_ip_ignores_forwarding_headers_from_non_loopback_peer() {
    let headers = header_map(&[
        ("cf-connecting-ip", "198.51.100.7"),
        ("x-real-ip", "198.51.100.8"),
        ("x-forwarded-for", "198.51.100.9"),
    ]);
    assert_eq!(
        client_ip(&headers, Some(&peer("203.0.113.9:443"))),
        "203.0.113.9"
    );
}

#[test]
fn client_ip_ignores_forwarding_headers_without_peer() {
    let headers = header_map(&[("cf-connecting-ip", "198.51.100.7")]);
    assert_eq!(client_ip(&headers, None), "unknown");
}

#[test]
fn client_ip_trusts_forwarding_headers_from_loopback_peer() {
    let headers = header_map(&[("cf-connecting-ip", "198.51.100.7")]);
    assert_eq!(
        client_ip(&headers, Some(&peer("127.0.0.1:8787"))),
        "198.51.100.7"
    );
    let headers = header_map(&[("x-forwarded-for", "198.51.100.9, 10.0.0.1")]);
    assert_eq!(
        client_ip(&headers, Some(&peer("[::1]:8787"))),
        "198.51.100.9"
    );
}

#[test]
fn client_ip_rejects_non_ip_forwarding_header_from_loopback_peer() {
    let headers = header_map(&[("cf-connecting-ip", "not-an-ip")]);
    assert_eq!(
        client_ip(&headers, Some(&peer("127.0.0.1:8787"))),
        "127.0.0.1"
    );
}

#[test]
fn redirect_origin_keeps_scheme_host_and_port_only() {
    for (uri, expected) in [
        (
            "https://chatgpt.com/connector/oauth/cb?x=1",
            Some("https://chatgpt.com"),
        ),
        (
            "http://127.0.0.1:33418/callback",
            Some("http://127.0.0.1:33418"),
        ),
        ("http://[::1]:33418/cb", Some("http://[::1]:33418")),
        ("https://user@evil.example/cb", Some("https://evil.example")),
        ("https://example.com", Some("https://example.com")),
        ("javascript:alert(1)", None),
        ("https://exa mple.com/cb", None),
        ("https://example.com\\cb", None),
        ("//example.com/cb", None),
        ("", None),
    ] {
        assert_eq!(
            redirect_origin(uri).as_deref(),
            expected,
            "redirect_origin({uri:?})"
        );
    }
}
