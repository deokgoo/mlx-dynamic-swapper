# Muse Glimmer 1.5 30B vs Qwen4-35B-A3B 벤치마크 보고서

- 작성일: 2026-12-25
- 환경: Mac Studio, Apple M5 Max, 36GB 통합 메모리, oMLX 0.8.7
- 한 줄 결론: **이 기기에서는 Qwen4가 decode 약 3배, prefill 약 5배 빠르다. 기본 모델은 Qwen4 유지를 권장한다.** Glimmer의 "토큰 효율" 이점은 아직 검증되지 않았다.

## 1. 비교 대상

| 항목 | Qwen4-35B-A3B oQ3h (현재 기본) | Muse Glimmer 1.5 30B oQ4e |
|---|---|---|
| 구조 | MoE (활성 약 3B) | dense 30B |
| 가속 | MTP (+ DFlash2 incoai) | DFlash2 드래프터 (kaisers 4bit) |
| 모델 경로 | `~/.mlx-models/Qwen4-35B-A3B-oQ3h-mtp` | `~/.mlx-models/Muse-Glimmer-1.5-30B-oQ4e` |

## 2. 측정 결과

측정 도구는 같은 폴더의 `bench_client.py`(아래 "재현 방법" 참고)이며, 같은 프롬프트로 두 모델을 측정했다.

| 항목 | Qwen4 (스와퍼 :1234) | Glimmer + DFlash (oMLX 직접) | Glimmer + DFlash (스와퍼 경유) |
|---|---|---|---|
| decode, 1024토큰 | **102.6 tok/s** | 34.9 tok/s | 31.4 / 31.3 tok/s (2회) |
| prefill, 8K 프롬프트 | **3,900 tok/s** | 785.6 tok/s (DFlash OFF 측정) | 미측정 |
| TTFT | 0.14초 | 0.22초 | 0.25~0.50초 |
| 한자/가나 누출 | 0건 | 0건 | 0건 (직접 측정분 기준) |
| 툴콜 | 성공 | 성공 | 성공 |
| DFlash 수락률 | 해당 없음 | 67~78%, 사이클당 2.4~3.1토큰 | 74~86%, 사이클당 3.6~5.3토큰 |

### 측정에서 유효하지 않은 값
- Glimmer DFlash ON의 prefill 27,633 tok/s: 같은 프롬프트가 캐시에 걸린 값이라 무시한다.
- Glimmer DFlash OFF의 decode 22.6 tok/s: prefill과 로드가 섞인 값이다. OFF decode는 제대로 측정하지 못했다.
- 한국어 테스트(스와퍼 경유): 서버는 3,209토큰을 78초에 생성했으나 클라이언트 연결이 끊겨 결과를 받지 못했다.

## 3. 해석

1. **DFlash는 동작하고 있고 느려진 원인이 아니다.** 수락률이 높고 사이클당 토큰도 늘었다. 병목은 Glimmer 본체의 디코드 속도다.
2. **Glimmer가 느린 것은 이 모델의 정상 수준에 가깝다.** 외부 보고에서도 MLX에서 M5 Max 약 31 tok/s, oMLX에서 약 15~26 tok/s, MoE Qwen4는 85~95 tok/s로 나온다. 우리 측정(31~35 대 102)과 같은 패턴이다. dense 30B는 토큰마다 전체 가중치를 읽기 때문에 MoE보다 구조적으로 느리다.
3. **오픈코드 세션이 인용한 74.6 tok/s는 재현되지 않았다.** 근거가 약한 수치였다.
4. **prefill 5배 차이는 에이전트 루프에서 크다.** 도구 결과를 계속 다시 읽기 때문이다.

## 4. 토큰 효율에 대해 (미검증)

- 웹 조사 수치로는 Glimmer가 작업당 출력 토큰 66.2K, Qwen4가 205.1K(약 3배 차이)다. 우리가 측정한 값이 아니다.
- 이 수치가 맞다면 생성 시간은 Qwen4 205K÷102 ≈ 33분, Glimmer 66K÷35 ≈ 31분으로 비슷해진다. 단 prefill 시간은 포함하지 않았고, 포함하면 Glimmer가 불리하다.
- 반대 방향의 관찰: 한국어 한 문장 요약 요청에서 **Glimmer는 3,209토큰, Qwen4는 50토큰**을 썼다. 다만 조건이 다르다. 스와퍼의 ThinkingNormalizer가 Qwen4용 기본값(`low`)을 넣었고, Glimmer 쪽은 model_settings의 `reasoning_effort: high`가 적용됐을 수 있다. 같은 설정으로 다시 비교해야 한다.
- 결론: 토큰 효율 이점은 **실제 작업 비교 없이는 알 수 없다.**

## 5. 권고

- 기본 모델은 **Qwen4 유지**.
- Glimmer는 품질이 중요한 작업에서 필요할 때만 수동으로 전환하는 후보로 둔다.
- 다음 검증이 필요하다면: 같은 코딩 작업 3~5개를 두 모델에 풀게 하여 완료까지의 총 토큰, 시간, 결과 품질을 비교한다. 이때 `reasoning_effort`를 양쪽 동일하게 맞춘다.

## 6. 스와퍼 멀티모델 라우팅 (구현됨)

두 모델을 모두 스와퍼에서 쓸 수 있도록 요청의 `model` 값으로 모델을 고르게 했다.

- `~/.mlx-server/config.toml`: 기본 모델 `main_path`는 Qwen4, `[models.aliases]`에 `qwen4`, `qwen4-35b-a3b`, `qwen4-35b-a3b-oq3h` → Qwen4, `glimmer`, `muse-glimmer` → Glimmer를 등록했다. 모델 디렉터리 이름(대소문자 무시)도 매칭된다.
- 요청 `model`이 별칭이면 해당 모델을 로드(필요 시 전환)하고, 등록되지 않은 값이면 현재 로드된 모델을 그대로 쓴다.
- `/v1/models`가 등록된 별칭을 모두 보여준다.
- 오픈코드(`~/.config/opencode/opencode.json`)의 `mlx` provider에 `glimmer` 모델 항목을 추가했다. 사용: `mlx/glimmer`. 기본 `mlx/qwen4-35b-a3b-oq3h`는 그대로 Qwen4로 간다.
- oMLX 모델별 설정(DFlash block 8, 드래프터 양자화 off, temp 1.0 / top_p 0.95 / top_k 64, reasoning_effort high)은 `~/.mlx-server/omlx/model_settings.json`에 있다.

### 동작 방식과 제약
- 한 번에 한 모델만 메모리에 올린다(Qwen4 약 17GB, Glimmer 약 21GB, 36GB 기기). 전환에는 약 20~60초가 걸린다.
- **다른 요청이 응답을 생성 중이면 끝날 때까지 기다린 뒤 전환한다**(최대 300초, 초과 시 503). 응답을 도중에 끊지 않는다.
- 전환은 요청과 분리된 태스크에서 수행되어, 클라이언트가 타임아웃으로 끊어도 로드가 계속된다.
- 두 모델을 번갈아 요청하는 클라이언트가 동시에 있으면 요청마다 전환이 일어나 매우 느려진다. 한 시점에는 한 모델만 쓰는 것을 권장한다.
- 검증: Qwen4가 1,024토큰 스트리밍 중일 때 Glimmer 요청을 보내면 Qwen4 응답이 끝까지 오고, 이후 Glimmer가 응답했다. 단위 테스트 109개 통과.

### 변경된 소스 (rust-swapper, 아직 커밋하지 않음)
- `src/config.rs`: `[models.aliases]` 파싱
- `src/main.rs`: `resolve_model_alias`, `ensure_main_model`(분리 실행), `wait_for_inflight_generations`, `/v1/models` 확장, 단위 테스트
- `src/proxy.rs`: 응답의 연결 단위 헤더(`transfer-encoding` 등) 미복사
- 이 저장소에는 이번 작업과 무관한 기존 미커밋 변경(토큰 이름 변경 API 등)도 있다.

### 원복
모델 전환 기능만 끄려면 `config.toml`에서 `[models.aliases]` 블록을 지우고 `launchctl kickstart -k gui/501/ai.mlx.server`를 실행한다(별칭이 없으면 현재 모델만 쓴다). 이전 바이너리는 `~/.mlx-server/bin/mlx-swapper.bak-premulti-20261225-131148`, 이전 설정은 `config.toml.bak-pre-glimmer-20261225-130524`다.

## 7. 이번 작업에서 겪은 문제 (참고)

- **코드서명 문제:** 2026-12-25 11:25에 교체한 `~/.mlx-server/bin/mlx-swapper`가 코드서명 검사에서 SIGKILL을 받아(`OS_REASON_CODESIGNING`) 기동하지 못했다. 바이너리를 교체한 뒤에는 `codesign --force -s - ~/.mlx-server/bin/mlx-swapper`로 다시 서명해야 한다. 빌드/설치 스크립트에는 아직 이 단계가 없다.
- **벤치 클라이언트 버그:** 인자 디스패치 오류, 인증 헤더 누락, reasoning 토큰 미집계, 모델 ID 오류(`qwen4-35b-a3b` 대신 `qwen4-35b-a3b-oq3h`)를 고친 뒤 재측정했다. 위 표의 값은 수정본 기준이다.
- **긴 비스트리밍 요청 실패(기존 버그, 미해결):** `stream:false`로 몇 초 이상 걸리는 요청(예: 600토큰)은 스와퍼 경유 시 `Empty reply from server`로 끊긴다. 수정 전 원본 바이너리에서도 동일하게 재현되고, 직접 oMLX(:18234) 호출은 정상이다. 스트리밍과 짧은 비스트리밍은 정상이다. oMLX가 긴 응답을 `Transfer-Encoding: chunked`로 보내는 점을 의심해 hop-by-hop 헤더 복사를 막았지만 해결되지 않았다. 원인은 아직 모른다. 오픈코드는 스트리밍을 쓰므로 일상 사용에는 영향이 적다.

## 8. 재현 방법

벤치 클라이언트는 이 폴더의 `bench_client.py`다. (DFlash OFF/ON을 번갈아 돌리던 오케스트레이션 스크립트 `/tmp/bench_glimmer.sh`는 저장소에 넣지 않았다.)
스와퍼 `:1234`는 Bearer 인증이 필요하며, 클라이언트는 환경변수 `BENCH_API_KEY`를 읽는다.

```
BENCH_API_KEY=<key> ~/.mlx-server/bin/python docs/benchmarks/bench_client.py \
  --port 1234 --model qwen4-35b-a3b-oq3h --mode speed --max-tokens 1024  # bench_client.py 경로 기준
# mode: speed | prefill | korean | tool
```
