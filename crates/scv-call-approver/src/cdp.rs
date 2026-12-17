//! Minimal Chrome DevTools Protocol client over the loopback debugging
//! port: list pages, open a page, evaluate an expression.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Deserialize)]
pub struct PageInfo {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    pub ws_url: Option<String>,
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(TIMEOUT)
        .no_proxy()
        .build()?)
}

fn base(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// Page targets only (no service workers or browser UI).
pub async fn list_pages(port: u16) -> Result<Vec<PageInfo>> {
    let pages: Vec<PageInfo> = client()?
        .get(format!("{}/json/list", base(port)))
        .send()
        .await
        .with_context(|| format!("debugging port {port} not reachable"))?
        .error_for_status()?
        .json()
        .await?;
    Ok(pages.into_iter().filter(|p| p.kind == "page").collect())
}

pub async fn open_page(port: u16, url: &str) -> Result<PageInfo> {
    let mut target = reqwest::Url::parse(&format!("{}/json/new", base(port)))?;
    target.set_query(Some(url));
    Ok(client()?
        .put(target)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

pub(crate) fn loopback_debugger_url(ws_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(ws_url) else {
        return false;
    };
    url.scheme() == "ws"
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(url.host_str(), Some("127.0.0.1" | "localhost"))
}

/// Evaluate `expression` in the page and return its JSON value.
pub async fn evaluate(ws_url: &str, expression: &str) -> Result<Value> {
    if !loopback_debugger_url(ws_url) {
        bail!("refusing non-loopback debugger url");
    }
    let run = async {
        let (mut socket, _) = tokio_tungstenite::connect_async(ws_url).await?;
        let request = json!({
            "id": 1,
            "method": "Runtime.evaluate",
            "params": {"expression": expression, "returnByValue": true, "awaitPromise": true},
        });
        socket.send(Message::Text(request.to_string())).await?;
        while let Some(message) = socket.next().await {
            let Message::Text(text) = message? else {
                continue;
            };
            let reply: Value = serde_json::from_str(&text)?;
            if reply.get("id") != Some(&json!(1)) {
                continue;
            }
            let _ = socket.close(None).await;
            if let Some(error) = reply.get("error") {
                bail!("cdp error: {error}");
            }
            let result = &reply["result"];
            if let Some(details) = result.get("exceptionDetails") {
                bail!(
                    "page exception: {}",
                    details["exception"]["description"]
                        .as_str()
                        .or(details["text"].as_str())
                        .unwrap_or("unknown")
                );
            }
            return Ok(result["result"]["value"].clone());
        }
        Err(anyhow!("debugger closed before replying"))
    };
    tokio::time::timeout(TIMEOUT, run)
        .await
        .map_err(|_| anyhow!("cdp evaluate timed out"))?
}

#[cfg(test)]
#[path = "cdp_tests.rs"]
mod tests;
