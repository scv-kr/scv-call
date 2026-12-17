use crate::mcp_events::Subscription;
use anyhow::{Result, ensure};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
};
use hmac::{Hmac, Mac};
use reqwest::{Client, Url, redirect::Policy};
use serde_json::{Value, json};
use sha2::Sha256;
use std::{collections::BTreeMap, net::IpAddr, time::Duration};
use time::OffsetDateTime;

#[cfg(test)]
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
};

fn public(ip: IpAddr) -> bool {
    scv_call_core::routine::is_public_ip(ip)
}

pub(super) fn callback(raw: &str) -> Result<Url> {
    ensure!(
        raw.len() <= 2048
            && !raw
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    );
    let url = Url::parse(raw)?;
    ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.port() != Some(0)
    );
    let host = url
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("missing host"))?;
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        ensure!(public(ip));
    }
    Ok(url)
}

pub(super) fn key(secret: &str) -> Option<Vec<u8>> {
    let encoded = secret.strip_prefix("whsec_")?;
    if encoded.len() > 88 {
        return None;
    }
    [STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD]
        .iter()
        .find_map(|engine| engine.decode(encoded).ok())
        .filter(|bytes| (24..=64).contains(&bytes.len()))
}

fn signature(key: &[u8], message: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(message);
    format!("v1,{}", STANDARD.encode(mac.finalize().into_bytes()))
}

pub(crate) struct SendResponse {
    pub(crate) status: u16,
    pub(crate) body: Vec<u8>,
    pub(crate) body_too_large: bool,
}

#[cfg(test)]
#[derive(Clone)]
pub(crate) struct TestRequest {
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

#[cfg(test)]
pub(crate) type TestFuture = Pin<Box<dyn Future<Output = Result<SendResponse>> + Send>>;

#[cfg(test)]
type TestResponder = Arc<dyn Fn(TestRequest) -> TestFuture + Send + Sync>;

#[cfg(test)]
static TEST_RESPONDERS: OnceLock<Mutex<BTreeMap<String, TestResponder>>> = OnceLock::new();

#[cfg(test)]
pub(crate) fn install_responder(
    url: &str,
    responder: impl Fn(TestRequest) -> TestFuture + Send + Sync + 'static,
) {
    let key = callback(url).expect("test callback URL").to_string();
    TEST_RESPONDERS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .insert(key, Arc::new(responder));
}

#[cfg(test)]
fn test_responder(url: &str) -> Option<TestResponder> {
    TEST_RESPONDERS
        .get()?
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .get(url)
        .cloned()
}

#[cfg(test)]
static TEST_LOCAL_URLS: OnceLock<Mutex<BTreeMap<String, ()>>> = OnceLock::new();

#[cfg(test)]
fn allow_local_transport(url: &str) {
    let key = callback(url).expect("test callback URL").to_string();
    TEST_LOCAL_URLS
        .get_or_init(|| Mutex::new(BTreeMap::new()))
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .insert(key, ());
}

#[cfg(test)]
fn local_transport_allowed(url: &str) -> bool {
    TEST_LOCAL_URLS.get().is_some_and(|urls| {
        urls.lock()
            .unwrap_or_else(|err| err.into_inner())
            .contains_key(url)
    })
}

fn now_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

fn signature_headers(sub: &Subscription, id: &str, ts: &str, body: &str) -> Result<String> {
    let message = format!("{id}.{ts}.{body}");
    let current_key =
        key(&sub.secret).ok_or_else(|| anyhow::anyhow!("invalid subscription key"))?;
    let mut signatures = vec![signature(&current_key, message.as_bytes())];
    if let Some(old) = &sub.old
        && old.until > now_ms()
        && let Some(old_key) = key(&old.secret)
    {
        signatures.push(signature(&old_key, message.as_bytes()));
    }
    Ok(signatures.join(" "))
}

pub(super) async fn send(sub: &Subscription, id: &str, body: &str) -> Result<SendResponse> {
    let url = callback(&sub.url)?;
    let ts = OffsetDateTime::now_utc().unix_timestamp().to_string();
    let signed = signature_headers(sub, id, &ts, body)?;
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_string(), "application/json".to_string());
    headers.insert("webhook-id".to_string(), id.to_string());
    headers.insert("webhook-timestamp".to_string(), ts);
    headers.insert("webhook-signature".to_string(), signed);
    headers.insert("x-mcp-subscription-id".to_string(), sub.id.clone());
    #[cfg(test)]
    if let Some(responder) = test_responder(url.as_str()) {
        return responder(TestRequest {
            headers: headers.clone(),
            body: body.to_string(),
        })
        .await;
    }
    let host = url.host_str().unwrap().trim_matches(['[', ']']);
    let timeout = Duration::from_secs(12);
    let addresses: Vec<_> = tokio::time::timeout(
        timeout,
        tokio::net::lookup_host((host, url.port_or_known_default().unwrap())),
    )
    .await??
    .collect();
    let all_public = addresses.iter().all(|addr| public(addr.ip()));
    #[cfg(test)]
    let all_public = all_public || local_transport_allowed(url.as_str());
    ensure!(!addresses.is_empty() && all_public);
    let client = Client::builder()
        .no_proxy()
        .https_only(true)
        .redirect(Policy::none())
        .resolve_to_addrs(host, &addresses)
        .timeout(timeout)
        .build()?;
    let mut request = client.post(url).body(body.to_owned());
    for (name, value) in &headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let mut response = request.send().await.map_err(send_error)?;
    let status = response.status().as_u16();
    let mut body = Vec::new();
    let body_too_large = loop {
        if let Some(too_large) = absorb_body_chunk(&mut body, response.chunk().await) {
            break too_large;
        }
    };
    Ok(SendResponse {
        status,
        body,
        body_too_large,
    })
}

/// reqwest's error text names the full request URL, query included. The
/// callback URL can carry a token, and these errors reach stderr
/// (`verify`), so drop the URL; logs name only the host.
fn send_error(err: reqwest::Error) -> anyhow::Error {
    err.without_url().into()
}

const MAX_RESPONSE_BODY: usize = 16384;

/// Folds one body read into `bytes`; returns `Some(body_too_large)` once reading
/// stops. The status line has already arrived, so a body read failure (timeout,
/// reset) ends the body instead of turning the response into a send error: a 2xx
/// would otherwise be retried and delivered again. A partial body is kept, and
/// verification rejects it as invalid JSON (`challenge_failed`).
fn absorb_body_chunk<B: AsRef<[u8]>, E>(
    bytes: &mut Vec<u8>,
    next: std::result::Result<Option<B>, E>,
) -> Option<bool> {
    match next {
        Ok(Some(chunk)) => {
            let chunk = chunk.as_ref();
            if bytes.len() + chunk.len() > MAX_RESPONSE_BODY {
                return Some(true);
            }
            bytes.extend_from_slice(chunk);
            None
        }
        Ok(None) | Err(_) => Some(false),
    }
}

#[cfg(test)]
pub(crate) fn read_body_for_test(
    chunks: Vec<std::result::Result<Option<Vec<u8>>, String>>,
) -> (Vec<u8>, bool) {
    let mut bytes = Vec::new();
    for next in chunks {
        if let Some(too_large) = absorb_body_chunk(&mut bytes, next) {
            return (bytes, too_large);
        }
    }
    (bytes, false)
}

pub(super) async fn verify(sub: &Subscription) -> std::result::Result<(), String> {
    let challenge = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>());
    let body = json!({"type":"verification","challenge":challenge}).to_string();
    let id = format!("msg_verification_{:032x}", rand::random::<u128>());
    let response = send(sub, &id, &body).await.map_err(|err| {
        // The caller sees a fixed class only: the cause names hosts and
        // addresses the server resolved, which an assistant must not probe.
        eprintln!(
            "scv-call-wake: subscription verification failed: {}",
            crate::mcp_events::escape_control(&format!("{err:#}"))
        );
        let timed_out = err.chain().any(|cause| {
            cause.is::<tokio::time::error::Elapsed>()
                || cause
                    .downcast_ref::<reqwest::Error>()
                    .is_some_and(reqwest::Error::is_timeout)
        });
        if timed_out {
            "timeout"
        } else {
            "transport_error"
        }
        .to_string()
    })?;
    if (300..400).contains(&response.status) {
        return Err("redirect".to_string());
    }
    if !(200..300).contains(&response.status) {
        return Err("http_error".to_string());
    }
    if response.body_too_large {
        return Err("challenge_failed".to_string());
    }
    let echo: Value =
        serde_json::from_slice(&response.body).map_err(|_| "challenge_failed".to_string())?;
    if echo["challenge"] != challenge {
        return Err("challenge_failed".to_string());
    }
    Ok(())
}

#[cfg(test)]
#[path = "webhook_send_error_tests.rs"]
mod send_error_tests;
#[cfg(test)]
mod tests;
