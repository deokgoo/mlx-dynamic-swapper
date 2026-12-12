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

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, Method, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use futures_util::stream::BoxStream;
use futures_util::{Stream, StreamExt};
use reqwest::Client;
use serde_json::Value;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::sync::OwnedSemaphorePermit;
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
        }
        polled
    }
}

pub async fn forward_request(
    client: &Client,
    method: Method,
    uri_path: &str,
    target_port: u16,
    headers: HeaderMap,
    payload: Option<Value>,
    permit: Option<OwnedSemaphorePermit>,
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

    // ⏱ 총합 타임아웃 제거: 접속/읽기 타임아웃은 Client 레벨에서 세분화 관리
    let upstream_resp = req_builder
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
        .filter_map(|(k, v)| {
            HeaderName::from_bytes(k.as_str().as_bytes()).ok().map(|n| (n, v.clone()))
        })
        .collect();

    // 비동기 바이트 스트림 중계 (SSE 스트리밍 완벽 지원)
    // permit 보유 시 스트림 종료까지 생성 슬롯 유지 → 동시 prefill 충돌 방지
    let body = if is_chat && is_sse {
        // SSE: 라인 단위로 파싱해 delta.content를 스크럽한 뒤 재직렬화
        let scrubbed = SseScrubStream::new(upstream_resp.bytes_stream());
        let stream: BoxStream<'static, Result<Bytes, reqwest::Error>> = match permit {
            Some(p) => Box::pin(TrackedByteStream {
                inner: scrubbed,
                permit: Some(p),
            }),
            None => Box::pin(scrubbed),
        };
        Body::from_stream(stream)
    } else if is_chat && is_json {
        // 논-스트리밍 JSON: 전체 버퍼링 후 content 스크럽
        // (chat completion JSON은 통상 수 KB 이하 — 버퍼링 오버헤드 무해)
        match upstream_resp.bytes().await {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(mut value) => {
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
                        match serde_json::to_vec(&value) {
                            Ok(new_bytes) => Body::from(new_bytes),
                            Err(_) => Body::from(bytes),
                        }
                    } else {
                        Body::from(bytes)
                    }
                }
                Err(_) => Body::from(bytes), // 파싱 불가 응답은 원본 통과
            },
            Err(e) => {
                error!(target: "proxy", "Failed to read upstream JSON body: {}", e);
                return Err((
                    StatusCode::BAD_GATEWAY,
                    format!("Upstream body read failed: {}", e),
                ));
            }
        }
    } else {
        let stream: BoxStream<'static, Result<Bytes, reqwest::Error>> = match permit {
            Some(p) => Box::pin(TrackedByteStream {
                inner: upstream_resp.bytes_stream(),
                permit: Some(p),
            }),
            None => Box::pin(upstream_resp.bytes_stream()),
        };
        Body::from_stream(stream)
    };

    response_builder
        .body(body)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
}
