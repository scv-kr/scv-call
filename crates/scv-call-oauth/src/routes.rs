use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use crate::store;
use crate::{
    DEFAULT_SCOPE, MAX_REDIRECT_URI_BYTES, MAX_REDIRECT_URIS, NewCode, OAuthError, OAuthState,
    TokenPairResponse, ct_eq, is_valid_redirect_uri, is_valid_s256_challenge, resource_matches,
    sha256_hex,
};

#[cfg(test)]
mod routes_tests;

const MSG_KEY_MISMATCH: &str = "The approval key does not match.";
const MSG_REQUEST_EXPIRED: &str =
    "The request expired. Restart the connection from your MCP client.";
const MSG_CLIENT_REREGISTER: &str =
    "The client must register again. Restart the connection from your MCP client.";
const MSG_SERVER_ERROR: &str = "A server error prevented the request from being processed.";
const MAX_OAUTH_BODY_BYTES: usize = 64 * 1024;
const MAX_CLIENT_METADATA_BYTES: usize = 8 * 1024;

pub fn router(state: Arc<OAuthState>) -> Router {
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server_metadata),
        )
        .route(
            "/oauth/register",
            post(register_client).layer(axum::middleware::map_response(map_register_rejection)),
        )
        .route("/oauth/authorize", get(authorize_get).post(authorize_post))
        .route("/oauth/token", post(token))
        .with_state(state)
        .layer(DefaultBodyLimit::max(MAX_OAUTH_BODY_BYTES))
}

async fn map_register_rejection(response: Response) -> Response {
    if response.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Registration body exceeds 64 KiB",
        );
    }
    response
}

async fn protected_resource_metadata(State(state): State<Arc<OAuthState>>) -> Response {
    json_response(
        StatusCode::OK,
        json!({
            "resource": state.resource,
            "authorization_servers": [state.base_url],
            "bearer_methods_supported": ["header"],
            "scopes_supported": [DEFAULT_SCOPE],
        }),
    )
}

async fn authorization_server_metadata(State(state): State<Arc<OAuthState>>) -> Response {
    let base = &state.base_url;
    json_response(
        StatusCode::OK,
        json!({
            "issuer": base,
            "authorization_endpoint": format!("{base}/oauth/authorize"),
            "token_endpoint": format!("{base}/oauth/token"),
            "registration_endpoint": format!("{base}/oauth/register"),
            "response_types_supported": ["code"],
            "response_modes_supported": ["query"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "token_endpoint_auth_methods_supported": [
                "none",
                "client_secret_post",
                "client_secret_basic"
            ],
            "code_challenge_methods_supported": ["S256"],
            "scopes_supported": [DEFAULT_SCOPE],
            "authorization_response_iss_parameter_supported": true,
        }),
    )
}

pub(crate) async fn register_client(State(state): State<Arc<OAuthState>>, body: Bytes) -> Response {
    if body.len() > MAX_OAUTH_BODY_BYTES {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Registration body exceeds 64 KiB",
        );
    }
    let Ok(value) = serde_json::from_slice::<Value>(&body) else {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Invalid JSON body",
        );
    };
    let Some(object) = value.as_object() else {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Registration body must be a JSON object",
        );
    };
    let Some(uris_value) = object.get("redirect_uris").and_then(Value::as_array) else {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "redirect_uris must be a non-empty array",
        );
    };
    if uris_value.is_empty() {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "Register one to ten redirect URIs",
        );
    }
    if uris_value.len() > MAX_REDIRECT_URIS {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Register one to ten redirect URIs",
        );
    }
    let mut redirect_uris = Vec::with_capacity(uris_value.len());
    for item in uris_value {
        let Some(uri) = item.as_str() else {
            return oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_redirect_uri",
                "Each redirect_uri must be a string",
            );
        };
        if uri.len() > MAX_REDIRECT_URI_BYTES {
            return oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_client_metadata",
                "Each redirect_uri must be at most 2048 bytes",
            );
        }
        if !is_valid_redirect_uri(uri) {
            return oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_redirect_uri",
                "Redirect URIs must be https or loopback http",
            );
        }
        redirect_uris.push(uri.to_string());
    }
    let token_endpoint_auth_method = match object.get("token_endpoint_auth_method") {
        None => "none",
        Some(value) => match value.as_str() {
            Some("none") => "none",
            Some("client_secret_post") => "client_secret_post",
            Some("client_secret_basic") => "client_secret_basic",
            _ => {
                return oauth_error_json(
                    StatusCode::BAD_REQUEST,
                    "invalid_client_metadata",
                    "Unsupported token_endpoint_auth_method",
                );
            }
        },
    };
    let grant_types = match object.get("grant_types") {
        None => vec![
            "authorization_code".to_string(),
            "refresh_token".to_string(),
        ],
        Some(value) => match parse_string_list(value, &["authorization_code", "refresh_token"]) {
            Some(list) => list,
            None => {
                return oauth_error_json(
                    StatusCode::BAD_REQUEST,
                    "invalid_client_metadata",
                    "Unsupported grant_types",
                );
            }
        },
    };
    let response_types = match object.get("response_types") {
        None => vec!["code".to_string()],
        Some(value) => match parse_string_list(value, &["code"]) {
            Some(list) => list,
            None => {
                return oauth_error_json(
                    StatusCode::BAD_REQUEST,
                    "invalid_client_metadata",
                    "Unsupported response_types",
                );
            }
        },
    };
    let client_name = match object.get("client_name") {
        None | Some(Value::Null) => "MCP Client".to_string(),
        Some(Value::String(name)) => {
            if name.chars().any(is_disallowed_client_name_char) {
                return oauth_error_json(
                    StatusCode::BAD_REQUEST,
                    "invalid_client_metadata",
                    "client_name contains disallowed control or bidi characters",
                );
            }
            let trimmed = name.trim();
            if trimmed.is_empty() {
                "MCP Client".to_string()
            } else {
                trimmed.chars().take(120).collect()
            }
        }
        Some(_) => {
            return oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_client_metadata",
                "client_name must be a string",
            );
        }
    };
    if client_metadata_bytes(&client_name, &redirect_uris, &grant_types, &response_types)
        > MAX_CLIENT_METADATA_BYTES
    {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_client_metadata",
            "Client metadata exceeds 8 KiB",
        );
    }
    match tokio::task::spawn_blocking(move || {
        state.register_client_with_auth_method(
            client_name,
            redirect_uris,
            grant_types,
            response_types,
            token_endpoint_auth_method.to_string(),
        )
    })
    .await
    {
        Ok(Ok((client, client_secret))) => {
            let mut body = json!({
                "client_id": client.client_id,
                "client_name": client.client_name,
                "redirect_uris": client.redirect_uris,
                "grant_types": client.grant_types,
                "response_types": client.response_types,
                "token_endpoint_auth_method": client.token_endpoint_auth_method,
                "client_id_issued_at": client.issued_at,
            });
            if let Some(client_secret) = client_secret {
                body["client_secret"] = json!(client_secret);
                body["client_secret_expires_at"] = json!(0);
            }
            json_response(StatusCode::CREATED, body)
        }
        Ok(Err(crate::RegistrationError::Full)) => oauth_error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "OAuth client registration limit reached",
        ),
        Ok(Err(crate::RegistrationError::Server)) | Err(_) => oauth_error_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "Could not register client",
        ),
    }
}

fn parse_string_list(value: &Value, allowed: &[&str]) -> Option<Vec<String>> {
    let items = value.as_array()?;
    if items.is_empty() || items.len() > allowed.len() {
        return None;
    }
    let mut out: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let text = item.as_str()?;
        if !allowed.contains(&text) || out.iter().any(|existing| existing.as_str() == text) {
            return None;
        }
        out.push(text.to_string());
    }
    Some(out)
}

fn client_metadata_bytes(
    client_name: &str,
    redirect_uris: &[String],
    grant_types: &[String],
    response_types: &[String],
) -> usize {
    let mut total = client_name.len();
    for value in redirect_uris
        .iter()
        .chain(grant_types.iter())
        .chain(response_types.iter())
    {
        total = total.saturating_add(value.len());
    }
    total
}

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}' | '\u{200E}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

fn is_disallowed_client_name_char(ch: char) -> bool {
    ch.is_control() || is_bidi_control(ch) || matches!(ch, '\u{2028}' | '\u{2029}')
}

fn sanitize_client_name_for_display(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if is_disallowed_client_name_char(ch) {
                '\u{FFFD}'
            } else {
                ch
            }
        })
        .collect()
}

struct AuthorizeRequest {
    client: store::ClientRecord,
    client_id: String,
    redirect_uri: String,
    state: Option<String>,
    scope: String,
    code_challenge: String,
    resource: String,
}

/// A request that fails validation is the client's error, except when the
/// client store could not be read: that is the server's.
fn authorize_error_page(message: &str) -> Response {
    let status = if message == MSG_SERVER_ERROR {
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        StatusCode::BAD_REQUEST
    };
    html_page(
        status,
        "Approve the scv-call connection",
        &format!("<p class=\"error\">{}</p>", html_escape(message)),
    )
}

fn validate_authorize_request(
    state: &OAuthState,
    params: &HashMap<String, String>,
) -> Result<AuthorizeRequest, &'static str> {
    let client_id = params
        .get("client_id")
        .filter(|value| !value.is_empty())
        .ok_or(MSG_REQUEST_EXPIRED)?;
    let redirect_uri = params
        .get("redirect_uri")
        .filter(|value| !value.is_empty())
        .ok_or(MSG_REQUEST_EXPIRED)?;
    if params.get("response_type").map(String::as_str) != Some("code") {
        return Err(MSG_REQUEST_EXPIRED);
    }
    if params.get("code_challenge_method").map(String::as_str) != Some("S256") {
        return Err(MSG_REQUEST_EXPIRED);
    }
    let code_challenge = params
        .get("code_challenge")
        .map(String::as_str)
        .unwrap_or("");
    if !is_valid_s256_challenge(code_challenge) {
        return Err(MSG_REQUEST_EXPIRED);
    }
    let client = state
        .get_client(client_id)
        .map_err(|_| MSG_SERVER_ERROR)?
        .ok_or(MSG_CLIENT_REREGISTER)?;
    if !client.redirect_uris.iter().any(|uri| uri == redirect_uri) {
        return Err(MSG_CLIENT_REREGISTER);
    }
    if !client
        .grant_types
        .iter()
        .any(|grant| grant == "authorization_code")
        || !client.response_types.iter().any(|kind| kind == "code")
    {
        return Err(MSG_CLIENT_REREGISTER);
    }
    if !resource_matches(params.get("resource").map(String::as_str), &state.resource) {
        return Err(MSG_REQUEST_EXPIRED);
    }
    let scope = params
        .get("scope")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_SCOPE);
    if scope != DEFAULT_SCOPE {
        return Err(MSG_REQUEST_EXPIRED);
    }
    let scope = scope.to_string();
    let oauth_state = params
        .get("state")
        .filter(|value| !value.is_empty())
        .cloned();
    // State is echoed into the redirect Location header; bound it so an
    // oversized value fails consent instead of the redirect builder.
    if oauth_state
        .as_deref()
        .is_some_and(|value| value.len() > 2048)
    {
        return Err(MSG_REQUEST_EXPIRED);
    }
    Ok(AuthorizeRequest {
        client,
        client_id: client_id.to_string(),
        redirect_uri: redirect_uri.to_string(),
        state: oauth_state,
        scope,
        code_challenge: code_challenge.to_string(),
        resource: state.resource.clone(),
    })
}

pub(crate) async fn authorize_get(
    State(state): State<Arc<OAuthState>>,
    headers: HeaderMap,
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    RawQuery(raw): RawQuery,
) -> Response {
    // RFC 6749 3.1 forbids a repeated request parameter, and the consent POST
    // already refuses a repeated form field. Parse the raw query with the same
    // parser so a repeated parameter fails consent instead of the last value
    // silently winning in a HashMap.
    let Some(params) = query_params(raw) else {
        return authorize_error_page(MSG_REQUEST_EXPIRED);
    };
    // Consent validation reads the OAuth file under its lock; keep that
    // blocking IO off the async workers like registration does.
    match tokio::task::spawn_blocking(move || {
        authorize_get_blocking(state, headers, connect, params)
    })
    .await
    {
        Ok(response) => response,
        Err(_) => html_page(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Server error",
            "<p class=\"error\">Could not start the authorization session.</p>",
        ),
    }
}

fn authorize_get_blocking(
    state: Arc<OAuthState>,
    headers: HeaderMap,
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    params: HashMap<String, String>,
) -> Response {
    let request = match validate_authorize_request(&state, &params) {
        Ok(request) => request,
        Err(message) => return authorize_error_page(message),
    };
    let ip = client_ip(&headers, connect.as_ref().map(|Extension(info)| info));
    let csrf = state.issue_csrf();
    render_consent_page(&state, StatusCode::OK, &request, &ip, &csrf, None)
}

pub(crate) async fn authorize_post(
    State(state): State<Arc<OAuthState>>,
    headers: HeaderMap,
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Bytes,
) -> Response {
    match tokio::task::spawn_blocking(move || {
        authorize_post_blocking(state, headers, connect, body)
    })
    .await
    {
        Ok(response) => response,
        Err(_) => html_page(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Server error",
            "<p class=\"error\">Could not verify the form session.</p>",
        ),
    }
}

fn authorize_post_blocking(
    state: Arc<OAuthState>,
    headers: HeaderMap,
    connect: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Bytes,
) -> Response {
    let Some(params) = parse_form_body(&body) else {
        return html_page(
            StatusCode::BAD_REQUEST,
            "Approve the scv-call connection",
            &format!(
                "<p class=\"error\">{}</p>",
                html_escape(MSG_REQUEST_EXPIRED)
            ),
        );
    };
    let request = match validate_authorize_request(&state, &params) {
        Ok(request) => request,
        Err(message) => return authorize_error_page(message),
    };
    let ip = client_ip(&headers, connect.as_ref().map(|Extension(info)| info));
    let csrf_token = params.get("csrf").map(String::as_str).unwrap_or("");
    if !state.consume_csrf(csrf_token) {
        let fresh = state.issue_csrf();
        return render_consent_page(
            &state,
            StatusCode::BAD_REQUEST,
            &request,
            &ip,
            &fresh,
            Some(MSG_REQUEST_EXPIRED),
        );
    }
    let decision = params.get("decision").map(String::as_str).unwrap_or("deny");
    if decision != "approve" {
        let mut query: Vec<(&str, &str)> = vec![("error", "access_denied")];
        if let Some(value) = request.state.as_deref() {
            query.push(("state", value));
        }
        if !state.base_url.is_empty() {
            query.push(("iss", state.base_url.as_str()));
        }
        return redirect_response(&build_redirect_url(&request.redirect_uri, &query));
    }
    let password = params
        .get("password")
        .map(|value| value.trim())
        .unwrap_or("");
    match state.resolve_approval(password) {
        Ok(Some((assistant, secret_generation))) => {
            let code = match state.issue_code(NewCode {
                assistant: &assistant,
                secret_generation,
                client_id: &request.client_id,
                redirect_uri: &request.redirect_uri,
                code_challenge: &request.code_challenge,
                scope: &request.scope,
                resource: &request.resource,
            }) {
                Ok(code) => code,
                Err(_) => {
                    return html_page(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Server error",
                        &format!("<p class=\"error\">{}</p>", html_escape(MSG_SERVER_ERROR)),
                    );
                }
            };
            let mut query: Vec<(&str, &str)> = vec![("code", code.as_str())];
            if let Some(value) = request.state.as_deref() {
                query.push(("state", value));
            }
            if !state.base_url.is_empty() {
                query.push(("iss", state.base_url.as_str()));
            }
            redirect_response(&build_redirect_url(&request.redirect_uri, &query))
        }
        Ok(None) => {
            let fresh = state.issue_csrf();
            render_consent_page(
                &state,
                StatusCode::FORBIDDEN,
                &request,
                &ip,
                &fresh,
                Some(MSG_KEY_MISMATCH),
            )
        }
        Err(_) => html_page(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Server error",
            &format!("<p class=\"error\">{}</p>", html_escape(MSG_SERVER_ERROR)),
        ),
    }
}

fn render_consent_page(
    state: &OAuthState,
    status: StatusCode,
    request: &AuthorizeRequest,
    ip: &str,
    csrf: &str,
    error: Option<&str>,
) -> Response {
    let action = if state.base_url.is_empty() {
        "/oauth/authorize".to_string()
    } else {
        format!("{}/oauth/authorize", state.base_url)
    };
    let hidden = format!(
        "<input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <input type=\"hidden\" name=\"client_id\" value=\"{client_id}\">\
         <input type=\"hidden\" name=\"redirect_uri\" value=\"{redirect_uri}\">\
         <input type=\"hidden\" name=\"state\" value=\"{state}\">\
         <input type=\"hidden\" name=\"scope\" value=\"{scope}\">\
         <input type=\"hidden\" name=\"code_challenge\" value=\"{challenge}\">\
         <input type=\"hidden\" name=\"response_type\" value=\"code\">\
         <input type=\"hidden\" name=\"code_challenge_method\" value=\"S256\">\
         <input type=\"hidden\" name=\"resource\" value=\"{resource}\">",
        csrf = html_escape(csrf),
        client_id = html_escape(&request.client_id),
        redirect_uri = html_escape(&request.redirect_uri),
        state = html_escape(request.state.as_deref().unwrap_or("")),
        scope = html_escape(&request.scope),
        challenge = html_escape(&request.code_challenge),
        resource = html_escape(&request.resource),
    );
    let error_html = error
        .map(|message| format!("<p class=\"error\">{}</p>", html_escape(message)))
        .unwrap_or_default();
    let redirect_host = redirect_authority(&request.redirect_uri);
    let body = format!(
        "<p><strong>{client}</strong> is requesting a connection to scv-call.</p>\
         <div class=\"meta\"><div>Redirect destination: {redirect_host}</div>\
         <div>Request IP: {ip}</div></div>\
         {error_html}\
         <form method=\"post\" action=\"{action}\">\
           {hidden}\
           <label for=\"password\">Approval key</label>\
           <input id=\"password\" name=\"password\" type=\"password\" autocomplete=\"off\" required>\
           <div class=\"actions\">\
             <button type=\"submit\" name=\"decision\" value=\"deny\" formnovalidate>Deny</button>\
             <button type=\"submit\" name=\"decision\" value=\"approve\" class=\"primary\">Approve</button>\
           </div>\
         </form>",
        client = html_escape(&sanitize_client_name_for_display(
            &request.client.client_name
        )),
        redirect_host = html_escape(redirect_host),
        ip = html_escape(ip),
        action = html_escape(&action),
    );
    let mut response = html_page(status, "Approve the scv-call connection", &body);
    apply_consent_csp(&mut response, &request.redirect_uri);
    response
}

/// A browser checks `form-action` again on the redirect that answers the
/// consent form's POST. `html_page` allows only `'self'`, which refuses the
/// client callback (always another origin) and drops the authorization code,
/// so the consent page also allows the client's redirect origin.
fn apply_consent_csp(response: &mut Response, redirect_uri: &str) {
    let Some(origin) = redirect_origin(redirect_uri) else {
        return;
    };
    let policy = format!(
        "default-src 'none'; style-src 'unsafe-inline'; form-action 'self' {origin}; base-uri 'none'; frame-ancestors 'none'"
    );
    if let Ok(value) = HeaderValue::from_str(&policy) {
        response
            .headers_mut()
            .insert(header::CONTENT_SECURITY_POLICY, value);
    }
}

/// `scheme://host[:port]` of a redirect URI, usable as a CSP source. `None`
/// when the URI cannot be expressed as one, which leaves the page with the
/// stricter `'self'`-only policy.
fn redirect_origin(uri: &str) -> Option<String> {
    let (scheme, _) = uri.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority = redirect_authority(uri);
    if authority.is_empty()
        || !authority.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':' | b'[' | b']')
        })
    {
        return None;
    }
    Some(format!("{scheme}://{authority}"))
}

/// Host (and port) of a redirect URI, so the consent page shows where the code goes.
pub(crate) fn redirect_authority(uri: &str) -> &str {
    let rest = uri.split_once("://").map_or(uri, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
}

pub(crate) async fn token(
    State(state): State<Arc<OAuthState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match tokio::task::spawn_blocking(move || token_blocking(state, headers, body)).await {
        Ok(response) => response,
        Err(_) => oauth_error_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "Could not process token request",
        ),
    }
}

fn token_blocking(state: Arc<OAuthState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(params) = parse_token_params(&headers, &body) else {
        return oauth_error_json(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Invalid token request body",
        );
    };
    let header_present = headers.get(header::AUTHORIZATION).is_some();
    let basic = parse_basic_credentials(&headers);
    let form_client_id = params
        .get("client_id")
        .map(String::as_str)
        .filter(|value| !value.is_empty());
    let basic_client_id = match &basic {
        BasicCredentials::Valid { client_id, .. } => Some(client_id.as_str()),
        _ => None,
    };
    let Some(client_id) = form_client_id.or(basic_client_id) else {
        if header_present {
            return invalid_client_response(true, "Invalid client credentials");
        }
        return oauth_error_json(StatusCode::BAD_REQUEST, "invalid_client", "Unknown client");
    };
    let client = match state.get_client(client_id) {
        Ok(Some(client)) => client,
        Ok(None) => {
            // RFC 6749 5.2: a client that tried the Authorization header gets 401.
            if header_present {
                return invalid_client_response(true, "Unknown client");
            }
            return oauth_error_json(StatusCode::BAD_REQUEST, "invalid_client", "Unknown client");
        }
        Err(_) => {
            return oauth_error_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "Could not read client",
            );
        }
    };
    if client.token_endpoint_auth_method == "none" {
        if params.contains_key("client_secret") {
            return oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "client_secret is not supported for public clients",
            );
        }
        if header_present {
            return oauth_error_json(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Authorization header is not supported for public clients",
            );
        }
    } else {
        let basic_secret = match &basic {
            BasicCredentials::Valid {
                client_id: basic_id,
                client_secret,
            } => {
                if form_client_id.is_some_and(|form_id| form_id != basic_id) {
                    return invalid_client_response(
                        true,
                        "client_id does not match Authorization header",
                    );
                }
                Some(client_secret.as_str())
            }
            BasicCredentials::Absent => None,
            BasicCredentials::Invalid => {
                return invalid_client_response(true, "Invalid client credentials");
            }
        };
        let form_secret = params.get("client_secret").map(String::as_str);
        let candidate = match (form_secret, basic_secret) {
            (Some(form), Some(header)) => {
                if !ct_eq(form.as_bytes(), header.as_bytes()) {
                    return invalid_client_response(true, "Invalid client credentials");
                }
                form
            }
            (Some(form), None) => form,
            (None, Some(header)) => header,
            (None, None) => {
                return invalid_client_response(header_present, "Missing client_secret");
            }
        };
        let Some(stored_hash) = client.client_secret_hash.as_deref() else {
            return invalid_client_response(header_present, "Invalid client credentials");
        };
        let computed_hash = sha256_hex(candidate);
        if !ct_eq(stored_hash.as_bytes(), computed_hash.as_bytes()) {
            return invalid_client_response(header_present, "Invalid client credentials");
        }
    }
    let resource = params.get("resource").map(String::as_str);
    match params.get("grant_type").map(String::as_str) {
        None | Some("") => oauth_error_response(OAuthError::InvalidRequest),
        Some("authorization_code") => {
            let code = params.get("code").map(String::as_str).unwrap_or("");
            let redirect_uri = params.get("redirect_uri").map(String::as_str).unwrap_or("");
            let code_verifier = params
                .get("code_verifier")
                .map(String::as_str)
                .unwrap_or("");
            match state.exchange_authorization_code(
                client_id,
                code,
                redirect_uri,
                code_verifier,
                resource,
            ) {
                Ok(pair) => token_response(pair),
                Err(error) => oauth_error_response(error),
            }
        }
        Some("refresh_token") => {
            let refresh_token = params
                .get("refresh_token")
                .map(String::as_str)
                .unwrap_or("");
            match state.exchange_refresh_token(client_id, refresh_token, resource) {
                Ok(pair) => token_response(pair),
                Err(error) => oauth_error_response(error),
            }
        }
        _ => oauth_error_json(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "Unsupported grant_type",
        ),
    }
}

enum BasicCredentials {
    Absent,
    Valid {
        client_id: String,
        client_secret: String,
    },
    Invalid,
}

fn parse_basic_credentials(headers: &HeaderMap) -> BasicCredentials {
    let Some(value) = headers.get(header::AUTHORIZATION) else {
        return BasicCredentials::Absent;
    };
    let Some(text) = value.to_str().ok() else {
        return BasicCredentials::Invalid;
    };
    let Some((scheme, encoded)) = text.split_once(' ') else {
        return BasicCredentials::Invalid;
    };
    if !scheme.eq_ignore_ascii_case("basic") {
        return BasicCredentials::Invalid;
    }
    let Ok(decoded) = STANDARD.decode(encoded.trim()) else {
        return BasicCredentials::Invalid;
    };
    let Ok(decoded) = String::from_utf8(decoded) else {
        return BasicCredentials::Invalid;
    };
    let Some((raw_client_id, raw_client_secret)) = decoded.split_once(':') else {
        return BasicCredentials::Invalid;
    };
    let (Some(client_id), Some(client_secret)) = (
        percent_decode(raw_client_id),
        percent_decode(raw_client_secret),
    ) else {
        return BasicCredentials::Invalid;
    };
    if client_id.is_empty() {
        return BasicCredentials::Invalid;
    }
    BasicCredentials::Valid {
        client_id,
        client_secret,
    }
}

fn invalid_client_response(header_used: bool, description: &str) -> Response {
    let mut response = oauth_error_json(StatusCode::UNAUTHORIZED, "invalid_client", description);
    if header_used {
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic"));
    }
    response
}

fn parse_token_params(headers: &HeaderMap, body: &Bytes) -> Option<HashMap<String, String>> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if content_type
        .to_ascii_lowercase()
        .starts_with("application/json")
    {
        if body.len() > 1_048_576 {
            return None;
        }
        let value: Value = serde_json::from_slice(body).ok()?;
        let object = value.as_object()?;
        let mut out = HashMap::new();
        for (key, item) in object {
            let text = item.as_str()?;
            out.insert(key.clone(), text.to_string());
        }
        Some(out)
    } else {
        parse_form_body(body)
    }
}

/// Parse a raw query string with the same rules as a form body: a repeated
/// parameter is refused (RFC 6749 3.1), values are percent-decoded, and the
/// size and parameter count stay bounded.
fn query_params(raw: Option<String>) -> Option<HashMap<String, String>> {
    parse_form_body(&Bytes::from(raw.unwrap_or_default().into_bytes()))
}

fn parse_form_body(body: &Bytes) -> Option<HashMap<String, String>> {
    if body.len() > 65_536 {
        return None;
    }
    let text = std::str::from_utf8(body).ok()?;
    let mut out = HashMap::new();
    if text.is_empty() {
        return Some(out);
    }
    for pair in text.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (key, value),
            None => (pair, ""),
        };
        let key = percent_decode(key)?;
        let value = percent_decode(value)?;
        if out.insert(key, value).is_some() {
            return None;
        }
        if out.len() > 64 {
            return None;
        }
    }
    Some(out)
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' => {
                if index + 2 >= bytes.len() {
                    return None;
                }
                let high = hex_value(bytes[index + 1])?;
                let low = hex_value(bytes[index + 2])?;
                out.push((high << 4) | low);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn build_redirect_url(base: &str, params: &[(&str, &str)]) -> String {
    let (without_fragment, fragment) = match base.split_once('#') {
        Some((head, fragment)) => (head, Some(fragment)),
        None => (base, None),
    };
    let mut url = without_fragment.to_string();
    let mut separator = match url.split_once('?') {
        None => '?',
        Some((_, query)) if query.is_empty() || query.ends_with('&') => '\0',
        Some(_) => '&',
    };
    for (key, value) in params {
        if separator != '\0' {
            url.push(separator);
        }
        url.push_str(&percent_encode(key));
        url.push('=');
        url.push_str(&percent_encode(value));
        separator = '&';
    }
    if let Some(fragment) = fragment {
        url.push('#');
        url.push_str(fragment);
    }
    url
}

fn percent_encode(input: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => {
                let _ = write!(&mut out, "%{byte:02X}");
            }
        }
    }
    out
}

fn client_ip(headers: &HeaderMap, connect: Option<&ConnectInfo<SocketAddr>>) -> String {
    // Forwarding headers are only trustworthy from a loopback peer: the
    // relay tunnel and any local proxy reach this listener over loopback,
    // while a direct client could spoof them. The tunnel itself strips
    // these headers, so a tunnelled request shows the loopback peer.
    if let Some(ConnectInfo(address)) = connect {
        if address.ip().is_loopback() {
            for name in ["cf-connecting-ip", "x-real-ip", "x-forwarded-for"] {
                if let Some(value) = headers.get(name).and_then(|value| value.to_str().ok()) {
                    let first = value.split(',').next().unwrap_or("").trim();
                    if let Ok(ip) = first.parse::<std::net::IpAddr>() {
                        return ip.to_string();
                    }
                }
            }
        }
        return address.ip().to_string();
    }
    "unknown".to_string()
}

fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn json_response(status: StatusCode, value: Value) -> Response {
    let mut response = Json(value).into_response();
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

fn oauth_error_json(status: StatusCode, error: &str, description: &str) -> Response {
    let mut response = Json(json!({
        "error": error,
        "error_description": description,
    }))
    .into_response();
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn oauth_error_response(error: OAuthError) -> Response {
    oauth_error_json(error.status_code(), error.code(), error.description())
}

fn token_response(pair: TokenPairResponse) -> Response {
    json_response(
        StatusCode::OK,
        json!({
            "access_token": pair.access_token,
            "token_type": pair.token_type,
            "expires_in": pair.expires_in,
            "refresh_token": pair.refresh_token,
            "scope": pair.scope,
        }),
    )
}

fn redirect_response(location: &str) -> Response {
    Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, location)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::REFERRER_POLICY, "no-referrer")
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn html_page(status: StatusCode, title: &str, body_html: &str) -> Response {
    let escaped_title = html_escape(title);
    let page = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{escaped_title}</title>\
         <style>body{{font-family:system-ui,sans-serif;margin:0;padding:24px;background:#f6f6f6;color:#111}}\
         .card{{max-width:460px;margin:40px auto;background:#fff;border:1px solid #ddd;border-radius:12px;padding:24px}}\
         label{{display:block;margin:14px 0 6px;font-weight:600}}\
         input[type=password]{{width:100%;box-sizing:border-box;padding:10px;font-size:16px}}\
         .actions{{display:flex;gap:10px;margin-top:16px}}\
         button{{flex:1;padding:10px;font-size:15px;border-radius:8px;border:1px solid #bbb;background:#fff}}\
         .primary{{background:#111;color:#fff;border-color:#111}}\
         .error{{color:#b00020;background:#fdecec;border:1px solid #f5c2c2;padding:10px;border-radius:8px}}\
         .meta{{background:#fafafa;border:1px solid #eee;border-radius:8px;padding:12px;margin:12px 0;word-break:break-all}}\
         </style></head><body><main class=\"card\"><h1>{escaped_title}</h1>{body_html}</main></body></html>"
    );
    let mut response = Html(page).into_response();
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
        ),
    );
    response
}
