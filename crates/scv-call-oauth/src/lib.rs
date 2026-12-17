#![forbid(unsafe_code)]

mod routes;
mod store;

#[cfg(test)]
#[path = "csrf_tests.rs"]
mod csrf_tests;
#[cfg(test)]
#[path = "redirect_uri_port_tests.rs"]
mod redirect_uri_port_tests;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::RngCore;
use scv_call_core::FileStore;
use sha2::{Digest, Sha256};

use store::{AccessTokenRecord, OAuthData, OAuthFile};

pub use routes::router;

pub(crate) const DEFAULT_SCOPE: &str = "mcp";
pub(crate) const ACCESS_TOKEN_TTL_SECS: u64 = 86_400;
pub(crate) const REFRESH_TOKEN_TTL_SECS: u64 = 2_592_000;
pub(crate) const AUTHORIZATION_CODE_TTL_SECS: u64 = 180;
pub(crate) const CSRF_TTL_SECS: u64 = 600;
pub(crate) const MAX_REDIRECT_URIS: usize = 10;
pub(crate) const MAX_REDIRECT_URI_BYTES: usize = 2048;
pub(crate) const MAX_CSRF_TOKENS: usize = 1024;
pub(crate) const MAX_AUTHORIZATION_CODES: usize = 1024;
/// Rotating a refresh token mints a new pair each time; without a cap a
/// client refreshing in a loop grows oauth.json (rewritten whole on every
/// update) without bound for the family's 30-day life. Older access tokens
/// beyond this many per family are dropped; used refresh records are kept
/// for reuse detection up to the second cap.
pub(crate) const MAX_ACCESS_TOKENS_PER_FAMILY: usize = 16;
pub(crate) const MAX_USED_REFRESH_TOKENS_PER_FAMILY: usize = 64;

#[derive(Debug, Clone)]
pub struct OAuthConfig {
    pub public_base_url: String,
    pub store: Arc<FileStore>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal {
    pub assistant: scv_call_core::AssistantId,
    pub client_id: String,
}

pub struct OAuthState {
    pub(crate) base_url: String,
    pub(crate) resource: String,
    pub(crate) store: Arc<FileStore>,
    pub(crate) file: OAuthFile,
    /// Consent CSRF tokens by SHA-256 hash, with expiry. Memory only:
    /// persisting them let unauthenticated authorize requests force a
    /// whole-file rewrite and fsync of `oauth.json` per request. A
    /// restart only invalidates pending consent pages.
    pub(crate) csrf: Mutex<BTreeMap<String, u64>>,
}

#[derive(Debug)]
pub(crate) enum RegistrationError {
    Full,
    Server,
}

impl From<std::io::Error> for RegistrationError {
    fn from(_: std::io::Error) -> Self {
        Self::Server
    }
}

impl OAuthState {
    pub fn open(cfg: OAuthConfig) -> Result<Arc<OAuthState>> {
        let base_url = cfg.public_base_url.trim().trim_end_matches('/').to_string();
        let resource = format!("{base_url}/mcp");
        let state_dir = cfg.store.state_dir().to_path_buf();
        let file = OAuthFile::open(&state_dir)
            .with_context(|| format!("open oauth state in {}", state_dir.display()))?;
        Ok(Arc::new(OAuthState {
            base_url,
            resource,
            store: cfg.store,
            file,
            csrf: Mutex::new(BTreeMap::new()),
        }))
    }

    pub fn validate_bearer(&self, authorization: Option<&str>) -> Result<Option<Principal>> {
        let Some(token) = parse_bearer(authorization) else {
            return Ok(None);
        };
        let hash = sha256_hex(token);
        let now = now_unix();
        let Some(found) = self.file.read(|data| {
            let mut matched: Option<AccessTokenRecord> = None;
            for (stored_hash, record) in &data.access_tokens {
                if ct_eq(stored_hash.as_bytes(), hash.as_bytes()) {
                    matched = Some(record.clone());
                }
            }
            Ok(matched)
        })?
        else {
            return Ok(None);
        };
        if found.expires_at <= now
            || !found
                .scope
                .split_whitespace()
                .any(|scope| scope == DEFAULT_SCOPE)
            || found.resource != self.resource
            || !self.generation_matches(&found.assistant, found.secret_generation)?
        {
            return Ok(None);
        }
        Ok(Some(Principal {
            assistant: found.assistant,
            client_id: found.client_id,
        }))
    }

    fn generation_matches(&self, assistant: &str, generation: u64) -> Result<bool> {
        match self.store.assistant_secret_generation(assistant) {
            Ok(current) => Ok(current == generation),
            Err(scv_call_core::StoreError::UnknownAssistant(_)) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub fn www_authenticate(&self) -> String {
        format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
            self.base_url
        )
    }

    pub(crate) fn resolve_approval(
        &self,
        secret: &str,
    ) -> Result<Option<(scv_call_core::AssistantId, u64)>> {
        let Some(id) = self.store.resolve_assistant_secret(secret)? else {
            return Ok(None);
        };
        let generation = self.store.assistant_secret_generation(&id)?;
        if self.store.resolve_assistant_secret(secret)?.as_ref() != Some(&id) {
            return Ok(None);
        }
        Ok(Some((id, generation)))
    }

    pub(crate) fn get_client(
        &self,
        client_id: &str,
    ) -> std::io::Result<Option<store::ClientRecord>> {
        self.file
            .read(|data| Ok(data.clients.get(client_id).cloned()))
    }

    #[cfg(test)]
    pub(crate) fn register_client(
        &self,
        client_name: String,
        redirect_uris: Vec<String>,
        grant_types: Vec<String>,
        response_types: Vec<String>,
    ) -> Result<store::ClientRecord, RegistrationError> {
        self.register_client_with_auth_method(
            client_name,
            redirect_uris,
            grant_types,
            response_types,
            "none".to_string(),
        )
        .map(|(record, _)| record)
    }

    pub(crate) fn register_client_with_auth_method(
        &self,
        client_name: String,
        redirect_uris: Vec<String>,
        grant_types: Vec<String>,
        response_types: Vec<String>,
        token_endpoint_auth_method: String,
    ) -> Result<(store::ClientRecord, Option<String>), RegistrationError> {
        self.file.try_update(|data| {
            let issued_at = now_unix();
            if !data.reserve_client_slot(issued_at) {
                return Err(RegistrationError::Full);
            }
            let client_secret =
                (token_endpoint_auth_method != "none").then(|| random_token("", 32));
            let client_secret_hash = client_secret.as_deref().map(sha256_hex);
            for _ in 0..5 {
                let client_id = random_token("dcr_", 24);
                if let std::collections::btree_map::Entry::Vacant(slot) =
                    data.clients.entry(client_id)
                {
                    let record = store::ClientRecord {
                        client_id: slot.key().clone(),
                        client_name,
                        redirect_uris,
                        grant_types,
                        response_types,
                        token_endpoint_auth_method,
                        client_secret_hash,
                        issued_at,
                        ever_issued_tokens: false,
                    };
                    slot.insert(record.clone());
                    return Ok((record, client_secret));
                }
            }
            Err(RegistrationError::Server)
        })
    }

    pub(crate) fn issue_csrf(&self) -> String {
        let token = random_token("", 32);
        let hash = sha256_hex(&token);
        let now = now_unix();
        let mut csrf = self.csrf.lock().unwrap_or_else(|p| p.into_inner());
        csrf.retain(|_, expires_at| *expires_at > now);
        insert_csrf(&mut csrf, hash, now + CSRF_TTL_SECS);
        token
    }

    pub(crate) fn consume_csrf(&self, token: &str) -> bool {
        if token.is_empty() || token.len() > 512 {
            return false;
        }
        let hash = sha256_hex(token);
        let now = now_unix();
        let mut csrf = self.csrf.lock().unwrap_or_else(|p| p.into_inner());
        csrf.retain(|_, expires_at| *expires_at > now);
        csrf.remove(&hash).is_some()
    }

    pub(crate) fn issue_code(&self, input: NewCode<'_>) -> std::io::Result<String> {
        let raw = random_token("scv_call_code_", 32);
        let hash = sha256_hex(&raw);
        let expires_at = now_unix() + AUTHORIZATION_CODE_TTL_SECS;
        let record = store::CodeRecord {
            assistant: input.assistant.to_string(),
            secret_generation: input.secret_generation,
            client_id: input.client_id.to_string(),
            redirect_uri: input.redirect_uri.to_string(),
            code_challenge: input.code_challenge.to_string(),
            scope: input.scope.to_string(),
            resource: input.resource.to_string(),
            expires_at,
        };
        self.file.update(move |data| {
            while data.codes.len() >= MAX_AUTHORIZATION_CODES && !data.codes.contains_key(&hash) {
                let Some(oldest) = data
                    .codes
                    .iter()
                    .min_by_key(|(_, record)| record.expires_at)
                    .map(|(hash, _)| hash.clone())
                else {
                    break;
                };
                data.codes.remove(&oldest);
            }
            data.codes.insert(hash, record);
            Ok(())
        })?;
        Ok(raw)
    }

    pub(crate) fn exchange_authorization_code(
        &self,
        client_id: &str,
        code: &str,
        redirect_uri: &str,
        code_verifier: &str,
        resource: Option<&str>,
    ) -> Result<TokenPairResponse, OAuthError> {
        if client_id.is_empty()
            || code.is_empty()
            || redirect_uri.is_empty()
            || code_verifier.is_empty()
        {
            return Err(OAuthError::InvalidRequest);
        }
        let code_hash = sha256_hex(code);
        let now = now_unix();
        let expected_resource = self.resource.clone();
        let computed_challenge = if is_valid_pkce_verifier(code_verifier) {
            Some(pkce_s256(code_verifier))
        } else {
            None
        };
        enum Outcome {
            Tokens(TokenPairResponse),
            Error(OAuthError),
        }
        let outcome = self
            .file
            .update(|data| {
                let Some(record) = data.codes.remove(&code_hash) else {
                    return Ok(Outcome::Error(OAuthError::InvalidGrant));
                };
                if record.client_id != client_id || record.expires_at <= now {
                    return Ok(Outcome::Error(OAuthError::InvalidGrant));
                }
                let Some(client) = data.clients.get(client_id) else {
                    return Ok(Outcome::Error(OAuthError::InvalidClient));
                };
                if !client
                    .grant_types
                    .iter()
                    .any(|grant| grant == "authorization_code")
                {
                    return Ok(Outcome::Error(OAuthError::UnauthorizedClient));
                }
                if record.redirect_uri != redirect_uri {
                    return Ok(Outcome::Error(OAuthError::InvalidGrant));
                }
                if let Some(requested) = resource
                    && (requested.is_empty()
                        || requested.trim_end_matches('/') != record.resource.as_str())
                {
                    return Ok(Outcome::Error(OAuthError::InvalidTarget));
                }
                if record.resource != expected_resource {
                    return Ok(Outcome::Error(OAuthError::InvalidGrant));
                }
                let Some(challenge) = computed_challenge.as_deref() else {
                    return Ok(Outcome::Error(OAuthError::InvalidGrant));
                };
                if !ct_eq(challenge.as_bytes(), record.code_challenge.as_bytes()) {
                    return Ok(Outcome::Error(OAuthError::InvalidGrant));
                }
                if !self
                    .generation_matches(&record.assistant, record.secret_generation)
                    .map_err(std::io::Error::other)?
                {
                    return Ok(Outcome::Error(OAuthError::InvalidGrant));
                }
                let pair = issue_pair(
                    data,
                    (&record.assistant, record.secret_generation),
                    &record.client_id,
                    &record.scope,
                    &record.resource,
                    None,
                    now,
                );
                Ok(Outcome::Tokens(pair))
            })
            .map_err(|_| OAuthError::ServerError)?;
        match outcome {
            Outcome::Tokens(pair) => Ok(pair),
            Outcome::Error(error) => Err(error),
        }
    }

    pub(crate) fn exchange_refresh_token(
        &self,
        client_id: &str,
        refresh_token: &str,
        resource: Option<&str>,
    ) -> Result<TokenPairResponse, OAuthError> {
        if client_id.is_empty() || refresh_token.is_empty() {
            return Err(OAuthError::InvalidRequest);
        }
        let token_hash = sha256_hex(refresh_token);
        let now = now_unix();
        enum Outcome {
            Tokens(TokenPairResponse),
            Error(OAuthError),
        }
        let outcome = self
            .file
            .update(|data| {
                let Some(record) = data.refresh_tokens.get(&token_hash).cloned() else {
                    return Ok(Outcome::Error(OAuthError::InvalidGrant));
                };
                // Reuse detection first: a spent token presented again
                // revokes the family even when the presenter names the
                // wrong client, the token has since expired, or the
                // server resource changed; otherwise the family's live
                // access tokens survive a detected replay.
                if record.used {
                    revoke_family(data, &record.family);
                    return Ok(Outcome::Error(OAuthError::InvalidGrant));
                }
                if record.client_id != client_id
                    || record.expires_at <= now
                    || record.resource != self.resource
                {
                    return Ok(Outcome::Error(OAuthError::InvalidGrant));
                }
                let Some(client) = data.clients.get(client_id) else {
                    return Ok(Outcome::Error(OAuthError::InvalidGrant));
                };
                if !client
                    .grant_types
                    .iter()
                    .any(|grant| grant == "refresh_token")
                {
                    return Ok(Outcome::Error(OAuthError::UnauthorizedClient));
                }
                if let Some(requested) = resource
                    && (requested.is_empty()
                        || requested.trim_end_matches('/') != record.resource.as_str())
                {
                    return Ok(Outcome::Error(OAuthError::InvalidTarget));
                }
                if !self
                    .generation_matches(&record.assistant, record.secret_generation)
                    .map_err(std::io::Error::other)?
                {
                    return Ok(Outcome::Error(OAuthError::InvalidGrant));
                }
                if let Some(existing) = data.refresh_tokens.get_mut(&token_hash) {
                    existing.used = true;
                }
                let pair = issue_pair(
                    data,
                    (&record.assistant, record.secret_generation),
                    &record.client_id,
                    &record.scope,
                    &record.resource,
                    Some((record.family.as_str(), record.expires_at)),
                    now,
                );
                Ok(Outcome::Tokens(pair))
            })
            .map_err(|_| OAuthError::ServerError)?;
        match outcome {
            Outcome::Tokens(pair) => Ok(pair),
            Outcome::Error(error) => Err(error),
        }
    }
}

/// Insert a CSRF token, evicting earliest-expiring entries first so the
/// token just issued is never the one dropped when many entries share an
/// expiry second (min_by_key would otherwise pick by hash order).
pub(crate) fn insert_csrf(csrf: &mut BTreeMap<String, u64>, hash: String, expires_at: u64) {
    while csrf.len() >= MAX_CSRF_TOKENS && !csrf.contains_key(&hash) {
        let Some(oldest) = csrf
            .iter()
            .min_by_key(|(_, expiry)| *expiry)
            .map(|(hash, _)| hash.clone())
        else {
            break;
        };
        csrf.remove(&oldest);
    }
    csrf.insert(hash, expires_at);
}

pub(crate) struct NewCode<'a> {
    pub assistant: &'a str,
    pub secret_generation: u64,
    pub client_id: &'a str,
    pub redirect_uri: &'a str,
    pub code_challenge: &'a str,
    pub scope: &'a str,
    pub resource: &'a str,
}

#[derive(Debug)]
pub(crate) struct TokenPairResponse {
    pub access_token: String,
    pub token_type: &'static str,
    pub expires_in: u64,
    pub refresh_token: String,
    pub scope: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OAuthError {
    InvalidClient,
    InvalidGrant,
    InvalidRequest,
    InvalidTarget,
    UnauthorizedClient,
    ServerError,
}

impl OAuthError {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::InvalidClient => "invalid_client",
            Self::InvalidGrant => "invalid_grant",
            Self::InvalidRequest => "invalid_request",
            Self::InvalidTarget => "invalid_target",
            Self::UnauthorizedClient => "unauthorized_client",
            Self::ServerError => "server_error",
        }
    }

    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::InvalidClient => "Unknown client",
            Self::InvalidGrant => "Invalid or expired grant",
            Self::InvalidRequest => "Invalid request",
            Self::InvalidTarget => "Invalid resource target",
            Self::UnauthorizedClient => "Client is not authorized for this grant type",
            Self::ServerError => "Internal OAuth error",
        }
    }

    pub(crate) fn status_code(self) -> axum::http::StatusCode {
        match self {
            Self::ServerError => axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            _ => axum::http::StatusCode::BAD_REQUEST,
        }
    }
}

fn issue_pair(
    data: &mut OAuthData,
    (assistant, secret_generation): (&str, u64),
    client_id: &str,
    scope: &str,
    resource: &str,
    existing_family: Option<(&str, u64)>,
    now: u64,
) -> TokenPairResponse {
    if let Some(client) = data.clients.get_mut(client_id) {
        client.ever_issued_tokens = true;
    }
    let (family, refresh_expires_at) = match existing_family {
        Some((family, expires_at)) => (family.to_string(), expires_at),
        None => (random_token("fam_", 16), now + REFRESH_TOKEN_TTL_SECS),
    };
    // A refresh shortly before the family expires must not mint an access
    // token that outlives the family (and its reuse-detection records).
    let access_expires_at = (now + ACCESS_TOKEN_TTL_SECS).min(refresh_expires_at);
    let access_raw = random_token("scv_call_at_", 32);
    let refresh_raw = random_token("scv_call_rt_", 48);
    let access_hash = sha256_hex(&access_raw);
    data.access_tokens.insert(
        access_hash.clone(),
        AccessTokenRecord {
            assistant: assistant.to_string(),
            secret_generation,
            client_id: client_id.to_string(),
            scope: scope.to_string(),
            family: family.clone(),
            resource: resource.to_string(),
            expires_at: access_expires_at,
        },
    );
    let refresh_hash = sha256_hex(&refresh_raw);
    data.refresh_tokens.insert(
        refresh_hash.clone(),
        store::RefreshTokenRecord {
            assistant: assistant.to_string(),
            secret_generation,
            client_id: client_id.to_string(),
            scope: scope.to_string(),
            family: family.clone(),
            resource: resource.to_string(),
            expires_at: refresh_expires_at,
            used: false,
        },
    );
    cap_family_tokens(data, &family, &access_hash);
    TokenPairResponse {
        access_token: access_raw,
        token_type: "Bearer",
        expires_in: access_expires_at.saturating_sub(now),
        refresh_token: refresh_raw,
        scope: scope.to_string(),
    }
}

/// Bound per-family token records (see the MAX_*_PER_FAMILY constants).
/// The just-issued access token is never evicted; used refresh records
/// beyond the cap go in hash order, which only narrows the reuse-detection
/// window for very old tokens.
fn cap_family_tokens(data: &mut OAuthData, family: &str, keep_access_hash: &str) {
    let mut access: Vec<(u64, String)> = data
        .access_tokens
        .iter()
        .filter(|(_, token)| token.family == family)
        .map(|(hash, token)| (token.expires_at, hash.clone()))
        .collect();
    access.sort_unstable();
    let mut excess = access.len().saturating_sub(MAX_ACCESS_TOKENS_PER_FAMILY);
    for (_, hash) in access {
        if excess == 0 {
            break;
        }
        if hash != keep_access_hash {
            data.access_tokens.remove(&hash);
            excess -= 1;
        }
    }
    let used: Vec<String> = data
        .refresh_tokens
        .iter()
        .filter(|(_, token)| token.family == family && token.used)
        .map(|(hash, _)| hash.clone())
        .collect();
    let excess = used
        .len()
        .saturating_sub(MAX_USED_REFRESH_TOKENS_PER_FAMILY);
    for hash in used.into_iter().take(excess) {
        data.refresh_tokens.remove(&hash);
    }
}

fn revoke_family(data: &mut OAuthData, family: &str) {
    data.access_tokens.retain(|_, token| token.family != family);
    data.refresh_tokens
        .retain(|_, token| token.family != family);
}

pub(crate) fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// `prefix` plus `len` CSPRNG bytes, base64url without padding.
pub fn random_token(prefix: &str, len: usize) -> String {
    let mut bytes = vec![0u8; len];
    let mut rng = rand::rngs::OsRng;
    rng.fill_bytes(&mut bytes);
    format!("{prefix}{}", URL_SAFE_NO_PAD.encode(bytes))
}

pub(crate) fn sha256_hex(input: &str) -> String {
    use std::fmt::Write as _;

    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(64);
    for &byte in digest.iter() {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub(crate) fn pkce_s256(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

pub(crate) fn ct_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        difference |= a ^ b;
    }
    difference == 0
}

pub(crate) fn parse_bearer(authorization: Option<&str>) -> Option<&str> {
    let value = authorization?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() || token.len() > 512 {
        return None;
    }
    if token
        .bytes()
        .any(|byte| byte <= 0x20 || byte >= 0x7f || byte == b',')
    {
        return None;
    }
    Some(token)
}

pub(crate) fn is_valid_s256_challenge(challenge: &str) -> bool {
    challenge.len() == 43
        && challenge
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

pub(crate) fn is_valid_pkce_verifier(verifier: &str) -> bool {
    (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~'))
}

pub(crate) fn resource_matches(provided: Option<&str>, expected: &str) -> bool {
    match provided {
        None => true,
        Some(value) => !value.is_empty() && value.trim_end_matches('/') == expected,
    }
}

pub(crate) fn is_valid_redirect_uri(uri: &str) -> bool {
    if uri.is_empty() || uri.len() > MAX_REDIRECT_URI_BYTES {
        return false;
    }
    if uri.bytes().any(|byte| {
        byte <= 0x20 || byte >= 0x7f || matches!(byte, b'\\' | b'#' | b'"' | b'\'' | b'<' | b'>')
    }) {
        return false;
    }
    let Some((scheme, rest)) = uri.split_once("://") else {
        return false;
    };
    let scheme_is_https = scheme.eq_ignore_ascii_case("https");
    let scheme_is_http = scheme.eq_ignore_ascii_case("http");
    if (!scheme_is_https && !scheme_is_http) || rest.is_empty() {
        return false;
    }
    let authority_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host: &str = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((inside, tail)) = bracketed.split_once(']') else {
            return false;
        };
        if inside.is_empty()
            || !inside
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b':' || byte == b'.')
            || inside.parse::<std::net::Ipv6Addr>().is_err()
        {
            return false;
        }
        if !tail.is_empty() {
            let Some(port) = tail.strip_prefix(':') else {
                return false;
            };
            if !valid_port(port) {
                return false;
            }
        }
        if !scheme_is_https
            && !inside
                .parse::<std::net::Ipv6Addr>()
                .is_ok_and(|addr| addr.is_loopback())
        {
            return false;
        }
        inside
    } else {
        let (parsed_host, port) = match authority.rsplit_once(':') {
            Some((parsed_host, port)) => (parsed_host, Some(port)),
            None => (authority, None),
        };
        if let Some(port) = port
            && !valid_port(port)
        {
            return false;
        }
        if parsed_host.is_empty() || parsed_host.contains(':') || parsed_host.len() > 255 {
            return false;
        }
        if !parsed_host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'.')
        {
            return false;
        }
        // A single trailing dot (FQDN root) is fine; empty labels
        // elsewhere ("a..b", ".example.com") and labels over 63 bytes
        // are not valid host names.
        let labels_host = parsed_host.strip_suffix('.').unwrap_or(parsed_host);
        if labels_host
            .split('.')
            .any(|label| label.is_empty() || label.len() > 63)
        {
            return false;
        }
        parsed_host
    };
    if scheme_is_https {
        true
    } else {
        host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::Ipv4Addr>()
                .is_ok_and(|addr| addr.is_loopback())
            || host
                .parse::<std::net::Ipv6Addr>()
                .is_ok_and(|addr| addr.is_loopback())
    }
}

fn valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<u16>().is_ok_and(|value| value > 0)
}
