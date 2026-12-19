//! [Reverse Proxy & SSE Streaming Module]
//! 클라이언트의 HTTP 요청을 내부 MLX 서버 포트로 전달하고 응답/스트리밍을 중계합니다.
//! 
//! 💡 [Python vs Rust 비교 학습]
//! - Python:
//!     async with client.stream(method, url, headers=headers, json=data) as resp:
//!         return StreamingResponse(resp.aiter_bytes(), media_type=resp.headers.get("content-type"))
//! - Rust:
//!     reqwest의 `bytes_stream()`을 Axum의 `Body::from_stream`으로 변환하여
//!     비동기 무복사(Zero-copy)에 가까운 초고속 SSE 중계를 실현합니다.

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderName, Method, StatusCode};
use axum::response::Response;
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::Value;
use std::time::Duration;
use tokio_stream::wrappers::ReceiverStream;
use tracing::error;

pub async fn forward_request(
    client: &Client,
    method: Method,
    uri_path: &str,
    target_port: u16,
    headers: HeaderMap,
    payload: Option<Value>,
) -> Result<Response, (StatusCode, String)> {
    forward_inner(client, method, uri_path, target_port, headers, payload, None).await
}

/// [Token Counting] 응답 스트림을 tee(복제)해서 전달하면서, 스트림 종료 후
/// 응답 본문에서 OpenAI 호환 `usage` 필드를 파싱해 콜백으로 보고합니다.
/// - SSE 스트리밍: `data: {...}` 라인별 파싱 (마지막 청크의 usage 포착)
/// - 논스트리밍 JSON: 본문 전체 파싱
pub async fn forward_request_with_usage(
    client: &Client,
    method: Method,
    uri_path: &str,
    target_port: u16,
    headers: HeaderMap,
    payload: Option<Value>,
    on_usage: impl Fn(u64, u64) + Send + 'static,
) -> Result<Response, (StatusCode, String)> {
    forward_inner(client, method, uri_path, target_port, headers, payload, Some(Box::new(on_usage))).await
}

async fn forward_inner(
    client: &Client,
    method: Method,
    uri_path: &str,
    target_port: u16,
    headers: HeaderMap,
    payload: Option<Value>,
    on_usage: Option<Box<dyn Fn(u64, u64) + Send + 'static>>,
) -> Result<Response, (StatusCode, String)> {
    let target_url = format!("http://127.0.0.1:{}{}", target_port, uri_path);

    let mut req_builder = client.request(method.clone(), &target_url);

    // 헤더 복사 (host 헤더는 대상 서버에 맞게 제외)
    for (name, val) in headers.iter() {
        if name != "host" && name != "content-length" {
            if let Ok(h_name) = HeaderName::from_bytes(name.as_str().as_bytes()) {
                req_builder = req_builder.header(h_name, val.clone());
            }
        }
    }

    if let Some(json_body) = payload {
        req_builder = req_builder.json(&json_body);
    }

    let upstream_resp = req_builder
        .timeout(Duration::from_secs(600))
        .send()
        .await
        .map_err(|e| {
            error!(target: "proxy", "Failed to connect to internal model backend: {}", e);
            (StatusCode::BAD_GATEWAY, format!("Upstream connection failed: {}", e))
        })?;

    let status = StatusCode::from_u16(upstream_resp.status().as_u16())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);

    let mut response_builder = Response::builder().status(status);

    for (k, v) in upstream_resp.headers().iter() {
        if let Ok(name) = HeaderName::from_bytes(k.as_str().as_bytes()) {
            response_builder = response_builder.header(name, v.clone());
        }
    }

    // 바이트 스트림 중계 (SSE 스트리밍 완벽 지원)
    let body = match on_usage {
        None => Body::from_stream(upstream_resp.bytes_stream()),
        Some(cb) => {
            // tee: 청크를 클라이언트로 전달하면서 버퍼에 누적, 종료 후 usage 파싱
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, reqwest::Error>>(32);
            tokio::spawn(async move {
                let mut stream = upstream_resp.bytes_stream();
                let mut acc: Vec<u8> = Vec::new();
                while let Some(chunk) = stream.next().await {
                    if let Ok(b) = &chunk {
                        acc.extend_from_slice(b);
                    }
                    if tx.send(chunk).await.is_err() {
                        break; // 클라이언트 연결 종료
                    }
                }
                if let Some((tin, tout)) = extract_usage(&acc) {
                    cb(tin, tout);
                }
            });
            Body::from_stream(ReceiverStream::new(rx))
        }
    };

    response_builder
        .body(body)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}

/// 응답 본문에서 OpenAI 호환 usage 토큰 수 추출
fn extract_usage(bytes: &[u8]) -> Option<(u64, u64)> {
    // 1. 논스트리밍: 본문 전체를 JSON으로 파싱
    if let Ok(v) = serde_json::from_slice::<Value>(bytes) {
        if let Some((tin, tout)) = parse_usage_object(&v) {
            return Some((tin, tout));
        }
    }

    // 2. SSE 스트리밍: `data: {...}` 라인별 파싱
    let text = std::str::from_utf8(bytes).ok()?;
    let mut result = None;
    for line in text.lines() {
        let data = line.strip_prefix("data:").unwrap_or(line).trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(data) {
            if let Some(usage) = parse_usage_object(&v) {
                result = Some(usage);
            }
        }
    }
    result
}

fn parse_usage_object(v: &Value) -> Option<(u64, u64)> {
    let u = v.get("usage")?;
    let tin = u.get("prompt_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
    let tout = u.get("completion_tokens").and_then(|x| x.as_u64()).unwrap_or(0);
    if tin > 0 || tout > 0 {
        Some((tin, tout))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_usage_from_json_body() {
        let body = br#"{"id":"x","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":34}}"#;
        assert_eq!(extract_usage(body), Some((12, 34)));
    }

    #[test]
    fn test_extract_usage_from_sse_stream() {
        let sse = b"data: {\"choices\":[{\"delta\":{}}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":7}}\n\ndata: [DONE]\n\n";
        assert_eq!(extract_usage(sse), Some((5, 7)));
    }

    #[test]
    fn test_extract_usage_none_when_absent() {
        let body = br#"{"id":"x","choices":[]}"#;
        assert_eq!(extract_usage(body), None);
    }

    #[test]
    fn test_extract_usage_ignores_zero_usage() {
        let body = br#"{"usage":{"prompt_tokens":0,"completion_tokens":0}}"#;
        assert_eq!(extract_usage(body), None);
    }
}
