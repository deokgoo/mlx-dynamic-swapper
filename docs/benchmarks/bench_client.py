#!/usr/bin/env python3
"""oMLX/OpenAI 호환 벤치마크 클라이언트 (stdlib only).
modes: speed | prefill | korean | tool
"""
import argparse, json, os, re, sys, time, urllib.request

HANJA = re.compile(r"[\u4e00-\u9fff\u3040-\u30ff]")

def post(port, payload, timeout=600):
    req = urllib.request.Request(
        f"http://127.0.0.1:{port}/v1/chat/completions",
        data=json.dumps(payload).encode(),
        headers={"Content-Type": "application/json",
                 **({"Authorization": "Bearer " + os.environ["BENCH_API_KEY"]} if os.environ.get("BENCH_API_KEY") else {})},
    )
    return urllib.request.urlopen(req, timeout=timeout)

def run_speed(port, model, max_tokens):
    payload = {
        "model": model,
        "messages": [{"role": "user", "content":
            "Write a detailed, well-structured essay (at least 800 words) about the history and future of local AI on personal computers. Be thorough."}],
        "max_tokens": max_tokens, "temperature": 0.7, "stream": True,
        "stream_options": {"include_usage": True},
    }
    t0 = time.time(); ttft = None; chunks = 0; usage = None; text = []
    with post(port, payload) as r:
        for raw in r:
            line = raw.decode().strip()
            if not line.startswith("data:"): continue
            data = line[5:].strip()
            if data == "[DONE]": break
            try: j = json.loads(data)
            except Exception: continue
            if j.get("usage"): usage = j["usage"]
            for ch in j.get("choices", []):
                d = ch.get("delta", {})
                if d.get("content") or d.get("reasoning_content") or d.get("reasoning"):
                    if ttft is None: ttft = time.time()
                    chunks += 1; text.append(d.get("content") or "")
    total = time.time() - t0
    gen = usage["completion_tokens"] if usage else chunks
    out = {
        "mode": "speed", "model": model,
        "completion_tokens": gen, "total_s": round(total, 2),
        "ttft_s": round(ttft - t0, 3) if ttft else None,
        "tok_s": round(gen / (total - (ttft - t0)), 1) if ttft and total > (ttft - t0) else None,
        "e2e_tok_s": round(gen / total, 1),
    }
    print(json.dumps(out, ensure_ascii=False))

def run_prefill(port, model):
    filler = ("The quick brown fox jumps over the lazy dog. Local AI inference on Apple Silicon "
              "unified memory changes how agents run. ") * 340  # ~8K tokens
    payload = {
        "model": model,
        "messages": [{"role": "user", "content": filler + "\n\nReply with exactly: OK"}],
        "max_tokens": 1, "temperature": 0, "stream": True,
        "stream_options": {"include_usage": True},
    }
    t0 = time.time(); usage = None
    with post(port, payload) as r:
        for raw in r:
            line = raw.decode().strip()
            if not line.startswith("data:"): continue
            try: j = json.loads(line[5:].strip())
            except Exception: continue
            if j.get("usage"): usage = j["usage"]
    total = time.time() - t0
    pt = usage["prompt_tokens"] if usage else -1
    print(json.dumps({"mode": "prefill", "model": model, "prompt_tokens": pt,
                      "ttft_s": round(total, 2), "prefill_tok_s": round(pt / total, 1) if pt > 0 else None},
                     ensure_ascii=False))

def run_korean(port, model):
    payload = {
        "model": model,
        "messages": [{"role": "user", "content":
            "다음 내용을 순수 한글로만 요약해줘. 한자나 가나/한자 문자는 절대 쓰지 마: "
            "The Muse Glimmer 1.5 model from Meta shows strong agentic coding performance "
            "compared to Qwen4 on benchmarks like DeepSWE and Terminal-Bench."}],
        "max_tokens": 4096, "temperature": 0.7,
    }
    with post(port, payload) as r:
        j = json.loads(r.read().decode())
    m = j["choices"][0]["message"]
    txt = m.get("content") or ""
    bad = HANJA.findall(txt)
    print(json.dumps({"mode": "korean", "model": model, "hanja_count": len(bad),
                      "hanja_sample": "".join(bad[:20]), "text": txt[:400], "finish": j["choices"][0].get("finish_reason")}, ensure_ascii=False))

def run_tool(port, model):
    payload = {
        "model": model,
        "messages": [{"role": "user", "content": "서울 날씨를 알려줘. Must call the tool."}],
        "tools": [{"type": "function", "function": {
            "name": "get_weather", "description": "Get current weather for a city",
            "parameters": {"type": "object", "properties":
                {"city": {"type": "string"}}, "required": ["city"]}}}],
        "max_tokens": 2048, "temperature": 0.7,
    }
    with post(port, payload) as r:
        j = json.loads(r.read().decode())
    msg = j["choices"][0]["message"]
    tc = msg.get("tool_calls")
    ok = bool(tc) and tc[0]["function"]["name"] == "get_weather"
    print(json.dumps({"mode": "tool", "model": model, "tool_called": ok,
                      "tool_name": tc[0]["function"]["name"] if tc else None,
                      "args": tc[0]["function"]["arguments"] if tc else None,
                      "content_preview": (msg.get("content") or "")[:150]}, ensure_ascii=False))

if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, required=True)
    ap.add_argument("--model", required=True)
    ap.add_argument("--mode", required=True, choices=["speed", "prefill", "korean", "tool"])
    ap.add_argument("--max-tokens", type=int, default=1024)
    a = ap.parse_args()
    if a.mode == "speed": run_speed(a.port, a.model, a.max_tokens)
    else: {"prefill": run_prefill, "korean": run_korean, "tool": run_tool}[a.mode](a.port, a.model)
