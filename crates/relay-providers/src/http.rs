//! Shared HTTP, URL, error-body, and stream helpers.

use std::time::Duration;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use relay_core::Provider;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Response};
use tokio_util::sync::CancellationToken;

use crate::ProviderError;

/// Maximum time between streamed chunks before a request is abandoned.
const IDLE_TIMEOUT: Duration = Duration::from_secs(180);
/// Maximum time to wait for response headers.
const HEADERS_TIMEOUT: Duration = Duration::from_secs(120);
/// Error bodies are truncated to this many bytes.
const ERROR_BODY_LIMIT: usize = 16 * 1024;
/// The message shown to users is truncated to this many characters.
const ERROR_MESSAGE_LIMIT: usize = 700;
/// Free-form (plain text or HTML) error bodies are truncated harder, since
/// they carry no structured message to trust.
const ERROR_SNIPPET_LIMIT: usize = 200;

/// Build the headers every JSON streaming request needs.
pub(crate) fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers
}

/// Insert a credential header without ever including it in an error message.
pub(crate) fn secret_header(
    headers: &mut HeaderMap,
    name: &'static str,
    value: &str,
    provider: Provider,
) -> Result<(), ProviderError> {
    let value =
        HeaderValue::from_str(value).map_err(|_| ProviderError::InvalidApiKey { provider })?;
    headers.insert(HeaderName::from_static(name), value);
    Ok(())
}

/// POST a JSON body and return a successful streaming response.
///
/// `secret` is used only to scrub the key from a provider error body.
pub(crate) async fn send_json(
    http: &Client,
    provider: Provider,
    url: &str,
    headers: HeaderMap,
    body: &serde_json::Value,
    secret: Option<&str>,
    cancel: &CancellationToken,
) -> Result<Response, ProviderError> {
    let request = http.post(url).headers(headers).json(body);
    let send = tokio::time::timeout(HEADERS_TIMEOUT, request.send());

    let response = tokio::select! {
        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
        result = send => {
            match result {
                Err(_) => return Err(ProviderError::Timeout { provider }),
                Ok(Err(error)) => {
                    // Local and self-hosted endpoints say nothing about the
                    // machine's own connectivity.
                    if Provider::CLOUD.contains(&provider)
                        && crate::network::is_connection_error(&error)
                    {
                        crate::network::mark_offline();
                    }
                    return Err(ProviderError::Transport {
                        provider,
                        message: redact(&error.to_string(), secret),
                    });
                }
                Ok(Ok(response)) => {
                    // Any response, even an HTTP error, proves the network works.
                    if Provider::CLOUD.contains(&provider) {
                        crate::network::mark_online();
                    }
                    response
                }
            }
        }
    };

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let body = read_error_body(response).await;
        return Err(status_error(provider, status, &body, secret));
    }

    Ok(response)
}

/// Read at most one chunk from a streaming response, honoring cancellation and
/// the idle timeout.
pub(crate) async fn next_chunk<S>(
    stream: &mut S,
    provider: Provider,
    cancel: &CancellationToken,
) -> Result<Option<Bytes>, ProviderError>
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Unpin,
{
    tokio::select! {
        _ = cancel.cancelled() => Err(ProviderError::Cancelled),
        result = tokio::time::timeout(IDLE_TIMEOUT, stream.next()) => {
            match result {
                Err(_) => Err(ProviderError::Timeout { provider }),
                Ok(None) => Ok(None),
                Ok(Some(Ok(chunk))) => Ok(Some(chunk)),
                Ok(Some(Err(error))) => Err(ProviderError::Stream {
                    provider,
                    message: error.to_string(),
                }),
            }
        }
    }
}

async fn read_error_body(response: Response) -> String {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(Ok(chunk)) = stream.next().await {
        let remaining = ERROR_BODY_LIMIT.saturating_sub(body.len());
        if remaining == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    String::from_utf8_lossy(&body).into_owned()
}

/// Build the error for a non-success HTTP response: the status plus a short
/// plain-text detail taken from `body`, with `secret` scrubbed out.
pub(crate) fn status_error(
    provider: Provider,
    status: u16,
    body: &str,
    secret: Option<&str>,
) -> ProviderError {
    ProviderError::Status {
        provider,
        status,
        message: remote_message(&redact(body, secret)),
    }
}

/// Extract a concise, human-readable, single-line message from an error body.
///
/// JSON bodies yield their error message field (OpenAI, Anthropic, Gemini and
/// Ollama shapes). HTML pages are reduced to their visible text, or their
/// title when they have none. Anything else is a whitespace-collapsed,
/// truncated snippet. The result never contains markup from an HTML page.
pub(crate) fn remote_message(body: &str) -> String {
    let trimmed = body.trim();
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        for pointer in [
            "/error/message",
            "/error/error/message",
            "/message",
            "/detail",
            "/error",
        ] {
            if let Some(text) = value.pointer(pointer).and_then(serde_json::Value::as_str) {
                return truncate(&compact(text), ERROR_MESSAGE_LIMIT);
            }
        }
    }
    if looks_like_html(trimmed) {
        return truncate(&html_text(trimmed), ERROR_SNIPPET_LIMIT);
    }
    truncate(&compact(trimmed), ERROR_SNIPPET_LIMIT)
}

fn looks_like_html(text: &str) -> bool {
    if !text.starts_with('<') {
        return false;
    }
    let head: String = text.chars().take(2048).collect::<String>().to_lowercase();
    ["<!doctype", "<html", "<head", "<body", "<title"]
        .iter()
        .any(|marker| head.contains(marker))
}

/// Reduce an HTML page to a one-line plain-text description: the visible body
/// text when there is any, otherwise the `<title>`.
fn html_text(html: &str) -> String {
    let mut title = String::new();
    let mut visible = String::new();
    let mut rest = html;
    let mut skip_until: Option<&'static str> = None;
    let mut in_title = false;
    while let Some(open) = rest.find('<') {
        let (text, after) = rest.split_at(open);
        if skip_until.is_none() {
            if in_title {
                title.push_str(text);
            } else {
                visible.push_str(text);
            }
        }
        let Some(close) = after.find('>') else {
            rest = "";
            break;
        };
        let tag = after[1..close].trim();
        let lowered = tag.to_ascii_lowercase();
        let name = lowered
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or_default()
            .to_owned();
        let closing = lowered.starts_with('/');
        match skip_until {
            Some(end) => {
                if closing && name == end {
                    skip_until = None;
                }
            }
            None if !closing && matches!(name.as_str(), "script" | "style") => {
                skip_until = Some(if name == "script" { "script" } else { "style" });
            }
            None if name == "title" => in_title = !closing,
            None => {
                // Keep words from adjacent blocks apart.
                visible.push(' ');
            }
        }
        rest = &after[close + 1..];
    }
    if skip_until.is_none() {
        if in_title {
            title.push_str(rest);
        } else {
            visible.push_str(rest);
        }
    }
    let visible = compact(&decode_entities(&visible));
    if visible.is_empty() {
        compact(&decode_entities(&title))
    } else {
        visible
    }
}

fn decode_entities(text: &str) -> String {
    text.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&amp;", "&")
}

/// Remove a known credential from text before it is shown, logged, or stored.
pub(crate) fn redact(text: &str, secret: Option<&str>) -> String {
    let Some(secret) = secret.filter(|secret| secret.len() >= 4) else {
        return text.to_owned();
    };
    text.replace(secret, "[redacted]")
}

/// Resolve a provider base URL, applying an explicit override.
pub(crate) fn base_url<'a>(endpoint: Option<&'a str>, default: &'a str) -> &'a str {
    endpoint
        .map(str::trim)
        .filter(|endpoint| !endpoint.is_empty())
        .unwrap_or(default)
}

/// Join a base URL and an absolute path.
pub(crate) fn join_url(base: &str, path: &str) -> Result<String, ProviderError> {
    let base = base.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(ProviderError::InvalidEndpoint(
            "endpoint is empty".to_owned(),
        ));
    }
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err(ProviderError::InvalidEndpoint(base.to_owned()));
    }
    Ok(format!("{base}{path}"))
}

/// Read a JSON number that may be encoded as a string.
pub(crate) fn number_u32(value: &serde_json::Value) -> Option<u32> {
    value
        .as_u64()
        .map(|number| number.min(u64::from(u32::MAX)) as u32)
        .or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<u32>().ok())
        })
}

/// Read a JSON pointer as a `u32`, defaulting to zero.
pub(crate) fn pointer_u32(value: &serde_json::Value, pointer: &str) -> u32 {
    value
        .pointer(pointer)
        .and_then(number_u32)
        .unwrap_or_default()
}

/// Extract a provider message from an in-stream error object.
pub(crate) fn value_message(value: &serde_json::Value) -> String {
    for pointer in [
        "/error/message",
        "/error/error/message",
        "/error",
        "/message",
        "/detail",
    ] {
        if let Some(text) = value.pointer(pointer).and_then(serde_json::Value::as_str) {
            return truncate(&compact(text), ERROR_MESSAGE_LIMIT);
        }
    }
    truncate(&compact(&value.to_string()), ERROR_MESSAGE_LIMIT)
}

fn compact(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_message_prefers_structured_fields() {
        let body = r#"{"error":{"message":"invalid api key"},"detail":"ignored"}"#;
        assert_eq!(remote_message(body), "invalid api key");
        assert_eq!(remote_message("  plain   failure \n"), "plain failure");
    }

    #[test]
    fn error_message_reads_each_providers_json_shape() {
        // OpenAI-compatible, Anthropic, Gemini.
        assert_eq!(
            remote_message(r#"{"error":{"message":"bad model","type":"x"}}"#),
            "bad model"
        );
        assert_eq!(
            remote_message(
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#
            ),
            "Overloaded"
        );
        assert_eq!(
            remote_message(
                r#"{"error":{"code":400,"message":"API key not valid","status":"INVALID_ARGUMENT"}}"#
            ),
            "API key not valid"
        );
        // Ollama.
        assert_eq!(
            remote_message(r#"{"error":"model 'x' not found"}"#),
            "model 'x' not found"
        );
    }

    #[test]
    fn html_error_pages_become_plain_text() {
        let page = "<!DOCTYPE HTML>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
            <style type=\"text/css\">:root { color-scheme: light dark; }</style>\n\
            <title>Error response</title>\n</head>\n<body>\n<h1>Error response</h1>\n\
            <p>Error code: 501</p>\n<p>Message: Unsupported method (&#x27;POST&#x27;).</p>\n</body>\n</html>";
        let message = remote_message(page);
        assert_eq!(
            message,
            "Error response Error code: 501 Message: Unsupported method ('POST')."
        );
        assert!(!message.contains('<') && !message.contains("color-scheme"));
    }

    #[test]
    fn html_without_body_text_falls_back_to_the_title() {
        let page = "<html><head><title>502 Bad Gateway</title></head><body></body></html>";
        assert_eq!(remote_message(page), "502 Bad Gateway");
    }

    #[test]
    fn long_free_form_bodies_are_truncated() {
        let message = remote_message(&"word ".repeat(200));
        assert_eq!(message.chars().count(), ERROR_SNIPPET_LIMIT);
        assert!(message.ends_with('…'));
        let html = format!("<html><body>{}</body></html>", "x ".repeat(500));
        assert_eq!(remote_message(&html).chars().count(), ERROR_SNIPPET_LIMIT);
    }

    #[test]
    fn status_errors_scrub_the_secret_and_read_well() {
        let error = status_error(
            Provider::OpenAi,
            401,
            r#"{"error":{"message":"bad key sk-secret-1"}}"#,
            Some("sk-secret-1"),
        );
        assert_eq!(
            error.to_string(),
            "OpenAI returned HTTP 401 Unauthorized: bad key [redacted]"
        );
    }

    #[test]
    fn redaction_removes_the_exact_secret() {
        assert_eq!(
            redact("bad key sk-ant-secret here", Some("sk-ant-secret")),
            "bad key [redacted] here"
        );
        assert_eq!(redact("no secret", None), "no secret");
        assert_eq!(redact("too short", Some("abc")), "too short");
    }

    #[test]
    fn urls_are_validated() {
        assert_eq!(
            join_url("http://localhost:11434/", "/api/chat").expect("valid"),
            "http://localhost:11434/api/chat"
        );
        assert!(join_url("", "/x").is_err());
        assert!(join_url("localhost:1234", "/x").is_err());
    }

    #[test]
    fn numbers_accept_strings() {
        let value = serde_json::json!({"a": 12, "b": "34"});
        assert_eq!(pointer_u32(&value, "/a"), 12);
        assert_eq!(pointer_u32(&value, "/b"), 34);
        assert_eq!(pointer_u32(&value, "/missing"), 0);
    }
}
