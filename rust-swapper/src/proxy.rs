//! [Reverse Proxy & SSE Streaming Module]
//! 클라이언트의 HTTP 요청을 내부 MLX 서버 포트로 전달하고 응답/스트리밍을 중계합니다.
//!
//! 💡 [Python vs Rust 비교 학습]
//! - Python:
//!     async with client.stream(method, url, headers=headers, json=data) as resp:
//!         return StreamingResponse(resp.aiter_bytes(), media_type=resp.headers.get("content-type"))
//! - Rust:
//!     reqwest의 `bytes_stream()`을 Axum의 `Body::from_stream`으로 변환하여
//!     비동기 무복사(Zero-copy)에 가까운 초고속 SSE 중계를 실현한다.
//!
//! ⏱ [Timeout 전략] (2026-11-24 agy-err-analysis P0-1)
//! - 기존: `.timeout(600s)` — 요청 전체(접속+본문 수신) 총합 타임아웃.
//!   긴 스트리밍(95K 컨텍스트 prefill + 저속 디코딩)이 10분을 넘기면
//!   정상 생성을 중간에 잘라 502 "stream disconnected"를 발생시켰다.
//! - 현재: Client 레벨 `connect_timeout(30s)` + `read_timeout(600s)`으로 분리.
//!   read_timeout은 reqwest가 응답 바디의 *각 chunk 읽기*에 적용하므로(총합 아님),
//!   10분간 어떤 데이터도 오지 않는(진짜 멈춘) 스트림만 죽이고,
//!   chunk가 계속 도착하는 긴 생성은 무제한으로 흘려보낸다.

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderName, Method, StatusCode};
use axum::response::Response;
use futures_util::stream::BoxStream;
use futures_util::{Stream, StreamExt};
use reqwest::Client;
use serde_json::Value;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::sync::OwnedSemaphorePermit;
use tokio_stream::wrappers::ReceiverStream;
use tracing::{error, info};

use crate::pipeline::response_scrub::{scrub_choice_contents, SseScrubStream};

/// 생성 슬롯(세마포어 permit)을 스트림 종료까지 보유한다.
///
/// MLX 백엔드가 여러 prefill을 동시에 돌리면 Metal VRAM이 OOM으로
/// 커맨드 버퍼를 죽이는 현상(2026-11-23 18:33, 95K prompt × 4 동시)을
/// 방지하기 위해, 응답 바디 스트림이 끝나거나 죽을 때까지 permit을
/// 이 구조체가 보유한다. drop 시 슬롯이 자동 반환된다.
pub struct TrackedByteStream<S: Stream> {
    inner: S,
    permit: Option<OwnedSemaphorePermit>,
    on_complete: Option<Box<dyn FnOnce() + Send>>,
}

impl<S> Stream for TrackedByteStream<S>
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Unpin,
{
    type Item = Result<Bytes, reqwest::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let polled = self.inner.poll_next_unpin(cx);
        if matches!(polled, Poll::Ready(None) | Poll::Ready(Some(Err(_)))) {
            self.permit = None; // 스트림 종료 → 슬롯 반환
            if let Some(cb) = self.on_complete.take() {
                cb();
            }
        }
        polled
    }
}

/// base 스트림에 (선택) usage 카운팅 tee와 (선택) permit 추상을 합성한다.
///
/// - `on_usage`가 주어지면 청크를 클라이언트로 전달하면서 버퍼에 누적하고,
///   스트림 종료 후 OpenAI 호환 `usage` 필드를 파싱해 콜백으로 보고한다.
/// - `permit`이 주어지면 `TrackedByteStream`으로 감싸 응답 스트림이 끝날
///   때까지 생성 슬롯을 보유한다(Metal OOM 방지).
fn wrap_stream<S>(
    base: S,
    permit: Option<OwnedSemaphorePermit>,
    on_usage: Option<Box<dyn Fn(u64, u64) + Send + 'static>>,
    on_complete: Option<Box<dyn FnOnce() + Send + 'static>>,
) -> BoxStream<'static, Result<Bytes, reqwest::Error>>
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Send + Unpin + 'static,
{
    match on_usage {
        None => match (permit, on_complete) {
            (None, None) => Box::pin(base),
            (permit, on_complete) => Box::pin(TrackedByteStream {
                inner: base,
                permit,
                on_complete,
            }),
        },
        Some(cb) => {
            // tee: 청크를 클라이언트로 전달하면서 버퍼에 누적, 종료 후 usage 파싱.
            // permit은 수신측(rx)이 아니라 이 태스크가 소유한다 (차단 3).
            // 클라이언트가 disconnect해도 백엔드 생성은 즉시 멈추지 않으므로
            // (연결 종료를 다음 쓰기 시점에야 감지하는 백엔드 실측), 스트림을
            // drop하고 슬롯을 푸는 대신 백엔드 스트림이 끝날 때까지 drain하며
            // permit을 보유한다. 그래야 동시 생성 수가 슬롯 수를 넘지 않는다.
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, reqwest::Error>>(32);
            tokio::spawn(async move {
                let _permit = permit;
                let mut stream = base;
                let mut acc: Vec<u8> = Vec::new();
                let mut client_gone = false;
                while let Some(chunk) = stream.next().await {
                    if let Ok(b) = &chunk {
                        acc.extend_from_slice(b);
                    }
                    if !client_gone {
                        // tx.closed()와 경합시켜, 끊긴 클라이언트 때문에
                        // 채널 버퍼가 차서 drain이 막히지 않게 한다.
                        tokio::select! {
                            biased;
                            _ = tx.closed() => client_gone = true,
                            sent = tx.send(chunk) => {
                                if sent.is_err() {
                                    client_gone = true;
                                }
                            }
                        }
                    }
                }
                if let Some((tin, tout)) = extract_usage(&acc) {
                    cb(tin, tout);
                }
                // 백엔드 스트림이 실제로 끝난 시점 (클라이언트 disconnect 포함).
                // idle 기준점을 요청 시작이 아닌 완료 시점으로 갱신하기 위함이다.
                if let Some(done) = on_complete {
                    done();
                }
            });
            Box::pin(ReceiverStream::new(rx))
        }
    }
}

/// [Token Counting] 응답 스트림을 tee(복제)해서 전달하면서, 스트림 종료 후
/// 응답 본문에서 OpenAI 호환 `usage` 필드를 파싱해 콜백으로 보고합니다.
/// - SSE 스트리밍: `data: {...}` 라인별 파싱 (마지막 청크의 usage 포착)
/// - 논스트리밍 JSON: 본문 전체 파싱
/// 업스트림으로 보낼 본문. JSON은 파이프라인 가공을 거친 값,
/// 그 외(멀티파트 등 비-JSON)는 원본 바이트 그대로 전달한다(#18).
#[derive(Clone)]
pub enum ForwardBody {
    Json(Value),
    Raw(Bytes),
}

pub async fn forward_request_with_usage(
    client: &Client,
    method: Method,
    uri_path: &str,
    target_port: u16,
    headers: HeaderMap,
    payload: Option<ForwardBody>,
    permit: Option<OwnedSemaphorePermit>,
    on_usage: impl Fn(u64, u64) + Send + 'static,
    on_complete: impl FnOnce() + Send + 'static,
) -> Result<Response, (StatusCode, String)> {
    forward_inner(
        client,
        method,
        uri_path,
        target_port,
        headers,
        payload,
        permit,
        Some(Box::new(on_usage)),
        Some(Box::new(on_complete)),
    )
    .await
}

/// 프록시가 그대로 전달하면 안 되는 연결 단위(hop-by-hop) 헤더인지.
fn is_hop_by_hop(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "transfer-encoding" | "connection" | "keep-alive" | "te" | "trailer" | "upgrade" | "proxy-connection"
    )
}

async fn forward_inner(
    client: &Client,
    method: Method,
    uri_path: &str,
    target_port: u16,
    headers: HeaderMap,
    payload: Option<ForwardBody>,
    permit: Option<OwnedSemaphorePermit>,
    on_usage: Option<Box<dyn Fn(u64, u64) + Send + 'static>>,
    on_complete: Option<Box<dyn FnOnce() + Send + 'static>>,
) -> Result<Response, (StatusCode, String)> {
    let mut on_complete = on_complete;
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

    match payload {
        Some(ForwardBody::Json(json_body)) => {
            req_builder = req_builder.json(&json_body);
        }
        Some(ForwardBody::Raw(raw)) => {
            req_builder = req_builder.body(raw);
        }
        None => {}
    }

    // ⏱ 총합 타임아웃 제거: 접속/읽기 타임아웃은 Client 레벨에서 세분화 관리
    let upstream_resp = req_builder
        .send()
        .await
        .map_err(|e| {
            error!(target: "proxy", "Failed to connect to internal model backend: {}", e);
            (StatusCode::BAD_GATEWAY, format!("Upstream connection failed: {}", e))
        });
    let upstream_resp = match upstream_resp {
        Ok(resp) => resp,
        Err(e) => {
            if let Some(done) = on_complete.take() {
                done();
            }
            return Err(e);
        }
    };

    let status = StatusCode::from_u16(upstream_resp.status().as_u16())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);

    let mut response_builder = Response::builder().status(status);

    for (k, v) in upstream_resp.headers().iter() {
        // 연결 단위(hop-by-hop) 헤더는 복사하지 않는다. 특히 transfer-encoding: chunked를
        // 버퍼링한 본문에 그대로 붙이면 hyper가 응답을 쓰지 못하고 연결을 닫는다.
        if is_hop_by_hop(k.as_str()) {
            continue;
        }
        if let Ok(name) = HeaderName::from_bytes(k.as_str().as_bytes()) {
            response_builder = response_builder.header(name, v.clone());
        }
    }

    // 🛡 [Outbound Scrub] chat/completions 응답의 content에 새어 나오는
    // think 태그를 제거한다 (2026-12-06 next-duck-blog 배포 실패 사고 재발 방지).
    // 그 외 엔드포인트는 기존 zero-copy 중계 유지.
    let is_chat = uri_path.contains("chat/completions");
    let content_type = upstream_resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let is_sse = content_type.contains("text/event-stream");
    let is_json = content_type.contains("application/json");

    // 응답 헤더를 미리 복사 (본문 소비로 upstream_resp가 이동하므로 사전 확보)
    let upstream_headers: Vec<(HeaderName, reqwest::header::HeaderValue)> = upstream_resp
        .headers()
        .iter()
        .filter(|(k, _)| !is_hop_by_hop(k.as_str()))
        .filter_map(|(k, v)| {
            HeaderName::from_bytes(k.as_str().as_bytes()).ok().map(|n| (n, v.clone()))
        })
        .collect();

    // 비동기 바이트 스트림 중계 (SSE 스트리밍 완벽 지원)
    // permit 보유 시 스트림 종료까지 생성 슬롯 유지 → 동시 prefill 충돌 방지
    let body = if is_chat && is_sse {
        // SSE: 라인 단위로 파싱해 delta.content를 스크럽한 뒤 재직렬화
        let scrubbed = SseScrubStream::new(upstream_resp.bytes_stream());
        Body::from_stream(wrap_stream(scrubbed, permit, on_usage, on_complete.take()))
    } else if is_chat && is_json {
        // 논-스트리밍 JSON: 전체 버퍼링 후 content 스크럽
        // (chat completion JSON은 통상 수 KB 이하 — 버퍼링 오버헤드 무해)
        // JSON은 본문 전체가 이미 도착한 상태이므로 permit은 함수 종료 시 자동 반환된다.
        match upstream_resp.bytes().await {
            Ok(bytes) => {
                let mut final_bytes = bytes;
                if let Ok(mut value) = serde_json::from_slice::<Value>(&final_bytes) {
                    if scrub_choice_contents(&mut value) {
                        info!(target: "scrub", "Stripped think tags from JSON response content");
                        // 스크럽으로 길이가 바뀌므로 content-length를 제거한
                        // 새 빌더로 헤더를 다시 구성한다 (Builder는 수정 불가).
                        response_builder = Response::builder().status(status);
                        for (name, v) in &upstream_headers {
                            if name == &axum::http::header::CONTENT_LENGTH {
                                continue;
                            }
                            response_builder =
                                response_builder.header(name.clone(), v.clone());
                        }
                        if let Ok(new_bytes) = serde_json::to_vec(&value) {
                            final_bytes = Bytes::from(new_bytes);
                        }
                    }
                }
                // [Token Counting] buffered 본문에서 usage 추출
                if let Some(cb) = on_usage {
                    if let Some((tin, tout)) = extract_usage(&final_bytes) {
                        cb(tin, tout);
                    }
                }
                if let Some(done) = on_complete.take() {
                    done();
                }
                Body::from(final_bytes)
            }
            Err(e) => {
                error!(target: "proxy", "Failed to read upstream JSON body: {}", e);
                if let Some(done) = on_complete.take() {
                    done();
                }
                return Err((
                    StatusCode::BAD_GATEWAY,
                    format!("Upstream body read failed: {}", e),
                ));
            }
        }
    } else {
        Body::from_stream(wrap_stream(upstream_resp.bytes_stream(), permit, on_usage, on_complete.take()))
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

    #[tokio::test]
    async fn test_tee_disconnect_holds_permit_until_backend_ends() {
        // 차단 3: 클라이언트 disconnect(rx drop) 후에도 백엔드 스트림이
        // 끝날 때까지 permit이 반환되면 안 된다 (동시 생성 수 ≤ 슬롯 수).
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let permit = sem.clone().acquire_owned().await.unwrap();
        // 150ms 간격으로 3개 청크를 내고 종료하는 느린 백엔드 대역
        let base = futures_util::stream::unfold(0u32, |n| async move {
            if n >= 3 {
                return None;
            }
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            Some((Ok(Bytes::from_static(b"data: {}\n\n")), n + 1))
        });
        let completed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let completed_cb = completed.clone();
        let wrapped = wrap_stream(
            Box::pin(base),
            Some(permit),
            Some(Box::new(|_, _| {})),
            Some(Box::new(move || {
                completed_cb.store(true, std::sync::atomic::Ordering::SeqCst);
            })),
        );
        assert_eq!(sem.available_permits(), 0, "slot held while streaming");

        drop(wrapped); // 클라이언트 disconnect
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            sem.available_permits(),
            0,
            "permit must stay held after disconnect until backend ends"
        );

        for _ in 0..200 {
            if sem.available_permits() == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(sem.available_permits(), 1, "permit released when backend ends");
        assert!(
            completed.load(std::sync::atomic::Ordering::SeqCst),
            "on_complete must fire when backend stream ends, even after disconnect"
        );
    }

    #[tokio::test]
    async fn test_tee_normal_completion_releases_permit_and_reports_usage() {
        let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let permit = sem.clone().acquire_owned().await.unwrap();
        let usage = std::sync::Arc::new(std::sync::Mutex::new(None));
        let usage_cb = usage.clone();
        let base = futures_util::stream::iter(vec![Ok(Bytes::from_static(
            br#"data: {"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":4}}"#,
        ))]);
        let mut wrapped = wrap_stream(
            base,
            Some(permit),
            Some(Box::new(move |tin, tout| {
                *usage_cb.lock().unwrap() = Some((tin, tout));
            })),
            None,
        );
        let mut received = Vec::new();
        while let Some(chunk) = wrapped.next().await {
            received.extend_from_slice(&chunk.unwrap());
        }
        assert!(!received.is_empty());
        for _ in 0..100 {
            if sem.available_permits() == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(sem.available_permits(), 1);
        assert_eq!(*usage.lock().unwrap(), Some((3, 4)));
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

    /// #10 + #18: 쿼리 문자열과 비-JSON 본문이 업스트림까지 그대로 간다.
    #[tokio::test]
    async fn test_forward_preserves_query_and_raw_body() {
        use axum::routing::any;
        use std::sync::{Arc, Mutex};

        let captured: Arc<Mutex<Option<(String, Bytes)>>> = Arc::new(Mutex::new(None));
        let captured_cb = captured.clone();
        let app = axum::Router::new().route(
            "/v1/audio/transcriptions",
            any(move |uri: axum::http::Uri, body: Bytes| {
                let captured = captured_cb.clone();
                async move {
                    *captured.lock().unwrap() = Some((uri.to_string(), body));
                    axum::Json(serde_json::json!({"ok": true}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let multipart = Bytes::from_static(
            b"--boundary\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\nBINARY\r\n--boundary--\r\n",
        );
        let resp = forward_request_with_usage(
            &Client::new(),
            Method::POST,
            "/v1/audio/transcriptions?language=ko&language=en&flag",
            port,
            HeaderMap::new(),
            Some(ForwardBody::Raw(multipart.clone())),
            None,
            |_, _| {},
            || {},
        )
        .await
        .expect("forward must succeed");
        assert_eq!(resp.status(), StatusCode::OK);

        let (uri, body) = captured.lock().unwrap().clone().expect("upstream hit");
        assert_eq!(uri, "/v1/audio/transcriptions?language=ko&language=en&flag");
        assert_eq!(body, multipart);
    }
}
