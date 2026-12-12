use super::{PayloadFilter, PipelineContext};
use serde_json::{json, Value};
use tracing::info;

pub const STRUCTURED_COMPACTION_CONSTRAINTS: &str = "\n\n========================================\n\
[CRITICAL ARCHITECTURAL CONSTRAINTS FOR COMPACTION — HIGHEST PRIORITY]\n\
1. ABSOLUTELY FORBIDDEN: Do NOT output turn-by-turn logs or long numbered action lists (e.g. '1. READ...', '2. PATCH...', 'Turn 1...', 'Turn 80...').\n\
2. MANDATORY COLLAPSE OF HISTORICAL ACTIONS: If the previous summary contains a long list of numbered actions (e.g. 1..80), DO NOT PRESERVE OR REPRODUCE THEM. You MUST collapse all historical actions into at most 3-5 concise bullet points.\n\
3. MANDATORY 4-SECTION SYNTHESIS: Distill the active conversation state directly into these 4 concise sections:\n\
   ## 1. Core Goal & User Intent\n\
   - Primary objectives, user preferences, and scope of work.\n\
   ## 2. Current Architecture & Code State\n\
   - Concrete list of modified files, created files, active services, config parameters, and environment state. (Include exact paths).\n\
   ## 3. Discovered Facts & Issues\n\
   - Root causes identified, bugs resolved, and any active blockers or errors still requiring resolution.\n\
   ## 4. Next Immediate Steps\n\
   - Prioritized bullet points of the exact next actions to take.\n\
4. STRICT TOKEN BUDGET: Total output MUST be under 500 words (~600 tokens). High density, zero fluff, zero timeline duplication.\n\
========================================\n";

/// 메시지 content(문자열 또는 멀티파트 배열)에서 텍스트를 안전하게 추출
fn extract_message_text(msg: &Value) -> String {
    match msg.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// OpenCode 2.4+ 압축(Compaction) 요청 감지 (Prefix Cache 재사용을 위해 tools가 함께 전송되므로 has_tools 무관하게 판별)
fn is_opencode_compaction_request(messages: &[Value]) -> bool {
    let last_msg = match messages.last() {
        Some(m) => m,
        None => return false,
    };
    let role = last_msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
    if role != "user" {
        return false;
    }

    let text = extract_message_text(last_msg);
    text.contains("You MUST summarize the conversation above into a structured summary")
        || text.contains("Update the existing checkpoint in the conversation above into one consolidated summary")
        || text.contains("The previous response did not fill in the required summary template")
        || (text.contains("You MUST use this format for your response")
            && text.contains("## Objective")
            && text.contains("## Work State"))
}

/// chat_template_kwargs 및 요청 루트에서 Thinking을 확실히 비활성화
fn force_thinking_off(obj: &mut serde_json::Map<String, Value>) {
    let mut kwargs = obj
        .get("chat_template_kwargs")
        .and_then(|k| k.as_object().cloned())
        .unwrap_or_default();
    kwargs.insert("enable_thinking".to_string(), json!(false));
    kwargs.remove("reasoning_effort");
    obj.insert("chat_template_kwargs".to_string(), Value::Object(kwargs));
    obj.remove("reasoning_effort");
    if let Some(extra) = obj.get_mut("extra_body").and_then(|e| e.as_object_mut()) {
        extra.remove("reasoning_effort");
    }
}

/// 3단계: 컨텍스트 압축(Compaction) 감지 시 Thinking 비활성화 및 (비-OpenCode 경로에 한해) 4섹션 고밀도 압축 제약조건 주입
pub struct CompactionInterceptorFilter;

impl PayloadFilter for CompactionInterceptorFilter {
    fn name(&self) -> &'static str {
        "CompactionInterceptor"
    }

    fn apply(&self, ctx: &mut PipelineContext, payload: &mut Value) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let obj = match payload.as_object_mut() {
            Some(o) => o,
            None => return Ok(()),
        };

        // 1. OpenCode 압축 요청 우선 감지 (tools 배열 존재 여부 무관, 문자열/배열 content 모두 지원)
        let is_opencode_compaction = obj
            .get("messages")
            .and_then(|m| m.as_array())
            .map(|msgs| is_opencode_compaction_request(msgs))
            .unwrap_or(false);

        if is_opencode_compaction {
            ctx.is_compaction = true;
            force_thinking_off(obj);
            ctx.record_modified(self.name());
            info!(
                target: "pipeline",
                "🗜️ [CompactionInterceptor] OpenCode compaction detected (tools preserved) -> Force thinking OFF (keeping native OpenCode template)"
            );
            return Ok(());
        }

        // 2. 일반/Hermes 압축 요청 감지 (tools 없음 + 요약/압축 키워드)
        let has_tools = obj.get("tools").and_then(|t| t.as_array()).map_or(false, |a| !a.is_empty());
        let mut is_generic_compaction = false;

        if !has_tools {
            if let Some(messages) = obj.get("messages").and_then(|m| m.as_array()) {
                for msg in messages {
                    let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
                    if role == "system" || role == "user" {
                        let content_lower = extract_message_text(msg).to_lowercase();
                        if content_lower.contains("summarize")
                            || content_lower.contains("compact")
                            || content_lower.contains("요약")
                        {
                            is_generic_compaction = true;
                            break;
                        }
                    }
                }
            }
        }

        if is_generic_compaction {
            ctx.is_compaction = true;
            force_thinking_off(obj);
            ctx.record_modified(self.name());

            info!(target: "pipeline", "🗜️ [CompactionInterceptor] Compaction detected -> Force thinking OFF & inject structured constraints");

            if let Some(messages) = obj.get_mut("messages").and_then(|m| m.as_array_mut()) {
                if let Some(last_msg) = messages.last_mut().and_then(|m| m.as_object_mut()) {
                    if let Some(content) = last_msg.get_mut("content") {
                        if let Some(s) = content.as_str() {
                            let new_content = format!("{}{}", s, STRUCTURED_COMPACTION_CONSTRAINTS);
                            *content = json!(new_content);
                        } else if let Some(arr) = content.as_array_mut() {
                            arr.push(json!({
                                "type": "text",
                                "text": STRUCTURED_COMPACTION_CONSTRAINTS
                            }));
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::process_chat_payload;

    #[test]
    fn test_opencode_compaction_with_tools_forces_thinking_off_without_overwriting_template() {
        let mut payload = json!({
            "model": "qwen3.8-27b-dspark",
            "tools": [
                {
                    "type": "function",
                    "function": { "name": "read", "parameters": {} }
                }
            ],
            "messages": [
                {"role": "system", "content": "You are OpenCode."},
                {"role": "user", "content": "Fix the bug."},
                {"role": "assistant", "content": "Working on it."},
                {
                    "role": "user",
                    "content": "You MUST summarize the conversation above into a structured summary that will be given to another agent to resume the work.\n\n## Objective\n## Work State"
                }
            ]
        });

        process_chat_payload(&mut payload, "/path/to/qwen");

        assert_eq!(payload["chat_template_kwargs"]["enable_thinking"], false);
        assert!(payload["chat_template_kwargs"].get("reasoning_effort").is_none());
        assert!(payload.get("reasoning_effort").is_none());
        let last_content = payload["messages"][3]["content"].as_str().unwrap();
        assert!(!last_content.contains("[CRITICAL ARCHITECTURAL CONSTRAINTS FOR COMPACTION"));
    }

    #[test]
    fn test_opencode_compaction_checkpoint_update_array_content() {
        let mut payload = json!({
            "model": "qwen3.8-27b-dspark",
            "tools": [{"type": "function", "function": {"name": "bash"}}],
            "messages": [
                {"role": "system", "content": "You are OpenCode."},
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "text",
                            "text": "Update the existing checkpoint in the conversation above into one consolidated summary."
                        }
                    ]
                }
            ]
        });

        process_chat_payload(&mut payload, "/path/to/qwen");

        assert_eq!(payload["chat_template_kwargs"]["enable_thinking"], false);
        assert!(payload.get("reasoning_effort").is_none());
    }

    #[test]
    fn test_opencode_compaction_skips_anti_loop_system_mutation() {
        let mut payload = json!({
            "model": "qwen3.8-27b-dspark",
            "tools": [{"type": "function", "function": {"name": "bash"}}],
            "messages": [
                {"role": "system", "content": "Base system prompt."},
                {"role": "tool", "name": "bash", "content": "Error: command failed"},
                {
                    "role": "user",
                    "content": "You MUST summarize the conversation above into a structured summary."
                }
            ]
        });

        process_chat_payload(&mut payload, "/path/to/qwen");

        assert_eq!(payload["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(payload["messages"][0]["content"], "Base system prompt.");
    }
}
