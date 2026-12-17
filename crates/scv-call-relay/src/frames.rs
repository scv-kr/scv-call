//! Wire frames for the scv.email relay tunnel.
//!
//! Every frame is one JSON
//! text message tagged by lowercase `type`; request/response bodies and chunk
//! data are standard base64 strings.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One protocol frame. Serialized as a flat JSON object with a `type` field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Frame {
    Auth(AuthFrame),
    Ready(ReadyFrame),
    Close(CloseFrame),
    Request(RequestFrame),
    Head(HeadFrame),
    Chunk(ChunkFrame),
    End(EndFrame),
    Error(ErrorFrame),
    Credit(CreditFrame),
    Cancel(CancelFrame),
}

/// Client -> gateway authentication handshake frame. Never includes `takeover`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthFrame {
    pub version: u8,
    pub user_id: String,
    pub token: String,
    pub kid: String,
    pub ts: String,
    pub nonce: String,
    pub signature: String,
    pub channel_id: String,
}

impl std::fmt::Debug for AuthFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthFrame")
            .field("version", &self.version)
            .field("user_id", &self.user_id)
            .field("token", &"<redacted>")
            .field("kid", &self.kid)
            .field("ts", &self.ts)
            .field("nonce", &self.nonce)
            .field("signature", &self.signature)
            .field("channel_id", &self.channel_id)
            .finish()
    }
}

/// Gateway -> client confirmation that the tunnel is ready.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadyFrame {
    pub tunnel_id: String,
    pub url: String,
}

/// Application-level close notice sent just before the WebSocket closes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CloseFrame {
    pub code: u16,
    pub reason: String,
}

/// Gateway -> client forwarded HTTP request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestFrame {
    pub id: String,
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: BTreeMap<String, String>,
    pub body: String,
}

/// Client -> gateway response status and headers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadFrame {
    pub id: String,
    pub status: u16,
    pub headers: BTreeMap<String, String>,
}

/// Client -> gateway response body chunk (at most 32 KiB decoded).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkFrame {
    pub id: String,
    pub data: String,
}

/// Client -> gateway end of response body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndFrame {
    pub id: String,
}

/// Client -> gateway upstream failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorFrame {
    pub id: String,
}

/// Gateway -> client permission to send one more chunk or end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditFrame {
    pub id: String,
}

/// Gateway -> client request cancellation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancelFrame {
    pub id: String,
}
