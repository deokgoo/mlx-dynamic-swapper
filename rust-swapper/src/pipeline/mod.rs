//! [Inbound Payload Pipeline Architecture]
//! AI Agent ➔ MLX 모델 사이에서 요청 페이로드를 A ➔ B ➔ C ➔ D ➔ E 순차 통과시키며
//! 안전하게 정규화, 오타 교정, 안티-루프 가이드 주입을 수행하는 파이프라인 엔진입니다.

pub mod anti_loop;
pub mod compaction;
pub mod model_route;
pub mod response_scrub;
pub mod thinking;
pub mod tool_guard;

use serde_json::Value;
use std::sync::{Arc, Mutex};
use tracing::{error, info};

pub use anti_loop::AntiLoopGuardFilter;
pub use compaction::CompactionInterceptorFilter;
pub use model_route::ModelRouteFilter;
pub use thinking::ThinkingNormalizerFilter;
pub use tool_guard::UniversalToolGuardFilter;

/// AI Agent의 빈 응답/추론 복구 넛지(Recovery Nudge) 메시지인지 확인하는 헬퍼 함수
pub fn is_recovery_nudge_message(msg: &Value) -> bool {
    let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
    if role != "user" && role != "tool" {
        return false;
    }

    let check_text = |text: &str| -> bool {
        text.contains("추론이 완료되었습니다")
            || text.contains("최종 답변 본문을 명확하게 작성")
            || text.contains("_empty_recovery_synthetic")
            || text.contains("only internal reasoning and never produced a visible answer")
            || text.contains("Do not keep thinking")
            || text.contains("returned an empty response")
            || text.contains("Please process the tool results above and continue")
    };

    if let Some(content) = msg.get("content") {
        if let Some(s) = content.as_str() {
            if check_text(s) {
                return true;
            }
        } else if let Some(arr) = content.as_array() {
            for item in arr {
                if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                    if check_text(text) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// [Plugin States] 동작 계열 플러그인들의 런타임 on/off 상태
/// 코어 라우팅(ModelRoute)은 항상 켜져 있고, 이 플래그들은 토글 대상입니다.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PluginStates {
    pub tool_guard: bool,
    pub anti_loop: bool,
    pub compaction: bool,
    pub thinking: bool,
}

impl Default for PluginStates {
    fn default() -> Self {
        Self {
            tool_guard: true,
            anti_loop: true,
            compaction: true,
            thinking: true,
        }
    }
}

/// 파이프라인 실행 중 각 레이어 간에 공유되는 컨텍스트
#[derive(Debug, Clone)]
pub struct PipelineContext {
    pub target_model: String,
    pub is_compaction: bool,
    pub modified_layers: Vec<&'static str>,
}

impl PipelineContext {
    pub fn new(target_model: &str) -> Self {
        Self {
            target_model: target_model.to_string(),
            is_compaction: false,
            modified_layers: Vec::new(),
        }
    }

    pub fn record_modified(&mut self, layer_name: &'static str) {
        if !self.modified_layers.contains(&layer_name) {
            self.modified_layers.push(layer_name);
        }
    }
}

/// 모든 파이프라인 레이어가 구현하는 표준 인터페이스
pub trait PayloadFilter: Send + Sync {
    /// 레이어 명칭 (로그 및 관측성용)
    fn name(&self) -> &'static str;

    /// 레이어 활성화 여부
    fn is_enabled(&self, _ctx: &PipelineContext, _payload: &Value) -> bool {
        true
    }

    /// 페이로드 변환 실행
    fn apply(&self, ctx: &mut PipelineContext, payload: &mut Value) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;
}

/// 등록된 필터들을 A ➔ B ➔ C 순서로 통과시키는 파이프라인 실행기
pub struct RequestPipeline {
    filters: Vec<Box<dyn PayloadFilter>>,
    /// 런타임 플러그인 토글 상태 (Tauri 트레이/HTTP API에서 변경 가능)
    states: Arc<Mutex<PluginStates>>,
}

impl RequestPipeline {
    /// 기본 프로덕션 파이프라인 빌드
    pub fn build_default() -> Self {
        Self {
            filters: vec![
                Box::new(ModelRouteFilter),
                Box::new(ThinkingNormalizerFilter),
                Box::new(CompactionInterceptorFilter),
                Box::new(UniversalToolGuardFilter),
                Box::new(AntiLoopGuardFilter),
            ],
            states: Arc::new(Mutex::new(PluginStates::default())),
        }
    }

    /// 필터 이름에 해당하는 플러그인 on/off 설정
    /// 반환값: 적용 성공 여부 (알 수 없는 플러그인이면 false)
    pub fn set_plugin(&self, name: &str, enabled: bool) -> bool {
        let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        match name {
            "tool_guard" => states.tool_guard = enabled,
            "anti_loop" => states.anti_loop = enabled,
            "compaction" => states.compaction = enabled,
            "thinking" => states.thinking = enabled,
            _ => return false,
        }
        true
    }

    /// 현재 플러그인 상태 스냅샷
    pub fn plugin_states(&self) -> PluginStates {
        self.states.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 필터 이름이 토글 상태에 따라 실행 대상인지 판단
    fn is_filter_allowed(&self, filter_name: &str) -> bool {
        let states = self.states.lock().unwrap_or_else(|e| e.into_inner());
        match filter_name {
            // 코어 라우팅은 항상 실행
            "ModelRoute" => true,
            "ThinkingNormalizer" => states.thinking,
            "CompactionInterceptor" => states.compaction,
            "UniversalToolGuard" => states.tool_guard,
            "AntiLoopGuard" => states.anti_loop,
            _ => true,
        }
    }

    /// 파이프라인 순차 실행
    pub fn execute(&self, target_model: &str, payload: &mut Value) {
        let mut ctx = PipelineContext::new(target_model);

        for filter in &self.filters {
            if !self.is_filter_allowed(filter.name()) {
                info!(target: "pipeline", "⏭️ Layer '{}' skipped (plugin disabled)", filter.name());
                continue;
            }
            if filter.is_enabled(&ctx, payload) {
                if let Err(e) = filter.apply(&mut ctx, payload) {
                    error!(target: "pipeline", "❌ Layer '{}' execution failed: {}", filter.name(), e);
                }
            }
        }

        let chain_summary: Vec<&'static str> = self.filters.iter().map(|f| f.name()).collect();
        info!(
            target: "pipeline",
            "🚀 [Pipeline Passed] {} | Modified by: {:?}",
            chain_summary.join(" ➔ "),
            ctx.modified_layers
        );
    }
}

/// 레거시 및 간편 호출용 헬퍼 함수
#[allow(dead_code)]
pub fn process_chat_payload(payload: &mut Value, target_model: &str) {
    let pipeline = RequestPipeline::build_default();
    pipeline.execute(target_model, payload);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_pipeline_thinking_on() {
        let mut data = json!({
            "model": "any",
            "reasoning_effort": "high",
            "messages": [{"role": "user", "content": "hello"}]
        });

        process_chat_payload(&mut data, "/path/to/target/model");

        assert_eq!(data["model"], "/path/to/target/model");
        assert_eq!(data["reasoning_effort"], "high");
        assert_eq!(data["chat_template_kwargs"]["enable_thinking"], true);
        assert_eq!(data["chat_template_kwargs"]["reasoning_effort"], "high");
    }

    #[test]
    fn test_pipeline_thinking_off_explicit() {
        let mut data = json!({
            "model": "any",
            "reasoning_effort": "none",
            "messages": [{"role": "user", "content": "hello"}]
        });

        process_chat_payload(&mut data, "/path/to/target/model");

        assert_eq!(data["chat_template_kwargs"]["enable_thinking"], false);
        assert!(data.get("reasoning_effort").is_none());
    }

    #[test]
    fn test_pipeline_compaction() {
        let mut data = json!({
            "model": "any",
            "reasoning_effort": "high",
            "messages": [
                {"role": "user", "content": "Please summarize and compact the conversation state."}
            ]
        });

        process_chat_payload(&mut data, "/path/to/compact/model");

        assert_eq!(data["chat_template_kwargs"]["enable_thinking"], false);
        let content = data["messages"][0]["content"].as_str().unwrap();
        assert!(content.contains("[CRITICAL ARCHITECTURAL CONSTRAINTS FOR COMPACTION"));
    }

    #[test]
    fn test_pipeline_tool_guard_and_anti_loop() {
        let mut data = json!({
            "model": "any",
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "web_search",
                        "parameters": {
                            "properties": {
                                "query": { "type": "string" }
                            }
                        }
                    }
                }
            ],
            "messages": [
                {
                    "role": "assistant",
                    "tool_calls": [
                        {
                            "id": "tc1",
                            "type": "function",
                            "function": {
                                "name": "web_search",
                                "arguments": "{\"queries\": \"[\\\"일본 면세\\\", \\\"환급\\\"]\"}"
                            }
                        }
                    ]
                },
                {
                    "role": "tool",
                    "name": "web_search",
                    "content": "{\"success\": false, \"error\": \"DDGSException: query is mandatory.\"}"
                },
                {
                    "role": "user",
                    "content": "계속 진행해줘"
                }
            ]
        });

        process_chat_payload(&mut data, "/path/to/target/model");

        // 1. 도구 인자 오타 교정 확인
        let args_str = data["messages"][0]["tool_calls"][0]["function"]["arguments"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(args_str).unwrap();
        assert_eq!(parsed["query"], "일본 면세");
        assert!(parsed.get("queries").is_none());

        // 2. 동적 안티-루프 가이드 주입 확인
        let last_content = data["messages"][2]["content"].as_str().unwrap();
        assert!(last_content.contains("[CRITICAL RUNTIME GUIDANCE — ANTI-LOOP GUARD]"));
        assert!(last_content.contains("web_search"));
    }

    #[test]
    fn test_pipeline_fuzzy_parameter_mapping_read_file() {
        let mut data = json!({
            "model": "any",
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "read_file",
                        "parameters": {
                            "properties": {
                                "path": { "type": "string" },
                                "offset": { "type": "integer" }
                            }
                        }
                    }
                }
            ],
            "messages": [
                {
                    "role": "assistant",
                    "tool_calls": [
                        {
                            "id": "tc_rf",
                            "type": "function",
                            "function": {
                                "name": "read_file",
                                "arguments": "{\"paths\": \"/workspace/project/index.ts\"}"
                            }
                        }
                    ]
                }
            ]
        });

        process_chat_payload(&mut data, "/path/to/target/model");

        let args_str = data["messages"][0]["tool_calls"][0]["function"]["arguments"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(args_str).unwrap();
        assert_eq!(parsed["path"], "/workspace/project/index.ts");
        assert!(parsed.get("paths").is_none());
    }
}
