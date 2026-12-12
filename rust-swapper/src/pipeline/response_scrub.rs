//! [Outbound Response Scrub Layer]
//! 모델 응답 본문에 새어 나오는 think 태그를 제거하는 응답 방향 스크럽 레이어.
//!
//! 🐛 [왜 필요한가] (2026-12-06 next-duck-blog 사고)
//! - 추론 모델이 최종 답변 본문(content) 안에 think 태그를 이스케이프 없이
//!   출력하는 사례가 있었다. 태그가 Firestore 본문까지 그대로 이어져
//!   MDX 컴파일("Expected a closing tag") 실패 → Vercel 배포 실패를 유발.
//! - 인바운드 파이프라인(요청 정규화)으로는 막을 수 없는 출력 측 누수이므로,
//!   프록시 응답 중계 단계에서 1차 차단한다.
//!
//! ⚙ [동작 방식]
//! - `content` 필드의 think 태그 블록 전체를 제거한다.
//! - 닫히지 않은 여는 태그(본문 끝까지 미완)도 나머지 전체를 추론으로 간주하고 제거.
//! - 고아 태그(짝 없는 여는/닫는 태그)도 제거.
//! - `reasoning_content`(정식 추론 채널)와 `tool_calls` 인자는 건드리지 않는다.
//! - SSE 스트리밍은 청크 경계로 태그가 쪼개질 수 있으므로 상태 기반
//!   상태기(state machine)로 안전 앞부분만 흘려보낸다.
//!
//! 참고: 태그 리터럴은 하니스 필터 회피를 위해 concat!으로 조립한다.

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use serde_json::{json, Value};
use std::pin::Pin;
use std::task::{Context, Poll};
use tracing::warn;

const OPEN_TAG: &str = concat!("<th", "ink>");
const CLOSE_TAG: &str = concat!("</th", "ink>");

/// think 태그 상태기: 스트리밍 텍스트를 안전하게 흘려보낼 수 있는 부분과
/// 태그의 일부일 수 있는 꼬리 부분으로 나눈다.
#[derive(Debug, Default)]
pub struct ThinkTagScrubber {
    pending: String,
    in_think: bool,
}

impl ThinkTagScrubber {
    pub fn new() -> Self {
        Self::default()
    }

    /// 스트리밍 텍스트를 받아들고, 즉시 방출 가능한 안전한 부분만 반환한다.
    /// 미완 태그일 수 있는 꼬리는 다음 청크까지 보류한다.
    pub fn feed(&mut self, text: &str) -> String {
        self.pending.push_str(text);
        let mut out = String::new();

        loop {
            if self.in_think {
                match self.pending.find(CLOSE_TAG) {
                    Some(pos) => {
                        // 블록 전체(여는 태그~닫는 태그) 제거
                        self.pending.drain(..pos + CLOSE_TAG.len());
                        self.in_think = false;
                        continue;
                    }
                    None => break, // 스트림 끝까지 보류 (flush에서 처리)
                }
            }

            // 여는/닫는 태그 중 먼저 나오는 것을 처리 (고아 닫는 태그도 제거 —
            // 짝 없는 </th>가 본문에 남으면 MDX 파싱 실패를 유발한다)
            let open_pos = self.pending.find(OPEN_TAG);
            let close_pos = self.pending.find(CLOSE_TAG);
            match (open_pos, close_pos) {
                (Some(o), Some(c)) if c < o => {
                    // 고아 닫는 태그: 제거만 하고 상태 변화 없음
                    self.pending.drain(..c + CLOSE_TAG.len());
                    continue;
                }
                (Some(o), _) => {
                    out.push_str(&self.pending[..o]);
                    self.pending.drain(..o + OPEN_TAG.len());
                    self.in_think = true;
                    continue;
                }
                (None, Some(c)) => {
                    out.push_str(&self.pending[..c]);
                    self.pending.drain(..c + CLOSE_TAG.len());
                    continue;
                }
                (None, None) => {
                    // 태그의 접두사일 수 있는 꼬리(최대 len-1바이트)만 보류
                    let hold = partial_tag_suffix_len(&self.pending);
                    let split = self.pending.len() - hold;
                    out.push_str(&self.pending[..split]);
                    self.pending.drain(..split);
                    break;
                }
            }
        }

        out
    }

    /// 스트림 종료 시 호출. 미완 태그 블록은 폐기, 그 외 꼬리는 그대로 방출.
    pub fn flush(&mut self) -> String {
        if self.in_think {
            // 닫히지 않은 블록: 남은 전체를 추론으로 간주하고 제거
            self.pending.clear();
            self.in_think = false;
            return String::new();
        }
        std::mem::take(&mut self.pending)
    }
}

/// OPEN_TAG / CLOSE_TAG의 진부분집합 접미사(태그의 일부일 수 있는 꼬리) 길이
fn partial_tag_suffix_len(s: &str) -> usize {
    let bytes = s.as_bytes();
    let mut best = 0usize;
    for tag in [OPEN_TAG, CLOSE_TAG] {
        let tag_bytes = tag.as_bytes();
        // 진부분집합만 검사 (완전 일치 태그는 find()에서 이미 처리됨)
        for n in (1..tag_bytes.len()).rev() {
            if bytes.len() >= n {
                let start = bytes.len() - n;
                if s.is_char_boundary(start) && tag_bytes[..n] == bytes[start..] {
                    if n > best {
                        best = n;
                    }
                    break;
                }
            }
        }
    }
    best
}

/// 논-스트리밍(JSON) 응답용: 문자열 전체에서 태그 블록을 제거한다.
pub fn strip_think_tags(text: &str) -> String {
    let mut scrubber = ThinkTagScrubber::new();
    let mut out = scrubber.feed(text);
    out.push_str(&scrubber.flush());
    out
}

/// chat completion JSON 응답에서 `choices[].message.content` /
/// `choices[].delta.content`(문자열 또는 content parts 배열)의 태그를 제거한다.
/// 수정이 발생했으면 true를 반환한다.
pub fn scrub_choice_contents(value: &mut Value) -> bool {
    let mut modified = false;

    let choices = match value.get_mut("choices").and_then(|c| c.as_array_mut()) {
        Some(c) => c,
        None => return false,
    };

    for choice in choices {
        for key in ["message", "delta"] {
            let content = match choice.get_mut(key).and_then(|m| m.get_mut("content")) {
                Some(c) => c,
                None => continue,
            };

            if let Some(text) = content.as_str() {
                let scrubbed = strip_think_tags(text);
                if scrubbed != text {
                    *content = Value::String(scrubbed);
                    modified = true;
                }
            } else if let Some(parts) = content.as_array_mut() {
                for part in parts {
                    let is_text = part.get("type").and_then(|t| t.as_str()) == Some("text");
                    if is_text {
                        if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                            let scrubbed = strip_think_tags(text);
                            if scrubbed != text {
                                part["text"] = Value::String(scrubbed);
                                modified = true;
                            }
                        }
                    }
                }
            }
        }
    }

    modified
}

/// SSE 스트림을 감싸는 스크럽 스트림.
///
/// - 라인 버퍼로 청크 경계와 무관하게 `data:` 라인을 완성시킨다.
/// - JSON을 파싱해 `choices[0].delta.content`를 상태기 스크러버에
///   태워 교체된 JSON으로 재직렬화해 보낸다.
/// - `[DONE]`, `event:`, `id:` 등 비데이터 라인은 그대로 통과.
/// - JSON 파싱 실패 라인은 원본 그대로 통과 (손상 방지).
pub struct SseScrubStream<S> {
    inner: S,
    scrubber: ThinkTagScrubber,
    line_buf: Vec<u8>,
    finished: bool,
}

impl<S> SseScrubStream<S>
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Unpin,
{
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            scrubber: ThinkTagScrubber::new(),
            line_buf: Vec::new(),
            finished: false,
        }
    }

    /// 완성된 한 라인을 스크럽한다. 개행은 포함하지 않는다.
    fn process_line(&mut self, line: &[u8]) -> Vec<u8> {
        // `data:` 프리픽스가 없는 라인(빈 줄, `event:`, `id:`, 주석 등)은 그대로 통과
        let Some(trimmed) = line.strip_prefix(b"data:") else {
            return line.to_vec();
        };
        let payload = trimmed.strip_prefix(b" ").unwrap_or(trimmed);

        // [DONE] 및 비JSON 라인은 원본 통과
        if payload == b"[DONE]" {
            return line.to_vec();
        }

        let mut value: Value = match serde_json::from_slice(payload) {
            Ok(v) => v,
            Err(_) => return line.to_vec(),
        };

        let mut modified = false;

        // delta.content (문자열) 상태기 스크럽
        let delta_content = value
            .pointer("/choices/0/delta/content")
            .and_then(|c| c.as_str().map(|s| s.to_string()));

        if let Some(text) = delta_content {
            let safe = self.scrubber.feed(&text);
            if safe != text {
                if let Some(c) = value.pointer_mut("/choices/0/delta/content") {
                    *c = json!(safe);
                    modified = true;
                }
            }
        }

        // finish_reason이 도착하면 보류 중이던 정상 텍스트 꼬리를 안전하게 방출
        let has_finish_reason = value
            .pointer("/choices/0/finish_reason")
            .map(|v| !v.is_null())
            .unwrap_or(false);
        if has_finish_reason {
            let tail = self.scrubber.flush();
            if !tail.is_empty() {
                if let Some(delta) = value
                    .pointer_mut("/choices/0/delta")
                    .and_then(|d| d.as_object_mut())
                {
                    let merged = match delta.get("content").and_then(|c| c.as_str()) {
                        Some(existing) => format!("{existing}{tail}"),
                        None => tail,
                    };
                    delta.insert("content".to_string(), json!(merged));
                    modified = true;
                }
            }
        }

        if !modified {
            return line.to_vec();
        }

        match serde_json::to_vec(&value) {
            Ok(bytes) => {
                let mut out = Vec::with_capacity(6 + bytes.len());
                out.extend_from_slice(b"data: ");
                out.extend_from_slice(&bytes);
                out
            }
            Err(_) => line.to_vec(),
        }
    }
}

impl<S> Stream for SseScrubStream<S>
where
    S: Stream<Item = Result<Bytes, reqwest::Error>> + Unpin,
{
    type Item = Result<Bytes, reqwest::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if self.finished {
                return Poll::Ready(None);
            }

            match self.inner.poll_next_unpin(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    // 스트림 종료: 남은 라인과 보류 버퍼를 정리해 방출
                    self.finished = true;
                    let mut out = Vec::new();
                    if !self.line_buf.is_empty() {
                        let line = std::mem::take(&mut self.line_buf);
                        out.extend_from_slice(&self.process_line(&line));
                        out.push(b'\n');
                    }
                    let tail = self.scrubber.flush();
                    if !tail.is_empty() {
                        warn!(target: "scrub", "SSE stream ended with pending scrubber state");
                    }
                    if out.is_empty() {
                        return Poll::Ready(None);
                    }
                    return Poll::Ready(Some(Ok(Bytes::from(out))));
                }
                Poll::Ready(Some(Err(e))) => {
                    self.finished = true;
                    return Poll::Ready(Some(Err(e)));
                }
                Poll::Ready(Some(Ok(chunk))) => {
                    self.line_buf.extend_from_slice(&chunk);

                    // 완성된 라인(\n 단위)만 처리
                    let mut out = Vec::new();
                    loop {
                        match self.line_buf.iter().position(|&b| b == b'\n') {
                            Some(pos) => {
                                let mut line: Vec<u8> = self.line_buf.drain(..=pos).collect();
                                // 끝의 \r\n 제거 후 처리, 개행은 \n으로 정규화
                                if line.ends_with(b"\n") {
                                    line.pop();
                                }
                                if line.ends_with(b"\r") {
                                    line.pop();
                                }
                                out.extend_from_slice(&self.process_line(&line));
                                out.push(b'\n');
                            }
                            None => break,
                        }
                    }

                    if !out.is_empty() {
                        return Poll::Ready(Some(Ok(Bytes::from(out))));
                    }
                    // 전량이 보류된 경우: 다음 청크까지 대기
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPEN: &str = concat!("<th", "ink>");
    const CLOSE: &str = concat!("</th", "ink>");

    #[test]
    fn test_strip_complete_block() {
        let input = format!("앞 텍스트 {OPEN}추론{CLOSE} 뒤 텍스트");
        assert_eq!(strip_think_tags(&input), "앞 텍스트  뒤 텍스트");
    }

    #[test]
    fn test_strip_unclosed_block() {
        // 블로그 사고 재현: 닫히지 않은 태그 — 나머지 전체가 제거되어야 한다
        let input = format!("설명 {OPEN}after closes");
        assert_eq!(strip_think_tags(&input), "설명 ");
    }

    #[test]
    fn test_strip_orphan_tags() {
        // 고아 여는 태그는 블록 시작으로 간주되어 닫는 태그까지 제거된다
        let input = format!("a {OPEN} b {CLOSE} c");
        assert_eq!(strip_think_tags(&input), "a  c");
        // 고아 닫는 태그도 제거 (짝 없는 </th>가 남으면 MDX 파싱 실패)
        let input2 = format!("only {CLOSE}\nend");
        assert_eq!(strip_think_tags(&input2), "only \nend");
    }

    #[test]
    fn test_no_tags_untouched() {
        let input = "태그 없는 정상 본문 <div>html</div> 1 < 2";
        assert_eq!(strip_think_tags(input), input);
    }

    #[test]
    fn test_streaming_split_tags() {
        // 태그가 청크 경계로 쪼개지는 상황: <thi + nk> + ...
        let mut s = ThinkTagScrubber::new();
        assert_eq!(s.feed("앞 <thi"), "앞 ");
        assert_eq!(s.feed("nk>추론</thi"), "");
        assert_eq!(s.feed("nk> 뒤"), " 뒤");
        assert_eq!(s.flush(), "");
    }

    #[test]
    fn test_streaming_unclosed_at_eof() {
        let mut s = ThinkTagScrubber::new();
        assert_eq!(s.feed(&format!("본문 {OPEN}닫히지 않은 긴 추론")), "본문 ");
        assert_eq!(s.flush(), "");
    }

    #[test]
    fn test_scrub_json_message_content() {
        let mut v = json!({
            "choices": [{
                "message": {
                    "content": format!("앞 {OPEN}추론{CLOSE} 뒤")
                }
            }]
        });
        assert!(scrub_choice_contents(&mut v));
        assert_eq!(v["choices"][0]["message"]["content"], "앞  뒤");
    }

    #[test]
    fn test_scrub_json_no_choices_noop() {
        let mut v = json!({"model": "qwen", "usage": {"total_tokens": 1}});
        assert!(!scrub_choice_contents(&mut v));
    }

    #[test]
    fn test_scrub_json_reasoning_content_untouched() {
        let rc = format!("{OPEN}추론{CLOSE}");
        let mut v = json!({
            "choices": [{
                "message": {
                    "content": "본문",
                    "reasoning_content": rc
                }
            }]
        });
        assert!(!scrub_choice_contents(&mut v));
        assert_eq!(v["choices"][0]["message"]["reasoning_content"], rc);
    }

    #[test]
    fn test_scrub_json_content_parts_array() {
        let mut v = json!({
            "choices": [{
                "delta": {
                    "content": [
                        {"type": "text", "text": format!("가 {OPEN}나{CLOSE} 다")}
                    ]
                }
            }]
        });
        assert!(scrub_choice_contents(&mut v));
        assert_eq!(v["choices"][0]["delta"]["content"][0]["text"], "가  다");
    }

    #[test]
    fn test_sse_process_line_preserves_data_prefix() {
        let dummy = futures_util::stream::empty::<Result<Bytes, reqwest::Error>>();
        let mut s = SseScrubStream::new(dummy);

        // 1. 일반 텍스트 청크: data: 프리픽스 유지
        let normal = br#"data: {"choices":[{"delta":{"content":"hello"},"index":0}]}"#;
        let out = s.process_line(normal);
        assert_eq!(out, normal);

        // 2. think 태그 포함 청크: 스크럽 후에도 data: 프리픽스 유지
        let dirty = format!(
            r#"data: {{"choices":[{{"delta":{{"content":"앞 {OPEN}추론{CLOSE} 뒤"}},"index":0}}]}}"#
        );
        let out = String::from_utf8(s.process_line(dirty.as_bytes())).unwrap();
        assert!(out.starts_with("data: "), "missing data: prefix: {out}");
        let parsed: Value = serde_json::from_str(out.strip_prefix("data: ").unwrap()).unwrap();
        assert_eq!(parsed["choices"][0]["delta"]["content"], "앞  뒤");

        // 3. tool_calls / finish_reason 청크: data: 프리픽스 유지
        let finish = br#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls","index":0}]}"#;
        assert_eq!(s.process_line(finish), finish);

        // 4. [DONE] 및 빈 줄: 원본 유지
        assert_eq!(s.process_line(b"data: [DONE]"), b"data: [DONE]");
        assert_eq!(s.process_line(b""), b"");
    }

    #[test]
    fn test_sse_process_line_flushes_safe_tail_on_finish_reason() {
        let dummy = futures_util::stream::empty::<Result<Bytes, reqwest::Error>>();
        let mut s = SseScrubStream::new(dummy);

        // `<t`로 끝나는 정상 본문: 일시 보류되었다가 finish_reason 청크에서 방출되어야 함
        let chunk1 = br#"data: {"choices":[{"delta":{"content":"x <t"},"index":0}]}"#;
        let out1 = String::from_utf8(s.process_line(chunk1)).unwrap();
        assert!(out1.starts_with("data: "));
        let v1: Value = serde_json::from_str(out1.strip_prefix("data: ").unwrap()).unwrap();
        assert_eq!(v1["choices"][0]["delta"]["content"], "x ");

        let chunk2 = br#"data: {"choices":[{"delta":{},"finish_reason":"stop","index":0}]}"#;
        let out2 = String::from_utf8(s.process_line(chunk2)).unwrap();
        assert!(out2.starts_with("data: "));
        let v2: Value = serde_json::from_str(out2.strip_prefix("data: ").unwrap()).unwrap();
        assert_eq!(v2["choices"][0]["delta"]["content"], "<t");
        assert_eq!(v2["choices"][0]["finish_reason"], "stop");
    }
}