#![forbid(unsafe_code)]
//! Client for the scv.email HTTPS relay: device identity, app sessions and
//! the tunnel that forwards relay requests to the local OAuth/MCP server.

pub mod auth;
pub mod frames;
pub mod tunnel;
