//! Talking to the MeasyAI API: plain JSON calls and the streamed chat.

use std::sync::OnceLock;
use std::time::Duration;

use futures_util::StreamExt;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::VERSION;

pub const DEFAULT_ROOT: &str = "https://api.measyai.com";

pub fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(format!("measycode/{VERSION}"))
            .connect_timeout(Duration::from_secs(15))
            // No overall timeout: a generation legitimately runs for minutes.
            .build()
            .expect("http client")
    })
}

/// "https://api.measyai.com/v1/" and "https://api.measyai.com" both become the root.
pub fn root_of(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    url.strip_suffix("/v1").unwrap_or(url).to_string()
}

/// The host the sign-in endpoints live on. MEASYAI_API_URL or MEASYAI_BASE_URL
/// may be given in either spelling.
pub fn env_root() -> String {
    for key in ["MEASYAI_API_URL", "MEASYAI_BASE_URL"] {
        if let Ok(v) = std::env::var(key) {
            if !v.trim().is_empty() {
                return root_of(&v);
            }
        }
    }
    DEFAULT_ROOT.to_string()
}

/// A failed call, with the API's own code where it sent one.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl ApiError {
    fn network(e: reqwest::Error) -> Self {
        let message = if e.is_timeout() {
            "MeasyAI did not answer in time.".to_string()
        } else if e.is_connect() {
            "Could not reach MeasyAI. Check your connection.".to_string()
        } else {
            format!("Network error: {e}")
        };
        ApiError { status: 0, code: "network".into(), message }
    }

    /// Whether sending the same request again after a short wait can help.
    pub fn transient(&self) -> bool {
        const RETRY_CODES: &[&str] = &[
            "provider_error",
            "provider_rate_limited",
            "provider_unreachable",
            "provider_bad_response",
            "network",
            "stream",
        ];
        matches!(self.status, 502..=504) || RETRY_CODES.contains(&self.code.as_str())
    }
}

async fn read_error(res: reqwest::Response) -> ApiError {
    let status = res.status();
    let body = res.bytes().await.unwrap_or_default();
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let code = parsed["error"]["code"].as_str().unwrap_or("").to_string();
    let message = parsed["error"]["message"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("MeasyAI answered {status}"));
    ApiError { status: status.as_u16(), code, message }
}

pub async fn get_json<T: DeserializeOwned>(url: &str, token: &str, timeout: Duration) -> Result<T, ApiError> {
    let res = client()
        .get(url)
        .bearer_auth(token)
        .timeout(timeout)
        .send()
        .await
        .map_err(ApiError::network)?;
    if !res.status().is_success() {
        return Err(read_error(res).await);
    }
    res.json::<T>().await.map_err(|e| ApiError { status: 0, code: "decode".into(), message: format!("Unexpected answer: {e}") })
}

pub async fn post_json<T: DeserializeOwned>(url: &str, token: Option<&str>, body: &Value, timeout: Duration) -> Result<T, ApiError> {
    let mut req = client().post(url).json(body).timeout(timeout);
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    let res = req.send().await.map_err(ApiError::network)?;
    if !res.status().is_success() {
        return Err(read_error(res).await);
    }
    res.json::<T>().await.map_err(|e| ApiError { status: 0, code: "decode".into(), message: format!("Unexpected answer: {e}") })
}

// ── chat ──────────────────────────────────────────────────────────────────

pub struct ChatRequest<'a> {
    pub root: &'a str,
    pub token: &'a str,
    pub model: &'a str,
    pub messages: &'a [Value],
    pub tools: &'a Value,
    /// low | medium | high
    pub effort: &'a str,
}

/// What streams back while a reply is being written.
pub enum Delta<'a> {
    Text(&'a str),
    Reasoning(&'a str),
}

#[derive(Default, Debug)]
pub struct Reply {
    pub content: String,
    pub tool_calls: Vec<Value>,
    /// "length" means the reply hit the output limit, so the last tool call may be cut off.
    pub finish_reason: String,
    pub tokens: u64,
    pub prompt_tokens: u64,
}

/// Streams one completion. `on_delta` sees text and reasoning as they arrive.
/// Returns Ok(None) when `stop` fired.
pub async fn chat(
    req: &ChatRequest<'_>,
    stop: &mut watch::Receiver<bool>,
    mut on_delta: impl FnMut(Delta<'_>),
) -> Result<Option<Reply>, ApiError> {
    let mut body = json!({
        "model": req.model,
        "stream": true,
        "stream_options": { "include_usage": true },
        "messages": req.messages,
        "reasoning": { "effort": req.effort },
    });
    if req.tools.as_array().is_some_and(|t| !t.is_empty()) {
        body["tools"] = req.tools.clone();
        body["tool_choice"] = json!("auto");
    }

    let send = client()
        .post(format!("{}/v1/chat/completions", req.root))
        .bearer_auth(req.token)
        // Asks the API for MeasyAI's agent rules (identity, prompt privacy),
        // also when signed in with an API key rather than a session.
        .header("X-MeasyAI-Agent", "measycode")
        .json(&body)
        .send();
    let res = tokio::select! {
        _ = stop.changed() => return Ok(None),
        res = send => res.map_err(ApiError::network)?,
    };
    if !res.status().is_success() {
        return Err(read_error(res).await);
    }

    let mut stream = res.bytes_stream();
    let mut pending: Vec<u8> = Vec::new();
    let mut reply = Reply::default();
    loop {
        let chunk = tokio::select! {
            _ = stop.changed() => return Ok(None),
            next = tokio::time::timeout(Duration::from_secs(300), stream.next()) => match next {
                Ok(next) => next,
                Err(_) => return Err(ApiError { status: 0, code: "stream".into(), message: "The model stopped sending for five minutes.".into() }),
            },
        };
        let Some(chunk) = chunk else { break };
        let chunk = chunk.map_err(|_| ApiError { status: 0, code: "stream".into(), message: "The connection dropped.".into() })?;
        pending.extend_from_slice(&chunk);
        while let Some(end) = pending.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let Some(data) = line.trim().strip_prefix("data:") else { continue };
            let data = data.trim();
            if data == "[DONE]" || data.is_empty() {
                continue;
            }
            let Ok(frame) = serde_json::from_str::<Value>(data) else { continue };
            if let Some(message) = frame["error"]["message"].as_str() {
                // Sent after the 200 is out: the model's host failed mid-answer.
                let code = frame["error"]["code"].as_str().unwrap_or("stream").to_string();
                return Err(ApiError { status: 0, code, message: message.to_string() });
            }
            if let Some(total) = frame["usage"]["total_tokens"].as_u64() {
                reply.tokens = total;
                reply.prompt_tokens = frame["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
            }
            let choice = &frame["choices"][0];
            if let Some(reason) = choice["finish_reason"].as_str().filter(|r| !r.is_empty()) {
                reply.finish_reason = reason.to_string();
            }
            let delta = &choice["delta"];
            if let Some(text) = delta["reasoning"].as_str().filter(|t| !t.is_empty()) {
                on_delta(Delta::Reasoning(text));
            }
            if let Some(text) = delta["content"].as_str().filter(|t| !t.is_empty()) {
                reply.content.push_str(text);
                on_delta(Delta::Text(text));
            }
            if let Some(parts) = delta["tool_calls"].as_array() {
                merge_tool_calls(&mut reply.tool_calls, parts);
            }
        }
    }
    Ok(Some(reply))
}

/// A tool call arrives in pieces, joined by index.
pub fn merge_tool_calls(calls: &mut Vec<Value>, parts: &[Value]) {
    for part in parts {
        let index = part["index"].as_u64().unwrap_or(calls.len() as u64) as usize;
        if index > 256 {
            continue;
        }
        while calls.len() <= index {
            calls.push(json!({ "id": "", "type": "function", "function": { "name": "", "arguments": "" } }));
        }
        let call = &mut calls[index];
        if let Some(id) = part["id"].as_str().filter(|s| !s.is_empty()) {
            call["id"] = json!(id);
        }
        if let Some(name) = part["function"]["name"].as_str() {
            let joined = format!("{}{}", call["function"]["name"].as_str().unwrap_or(""), name);
            call["function"]["name"] = json!(joined);
        }
        if let Some(args) = part["function"]["arguments"].as_str() {
            let joined = format!("{}{}", call["function"]["arguments"].as_str().unwrap_or(""), args);
            call["function"]["arguments"] = json!(joined);
        }
    }
    // Some providers omit ids; the API needs one to tie the result to the call.
    for (n, call) in calls.iter_mut().enumerate() {
        if call["id"].as_str().unwrap_or("").is_empty() {
            call["id"] = json!(format!("call_{n}_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
        }
    }
}

// ── catalogue ─────────────────────────────────────────────────────────────

#[derive(serde::Deserialize, Clone, Debug)]
pub struct ModelInfo {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub tagline: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tier: String,
    #[serde(default)]
    pub context_length: u64,
    #[serde(default = "yes")]
    pub available: bool,
    #[serde(default)]
    pub available_from: Option<String>,
    /// Whether the model reads images. None when the catalogue does not say.
    #[serde(default)]
    pub vision: Option<bool>,
}

fn yes() -> bool {
    true
}

impl ModelInfo {
    pub fn tagline(&self) -> &str {
        [&self.tagline, &self.description, &self.tier, &self.name]
            .into_iter()
            .find(|s| !s.is_empty())
            .map(String::as_str)
            .unwrap_or("")
    }
}

/// The rich catalogue (context window, availability). Lives above /v1.
pub async fn models(root: &str, token: &str) -> Result<Vec<ModelInfo>, ApiError> {
    #[derive(serde::Deserialize)]
    struct Out {
        #[serde(default)]
        models: Vec<ModelInfo>,
    }
    match get_json::<Out>(&format!("{root}/models"), token, Duration::from_secs(20)).await {
        Ok(out) if !out.models.is_empty() => Ok(out.models),
        // Fall back to the OpenAI-shaped list, which every key can read.
        _ => {
            #[derive(serde::Deserialize)]
            struct List {
                data: Vec<ModelInfo>,
            }
            let list: List = get_json(&format!("{root}/v1/models"), token, Duration::from_secs(20)).await?;
            Ok(list.data)
        }
    }
}

pub fn human_context(n: u64) -> String {
    match n {
        0 => "unknown".into(),
        n if n >= 1_000_000 => format!("{}M", (n as f64 / 1_000_000.0).round()),
        n if n >= 1_000 => format!("{}k", (n as f64 / 1_000.0).round()),
        n => n.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roots() {
        assert_eq!(root_of("https://api.measyai.com/v1/"), "https://api.measyai.com");
        assert_eq!(root_of(" https://x.test "), "https://x.test");
    }

    #[test]
    fn merges_streamed_calls() {
        let mut calls = Vec::new();
        merge_tool_calls(&mut calls, &[json!({"index":0,"id":"a","function":{"name":"read_","arguments":"{\"pa"}})]);
        merge_tool_calls(&mut calls, &[json!({"index":0,"function":{"name":"file","arguments":"th\":1}"}})]);
        merge_tool_calls(&mut calls, &[json!({"index":1,"function":{"name":"list_files","arguments":""}})]);
        assert_eq!(calls[0]["function"]["name"], "read_file");
        assert_eq!(calls[0]["function"]["arguments"], "{\"path\":1}");
        assert_eq!(calls[0]["id"], "a");
        assert!(!calls[1]["id"].as_str().unwrap().is_empty());
    }
}
