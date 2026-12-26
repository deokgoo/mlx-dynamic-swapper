//! [MLX Dynamic Model Swapper - Rust Implementation]
//! 
//! Apple Silicon Mac 및 AI Agent를 위한 초경량, 고성능 동적 모델 스왑 프록시 데몬입니다.
//! Python (FastAPI/Uvicorn) 대비 메모리 점유율을 90% 이상 절감하며, 무중단으로 LLM 프로세스를 교대 기동합니다.

mod comfy;
mod config;
mod pipeline;
mod process;
mod proxy;
mod tokens;

use axum::extract::{ConnectInfo, Path, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Json, Redirect, Response};
use axum::routing::{delete, get, post};
use axum::Router;
use config::Config;
use process::ProcessManager;
use reqwest::Client;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tower_http::cors::CorsLayer;
use tower_http::services::ServeDir;
use tracing::{info, warn};

#[derive(Clone)]
pub struct AppState {
    pub config: Config,
    pub process_mgr: ProcessManager,
    pub http_client: Client,
    pub swap_lock: Arc<Mutex<()>>,
    pub last_active_model: Arc<Mutex<String>>,
    pub current_main_model: Arc<Mutex<PathBuf>>,
    pub current_main_backend: Arc<Mutex<String>>,
    pub pipeline: Arc<pipeline::RequestPipeline>,
    /// [P1-1] 생성 슬롯: 동시 prefill 제한(Metal VRAM OOM 방지, 2026-11-24)
    pub generation_sem: Arc<Semaphore>,
    /// 슬롯은 쥐었지만 swap_lock을 기다리는 요청 수. 모델 교체 시 "실제로 생성 중인"
    /// 요청만 세기 위해 쓴다 (대기 요청끼리의 교착 방지).
    pub swap_waiters: Arc<std::sync::atomic::AtomicUsize>,
    pub token_stats: Arc<Mutex<TokenStats>>,
    pub token_store: Arc<Mutex<tokens::TokenStore>>,
    /// blocker B: issue/revoke 전 과정(메모리 변경→저장→롤백) 직렬화 전용 락.
    /// token_store 락과 분리 — verify()는 이 락을 잡지 않아 프록시 경로에 영향 없음.
    pub token_write_lock: Arc<Mutex<()>>,
    /// [idle] 최근 프록시 요청 시각 — 유휴 자동 언로드 기준점
    pub last_activity: Arc<Mutex<std::time::Instant>>,
    /// [idle] 유휴 자동 언로드 런타임 상태. config.toml [idle]이 초기값이고,
    /// GET/POST /v1/system/idle(데스크톱 앱 토글)로 즉시 변경 가능하다.
    pub idle_enabled: Arc<std::sync::atomic::AtomicBool>,
    pub idle_timeout_secs: Arc<std::sync::atomic::AtomicU64>,
    pub idle_check_interval_secs: Arc<std::sync::atomic::AtomicU64>,
    /// 데몬 기동 시각 — stats uptime_secs의 실측 기준점.
    pub started_at: std::time::Instant,
    /// 수동 스왑 락 대상 (예: "comfyui"). Some이면 다른 스왑 경로는
    /// 409로 거부되고 unlock만 락을 풀 수 있다. stats is_locked의 원본.
    pub manual_lock: Arc<Mutex<Option<String>>>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TokenStats {
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub requests: u64,
    pub swaps: u64,
    /// 스왑 소요 시간 누적/최근/최대 (ms). 스왑 비용을 숫자로 보기 위한 관측값.
    pub swap_total_ms: u64,
    pub swap_last_ms: u64,
    pub swap_max_ms: u64,
}

/// Metal OOM 방지용 동시 생성(prefill+decode) 최대 개수.
/// 4개 동시 95K prefill이 36GB 통합메모리를 넘어서 커맨드 버퍼를 죽인 사례 있음.
const MAX_CONCURRENT_GENERATIONS: usize = 2;

/// 생성 슬롯(세마포어 permit)을 취득한다.
/// 슬롯이 가득 차 있으면 최대 300초까지 대기한 뒤 429를 반환한다.
/// 대기 중 클라이언트가 끊기면 핸들러 future가 drop되면서 acquire future도
/// 함께 drop되어 대기열에서 빠진다 (permit을 잡은 채 남지 않음).
async fn acquire_generation_permit(
    state: &AppState,
) -> Result<Option<OwnedSemaphorePermit>, (StatusCode, String)> {
    match tokio::time::timeout(
        Duration::from_secs(300),
        state.generation_sem.clone().acquire_owned(),
    )
    .await
    {
        Ok(Ok(permit)) => Ok(Some(permit)),
        _ => Err((
            StatusCode::TOO_MANY_REQUESTS,
            "main model busy: no free generation slot within 300s".to_string(),
        )),
    }
}

/// 모델 교체 전에 다른 요청의 생성이 끝나길 기다린다. 호출자는 자신의 슬롯 1개를 쥔 채,
/// swap_lock을 이미 잡고 `swap_waiters`에서 자신을 뺀 상태여야 한다.
/// 생성 중 요청 수 = (사용 중 슬롯 - 자신 1 - swap_lock 대기 중 요청 수).
async fn wait_for_inflight_generations(state: &AppState, max_wait: Duration) -> bool {
    use std::sync::atomic::Ordering;
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        let held = MAX_CONCURRENT_GENERATIONS.saturating_sub(state.generation_sem.available_permits());
        let waiting = state.swap_waiters.load(Ordering::SeqCst);
        if held.saturating_sub(1).saturating_sub(waiting) == 0 {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// 생성 슬롯이 하나라도 사용 중인지 (생성 진행 중 또는 스왑 대기 중).
/// idle 모니터와 스왑 핸들러(trellis/comfy)가 같은 기준으로 판단한다.
fn generation_in_progress(state: &AppState) -> bool {
    state.generation_sem.available_permits() < MAX_CONCURRENT_GENERATIONS
}

/// 생성 중 스왑 거부 응답 (409). 생성 중인 메인 모델을 내리면 요청이 죽고
/// 프록시 self-heal이 다른 모델과 공존 상태로 main을 부활시킬 수 있다.
fn generation_busy_conflict() -> (StatusCode, String) {
    (
        StatusCode::CONFLICT,
        "main model is generating; retry the swap after the current request finishes".to_string(),
    )
}

/// 상수시간 문자열 비교 (길이 차이도 해시로 흡수해 타이밍 누출 방지).
fn constant_time_eq(a: &str, b: &str) -> bool {
    let ha = Sha256::digest(a.as_bytes());
    let hb = Sha256::digest(b.as_bytes());
    ha.iter().zip(hb.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// [idle] 유휴 자동 언로드 모니터.
/// timeout_secs 동안 프록시 요청이 없으면 메인 모델을 종료해 Metal VRAM을
/// 반환한다. 다음 프록시 요청은 기존 스왑 로직(active != "main")이 자동으로
/// 메인 모델을 다시 띄운다 — 데몬(프록시 포트 1234)은 계속 살아있다.
/// 언로드 조건: 생성 슬롯이 비어 있고(요청 처리 중 아님), comfy/trellis가
/// 스왑을 점유하지 않으며, 메인 모델이 실제로 실행 중일 때만.
fn spawn_idle_monitor(state: AppState) {
    use std::sync::atomic::Ordering::Relaxed;
    tokio::spawn(async move {
        info!(
            "💤 [idle] monitor started: timeout={}s, check_interval={}s",
            state.idle_timeout_secs.load(Relaxed),
            state.idle_check_interval_secs.load(Relaxed)
        );
        loop {
            let interval = state
                .idle_check_interval_secs
                .load(Relaxed)
                .max(5);
            tokio::time::sleep(Duration::from_secs(interval)).await;

            if !state.idle_enabled.load(Relaxed) {
                continue;
            }
            let timeout = state.idle_timeout_secs.load(Relaxed);
            let idle_secs = state.last_activity.lock().await.elapsed().as_secs();
            if idle_secs < timeout {
                continue;
            }
            // 생성 중이면 언로드 금지 (슬롯이 전부 사용 중 = 요청 처리 중)
            if generation_in_progress(&state) {
                continue;
            }
            // comfy/trellis가 스왑을 점유 중이면 간섭 금지
            if state.process_mgr.is_comfy_running().await || state.process_mgr.is_trellis_running().await {
                continue;
            }
            // 메인 모델이 없으면 할 일이 없음 (죽은 자식은 is_main_running이 제거)
            if !state.process_mgr.is_main_running().await {
                continue;
            }

            let _lock = state.swap_lock.lock().await;
            // 락 대기 중 상태가 바뀌었을 수 있으므로 재확인
            if !state.idle_enabled.load(Relaxed) {
                continue;
            }
            if state.last_activity.lock().await.elapsed().as_secs() < timeout {
                continue;
            }
            if generation_in_progress(&state) {
                continue;
            }
            if state.process_mgr.is_comfy_running().await || state.process_mgr.is_trellis_running().await {
                continue;
            }
            if !state.process_mgr.is_main_running().await {
                continue;
            }

            info!(
                "💤 [idle] {}s no requests — unloading main model (Metal VRAM returned). \
                 Next request on port {} will auto-start it.",
                idle_secs, state.config.proxy_port_main
            );
            state.process_mgr.stop_main().await;
            let mut active = state.last_active_model.lock().await;
            *active = "none".to_string();
        }
    });
}

/// 제공된 키가 config 키 목록 중 하나와 일치하는지 검사한다.
/// 첫 일치에서 단락하지 않고 전부 비교해 OR로 합친다(타이밍 누출 방지).
fn config_key_authorized(provided: &str, config_keys: &[String]) -> bool {
    config_keys
        .iter()
        .fold(false, |acc, key| acc | constant_time_eq(provided, key))
}

/// 백엔드 문자열을 정규화합니다 (단일 메인 백엔드: "omlx").
fn normalize_backend(_raw: &str) -> &'static str {
    "omlx"
}

/// 명시적 백엔드 감지 (현재 단일 oMLX 메인 엔진 체제이므로 항상 None 반환하여 현재 엔진 유지).
fn detect_explicit_backend_from_model(_model: &str) -> Option<&'static str> {
    None
}

/// 스왑 대상 경로가 실제로 존재하는지 검증한다 (B2).
/// TRELLIS의 `validate_trellis_paths`와 같은 패턴: 메인 모델을 내리기 전에
/// 호출해야 설정 오류(존재하지 않는 별칭 경로 등)로 멀쩡한 현재 모델을
/// 죽이지 않는다. `target_desc`는 에러 메시지가 가리킬 대상 설명이다
/// (예: "model alias 'bad' (check [models.aliases] in config.toml)").
fn validate_model_target(
    target_desc: &str,
    requested_model_path: &std::path::Path,
) -> Result<(), (StatusCode, String)> {
    if requested_model_path.exists() {
        return Ok(());
    }
    Err((
        StatusCode::INTERNAL_SERVER_ERROR,
        format!(
            "{target_desc} points to a path that does not exist: {}; current model left running",
            requested_model_path.display()
        ),
    ))
}

/// 수동 락이 걸려 있으면 해당 동작을 거부할 사유를 반환한다 (순수 함수).
fn lock_conflict(lock: &Option<String>, action: &str) -> Option<String> {
    lock.as_ref().map(|target| {
        format!(
            "swap is manually locked to {target}; {action} is rejected until POST /v1/swap/unlock"
        )
    })
}

async fn ensure_not_locked(state: &AppState, action: &str) -> Result<(), (StatusCode, String)> {
    let lock = state.manual_lock.lock().await;
    match lock_conflict(&lock, action) {
        Some(msg) => Err((StatusCode::CONFLICT, msg)),
        None => Ok(()),
    }
}

/// 요청에 필요한 메인 모델을 보장한다(필요 시 스왑). 별도 태스크로 실행되므로
/// 클라이언트가 중간에 연결을 끊어도 모델 교체가 중단되지 않는다.
async fn ensure_main_model(
    state: AppState,
    requested_model_path: PathBuf,
    target_desc: String,
    backend: &'static str,
    py_bin: PathBuf,
    mtp_opt: Option<PathBuf>,
) -> Result<(), (StatusCode, String)> {
    ensure_not_locked(&state, "main model request").await?;
    // B2: 스왑이 필요한 경우에만, 그리고 swap_lock을 잡거나 TRELLIS/ComfyUI/
    // 현재 메인 모델 중 무엇도 내리기 전에 대상 경로를 검증한다.
    // 잘못된 별칭 요청이 건강한 현재 모델을 매번 내리는 스래싱 방지.
    {
        let active = state.last_active_model.lock().await;
        let current_main = state.current_main_model.lock().await;
        let current_backend = state.current_main_backend.lock().await;
        let needs_swap = *active != "main"
            || *current_main != requested_model_path
            || *current_backend != backend;
        if needs_swap {
            validate_model_target(&target_desc, &requested_model_path)?;
        }
    }
    let queue_started = std::time::Instant::now();
    state.swap_waiters.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let _lock = state.swap_lock.lock().await;
    state.swap_waiters.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    let mut queue_ms = queue_started.elapsed().as_millis() as u64;
    if state.process_mgr.is_trellis_running().await {
        if state.process_mgr.is_trellis_busy(&state.config.log_dir).await {
            return Err((
                StatusCode::SERVICE_UNAVAILABLE,
                "TRELLIS.2 is actively generating a 3D model. Wait for it to finish or stop it in the TRELLIS Web UI.".to_string(),
            ));
        }
        info!("🔄 TRELLIS.2 is idle — auto-swapping back to Main LLM for incoming request...");
        state.process_mgr.stop_trellis().await;
    }
    // 어떤 경로로든 ComfyUI가 남아 있으면 main 생성과 공존하므로 내린다.
    state.process_mgr.stop_comfy().await;
    let mut active = state.last_active_model.lock().await;
    let mut current_main = state.current_main_model.lock().await;
    let mut current_backend = state.current_main_backend.lock().await;

    if *active != "main" || *current_main != requested_model_path || *current_backend != backend {
        let mut swap_started = std::time::Instant::now();
        info!(
            "🔄 Swapping Main Model to {:?} (backend={})...",
            requested_model_path.file_name().unwrap_or_default(),
            backend
        );
        if *current_main != requested_model_path || *current_backend != backend {
            // 다른 요청이 응답을 생성 중이면 끝날 때까지 기다린다 (응답 도중 모델을 내리지 않는다).
            if !wait_for_inflight_generations(&state, Duration::from_secs(300)).await {
                return Err((
                    StatusCode::SERVICE_UNAVAILABLE,
                    "model swap deferred: another request is still generating (waited 300s)".to_string(),
                ));
            }
            // 대기 중 경로가 사라졌을 수 있다. 내리기 직전 재검증(B2).
            validate_model_target(&target_desc, &requested_model_path)?;
            // 생성 대기는 스왑 자체가 아니라 큐 대기로 센다 (B-3):
            // duration_ms는 내리기+올리기만, queue_ms는 락+생성 대기 전부.
            queue_ms = queue_started.elapsed().as_millis() as u64;
            swap_started = std::time::Instant::now();
            state.process_mgr.stop_main().await;
        }
        state
            .process_mgr
            .start_main(
                &py_bin,
                backend,
                &requested_model_path,
                mtp_opt.as_deref(),
                state.config.port_main_internal,
                &state.config.prefill_step_size,
                &state.config.thinking_budget,
                &state.config.log_dir,
            )
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
        *active = "main".to_string();
        *current_main = requested_model_path.clone();
        *current_backend = backend.to_string();
        drop(active);
        drop(current_main);
        drop(current_backend);
        let target_label = requested_model_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("main")
            .to_string();
        record_swap(&state, &target_label, swap_started, queue_ms).await;
    }
    Ok(())
}

/// `/v1/models`가 항상 광고하는 기본 메인 모델 ID.
/// 광고하는 ID는 그 ID로 요청했을 때 반드시 해당 모델로 라우팅돼야 한다(B1):
/// 별칭 등록이 없어도 이 ID는 메인 모델 경로(`model_main_path`)로 resolve되고,
/// 사용자가 이 ID를 별칭으로 직접 등록하면 그 등록이 우선한다.
const DEFAULT_MAIN_MODEL_ID: &str = "qwen4-35b-a3b";

/// `/v1/models`에 광고할 모델 ID 목록 (기본 ID + 별칭 키, 중복 제거).
/// 광고 목록과 라우팅이 같은 기준을 쓰도록 한곳에서 도출한다.
/// 경로가 존재하지 않는 별칭/기본 모델은 광고하지 않는다(B2) — 광고된
/// ID로 요청하면 반드시 그 모델로 스왑될 수 있어야 하기 때문이다.
fn advertised_model_ids(config: &Config) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut push_if_routable = |id: &str| {
        if ids.iter().any(|existing| existing == id) {
            return;
        }
        if let Some(path) = resolve_model_alias(config, id) {
            if path.exists() {
                ids.push(id.to_string());
            }
        }
    };
    push_if_routable(DEFAULT_MAIN_MODEL_ID);
    for (k, _) in &config.model_aliases {
        push_if_routable(k);
    }
    ids
}

/// 요청 `model` 값을 [models.aliases]에서 찾아 모델 경로를 반환한다.
/// 별칭 키 또는 모델 디렉터리 이름과 대소문자 무시로 일치해야 한다.
/// 광고되는 기본 ID는 별칭이 없어도 메인 모델 경로로 라우팅한다(B1) —
/// 그러지 않으면 현재 로드된 다른 모델이 조용히 서빙된다.
fn resolve_model_alias(config: &Config, requested: &str) -> Option<PathBuf> {
    let want = requested.trim().to_lowercase();
    if want.is_empty() {
        return None;
    }
    // 명시적 별칭 키가 디렉터리 이름보다 우선한다(B2 충돌 규칙).
    if let Some((_, p)) = config.model_aliases.iter().find(|(k, _)| *k == want) {
        return Some(p.clone());
    }
    if let Some((_, p)) = config.model_aliases.iter().find(|(_, p)| {
        p.file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.to_lowercase() == want)
            .unwrap_or(false)
    }) {
        return Some(p.clone());
    }
    if want == DEFAULT_MAIN_MODEL_ID {
        return Some(config.model_main_path.clone());
    }
    None
}

/// 메인 백엔드 실행 바이너리(oMLX)를 반환합니다.
fn resolve_main_runtime<'a>(
    config: &'a Config,
    _backend: &str,
    _model_path: &std::path::Path,
) -> (&'a std::path::Path, &'static str, Option<&'a std::path::Path>) {
    (&config.omlx_bin, "omlx", None)
}

/// CJK 페널티 설정 파일 경로 (config.rs의 검색 순서와 동일)
fn penalty_config_path() -> PathBuf {
    if let Some(p) = std::env::var_os("MLX_CONFIG_PATH") {
        return PathBuf::from(p);
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let p = PathBuf::from(home).join(".mlx-server/config.toml");
    if p.exists() {
        return p;
    }
    PathBuf::from("./config.toml")
}

/// 텍스트 기반 TOML 갱신: [cjk_penalty] 섹션의 enable/mode 키만 교체.
/// 섹션이 없으면 파일 끝에 추가. 나머지 내용(주석·서술)은 보존.
fn set_cjk_penalty_keys(text: &str, enable: bool, mode: &str) -> String {
    let header = "[cjk_penalty]";
    let mut lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
    if let Some(pos) = lines.iter().position(|l| l.trim() == header) {
        let mut end = pos + 1;
        while end < lines.len() && !lines[end].trim_start().starts_with('[') {
            end += 1;
        }
        let mut has_enable = false;
        let mut has_mode = false;
        for i in (pos + 1)..end {
            let t = lines[i].trim();
            if t.starts_with("enable") {
                lines[i] = format!("enable = {}", enable);
                has_enable = true;
            } else if t.starts_with("mode") {
                lines[i] = format!("mode = \"{}\"", mode);
                has_mode = true;
            }
        }
        let mut insert_at = end;
        if !has_mode {
            lines.insert(insert_at, format!("mode = \"{}\"", mode));
            insert_at += 1;
        }
        if !has_enable {
            lines.insert(insert_at, format!("enable = {}", enable));
        }
    } else {
        lines.push(String::new());
        lines.push(header.to_string());
        lines.push(format!("enable = {}", enable));
        lines.push(format!("mode = \"{}\"", mode));
    }
    let mut out = lines.join("\n");
    if text.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// 현재 [cjk_penalty] TOML 값 파싱 (없으면 기본값)
fn read_cjk_penalty(path: &PathBuf) -> (bool, String, String) {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let v: toml::Value = text
        .parse()
        .unwrap_or_else(|_| toml::Value::Table(toml::map::Map::new()));
    let sec = v
        .get("cjk_penalty")
        .cloned()
        .unwrap_or_else(|| toml::Value::Table(toml::map::Map::new()));
    let enable = sec.get("enable").and_then(|x| x.as_bool()).unwrap_or(true);
    let mode = sec
        .get("mode")
        .and_then(|x| x.as_str())
        .unwrap_or("multi")
        .to_string();
    let delta = sec
        .get("delta")
        .and_then(|x| x.as_str())
        .unwrap_or("-5.0")
        .to_string();
    (enable, mode, delta)
}

/// `mlx-swapper penalty status|on|off|multi|all`
/// config.toml의 [cjk_penalty]를 갱신하고 launchd 데몬을 재시작한다.
async fn handle_penalty(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let action = args.get(1).map(|s| s.as_str()).unwrap_or("status");
    let path = penalty_config_path();

    if action == "status" {
        let (enable, mode, delta) = read_cjk_penalty(&path);
        println!("config : {}", path.display());
        println!("enable = {}", enable);
        println!("mode   = {}", mode);
        println!("delta  = {}", delta);
        for var in ["CJK_PENALTY_ENABLE", "CJK_PENALTY_MODE", "CJK_PENALTY_DELTA"] {
            if let Ok(val) = std::env::var(var) {
                println!("       (env override: {}={})", var, val);
            }
        }
        return Ok(());
    }

    let (_cur_enable, cur_mode, _cur_delta) = read_cjk_penalty(&path);
    let (enable, mode) = match action {
        "on" => (true, cur_mode.clone()),
        "off" => (false, cur_mode.clone()),
        "multi" => (true, "multi".to_string()),
        "all" => (true, "all".to_string()),
        _ => {
            eprintln!("usage: mlx-swapper penalty status|on|off|multi|all");
            std::process::exit(2);
        }
    };

    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let updated = set_cjk_penalty_keys(&text, enable, &mode);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, updated)?;
    println!("✅ {} 갱신: enable={}, mode={}", path.display(), enable, mode);

    // launchd 데몬 재시작
    let uid = std::process::Command::new("id")
        .arg("-u")
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|_| "501".to_string());
    let kick = std::process::Command::new("launchctl")
        .args(["kickstart", "-k", &format!("gui/{}/ai.mlx.server", uid)])
        .status();
    match kick {
        Ok(s) if s.success() => {
            println!("🔄 launchd 재시작 중... (proxy 포트 대기)");
            for _ in 0..180 {
                if std::net::TcpStream::connect_timeout(
                    &"127.0.0.1:1234".parse().unwrap(),
                    std::time::Duration::from_millis(300),
                )
                .is_ok()
                {
                    println!("✅ 데몬 기동 완료 — 페널티 설정 적용됨");
                    return Ok(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            eprintln!("⚠️  1234 포트가 90초 내 응답하지 않습니다. `mlx-swapper penalty status`로 확인하세요.");
        }
        _ => {
            println!("⚠️  launchd 재시작 실패 — 수동으로 재시작하거나 TOML/env를 확인하세요.");
        }
    }
    Ok(())
}

/// `mlx-swapper help` / `--help` 로 출력하는 사용법 문구
fn print_help() {
    println!(
        r#"mlx-swapper — Apple Silicon 동적 모델 스왑 프록시 데몬 (Rust)

사용법:
  mlx-swapper                     데몬 시작 (프록시 서버 리스닝 + 모델 자동 기동)
  mlx-swapper -p | --penalty      데몬 시작 시 페널티 강제 활성화 (TOML 불변, env 오버라이드)
  mlx-swapper penalty status      현재 CJK 페널티 설정 조회
  mlx-swapper penalty on          페널티 켜기 (config.toml 갱신 + 데몬 자동 재시작)
  mlx-swapper penalty off         페널티 끄기 (동일하게 자동 재시작)
  mlx-swapper penalty multi       mode=multi (한자 2연속만 페널티, 일본어 보존 — 권장)
  mlx-swapper penalty all         mode=all (모든 한자 페널티, 일본어 생성 파괴 주의)
  mlx-swapper help | -h           이 도움말 출력

※ CJK 페널티를 제어하는 가장 쉬운 방법: `mlx-swapper penalty on|off|multi|all`
   (`mlx` 래퍼에서도 동일하게 사용 가능)

설정 파일 (우선순위: 환경변수 > TOML > 기본값)
  검색 순서:
    1. $MLX_CONFIG_PATH
    2. ~/.mlx-server/config.toml
    3. ./config.toml

[TOML 섹션]
  [server]
    proxy_port_main       프록시 외부 포트 (기본 1234)        env: PROXY_PORT_MAIN
    port_main_internal    oMLX 내부 포트 (기본 18234)         env: PORT_MAIN_INTERNAL
    prefill_step_size     prefill 청크 크기 (기본 "1024")     env: PREFILL_STEP_SIZE
    thinking_budget       thinking 예산 (기본 "off")          env: THINKING_BUDGET
    main_backend          메인 백엔드 (기본 "omlx")           env: MAIN_BACKEND

  [models]
    main_path    메인 모델 경로 (기본 ~/.mlx-models/Qwen4-35B-A3B-oQ4e-mtp)
                 env: MODEL_MAIN_PATH / MODEL_QWEN4_PATH

  [paths]
    python_bin    python 경로 (기본 ~/.mlx-server/bin/python)   env: PYTHON_BIN
    omlx_bin      oMLX 경로 (기본 /opt/homebrew/opt/omlx/bin/omlx) env: OMLX_BIN
    log_dir       로그 디렉터리 (기본 ~/.mlx-server)            env: MLX_LOG_DIR
    web_dist_dir  웹 대시보드 정적 파일 경로                    env: WEB_DIST_DIR

  [cjk_penalty]  oMLX CJK 소프트 페널티 (한국어 출력에서 한자 누출 차단,
                 일본어 가나·상용 한자 보존)
    enable  true/false (기본 true)   env: CJK_PENALTY_ENABLE (0/false/off = 비활성)
            false면 OMLX_CJK_SOFT_PENALTY=0으로 페널티 완전 해제
    mode    "multi" (기본) = 한자 2연속 + 가나 토큰만 페널티 (일본어 유지)
            "all"   = 모든 한자 + 가나 페널티 (일본어 생성 파괴 주의)
                                      env: CJK_PENALTY_MODE
    delta   페널티 강도, 음수 float (기본 "-5.0")
                                      env: CJK_PENALTY_DELTA

  [comfyui]
    python_bin / main_py / port / input_dir / output_dir / workflows_dir
    (ComfyUI 경로 설정, 기본값은 ~/.mlx-server/config.example.toml 참조)

  [trellis] TRELLIS.2 3D Web UI 스왑 — 메인 LLM을 내리고 TRELLIS를 띄운다.
            (POST /v1/trellis/start|stop, `mlx trellis` / `mlx llm`)
    bin       trellis-silicon-web 경로   env: TRELLIS_BIN
    work_dir  TRELLIS 작업 디렉터리      env: TRELLIS_WORK_DIR
    port      Web UI 포트 (기본 7860)    env: TRELLIS_PORT
    preload   프리로드 파이프라인 (기본 "512")  env: TRELLIS_PRELOAD
            생성 중에는 $MLX_LOG_DIR/trellis.busy 파일(내용: 생성 PID 한 줄)을
            만들고 끝나면 지울 것 — 파일이 있으면 데몬이 busy로 간주해
            자동 스왑 복귀를 503으로 거부한다 (TRELLIS_BUSY_FILE env로 경로 전달).

  [idle]    유휴 자동 언로드 — 오랫동안 LLM 요청이 없으면 메인 모델을 내리고
            Metal VRAM을 반환한다. 다음 프록시 요청이 들어오면 자동으로 재기동된다.
            (데스크톱 앱 트레이 팝업에서도 토글 가능: POST /v1/system/idle)
    enable  true/false (기본 false)  env: IDLE_UNLOAD_ENABLE (true/1/on/yes만 활성)
    timeout_secs        유휴 기준 시간 (기본 1800 = 30분, 범위 60~86400, 밖이면 클램프)
                                       env: IDLE_TIMEOUT_SECS
    check_interval_secs 모니터 확인 주기 (기본 30, 범위 5~3600, 밖이면 클램프)
                                       env: IDLE_CHECK_INTERVAL_SECS

예시 (~/.mlx-server/config.toml):
  [cjk_penalty]
  enable = true
  mode = "multi"
  delta = "-5.0""#
    );
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 0. CLI 인자: help / --help / -h면 사용법 출력 후 종료
    let argv: Vec<String> = std::env::args().collect();
    if matches!(argv.get(1).map(|s| s.as_str()), Some("help") | Some("--help") | Some("-h")) {
        print_help();
        return Ok(());
    }
    // 0.1 penalty 서브커맨드: config.toml 갱신 + launchd 재시작 후 종료
    // 0.1b check-config: config만 검증하고 종료 (install.sh가 재시작 전 호출)
    if argv.get(1).map(|s| s.as_str()) == Some("check-config") {
        return match Config::from_env() {
            Ok(_) => {
                println!("config OK");
                Ok(())
            }
            Err(e) => {
                eprintln!("config error: {e}");
                std::process::exit(1);
            }
        };
    }
    if argv.get(1).map(|s| s.as_str()) == Some("penalty") {
        return handle_penalty(&argv[1..]).await;
    }
    // 0.2 부트 플래그: -p / --penalty → 이번 기동에서 페널티 강제 활성화
    //     (config.toml은 건드리지 않음. env 우선순위로 TOML을 덮음)
    if argv.iter().skip(1).any(|a| a == "-p" || a == "--penalty") {
        std::env::set_var("CJK_PENALTY_ENABLE", "1");
    }

    // 1. 로깅 초기화
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("mlx_swapper=info".parse()?)
                .add_directive("pipeline=info".parse()?),
        )
        .init();

    info!("🚀 Initializing MLX Dynamic Swapper (Rust Native Daemon)...");

    // 2. 환경 설정 로드. config 파일이 있는데 깨졌으면 기동 거부
    //    (fail-closed: api_key 소실로 인증이 조용히 꺼지는 것 방지).
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(e) => {
            tracing::error!("🚨 {e}");
            return Err(e.into());
        }
    };
    info!("📂 Main Model: {:?}", config.model_main_path);

    // 2.1 CJK Soft Penalty 설정 주입 — 자식 프로세스(omlx 등)가 상속
    if config.cjk_penalty_enabled {
        std::env::set_var("OMLX_CJK_SOFT_PENALTY", &config.cjk_penalty_delta);
        std::env::set_var("OMLX_CJK_PENALTY_MODE", &config.cjk_penalty_mode);
        info!(
            "🈶 CJK penalty enabled: mode={}, delta={}",
            config.cjk_penalty_mode, config.cjk_penalty_delta
        );
    } else {
        std::env::set_var("OMLX_CJK_SOFT_PENALTY", "0");
        info!("🈶 CJK penalty disabled");
    }

    let process_mgr = ProcessManager::new();
    // ⏱ [P0-1] 접속(30s) + 읽기(600s/각 chunk) 세분화 타임아웃 —
    //   전체 총합 600s 타임아웃이 긴 스트리밍을 중간에 자르는 문제 해결
    let http_client = Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(600))
        .build()?;

    let initial_main_model = config.model_main_path.clone();
    let initial_backend = normalize_backend(&config.main_backend).to_string();

    let state = AppState {
        config: config.clone(),
        process_mgr: process_mgr.clone(),
        http_client,
        swap_lock: Arc::new(Mutex::new(())),
        last_active_model: Arc::new(Mutex::new("main".to_string())),
        current_main_model: Arc::new(Mutex::new(initial_main_model.clone())),
        current_main_backend: Arc::new(Mutex::new(initial_backend.clone())),
        pipeline: Arc::new(pipeline::RequestPipeline::build_default()),
        generation_sem: Arc::new(Semaphore::const_new(MAX_CONCURRENT_GENERATIONS)),
        swap_waiters: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        token_stats: Arc::new(Mutex::new(TokenStats::default())),
        token_store: Arc::new(Mutex::new(tokens::TokenStore::new())),
        token_write_lock: Arc::new(Mutex::new(())),
        last_activity: Arc::new(Mutex::new(std::time::Instant::now())),
        idle_enabled: Arc::new(std::sync::atomic::AtomicBool::new(config.idle_enable)),
        idle_timeout_secs: Arc::new(std::sync::atomic::AtomicU64::new(config.idle_timeout_secs)),
        idle_check_interval_secs: Arc::new(std::sync::atomic::AtomicU64::new(
            config.idle_check_interval_secs,
        )),
        started_at: std::time::Instant::now(),
        manual_lock: Arc::new(Mutex::new(None)),
    };

    // 3. 서버 시작 시 Main 모델 자동 기동
    info!(
        "⚡ Pre-warming Main Model on background: {:?} (backend={})",
        initial_main_model.file_name().unwrap_or_default(),
        initial_backend
    );
    let pm = process_mgr.clone();
    let conf = config.clone();
    let init_model = initial_main_model.clone();
    let init_be = initial_backend.clone();
    // 프리워밍 동안 swap_lock을 쥔다(#14): 기동 직후 들어온 요청이
    // 로딩 중인 모델을 self-heal로 죽이고 재시작하는 경합을 막는다.
    // 요청은 ensure_main_model에서 이 락을 기다렸다가 이어진다.
    let prewarm_guard = state.swap_lock.clone().lock_owned().await;
    tokio::spawn(async move {
        let _prewarm_guard = prewarm_guard;
        let (py_bin, backend, init_draft) = resolve_main_runtime(&conf, &init_be, &init_model);
        if let Err(e) = pm
            .start_main(
                py_bin,
                backend,
                &init_model,
                init_draft,
                conf.port_main_internal,
                &conf.prefill_step_size,
                &conf.thinking_budget,
                &conf.log_dir,
            )
            .await
        {
            warn!("Pre-warming main model failed: {}", e);
        }
    });

    let main_router = create_main_router(state.clone());

    // [idle] 유휴 자동 언로드 모니터 (설정 여부와 무관하게 태스크는 상시 대기,
    // enable 플래그를 매 주기마다 확인하므로 앱 토글로 즉시 켜고 껐다 가능)
    spawn_idle_monitor(state.clone());

    // 6. 메인 프록시 리스너 바인딩
    let main_addr = format!("0.0.0.0:{}", config.proxy_port_main);
    let main_listener = tokio::net::TcpListener::bind(&main_addr).await?;

    info!("✔ Main Proxy listening on http://127.0.0.1:{}", config.proxy_port_main);

    // blocker 2: API 키가 0개인데 0.0.0.0에 바인딩된 상태 → 강력한 시작 경고.
    // blocker 4: 토큰 파일 손상 시(fail-closed) 모든 프록시 요청이 401이므로
    // 시작 로그에 강한 오류를 남긴다 (TokenStore::open에서 error! 로깅됨).
    {
        let store = state.token_store.lock().await;
        if store.load_failed() {
            warn!("********************************************************");
            warn!("* 🚨 ERROR: tokens.json is corrupt/unreadable — FAIL-CLOSED mode.");
            warn!("* 🚨 ALL proxy requests will be rejected with 401 until fixed.");
            warn!("* 🚨 Repair or delete the file, then restart the daemon.");
            warn!("********************************************************");
        } else if !store.has_tokens() && config.api_keys.is_empty() {
            warn!("********************************************************");
            warn!("* ⚠️  WARNING: No API tokens issued and no config api_key — proxy auth is DISABLED.");
            warn!("* ⚠️  Server is bound to 0.0.0.0 (reachable from the network).");
            warn!("* ⚠️  Issue a key from the tray app, or via localhost:");
            warn!("*      POST /v1/system/tokens");
            warn!("********************************************************");
        }
    }

    // 7. 메인 서버 실행 + Graceful Shutdown (SIGINT + SIGTERM)
    //    (메인 라우터는 ConnectInfo 필요 — 컨트롤 플레인 가드 미들웨어의 루프백 검사용)
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = axum::serve(
            main_listener,
            main_router.into_make_service_with_connect_info::<SocketAddr>(),
        ) => {},
        _ = tokio::signal::ctrl_c() => {
            info!("🛑 SIGINT received! Cleaning up all child processes...");
            process_mgr.stop_main().await;
            process_mgr.stop_comfy().await;
            process_mgr.stop_trellis().await;
            info!("✔ Clean exit. Metal VRAM 100% returned.");
        }
        _ = sigterm.recv() => {
            info!("🛑 SIGTERM received! Cleaning up all child processes...");
            process_mgr.stop_main().await;
            process_mgr.stop_comfy().await;
            process_mgr.stop_trellis().await;
            info!("✔ Clean exit. Metal VRAM 100% returned.");
        }
    }

    Ok(())
}

pub fn create_main_router(state: AppState) -> Router {
    let dist_path = state.config.web_dist_dir.clone();

    // --- 컨트롤 플레인 (blocker 2+3) ---
    // 루프백 소스 IP + Host/Origin 검증 전용 미들웨어 적용, CORS 레이어 없음.
    // 정책: /v1/system/*, /v1/comfy/run, /v1/swap/* 는 localhost 전용.
    let control = Router::new()
        .route("/v1/system/stats", get(system_stats_handler))
        .route("/v1/system/models", get(system_models_handler))
        .route("/v1/system/switch-model", post(handle_system_switch_model))
        .route("/v1/system/switch-engine", post(handle_system_switch_engine))
        .route("/v1/system/plugins", get(get_plugin_states))
        .route("/v1/system/toggle-plugin", post(handle_toggle_plugin))
        .route("/v1/system/idle", get(get_idle_state).post(set_idle_state))
        .route(
            "/v1/system/tokens",
            get(list_tokens).post(issue_token),
        )
        .route("/v1/system/tokens/:id", delete(revoke_token).patch(rename_token))
        .route("/v1/comfy/run", post(handle_comfy_run))
        .route("/v1/trellis/start", post(handle_trellis_start))
        .route("/v1/trellis/stop", post(handle_trellis_stop))
        .route("/v1/swap/lock", post(handle_swap_lock))
        .route("/v1/swap/unlock", post(handle_swap_unlock))
        .layer(axum::middleware::from_fn(control_plane_guard));

    // --- 공개 플레인 ---
    // 정보성 엔드포인트(/v1/models, /status, /health 등)와 대시보드.
    let public = Router::new()
        .route("/", get(redirect_to_dashboard))
        .route("/health", get(health_check))
        .route("/status", get(status_check))
        .route("/props", get(props_check))
        .route("/v1/props", get(props_check))
        .route("/v1/models", get(models_main))
        .route("/models", get(models_main))
        .nest_service("/dashboard", ServeDir::new(dist_path))
        .layer(CorsLayer::permissive());

    // --- 프록시 폴백 (blocker C) ---
    // fallback은 어떤 명시 라우트에도 매칭되지 않는 경로만 받는다: 컨트롤 플레인
    // 경로는 위에서 전부 명시 등록했으므로 fallback은 컨트롤 플레인 요청을 절대
    // 처리하지 않는다 → CORS를 여기에만 적용해도 컨트롤 플레인은 무영향
    // (계속 CORS 레이어 없음).
    // CorsLayer가 preflight(OPTIONS)를 데몬에서 직접 응답하고(백엔드 전달 금지),
    // 실제 프록시 응답에도 ACAO 헤더를 붙인다 — 브라우저 클라이언트가 1234
    // 포트를 직접 호출할 수 있도록 하기 위함.
    let proxy = Router::new()
        .fallback(handle_main_proxy)
        .layer(CorsLayer::permissive())
        .with_state(state.clone());

    public.merge(control).fallback_service(proxy).with_state(state)
}

// --- 핸들러 함수들 ---

async fn redirect_to_dashboard() -> impl IntoResponse {
    Redirect::temporary("/dashboard/")
}

async fn get_process_rss_mb(pid: u32) -> Option<u64> {
    let output = tokio::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .await
        .ok()?;
    let out_str = String::from_utf8_lossy(&output.stdout);
    let kb: u64 = out_str.trim().parse().ok()?;
    Some(kb / 1024)
}

async fn get_total_system_memory_gb() -> Option<f64> {
    let output = tokio::process::Command::new("sysctl")
        .arg("-n")
        .arg("hw.memsize")
        .output()
        .await
        .ok()?;
    let out_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let bytes = out_str.parse::<u64>().ok()?;
    let gb = (bytes as f64) / (1024.0 * 1024.0 * 1024.0);
    Some((gb * 10.0).round() / 10.0)
}

/// [System Stats] GPU/RAM 상태 + 모델 포트 상태 + 활성 모델 + 토큰 통계
async fn system_stats_handler(State(state): State<AppState>) -> impl IntoResponse {
    // 측정 실패 시 가짜 기본값 대신 null로 보고한다.
    let mut free_pct: Option<f64> = None;
    if let Ok(output) = tokio::process::Command::new("memory_pressure").output().await {
        let out_str = String::from_utf8_lossy(&output.stdout);
        for line in out_str.lines() {
            if line.contains("System-wide memory free percentage:") {
                if let Some(pct_str) = line.split(':').nth(1) {
                    let clean_str = pct_str.trim().trim_end_matches('%');
                    if let Ok(v) = clean_str.parse::<f64>() {
                        free_pct = Some(v);
                    }
                }
            }
        }
    }
    let used_pct = free_pct.map(|f| (100.0 - f).round());
    let total_gb = get_total_system_memory_gb().await;
    let used_gb = match (used_pct, total_gb) {
        (Some(pct), Some(total)) => Some(((pct / 100.0) * total * 10.0).round() / 10.0),
        _ => None,
    };
    let pressure_status = match used_pct {
        None => "unknown",
        Some(pct) if pct < 75.0 => "normal",
        Some(pct) if pct < 90.0 => "warn",
        Some(_) => "critical",
    };

    let pid = std::process::id();
    let ram_mb = get_process_rss_mb(pid).await;
    let manual_lock = state.manual_lock.lock().await.clone();

    let main_running = state.process_mgr.is_main_running().await;
    let comfy_running = state.process_mgr.is_comfy_running().await;
    let trellis_running = state.process_mgr.is_trellis_running().await;
    let trellis_url = format!("http://127.0.0.1:{}", state.config.trellis_port);
    let active = state.last_active_model.lock().await.clone();
    let token_stats = state.token_stats.lock().await.clone();
    let plugin_states = state.pipeline.plugin_states();

    Json(json!({
        "system_memory": {
            "total_gb": total_gb,
            "used_gb": used_gb,
            "used_pct": used_pct.map(|v| v as u64),
            "free_pct": free_pct.map(|v| v.round() as u64),
            "pressure_status": pressure_status
        },
        "daemon": {
            "engine": "Rust Native (Axum)",
            "pid": pid,
            "ram_mb": ram_mb,
            "uptime_secs": state.started_at.elapsed().as_secs()
        },
        "active_model": active,
        "main_running": main_running,
        "comfy_running": comfy_running,
        "trellis_running": trellis_running,
        "trellis_url": trellis_url,
        "is_locked": manual_lock.is_some(),
        "locked_target": manual_lock,
        "idle": {
            "enable": state.idle_enabled.load(std::sync::atomic::Ordering::Relaxed),
            "timeout_secs": state.idle_timeout_secs.load(std::sync::atomic::Ordering::Relaxed),
            "idle_secs": state.last_activity.lock().await.elapsed().as_secs()
        },
        "tokens": {
            "in": token_stats.tokens_in,
            "out": token_stats.tokens_out,
            "requests": token_stats.requests,
            "swaps": token_stats.swaps,
            "swap_total_ms": token_stats.swap_total_ms,
            "swap_last_ms": token_stats.swap_last_ms,
            "swap_max_ms": token_stats.swap_max_ms,
            "swap_avg_ms": if token_stats.swaps > 0 {
                token_stats.swap_total_ms / token_stats.swaps
            } else {
                0
            }
        },
        "plugins": plugin_states
    }))
}

/// [System Models] 현재 등록된 모델/엔진 목록 및 활성 상태 반환
async fn system_models_handler(State(state): State<AppState>) -> impl IntoResponse {
    let current_backend = state.current_main_backend.lock().await.clone();

    let models = vec![
        json!({
            "id": "qwen4-35b-a3b",
            "path": state.config.model_qwen4_path.to_string_lossy(),
            "engine": "omlx",
            "role": "main",
            "is_active": current_backend == "omlx",
            "description": "Qwen4-35B-A3B oQ4e + Lightning MTP + PLE SSD Offload (oMLX 0.8.5, Vision + ~129-149 tok/s)"
        }),
    ];

    Json(json!({
        "models": models,
        "active_main": "qwen4-35b-a3b",
        "active_backend": current_backend
    }))
}

#[derive(Deserialize)]
struct SwitchModelRequest {
    model: String,
}

#[derive(Deserialize)]
struct SwitchEngineRequest {
    engine: String,
}

#[derive(Deserialize)]
struct TogglePluginRequest {
    plugin: String,
    enabled: bool,
}

/// [Plugin States] 현재 플러그인 활성화 상태 반환
async fn get_plugin_states(State(state): State<AppState>) -> impl IntoResponse {
    let states = state.pipeline.plugin_states();
    Json(json!({ "plugins": states }))
}

/// [Toggle Plugin] 플러그인 on/off 토글 (파이프라인에 즉시 반영)
async fn handle_toggle_plugin(
    State(state): State<AppState>,
    Json(req): Json<TogglePluginRequest>,
) -> impl IntoResponse {
    if !state.pipeline.set_plugin(&req.plugin, req.enabled) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "status": "error", "message": format!("Unknown plugin: {}", req.plugin) })),
        );
    }
    info!("🔌 Plugin '{}' toggled to {}", req.plugin, req.enabled);
    let states = state.pipeline.plugin_states();
    (StatusCode::OK, Json(json!({ "status": "success", "plugins": states })))
}

/// [Idle State] 유휴 자동 언로드 현재 상태 조회
async fn get_idle_state(State(state): State<AppState>) -> impl IntoResponse {
    use std::sync::atomic::Ordering::Relaxed;
    let main_running = state.process_mgr.is_main_running().await;
    Json(json!({
        "enable": state.idle_enabled.load(Relaxed),
        "timeout_secs": state.idle_timeout_secs.load(Relaxed),
        "check_interval_secs": state.idle_check_interval_secs.load(Relaxed),
        "idle_secs": state.last_activity.lock().await.elapsed().as_secs(),
        "main_running": main_running,
    }))
}

#[derive(Deserialize)]
struct SetIdleRequest {
    enable: Option<bool>,
    timeout_secs: Option<u64>,
}

/// [Idle State] 유휴 자동 언로드 설정 변경 (데스크톱 앱 토글)
///
/// 런타임 상태만 변경한다 — config.toml에는 기록하지 않으므로 데몬 재시작 시
/// TOML/env 값으로 되돌아간다. 영구 설정은 [idle] 섹션 참조.
async fn set_idle_state(
    State(state): State<AppState>,
    Json(body): Json<Value>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    use std::sync::atomic::Ordering::Relaxed;

    // 모르는 필드를 조용히 무시하면 토글 UI가 적용된 줄로 오인한다.
    // 지원 필드(enable, timeout_secs) 외에는 400으로 거부한다.
    if let Some(obj) = body.as_object() {
        for key in obj.keys() {
            if key != "enable" && key != "timeout_secs" {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("unsupported field: {key} (supported: enable, timeout_secs)"),
                ));
            }
        }
    }
    let req: SetIdleRequest = serde_json::from_value(body).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("invalid idle request: {e}"),
        )
    })?;

    if let Some(timeout) = req.timeout_secs {
        // 너무 짧은 값은 기동 중인 모델을 중간에 내릴 수 있다 (oMLX 기동 최대 60s)
        if !(config::IDLE_TIMEOUT_MIN_SECS..=config::IDLE_TIMEOUT_MAX_SECS).contains(&timeout) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "timeout_secs must be between {} and {}",
                    config::IDLE_TIMEOUT_MIN_SECS,
                    config::IDLE_TIMEOUT_MAX_SECS
                ),
            ));
        }
        state.idle_timeout_secs.store(timeout, Relaxed);
    }
    if let Some(enable) = req.enable {
        state.idle_enabled.store(enable, Relaxed);
        // 언로드를 켤 때 기준점을 지금으로 리셋하지 않는다 — 이미 유휴 시간이
        // 지났다면 다음 체크 주기마다 모니터가 판단한다.
        info!("💤 [idle] auto-unload toggled to {} via control plane", enable);
    }

    Ok(Json(json!({
        "status": "success",
        "enable": state.idle_enabled.load(Relaxed),
        "timeout_secs": state.idle_timeout_secs.load(Relaxed),
        "check_interval_secs": state.idle_check_interval_secs.load(Relaxed),
        "idle_secs": state.last_activity.lock().await.elapsed().as_secs(),
        "main_running": state.process_mgr.is_main_running().await,
    })))
}

/// 프록시 요청 완료 시 idle 기준점을 갱신하는 콜백을 만든다.
/// 요청 시작 시각만 갱신하면 긴 생성이 끝난 직후 언로드될 수 있다.
fn activity_touch_callback(state: &AppState) -> impl FnOnce() + Send + 'static {
    let last_activity = state.last_activity.clone();
    move || {
        tokio::spawn(async move {
            *last_activity.lock().await = std::time::Instant::now();
        });
    }
}

/// 토큰 통계 누적 (프록시에서 SSE 응답 파싱 시 호출)
async fn record_token_usage(state: &AppState, tokens_in: u64, tokens_out: u64) {
    let mut stats = state.token_stats.lock().await;
    stats.tokens_in += tokens_in;
    stats.tokens_out += tokens_out;
    stats.requests += 1;
}

// ---------------------------------------------------------------------------
// API 토큰 관리 엔드포인트 (컨트롤 플레인 미들웨어가 localhost 전용 보장)
// ---------------------------------------------------------------------------

/// 컨트롤 플레인 거부 응답 (403)
fn control_plane_denied(message: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "status": "error", "message": message })),
    )
        .into_response()
}

/// Host 헤더의 호스트부가 루프백(localhost/127.0.0.1/[::1])인지 확인.
/// DNS rebinding 방어용 — 선택적 포트 포함.
fn is_loopback_host(host: &str) -> bool {
    let h = match host.rsplit_once(':') {
        Some((rest, port)) if port.parse::<u16>().is_ok() => rest,
        _ => host,
    };
    let h = h.trim_matches(|c| c == '[' || c == ']');
    matches!(h, "localhost" | "127.0.0.1" | "::1")
}

/// 컨트롤 플레인 가드 미들웨어 (blocker 2+3):
/// 1. 소스 IP가 루프백이어야 함 (ConnectInfo 부재 = 거부, fail-closed)
/// 2. Host 헤더가 localhost/127.0.0.1/[::1] 이어야 함 (DNS rebinding 방어)
/// 3. Origin 헤더가 있으면 루프백만 허용 (크로스 오리진 거부; 부재는 네이티브 클라이언트)
async fn control_plane_guard(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    match req.extensions().get::<ConnectInfo<SocketAddr>>() {
        Some(ci) if ci.0.ip().is_loopback() => {}
        _ => return control_plane_denied("control plane is localhost-only"),
    }

    let host_ok = req
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(is_loopback_host)
        .unwrap_or(false);
    if !host_ok {
        return control_plane_denied("invalid Host header");
    }

    let origin_ok = req
        .headers()
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(|o| {
            o.parse::<axum::http::Uri>()
                .ok()
                .and_then(|u| u.host().map(is_loopback_host))
                .unwrap_or(false)
        })
        .unwrap_or(true);
    if !origin_ok {
        return control_plane_denied("cross-origin requests are not allowed");
    }

    next.run(req).await
}

/// [List Tokens] 발급된 토큰 메타데이터 목록 (평문 키·해시는 포함되지 않음)
async fn list_tokens(State(state): State<AppState>) -> axum::response::Response {
    let store = state.token_store.lock().await;
    match store.list() {
        Ok(tokens) => Json(json!({ "tokens": tokens })).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "status": "error",
                "message": "token store failed to load (corrupt file) — see daemon log; refusing to serve token list (fail-closed)"
            })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct IssueTokenRequest {
    name: Option<String>,
}

/// [Issue Token] 새 API 키 발급 — 평문 키는 이 응답에서 1회만 표시
///
/// 저장 정책(blocker 5+B): "메모리 변경 → 디스크 저장 → 실패 시 롤백" 전 과정을
/// `token_write_lock`으로 직렬화한다. 동시 issue/revoke가 서로의 tmp 파일을
/// 지우거나(고정 tmp 경로 시절) 다른 요청의 변경을 롤백하는 것을 막는다.
/// 직렬화 덕분에 실패 시 `restore(prev)`는 "내 변경만" 되돌리는 것이 정확해진다.
/// verify()는 이 락을 잡지 않는다 — 프록시 경로 성능 무영향.
async fn issue_token(
    State(state): State<AppState>,
    Json(req): Json<IssueTokenRequest>,
) -> axum::response::Response {
    // blocker B: 발급 전 과정을 직렬화 (token_store 락과 분리된 전용 락)
    let _write_guard = state.token_write_lock.lock().await;

    let name = req
        .name
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| format!("key-{}", std::process::id()));
    if let Err(e) = tokens::validate_token_name(name.trim()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "status": "error", "message": e })),
        )
            .into_response();
    }

    // 1) 락 안에서 메모리 변경 + 스냅샷/경로 확보
    let (result, snapshot, prev, path) = {
        let mut store = state.token_store.lock().await;
        let prev = store.snapshot();
        let path = store.path().to_path_buf();
        match store.issue(name.trim()) {
            Ok((meta, plain)) => (Ok((meta, plain)), store.snapshot(), prev, path),
            Err(e) => (Err(e), prev.clone(), prev, path),
        }
    }; // 락 해제

    let (meta, plain) = match result {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "status": "error", "message": e })),
            )
                .into_response()
        }
    };

    // 2) 락 밖에서 원자적 저장 — 실패 시 롤백 + 500
    if let Err(e) = tokens::save_to(&path, &snapshot) {
        let mut store = state.token_store.lock().await;
        store.restore(prev);
        drop(store);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "status": "error",
                "message": format!("failed to persist token (in-memory change rolled back): {e}")
            })),
        )
            .into_response();
    }

    Json(json!({ "status": "success", "token": plain, "meta": meta })).into_response()
}

/// [Revoke Token] id로 토큰 폐기 (issue_token과 동일한 직렬화/저장/롤백 정책 — blocker B)
async fn revoke_token(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> axum::response::Response {
    // blocker B: 폐기 전 과정을 직렬화 (token_store 락과 분리된 전용 락)
    let _write_guard = state.token_write_lock.lock().await;

    let (found, snapshot, prev, path) = {
        let mut store = state.token_store.lock().await;
        let prev = store.snapshot();
        let path = store.path().to_path_buf();
        match store.revoke(&id) {
            Ok(found) => (Ok(found), store.snapshot(), prev, path),
            Err(e) => (Err(e), prev.clone(), prev, path),
        }
    }; // 락 해제

    let found = match found {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "status": "error", "message": e })),
            )
                .into_response()
        }
    };

    if !found {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "status": "error", "message": format!("token not found: {id}") })),
        )
            .into_response();
    }

    if let Err(e) = tokens::save_to(&path, &snapshot) {
        let mut store = state.token_store.lock().await;
        store.restore(prev);
        drop(store);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "status": "error",
                "message": format!("failed to persist revoke (in-memory change rolled back): {e}")
            })),
        )
            .into_response();
    }

    Json(json!({ "status": "success", "revoked": id })).into_response()
}

#[derive(Deserialize)]
struct RenameTokenRequest {
    name: String,
}

/// [Rename Token] id로 토큰 이름 변경 — 키(해시)는 그대로, 표시 이름만 바뀐다.
/// issue_token/revoke_token과 동일한 직렬화/저장/롤백 정책 (blocker B).
async fn rename_token(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RenameTokenRequest>,
) -> axum::response::Response {
    let name = req.name.trim();
    if let Err(e) = tokens::validate_token_name(name) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "status": "error", "message": e })),
        )
            .into_response();
    }

    // blocker B: 변경 전 과정을 직렬화 (token_store 락과 분리된 전용 락)
    let _write_guard = state.token_write_lock.lock().await;

    let (found, snapshot, prev, path) = {
        let mut store = state.token_store.lock().await;
        let prev = store.snapshot();
        let path = store.path().to_path_buf();
        match store.rename(&id, name) {
            Ok(found) => (Ok(found), store.snapshot(), prev, path),
            Err(e) => (Err(e), prev.clone(), prev, path),
        }
    }; // 락 해제

    let found = match found {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "status": "error", "message": e })),
            )
                .into_response()
        }
    };

    if !found {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "status": "error", "message": format!("token not found: {id}") })),
        )
            .into_response();
    }

    if let Err(e) = tokens::save_to(&path, &snapshot) {
        let mut store = state.token_store.lock().await;
        store.restore(prev);
        drop(store);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "status": "error",
                "message": format!("failed to persist rename (in-memory change rolled back): {e}")
            })),
        )
            .into_response();
    }

    Json(json!({ "status": "success", "renamed": id })).into_response()
}

/// 스왑 카운트 증가
/// 스왑 완료를 기록한다: 횟수 + 소요 시간(누적/최근/최대)과 구조화 로그 한 줄.
/// 로그 형식: swap_completed target=<label> duration_ms=<n> queue_ms=<n>
async fn record_swap(
    state: &AppState,
    target_label: &str,
    started: std::time::Instant,
    queue_ms: u64,
) {
    let duration_ms = started.elapsed().as_millis() as u64;
    {
        let mut stats = state.token_stats.lock().await;
        stats.swaps += 1;
        stats.swap_total_ms += duration_ms;
        stats.swap_last_ms = duration_ms;
        stats.swap_max_ms = stats.swap_max_ms.max(duration_ms);
    }
    info!(
        "swap_completed target={} duration_ms={} queue_ms={}",
        target_label, duration_ms, queue_ms
    );
}

/// 내부 공통 엔진/모델 수동 전환 헬퍼
async fn switch_main_engine_internal(
    state: &AppState,
    target_path: PathBuf,
    target_backend: &'static str,
) -> Result<(String, &'static str), String> {
    let (py_bin, backend, draft_opt) = resolve_main_runtime(&state.config, target_backend, &target_path);

    ensure_not_locked(state, "manual model switch")
        .await
        .map_err(|(_, e)| e)?;
    // B2와 같은 패턴: 대상 경로가 없으면 아무것도 내리지 않고 실패한다.
    validate_model_target(
        "main model (check [models] qwen4_path/main_path in config.toml)",
        &target_path,
    )
    .map_err(|(_, e)| e)?;

    let _lock = state.swap_lock.lock().await;
    let mut active = state.last_active_model.lock().await;
    let mut current_main = state.current_main_model.lock().await;
    let mut current_backend = state.current_main_backend.lock().await;

    info!(
        "🔄 Manual switch requested: model={:?}, backend={}",
        target_path.file_name().unwrap_or_default(),
        backend
    );
    state.process_mgr.stop_comfy().await;
    state.process_mgr.stop_trellis().await;
    state.process_mgr.stop_main().await;

    state
        .process_mgr
        .start_main(
            py_bin,
            backend,
            &target_path,
            draft_opt,
            state.config.port_main_internal,
            &state.config.prefill_step_size,
            &state.config.thinking_budget,
            &state.config.log_dir,
        )
        .await?;

    *current_main = target_path.clone();
    *current_backend = backend.to_string();
    *active = "main".to_string();

    let name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("unknown")
        .to_string();
    Ok((name, backend))
}

/// [System Switch Engine] CLI/API에서 mlx_dspark ↔ mlx_vlm 수동 전환
async fn handle_system_switch_engine(
    State(state): State<AppState>,
    Json(req): Json<SwitchEngineRequest>,
) -> impl IntoResponse {
    let target_backend = normalize_backend(&req.engine);
    let target_path = state.config.model_qwen4_path.clone();

    match switch_main_engine_internal(&state, target_path, target_backend).await {
        Ok((model, backend)) => (
            StatusCode::OK,
            Json(json!({
                "status": "success",
                "model": model,
                "backend": backend
            })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "status": "error",
                "message": e
            })),
        ),
    }
}

/// [System Switch Model] UI에서 요청 시 지정 모델/엔진으로 원자적 스왑
async fn handle_system_switch_model(
    State(state): State<AppState>,
    Json(req): Json<SwitchModelRequest>,
) -> impl IntoResponse {
    let target_path = state.config.model_qwen4_path.clone();
    let target_backend = normalize_backend(&req.model);

    match switch_main_engine_internal(&state, target_path, target_backend).await {
        Ok((model, backend)) => (
            StatusCode::OK,
            Json(json!({
                "status": "success",
                "model": model,
                "backend": backend
            })),
        ),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "status": "error",
                "message": e
            })),
        ),
    }
}

async fn health_check() -> impl IntoResponse {
    Json(json!({"status": "ok"}))
}

/// [Status] 상태 조회 (Rust 네이티브 메모리 기반)
async fn status_check(State(state): State<AppState>) -> impl IntoResponse {
    let main_running = state.process_mgr.is_main_running().await;
    let comfy_running = state.process_mgr.is_comfy_running().await;
    let trellis_running = state.process_mgr.is_trellis_running().await;
    let trellis_url = format!("http://127.0.0.1:{}", state.config.trellis_port);
    let active = state.last_active_model.lock().await.clone();
    let current_main = state.current_main_model.lock().await.clone();
    let current_backend = state.current_main_backend.lock().await.clone();

    let mut active_models = Vec::new();
    if active == "main" && main_running {
        let name = "Qwen4-35B-A3B oQ4e MTP (oMLX 0.8.5, 18234)";
        let pid = state.process_mgr.get_main_pid().await.unwrap_or(0);
        active_models.push(json!({
            "name": name,
            "backend": current_backend,
            "port": state.config.port_main_internal,
            // blocker 3: 공개 엔드포인트 — 전체 경로는 컨트롤 플레인(/v1/system/models)에서만
            "model_path": current_main.file_name().map(|n| n.to_string_lossy().to_string()),
            "pid": pid
        }));
    } else if active == "trellis" && trellis_running {
        active_models.push(json!({
            "name": "TRELLIS.2-4B 3D Web UI",
            "backend": "metal",
            "port": state.config.trellis_port,
            "url": trellis_url
        }));
    }

    Json(json!({
        "status": "online",
        "active_model": active,
        "active_backend": current_backend,
        "active_models": active_models,
        "main_running": main_running,
        "comfy_running": comfy_running,
        "trellis_running": trellis_running,
        "trellis_url": trellis_url,
        "proxy": "mlx-swapper-rust"
    }))
}

async fn props_check() -> impl IntoResponse {
    Json(json!({
        "default_generation_settings": {
            "n_ctx": 65536
        }
    }))
}

async fn models_main(State(_state): State<AppState>) -> impl IntoResponse {
    let ctx_len = 65536;
    // blocker 3: 공개 엔드포인트 — 고정 모델 ID만 노출 (전체 파일 경로 없음).
    // 광고 목록은 라우팅(resolve_model_alias)과 같은 기준에서 도출한다(B1).
    let ids = advertised_model_ids(&_state.config);
    let data: Vec<Value> = ids
        .into_iter()
        .map(|id| {
            json!({
                "id": id,
                "object": "model",
                "owned_by": "omlx",
                "context_length": ctx_len,
                "max_context_length": ctx_len,
                "max_tokens": 32768
            })
        })
        .collect();

    Json(json!({
        "object": "list",
        "data": data
    }))
}

/// ComfyUI 온디맨드 스왑 실행기 (`POST /v1/comfy/run`)
/// 메인 모델 일시 중지 -> ComfyUI 기동 -> 워크플로우 실행 및 이미지 수집 -> ComfyUI 종료 -> 메인 모델 복원
async fn handle_comfy_run(
    State(state): State<AppState>,
    body: axum::body::Bytes,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let data: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
    let action = data.get("action").and_then(|v| v.as_str()).unwrap_or("t2i");
    // 메인 모델을 내리기 전에 검증한다 (음수/NaN이면 400, 메인 무손상).
    let timeout = comfy::validate_timeout(data.get("timeout").and_then(|v| v.as_f64()))
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let wf_payload = comfy::build_workflow(
        action,
        &data,
        &state.config.comfy_workflows_dir,
        &state.config.comfy_input_dir,
    )
    .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    ensure_not_locked(&state, "ComfyUI run").await?;
    let _lock = state.swap_lock.lock().await;
    // 생성 중이면 메인 모델을 내리지 않는다 (상호배제 + 생성 보호).
    if generation_in_progress(&state) {
        return Err(generation_busy_conflict());
    }
    info!("🎨 ComfyUI run requested (action={})! Swapping Main model out...", action);

    // 1. LLM 모델 종료
    state.process_mgr.stop_trellis().await;
    state.process_mgr.stop_main().await;
    {
        let mut active = state.last_active_model.lock().await;
        *active = "comfyui".to_string();
    }

    // 2. ComfyUI 기동 + 워크플로우 실행. 별도 태스크로 격리해 패닉이 나도
    //    아래 복원 경로에 도달하게 한다 (start 실패·워크플로 실패·패닉 모두).
    let task_state = state.clone();
    let run_res = tokio::spawn(async move {
        task_state
            .process_mgr
            .start_comfy(
                &task_state.config.comfy_python_bin,
                &task_state.config.comfy_main_py,
                task_state.config.comfy_port,
                &task_state.config.comfy_input_dir,
                &task_state.config.comfy_output_dir,
                &task_state.config.log_dir,
            )
            .await?;
        comfy::execute_workflow(
            &task_state.http_client,
            task_state.config.comfy_port,
            &task_state.config.comfy_output_dir,
            wf_payload,
            timeout,
        )
        .await
    })
    .await
    .unwrap_or_else(|e| Err(format!("ComfyUI task failed: {e}")));

    // 3. 결과와 무관하게 ComfyUI 종료 -> 메인 모델 복원
    info!("🎨 ComfyUI workflow finished. Stopping ComfyUI and restoring Main model...");
    state.process_mgr.stop_comfy().await;

    let target_main = state.current_main_model.lock().await.clone();
    let target_backend = state.current_main_backend.lock().await.clone();
    let (py_bin, backend, target_mtp) = resolve_main_runtime(&state.config, &target_backend, &target_main);

    let restore_res = state
        .process_mgr
        .start_main(
            py_bin,
            backend,
            &target_main,
            target_mtp,
            state.config.port_main_internal,
            &state.config.prefill_step_size,
            &state.config.thinking_budget,
            &state.config.log_dir,
        )
        .await;

    // 복원 결과대로 active 상태를 기록한다 (실패 시 "main"으로 거짓 보고 금지).
    // "none"이면 다음 프록시 요청의 스왑 로직이 재기동을 시도한다.
    {
        let mut active = state.last_active_model.lock().await;
        *active = match &restore_res {
            Ok(()) => "main".to_string(),
            Err(e) => {
                warn!("🎨 Main model restore after ComfyUI failed: {e}");
                "none".to_string()
            }
        };
    }

    match run_res {
        Ok(result) => Ok(Json(result)),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e)),
    }
}

/// TRELLIS.2 3D Web UI 스왑 기동 (`POST /v1/trellis/start`)
/// 메인 LLM 종료(VRAM 100% 반환) -> TRELLIS.2 Web UI 기동 + 모델 백그라운드 프리로드
async fn handle_trellis_start(
    State(state): State<AppState>,
    body: axum::body::Bytes,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let data: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
    let preload = data
        .get("preload")
        .and_then(|v| v.as_str())
        .unwrap_or(&state.config.trellis_preload)
        .to_string();
    let url = format!("http://127.0.0.1:{}", state.config.trellis_port);

    ensure_not_locked(&state, "TRELLIS start").await?;
    let _lock = state.swap_lock.lock().await;
    if state.process_mgr.is_trellis_running().await {
        // 요청한 preload가 아니라 실제 기동에 적용된 값을 보고한다.
        let applied_preload = state
            .process_mgr
            .get_trellis_preload()
            .await
            .unwrap_or_else(|| state.config.trellis_preload.clone());
        return Ok(Json(json!({
            "status": "already_running",
            "url": url,
            "preload": applied_preload
        })));
    }

    // 생성 중이면 메인 모델을 내리지 않는다. 내리면 진행 중 요청이 죽고
    // 프록시 self-heal이 TRELLIS와 공존 상태로 main을 부활시킨다.
    if generation_in_progress(&state) {
        return Err(generation_busy_conflict());
    }

    // 스왑 전 검증: 바이너리/작업 디렉터리/포트 점유가 잘못됐으면
    // 멀쩡한 main/comfy를 내리지 않고 그대로 실패한다.
    process::validate_trellis_paths(&state.config.trellis_bin, &state.config.trellis_work_dir)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    process::check_trellis_port_free(state.config.trellis_port)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    info!("🧊 TRELLIS.2 start requested! Swapping Main LLM out...");
    let swap_started = std::time::Instant::now();
    state.process_mgr.stop_main().await;
    state.process_mgr.stop_comfy().await;

    match state
        .process_mgr
        .start_trellis(
            &state.config.trellis_bin,
            &state.config.trellis_work_dir,
            state.config.trellis_port,
            &preload,
            state.config.proxy_port_main,
            &state.config.log_dir,
        )
        .await
    {
        Ok(()) => {
            {
                let mut active = state.last_active_model.lock().await;
                *active = "trellis".to_string();
            }
            record_swap(&state, "trellis", swap_started, 0).await;
            Ok(Json(json!({
                "status": "running",
                "url": url,
                "preload": preload
            })))
        }
        Err(e) => {
            warn!("🧊 TRELLIS.2 start failed ({e}); restoring Main LLM...");
            let target_main = state.current_main_model.lock().await.clone();
            let target_backend = state.current_main_backend.lock().await.clone();
            let (py_bin, backend, target_mtp) =
                resolve_main_runtime(&state.config, &target_backend, &target_main);
            let restore_res = state
                .process_mgr
                .start_main(
                    py_bin,
                    backend,
                    &target_main,
                    target_mtp,
                    state.config.port_main_internal,
                    &state.config.prefill_step_size,
                    &state.config.thinking_budget,
                    &state.config.log_dir,
                )
                .await;
            let mut active = state.last_active_model.lock().await;
            *active = if restore_res.is_ok() {
                "main".to_string()
            } else {
                "none".to_string()
            };
            Err((StatusCode::INTERNAL_SERVER_ERROR, e))
        }
    }
}

/// TRELLIS.2 종료 및 메인 LLM 자동 복원 (`POST /v1/trellis/stop`)
async fn handle_trellis_stop(
    State(state): State<AppState>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    ensure_not_locked(&state, "TRELLIS stop").await?;
    let _lock = state.swap_lock.lock().await;
    info!("🤖 Returning from TRELLIS.2 to Main LLM...");
    state.process_mgr.stop_trellis().await;
    // ComfyUI가 떠 있는 상태에서 main을 올리면 공존한다 — 함께 내린다.
    state.process_mgr.stop_comfy().await;

    let target_main = state.current_main_model.lock().await.clone();
    let target_backend = state.current_main_backend.lock().await.clone();
    let (py_bin, backend, target_mtp) =
        resolve_main_runtime(&state.config, &target_backend, &target_main);
    let swap_started = std::time::Instant::now();

    match state
        .process_mgr
        .start_main(
            py_bin,
            backend,
            &target_main,
            target_mtp,
            state.config.port_main_internal,
            &state.config.prefill_step_size,
            &state.config.thinking_budget,
            &state.config.log_dir,
        )
        .await
    {
        Ok(()) => {
            {
                let mut active = state.last_active_model.lock().await;
                *active = "main".to_string();
            }
            record_swap(&state, "main", swap_started, 0).await;
            Ok(Json(json!({
                "status": "stopped",
                "active_model": "main"
            })))
        }
        Err(e) => {
            {
                let mut active = state.last_active_model.lock().await;
                *active = "none".to_string();
            }
            Err((StatusCode::INTERNAL_SERVER_ERROR, e))
        }
    }
}

/// 외부 스크립트용 수동 스왑 락 (`POST /v1/swap/lock`)
/// ComfyUI로 스왑하고 manual_lock을 걸어, unlock 전까지 다른 스왑 경로
/// (메인 프록시/모델 전환/ComfyUI run/TRELLIS)를 409로 거부한다.
/// ComfyUI 기동 실패 시 락을 걸지 않고 500으로 보고한다.
async fn handle_swap_lock(
    State(state): State<AppState>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let _lock = state.swap_lock.lock().await;
    if generation_in_progress(&state) {
        return Err(generation_busy_conflict());
    }
    // TRELLIS를 내리지 않고 ComfyUI를 올리면 공존한다.
    state.process_mgr.stop_trellis().await;
    state.process_mgr.stop_main().await;
    let start_res = state
        .process_mgr
        .start_comfy(
            &state.config.comfy_python_bin,
            &state.config.comfy_main_py,
            state.config.comfy_port,
            &state.config.comfy_input_dir,
            &state.config.comfy_output_dir,
            &state.config.log_dir,
        )
        .await;

    match start_res {
        Ok(()) => {
            *state.last_active_model.lock().await = "comfyui".to_string();
            *state.manual_lock.lock().await = Some("comfyui".to_string());
            Ok(Json(json!({"status": "locked", "target": "comfyui"})))
        }
        Err(e) => {
            *state.last_active_model.lock().await = "none".to_string();
            *state.manual_lock.lock().await = None;
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("swap lock failed: ComfyUI did not start: {e}"),
            ))
        }
    }
}

/// 수동 스왑 언락 (`POST /v1/swap/unlock`): 락을 풀고 메인 LLM을 복원한다.
/// 복원 실패 시에도 락은 해제된 상태로 500을 보고한다 (다음 프록시
/// 요청이 재기동을 시도할 수 있게).
async fn handle_swap_unlock(
    State(state): State<AppState>,
) -> Result<impl IntoResponse, (StatusCode, String)> {
    let _lock = state.swap_lock.lock().await;
    state.process_mgr.stop_comfy().await;
    // TRELLIS를 내리지 않고 main을 올리면 공존한다.
    state.process_mgr.stop_trellis().await;

    let target_main = state.current_main_model.lock().await.clone();
    let target_backend = state.current_main_backend.lock().await.clone();
    let (py_bin, backend, target_mtp) =
        resolve_main_runtime(&state.config, &target_backend, &target_main);

    let start_res = state
        .process_mgr
        .start_main(
            py_bin,
            backend,
            &target_main,
            target_mtp,
            state.config.port_main_internal,
            &state.config.prefill_step_size,
            &state.config.thinking_budget,
            &state.config.log_dir,
        )
        .await;

    *state.manual_lock.lock().await = None;
    match start_res {
        Ok(()) => {
            *state.last_active_model.lock().await = "main".to_string();
            Ok(Json(json!({"status": "unlocked", "active_model": "main"})))
        }
        Err(e) => {
            *state.last_active_model.lock().await = "none".to_string();
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("swap unlock failed: main model did not start: {e}"),
            ))
        }
    }
}

/// Port 1234 메인 프록시 요청 처리기
async fn handle_main_proxy(
    State(state): State<AppState>,
    method: Method,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, (StatusCode, String)> {
    // -1. API 키 인증. 발급된 토큰이 있거나 config.api_key(SWAPPER_API_KEY/
    // [server] api_key, 다중 키 허용)가 설정돼 있으면 강제한다.
    // api_key를 조용히 무시하면
    // 기존 설정으로 인증을 켰다고 믿는 사용자가 무방비가 되므로(차단 1),
    // api_key는 토큰과 동등한 자격으로 취급한다.
    {
        let mut store = state.token_store.lock().await;
        // fail-closed(blocker 4): tokens.json이 손상/판독 불가면 어떤 키도
        // 통과시키지 않는다 (조용한 "키 없음" 폴백으로 인증 우회 금지).
        if store.load_failed() {
            return Err((
                StatusCode::UNAUTHORIZED,
                "token store corrupted — authentication unavailable (fail-closed); see daemon log"
                    .to_string(),
            ));
        }
        let config_keys = &state.config.api_keys;
        if store.has_tokens() || !config_keys.is_empty() {
            let provided = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer ").map(str::trim));
            let authorized = match provided {
                Some(key) => {
                    config_key_authorized(key, config_keys)
                        || matches!(store.verify(key), Ok(Some(_)))
                }
                None => false,
            };
            if !authorized {
                return Err((
                    StatusCode::UNAUTHORIZED,
                    "invalid or missing API key (Authorization: Bearer <key>)".to_string(),
                ));
            }
        }
    }
    // 백엔드에는 인증 헤더 전달하지 않음
    let mut headers = headers;
    headers.remove("authorization");

    // [idle] 프록시 요청이 도착했으므로 유휴 기준점을 갱신한다
    *state.last_activity.lock().await = std::time::Instant::now();

    // 0. 요청 모델은 항상 현재 메인 모델(Qwen4-35B-A3B via oMLX)로 단일 라우팅
    let explicit_backend = if !body.is_empty() {
        serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(detect_explicit_backend_from_model))
            .flatten()
    } else {
        None
    };
    // 요청 model이 [models.aliases]에 등록돼 있으면 그 모델로 라우팅한다(필요 시 스왑).
    // 등록되지 않은 값/빈 값은 기존대로 현재 메인 모델을 사용한다.
    let requested_model = if !body.is_empty() {
        serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(str::to_string))
    } else {
        None
    };
    let alias_path = requested_model
        .as_deref()
        .and_then(|m| resolve_model_alias(&state.config, m));
    // B2: 스왑 전 검증 실패 시 에러가 실제 원인(별칭 vs main_path)을 가리키게 한다.
    let target_desc = match (&requested_model, &alias_path) {
        (Some(m), Some(_)) => {
            let want = m.trim().to_lowercase();
            let is_alias = state.config.model_aliases.iter().any(|(k, p)| {
                *k == want
                    || p.file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| n.to_lowercase() == want)
                        .unwrap_or(false)
            });
            if is_alias {
                format!("model alias '{m}' (check [models.aliases] in config.toml)")
            } else {
                "main model (check [models] main_path in config.toml)".to_string()
            }
        }
        _ => "main model (check [models] main_path in config.toml)".to_string(),
    };
    let requested_model_path = match alias_path {
        Some(p) => p,
        None => state.current_main_model.lock().await.clone(),
    };

    let requested_backend = match explicit_backend {
        Some(be) => be.to_string(),
        None => state.current_main_backend.lock().await.clone(),
    };

    let (py_bin, backend, mtp_opt) =
        resolve_main_runtime(&state.config, &requested_backend, &requested_model_path);

    // 1. 생성 슬롯을 스왑보다 먼저 잡는다. 스왑 핸들러(trellis/comfy)가
    //    "생성 중"을 permit 점유로 판단하므로, swap_lock 해제 후 permit을
    //    잡는 짧은 창에서 메인 모델이 내려가는 경합을 없앤다.
    let permit = acquire_generation_permit(&state).await?;

    // 2. 필요한 경우 Main 모델로 스왑 복귀 또는 엔진(dspark ↔ vlm) 전환.
    //    스왑은 요청 future와 분리된 태스크에서 수행한다(클라이언트 타임아웃/연결 끊김이
    //    모델 로드를 중간에 취소하고 재시도를 반복하는 것을 막는다). 슬롯은 태스크가 끝날 때까지 쥔다.
    let permit = {
        let task_state = state.clone();
        let task_path = requested_model_path.clone();
        let task_py = py_bin.to_path_buf();
        let task_mtp = mtp_opt.map(|p| p.to_path_buf());
        let handle = tokio::spawn(async move {
            let r = ensure_main_model(
                task_state,
                task_path,
                target_desc,
                backend,
                task_py,
                task_mtp,
            )
            .await;
            (permit, r)
        });
        match handle.await {
            Ok((permit, Ok(()))) => permit,
            Ok((_, Err(e))) => return Err(e),
            Err(e) => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("model swap task failed: {e}"),
                ))
            }
        }
    };

    // 3. 바디 JSON 페이로드 가공 (A -> B -> C 순차 Inbound 파이프라인)
    // 쿼리 문자열까지 그대로 전달한다(#10): path만 넘기면 ?foo=bar가 사라진다.
    let path = uri
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or_else(|| uri.path())
        .to_string();
    let path = path.as_str();
    let mut payload = None;
    if !body.is_empty() {
        if let Ok(mut json_val) = serde_json::from_slice::<Value>(&body) {
            let target_model_id = if backend == "omlx" {
                requested_model_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("Qwen4-35B-A3B-oQ4e-mtp")
                    .to_string()
            } else {
                requested_model_path.to_string_lossy().to_string()
            };
            state.pipeline.execute(&target_model_id, &mut json_val);
            payload = Some(proxy::ForwardBody::Json(json_val));
        } else {
            // 비-JSON 본문(멀티파트 업로드 등)은 원본 그대로 전달한다(#18).
            // 예전에는 여기서 버려져 빈 본문이 업스트림에 갔다.
            payload = Some(proxy::ForwardBody::Raw(body.clone()));
        }
    }

    // 4. 🩹 [EAFP / Retry] 1차 프록시 전달 시도
    // (생성 슬롯 2개 제한 — Metal OOM 방지 + 토큰 usage 카운팅 tee)
    let state_for_usage = state.clone();
    let on_usage = move |tin: u64, tout: u64| {
        let st = state_for_usage.clone();
        tokio::spawn(async move {
            record_token_usage(&st, tin, tout).await;
        });
    };

    let first_try = proxy::forward_request_with_usage(
        &state.http_client,
        method.clone(),
        path,
        state.config.port_main_internal,
        headers.clone(),
        payload.clone(),
        permit,
        on_usage,
        activity_touch_callback(&state),
    )
    .await;

    // 백엔드 다운(502 Connection Refused / Closed) 감지 시: 자동 재시작 후 1회 재시도
    match first_try {
        Ok(resp) => Ok(resp),
        Err((StatusCode::BAD_GATEWAY, _)) => {
            warn!("🩹 [SelfHeal] Main backend connection failed — auto-restarting and retrying...");
            {
                let _lock = state.swap_lock.lock().await;
                // TRELLIS가 생성 중이면 죽이지 않고 503 (스왑 구간과 동일 정책).
                // 그 외에는 TRELLIS/ComfyUI를 모두 내린 뒤 main을 올려 공존을 막는다.
                if state.process_mgr.is_trellis_running().await
                    && state.process_mgr.is_trellis_busy(&state.config.log_dir).await
                {
                    return Err((
                        StatusCode::SERVICE_UNAVAILABLE,
                        "TRELLIS.2 is actively generating a 3D model. Wait for it to finish or stop it in the TRELLIS Web UI.".to_string(),
                    ));
                }
                state.process_mgr.stop_trellis().await;
                state.process_mgr.stop_comfy().await;
                state
                    .process_mgr
                    .restart_main(
                        py_bin,
                        backend,
                        &requested_model_path,
                        mtp_opt,
                        state.config.port_main_internal,
                        &state.config.prefill_step_size,
                        &state.config.thinking_budget,
                        &state.config.log_dir,
                    )
                    .await
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
                let mut active = state.last_active_model.lock().await;
                *active = "main".to_string();
                let mut current_main = state.current_main_model.lock().await;
                *current_main = requested_model_path.clone();
                let mut current_backend = state.current_main_backend.lock().await;
                *current_backend = backend.to_string();
            }

            // 2차 재시도 (생성 슬롯 + 토큰 usage 카운팅 tee)
            let state_for_retry = state.clone();
            let on_usage_retry = move |tin: u64, tout: u64| {
                let st = state_for_retry.clone();
                tokio::spawn(async move {
                    record_token_usage(&st, tin, tout).await;
                });
            };
            match acquire_generation_permit(&state).await {
                Ok(permit) => proxy::forward_request_with_usage(
                    &state.http_client,
                    method,
                    path,
                    state.config.port_main_internal,
                    headers,
                    payload,
                    permit,
                    on_usage_retry,
                    activity_touch_callback(&state),
                )
                .await,
                Err(e) => Err(e),
            }
        }
        Err(other) => Err(other),
    }
}

#[cfg(test)]
mod http_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn setup_test_app() -> AppState {
        let mut conf = Config::from_env().expect("test config must load");
        conf.api_keys = Vec::new();
        let init_backend = normalize_backend(&conf.main_backend).to_string();
        AppState {
            config: conf.clone(),
            process_mgr: ProcessManager::new(),
            http_client: Client::new(),
            swap_lock: Arc::new(Mutex::new(())),
            last_active_model: Arc::new(Mutex::new("main".to_string())),
            current_main_model: Arc::new(Mutex::new(conf.model_main_path.clone())),
            current_main_backend: Arc::new(Mutex::new(init_backend)),
            pipeline: Arc::new(pipeline::RequestPipeline::build_default()),
            generation_sem: Arc::new(Semaphore::const_new(MAX_CONCURRENT_GENERATIONS)),
            swap_waiters: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            token_stats: Arc::new(Mutex::new(TokenStats::default())),
            token_store: Arc::new(Mutex::new(tokens::TokenStore::new())),
            token_write_lock: Arc::new(Mutex::new(())),
            last_activity: Arc::new(Mutex::new(std::time::Instant::now())),
            idle_enabled: Arc::new(std::sync::atomic::AtomicBool::new(conf.idle_enable)),
            idle_timeout_secs: Arc::new(std::sync::atomic::AtomicU64::new(conf.idle_timeout_secs)),
            idle_check_interval_secs: Arc::new(std::sync::atomic::AtomicU64::new(
                conf.idle_check_interval_secs,
            )),
            started_at: std::time::Instant::now(),
            manual_lock: Arc::new(Mutex::new(None)),
        }
    }

    #[tokio::test]
    async fn test_health_endpoint() {
        let state = setup_test_app();
        let app = create_main_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "ok");
    }

    #[tokio::test]
    async fn test_stats_reports_real_lock_and_uptime() {
        let state = setup_test_app();
        *state.manual_lock.lock().await = Some("comfyui".to_string());
        let app = create_main_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/v1/system/stats")
                    .header(HOST, "localhost:1234")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["is_locked"], true);
        assert_eq!(json["locked_target"], "comfyui");
        // 실측 uptime: 방금 만든 state라 3600 같은 고정값이 아니어야 한다.
        assert!(json["daemon"]["uptime_secs"].as_u64().unwrap() < 60);
    }

    #[tokio::test]
    async fn test_locked_swap_paths_return_409() {
        let state = setup_test_app();
        *state.manual_lock.lock().await = Some("comfyui".to_string());
        let app = create_main_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/trellis/start")
                    .header(HOST, "localhost:1234")
                    .header("content-type", "application/json")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))))
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn test_props_endpoint() {
        let state = setup_test_app();
        let app = create_main_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/props")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["default_generation_settings"]["n_ctx"], 65536);
    }

    #[tokio::test]
    async fn test_status_endpoint() {
        let state = setup_test_app();
        let app = create_main_router(state);

        let response = app
            .oneshot(
                Request::builder()
                    .uri("/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "online");
        assert_eq!(json["proxy"], "mlx-swapper-rust");
    }

    // -------------------------------------------------------------------------
    // 상호배제: 생성 중 스왑 거부 (PR #23 리뷰 차단 1)
    // -------------------------------------------------------------------------

    fn control_post(uri: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri(uri)
            .header(HOST, "localhost:1234")
            .header(CONTENT_TYPE, "application/json")
            .extension(ConnectInfo("127.0.0.1:54321".parse::<SocketAddr>().unwrap()))
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    fn control_patch(uri: &str, body: &str) -> Request<Body> {
        Request::builder()
            .method("PATCH")
            .uri(uri)
            .header(HOST, "localhost:1234")
            .header(CONTENT_TYPE, "application/json")
            .extension(ConnectInfo("127.0.0.1:54321".parse::<SocketAddr>().unwrap()))
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn test_trellis_start_rejected_while_generating() {
        let (state, path) = state_with_temp_store();
        // 생성 슬롯 하나를 점유해 "생성 중" 상태를 만든다.
        let _permit = state.generation_sem.clone().acquire_owned().await.unwrap();
        let app = create_main_router(state);
        let resp = app.oneshot(control_post("/v1/trellis/start", "{}")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_set_idle_rejects_unknown_field() {
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state);
        let resp = app
            .oneshot(control_post(
                "/v1/system/idle",
                r#"{"check_interval_secs":1}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_set_idle_accepts_known_fields() {
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state);
        let resp = app
            .oneshot(control_post(
                "/v1/system/idle",
                r#"{"enable":false,"timeout_secs":600}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_comfy_run_rejected_while_generating() {
        let (state, path) = state_with_temp_store();
        let _permit = state.generation_sem.clone().acquire_owned().await.unwrap();
        let app = create_main_router(state);
        let resp = app
            .oneshot(control_post(
                "/v1/comfy/run",
                r#"{"action":"raw","workflow":{}}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let _ = std::fs::remove_file(&path);
    }

    // -------------------------------------------------------------------------
    // 컨트롤 플레인 가드 테스트 (blocker 2+3)
    // -------------------------------------------------------------------------

    use axum::http::header::{CONTENT_TYPE, HOST, ORIGIN};

    /// 임시 토큰 스토어를 사용한 상태 (실제 ~/.config 파일과 격리). (state, 임시 파일 경로)
    fn state_with_temp_store() -> (AppState, std::path::PathBuf) {
        let mut state = setup_test_app();
        let path = std::env::temp_dir().join(format!(
            "mlx-tokens-http-test-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_file(&path);
        state.token_store = Arc::new(Mutex::new(tokens::TokenStore::new_for_test(path.clone())));
        (state, path)
    }

    fn control_request(
        uri: &str,
        peer: &str,
        host: &str,
        origin: Option<&str>,
    ) -> Request<Body> {
        let mut b = Request::builder()
            .uri(uri)
            .header(HOST, host)
            .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()));
        if let Some(o) = origin {
            b = b.header(ORIGIN, o);
        }
        b.body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn test_control_plane_rejects_non_loopback_ip() {
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state);
        let resp = app
            .oneshot(control_request(
                "/v1/system/tokens",
                "203.0.113.7:54321",
                "localhost:1234",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_control_plane_allows_loopback() {
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state);
        let resp = app
            .oneshot(control_request(
                "/v1/system/tokens",
                "127.0.0.1:54321",
                "localhost:1234",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_control_plane_rejects_missing_connect_info() {
        // ConnectInfo 부재 = fail-closed 거부
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state);
        let req = Request::builder()
            .uri("/v1/system/tokens")
            .header(HOST, "localhost:1234")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_control_plane_rejects_foreign_host() {
        // DNS rebinding 방어: Host가 루프백이 아니면 거부
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state);
        let resp = app
            .oneshot(control_request(
                "/v1/system/tokens",
                "127.0.0.1:54321",
                "evil.example.com",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_control_plane_rejects_cross_origin() {
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state);
        let resp = app
            .oneshot(control_request(
                "/v1/system/tokens",
                "127.0.0.1:54321",
                "localhost:1234",
                Some("https://evil.example.com"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_public_routes_ignore_host_header() {
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state);
        // 공개 엔드포인트는 의도적으로 네트워크 접근 가능 — Host 검증 없음
        let resp = app
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .header(HOST, "evil.example.com")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_issue_token_response_has_no_key_hash() {
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state);
        let req = Request::builder()
            .method("POST")
            .uri("/v1/system/tokens")
            .header(HOST, "localhost:1234")
            .header(CONTENT_TYPE, "application/json")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))))
            .body(Body::from(json!({ "name": "http-test" }).to_string()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["status"], "success");
        assert!(v["token"].as_str().unwrap().starts_with("sk-mlx-"));
        assert!(v["meta"].get("key_hash").is_none(), "key_hash must not leak");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_rename_token_persists_and_keeps_key() {
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state.clone());

        // 1) 키 발급 → id 확보
        let resp = app
            .clone()
            .oneshot(control_post("/v1/system/tokens", r#"{"name":"before"}"#))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let id = v["meta"]["id"].as_str().unwrap().to_string();
        let plain = v["token"].as_str().unwrap().to_string();

        // 2) 이름 변경 → 200
        let resp = app
            .clone()
            .oneshot(control_patch(
                &format!("/v1/system/tokens/{id}"),
                r#"{"name":"after"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // 3) 목록에 새 이름 반영
        let resp = app
            .clone()
            .oneshot(control_request(
                "/v1/system/tokens",
                "127.0.0.1:54321",
                "localhost:1234",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let arr = v["tokens"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["name"], "after");

        // 4) 디스크 영속화 확인 — 파일 재로드 후에도 새 이름 + 키 검증 통과
        let store = tokens::TokenStore::open(path.clone());
        assert!(!store.load_failed());
        assert_eq!(store.list().unwrap()[0].name, "after");
        let mut store2 = tokens::TokenStore::open(path.clone());
        assert!(store2.verify(&plain).unwrap().is_some(), "rename must not break the key");

        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_rename_token_not_found() {
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state);
        let resp = app
            .oneshot(control_patch(
                "/v1/system/tokens/tok_nonexistent",
                r#"{"name":"x"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_rename_token_empty_name_rejected() {
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state);
        // 먼저 키를 발급해 실제 id로 테스트한다.
        let resp = app
            .clone()
            .oneshot(control_post("/v1/system/tokens", r#"{"name":"tmp"}"#))
            .await
            .unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let id = v["meta"]["id"].as_str().unwrap().to_string();

        // 빈 이름(공백 포함) → 400
        let resp = app
            .oneshot(control_patch(
                &format!("/v1/system/tokens/{id}"),
                r#"{"name":"   "}"#,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_file(&path);
    }

    /// 토큰 이름 상한(128자): 발급/rename 모두 초과 시 400, 경계값은 허용.
    #[tokio::test]
    async fn test_token_name_length_cap() {
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state);
        let too_long = "a".repeat(tokens::MAX_TOKEN_NAME_LEN + 1);

        let resp = app
            .clone()
            .oneshot(control_post(
                "/v1/system/tokens",
                &json!({ "name": too_long }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "overlong issue name");

        let resp = app
            .clone()
            .oneshot(control_post("/v1/system/tokens", r#"{"name":"tmp"}"#))
            .await
            .unwrap();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        let id = v["meta"]["id"].as_str().unwrap().to_string();

        let resp = app
            .clone()
            .oneshot(control_patch(
                &format!("/v1/system/tokens/{id}"),
                &json!({ "name": too_long }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "overlong rename");

        let at_cap = "b".repeat(tokens::MAX_TOKEN_NAME_LEN);
        let resp = app
            .oneshot(control_patch(
                &format!("/v1/system/tokens/{id}"),
                &json!({ "name": at_cap }).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "name at cap must be allowed");
        let _ = std::fs::remove_file(&path);
    }

    // -------------------------------------------------------------------------
    // blocker 4: 손상 토큰 파일 → fail-closed HTTP 동작 테스트
    // -------------------------------------------------------------------------

    /// 손상된 tokens.json이 있으면 프록시 인증이 fail-closed:
    /// 어떤 키(혹은 키 없이)로도 프록시 요청이 통과하지 못한다 (401).
    #[tokio::test]
    async fn test_corrupt_token_file_proxy_fail_closed() {
        let mut state = setup_test_app();
        let path = std::env::temp_dir().join(format!(
            "mlx-tokens-corrupt-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        write_corrupt_file(&path, "not json{{{");
        state.token_store = Arc::new(Mutex::new(tokens::TokenStore::new_for_test(path.clone())));
        let app = create_main_router(state);

        // 키 없이도 401 (손상 상태에서는 인증 자체가 비활성 불가)
        let resp = app
            .clone()
            .oneshot(proxy_request("http://localhost/v1/chat/completions", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // 임의 키로도 401
        let resp = app
            .oneshot(proxy_request(
                "http://localhost/v1/chat/completions",
                Some("sk-mlx-fake"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let _ = std::fs::remove_file(&path);
    }

    /// 손상 상태에서는 관리 API(list/issue/revoke)도 500을 반환한다.
    #[tokio::test]
    async fn test_corrupt_token_file_management_500() {
        let mut state = setup_test_app();
        let path = std::env::temp_dir().join(format!(
            "mlx-tokens-corrupt-mgmt-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        write_corrupt_file(&path, "{\"tokens\":\"x\"}");
        state.token_store = Arc::new(Mutex::new(tokens::TokenStore::new_for_test(path.clone())));
        let app = create_main_router(state);

        let resp = app
            .clone()
            .oneshot(control_request(
                "/v1/system/tokens",
                "127.0.0.1:54321",
                "localhost:1234",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/system/tokens")
                    .header(HOST, "localhost:1234")
                    .header(CONTENT_TYPE, "application/json")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))))
                    .body(Body::from(json!({ "name": "x" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let _ = std::fs::remove_file(&path);
    }

    // -------------------------------------------------------------------------
    // blocker A/B: 동시 issue/revoke HTTP 테스트
    // -------------------------------------------------------------------------

    /// 30개 동시 issue → 전부 200, list = 파일 = 30개, 재시작 후 전부 인증 통과.
    /// (고정 tmp 경로 시절에는 rename ENOENT 500과 메모리-파일 불일치가 발생했다)
    #[tokio::test]
    async fn test_concurrent_issue_30_all_succeed() {
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state.clone());

        let mut handles = Vec::new();
        for i in 0..30 {
            let app = app.clone();
            handles.push(tokio::spawn(async move {
                let req = Request::builder()
                    .method("POST")
                    .uri("/v1/system/tokens")
                    .header(HOST, "localhost:1234")
                    .header(CONTENT_TYPE, "application/json")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))))
                    .body(Body::from(json!({ "name": format!("conc-{i}") }).to_string()))
                    .unwrap();
                let resp = app.oneshot(req).await.unwrap();
                (resp.status(), resp.into_body().collect().await.unwrap().to_bytes())
            }));
        }

        let mut plains = Vec::new();
        let mut ids = std::collections::HashSet::new();
        for (i, h) in handles.into_iter().enumerate() {
            let (status, body) = h.await.unwrap();
            assert_eq!(status, StatusCode::OK, "concurrent issue #{i} must be 200");
            let v: Value = serde_json::from_slice(&body).unwrap();
            plains.push(v["token"].as_str().unwrap().to_string());
            assert!(ids.insert(v["meta"]["id"].as_str().unwrap().to_string()));
        }

        // 메모리(list) = 파일 = 30개 일치
        let list_resp = create_main_router(state.clone())
            .oneshot(control_request(
                "/v1/system/tokens",
                "127.0.0.1:54321",
                "localhost:1234",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_body = list_resp.into_body().collect().await.unwrap().to_bytes();
        let list: Value = serde_json::from_slice(&list_body).unwrap();
        assert_eq!(list["tokens"].as_array().unwrap().len(), 30);

        // 파일도 30개 (메모리-파일 불일치 방지)
        let file: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(file["tokens"].as_array().unwrap().len(), 30);

        // "재시작" = 파일에서 재로드 → 30개 모두 인증 통과
        let mut store = tokens::TokenStore::new_for_test(path.clone());
        assert!(!store.load_failed());
        assert_eq!(store.list().unwrap().len(), 30);
        for plain in &plains {
            assert!(
                store.verify(plain).unwrap().is_some(),
                "key must authenticate after reload"
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    /// issue+revoke 혼합 동시 부하 → 결과 개 일관성 (부활/소실 없음):
    /// 최종 파일 = 메모리 = (기존 5 + 20 issue - 10 revoke)개.
    #[tokio::test]
    async fn test_concurrent_issue_revoke_mixed() {
        let (state, path) = state_with_temp_store();
        // 기존 토큰 5개 시드
        {
            let mut store = state.token_store.lock().await;
            for i in 0..5 {
                store.issue(&format!("seed-{i}")).unwrap();
            }
            tokens::save_to(&path, &store.snapshot()).unwrap();
        }

        // 20개 issue
        let mut issued_ids = Vec::new();
        let mut issue_handles = Vec::new();
        let app = create_main_router(state.clone());
        for i in 0..20 {
            let app = app.clone();
            issue_handles.push(tokio::spawn(async move {
                let req = Request::builder()
                    .method("POST")
                    .uri("/v1/system/tokens")
                    .header(HOST, "localhost:1234")
                    .header(CONTENT_TYPE, "application/json")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))))
                    .body(Body::from(json!({ "name": format!("mix-{i}") }).to_string()))
                    .unwrap();
                let resp = app.oneshot(req).await.unwrap();
                let body = resp.into_body().collect().await.unwrap().to_bytes();
                let v: Value = serde_json::from_slice(&body).unwrap();
                v["meta"]["id"].as_str().unwrap().to_string()
            }));
        }
        for h in issue_handles {
            issued_ids.push(h.await.unwrap());
        }

        // 그중 10개를 동시에 revoke
        let mut revoke_handles = Vec::new();
        let app = create_main_router(state.clone());
        for id in issued_ids.iter().take(10) {
            let app = app.clone();
            let id = id.clone();
            revoke_handles.push(tokio::spawn(async move {
                let req = Request::builder()
                    .method("DELETE")
                    .uri(format!("/v1/system/tokens/{id}"))
                    .header(HOST, "localhost:1234")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))))
                    .body(Body::empty())
                    .unwrap();
                app.oneshot(req).await.unwrap().status()
            }));
        }
        for h in revoke_handles {
            assert_eq!(h.await.unwrap(), StatusCode::OK);
        }

        // 최종: 메모리 = 파일 = 5 + 20 - 10 = 15
        let list_resp = create_main_router(state.clone())
            .oneshot(control_request(
                "/v1/system/tokens",
                "127.0.0.1:54321",
                "localhost:1234",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list: Value =
            serde_json::from_slice(&list_resp.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(list["tokens"].as_array().unwrap().len(), 15);

        let file: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(file["tokens"].as_array().unwrap().len(), 15);

        // revoke된 id가 부활하지 않는지
        let remaining: Vec<String> = list["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["id"].as_str().unwrap().to_string())
            .collect();
        for id in issued_ids.iter().take(10) {
            assert!(!remaining.contains(id), "revoked id {id} must not resurrect");
        }
        let _ = std::fs::remove_file(&path);
    }

    fn write_corrupt_file(path: &std::path::Path, content: &str) {
        std::fs::write(path, content).unwrap();
    }

    /// 프록시(fallback) 대상 요청 — 인증 블록에서 401을 반환해야 하므로
    /// 라우팅 이전 단계에서 거부된다.
    fn proxy_request(uri: &str, bearer: Option<&str>) -> Request<Body> {
        let mut b = Request::builder()
            .method("POST")
            .uri(uri)
            .header(HOST, "localhost:1234")
            .header(CONTENT_TYPE, "application/json")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))));
        if let Some(key) = bearer {
            b = b.header("authorization", format!("Bearer {key}"));
        }
        b.body(Body::from(
            json!({ "model": "test", "messages": [] }).to_string(),
        ))
        .unwrap()
    }

    #[test]
    fn test_constant_time_eq() {
        assert!(constant_time_eq("config-secret", "config-secret"));
        assert!(!constant_time_eq("config-secret", "config-secreT"));
        assert!(!constant_time_eq("short", "a-much-longer-key"));
        assert!(!constant_time_eq("", "x"));
    }

    /// 모델 별칭: 별칭 키/디렉터리 이름(대소문자 무시)은 해당 경로로, 미등록·빈 값은 None.
    #[test]
    fn test_resolve_model_alias() {
        let mut conf = Config::from_env().expect("test config must load");
        conf.model_aliases = vec![
            ("glimmer".to_string(), PathBuf::from("/m/Muse-Glimmer-1.5-30B-oQ4e")),
            ("qwen4-35b-a3b-oq3h".to_string(), PathBuf::from("/m/Qwen4-35B-A3B-oQ3h-mtp")),
        ];
        assert_eq!(
            resolve_model_alias(&conf, "Glimmer"),
            Some(PathBuf::from("/m/Muse-Glimmer-1.5-30B-oQ4e"))
        );
        assert_eq!(
            resolve_model_alias(&conf, "muse-glimmer-1.5-30b-oq4e"),
            Some(PathBuf::from("/m/Muse-Glimmer-1.5-30B-oQ4e"))
        );
        assert_eq!(
            resolve_model_alias(&conf, " qwen4-35b-a3b-oq3h "),
            Some(PathBuf::from("/m/Qwen4-35B-A3B-oQ3h-mtp"))
        );
        assert_eq!(resolve_model_alias(&conf, "gpt-4"), None);
        assert_eq!(resolve_model_alias(&conf, ""), None);
    }

    /// B1: /v1/models가 광고하는 기본 ID(qwen4-35b-a3b)는 예시 설정
    /// (qwen4/glimmer 별칭만 등록)에서도 메인 모델 경로로 라우팅돼야 한다.
    /// 현재 모델이 glimmer일 때 조용히 glimmer로 서빙되면 안 된다.
    #[test]
    fn test_advertised_default_model_id_resolves_to_main_path() {
        let root = std::env::temp_dir().join(format!(
            "mlx-alias-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let qwen = root.join("Qwen4-35B-A3B-oQ4e-mtp");
        let glimmer = root.join("Muse-Glimmer-1.5-30B-oQ4e");
        std::fs::create_dir_all(&qwen).unwrap();
        std::fs::create_dir_all(&glimmer).unwrap();

        let mut conf = Config::from_env().expect("test config must load");
        conf.model_main_path = qwen.clone();
        conf.model_aliases = vec![
            ("qwen4".to_string(), qwen.clone()),
            ("glimmer".to_string(), glimmer.clone()),
        ];
        assert_eq!(
            resolve_model_alias(&conf, "qwen4-35b-a3b"),
            Some(qwen.clone())
        );
        // 광고 목록의 모든 id는 resolve 가능해야 한다 (광고-라우팅 계약).
        let advertised = advertised_model_ids(&conf);
        assert!(advertised.contains(&"qwen4-35b-a3b".to_string()));
        for id in &advertised {
            assert!(
                resolve_model_alias(&conf, id).is_some(),
                "advertised id {id} must resolve"
            );
        }
        // 사용자가 기본 ID를 별칭으로 직접 등록한 경우 그 등록이 우선한다.
        let qwen_oq3h = root.join("Qwen4-35B-A3B-oQ3h-mtp");
        std::fs::create_dir_all(&qwen_oq3h).unwrap();
        conf.model_aliases
            .push(("qwen4-35b-a3b".to_string(), qwen_oq3h.clone()));
        assert_eq!(
            resolve_model_alias(&conf, "qwen4-35b-a3b"),
            Some(qwen_oq3h)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// B2: 존재하지 않는 별칭 경로는 /v1/models에 광고되지 않고,
    /// 별칭 키가 다른 모델 디렉터리 이름과 충돌하면 명시적 키가 이긴다.
    #[test]
    fn test_bad_alias_not_advertised_and_key_wins_collision() {
        let mut conf = Config::from_env().expect("test config must load");
        conf.model_main_path = PathBuf::from("/nonexistent-main/Qwen");
        conf.model_aliases = vec![
            ("bad".to_string(), PathBuf::from("/nonexistent/DoesNotExist")),
            // 키 "glimmer"가 아래 디렉터리 이름 "glimmer"와 충돌
            ("glimmer".to_string(), PathBuf::from("/m/GlimmerReal")),
            ("other".to_string(), PathBuf::from("/m/glimmer")),
        ];
        let advertised = advertised_model_ids(&conf);
        assert!(
            !advertised.contains(&"bad".to_string()),
            "nonexistent alias must not be advertised: {advertised:?}"
        );
        assert_eq!(
            resolve_model_alias(&conf, "glimmer"),
            Some(PathBuf::from("/m/GlimmerReal")),
            "explicit alias key must win over directory-name match"
        );
    }

    /// B2: 존재하지 않는 별칭 경로로 스왑을 시도하면 500으로 실패하되
    /// 현재 모델 상태(active/current)는 건드리지 않는다.
    #[tokio::test]
    async fn test_ensure_main_model_bad_alias_leaves_current_model() {
        let mut state = setup_test_app();
        state.config.api_keys = Vec::new();
        let current = PathBuf::from("/m/Muse-Glimmer-1.5-30B-oQ4e");
        *state.current_main_model.lock().await = current.clone();
        *state.last_active_model.lock().await = "main".to_string();

        let err = ensure_main_model(
            state.clone(),
            PathBuf::from("/nonexistent/DoesNotExist"),
            "model alias 'bad' (check [models.aliases] in config.toml)".to_string(),
            "omlx",
            PathBuf::from("/nonexistent/omlx"),
            None,
        )
        .await
        .expect_err("bad alias path must fail before swapping");
        assert_eq!(err.0, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(err.1.contains("model alias 'bad'"), "error must point at the alias: {}", err.1);
        assert!(err.1.contains("[models.aliases]"), "{}", err.1);
        // 현재 모델 무손상 + swap_waiters 누수 없음
        assert_eq!(*state.current_main_model.lock().await, current);
        assert_eq!(*state.last_active_model.lock().await, "main");
        assert_eq!(
            state.swap_waiters.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    /// 차단 1: config.api_key가 설정돼 있으면 발급 토큰이 0개여도
    /// 무인증/오답 키는 401이어야 한다 (조용한 무시 금지).
    #[tokio::test]
    async fn test_config_api_key_enforced_with_zero_tokens() {
        let (mut state, path) = state_with_temp_store();
        state.config.api_keys = vec!["config-secret".to_string()];

        let resp = create_main_router(state.clone())
            .oneshot(proxy_request("/v1/chat/completions", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "no key must be rejected");

        let resp = create_main_router(state)
            .oneshot(proxy_request("/v1/chat/completions", Some("wrong-key")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "wrong key must be rejected");
        let _ = std::fs::remove_file(&path);
    }

    /// 다중 config 키: 각 키는 통과하고(백엔드 다운이라 401만 아니면 됨),
    /// 오답과 콤마로 이은 통째 문자열은 401이어야 한다.
    #[tokio::test]
    async fn test_multiple_config_api_keys() {
        let (mut state, path) = state_with_temp_store();
        state.config.api_keys = crate::config::parse_api_keys(Some("key1, key2,,"));

        for key in ["key1", "key2"] {
            let resp = create_main_router(state.clone())
                .oneshot(proxy_request("/v1/chat/completions", Some(key)))
                .await
                .unwrap();
            assert_ne!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "{key} must be authorized"
            );
        }
        for key in ["wrong-key", "key1,key2", "key1, key2"] {
            let resp = create_main_router(state.clone())
                .oneshot(proxy_request("/v1/chat/completions", Some(key)))
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "{key:?} must be rejected"
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    /// 전부 빈 항목인 api_key는 미설정 취급: 토큰도 없으면 인증 비활성.
    #[tokio::test]
    async fn test_all_empty_config_api_keys_is_unset() {
        let (mut state, path) = state_with_temp_store();
        state.config.api_keys = crate::config::parse_api_keys(Some(",, ,"));
        assert!(state.config.api_keys.is_empty());

        let resp = create_main_router(state)
            .oneshot(proxy_request("/v1/chat/completions", None))
            .await
            .unwrap();
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);
        let _ = std::fs::remove_file(&path);
    }

    /// 차단 5: timeout 음수는 메인 모델을 내리기 전에 400으로 거부되고
    /// active 상태가 그대로여야 한다.
    #[tokio::test]
    async fn test_comfy_run_negative_timeout_rejected_before_swap() {
        let (state, path) = state_with_temp_store();
        let resp = create_main_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/comfy/run")
                    .header(HOST, "localhost:1234")
                    .header(CONTENT_TYPE, "application/json")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))))
                    .body(Body::from(
                        json!({ "action": "raw", "workflow": {}, "timeout": -1 }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(*state.last_active_model.lock().await, "main");
        let _ = std::fs::remove_file(&path);
    }

    // -------------------------------------------------------------------------
    // [idle] 유휴 자동 언로드 엔드포인트 테스트
    // -------------------------------------------------------------------------

    /// GET /v1/system/idle: 현재 설정 상태 반환 (기본 비활성)
    #[tokio::test]
    async fn test_idle_get_returns_state() {
        let (state, path) = state_with_temp_store();
        let resp = create_main_router(state)
            .oneshot(control_request(
                "/v1/system/idle",
                "127.0.0.1:54321",
                "localhost:1234",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["enable"].as_bool(), Some(false));
        assert!(v["timeout_secs"].as_u64().unwrap() >= 60);
        let _ = std::fs::remove_file(&path);
    }

    /// POST /v1/system/idle: 토글이 런타임 상태에 즉시 반영된다
    #[tokio::test]
    async fn test_idle_post_toggles_runtime_state() {
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state.clone());

        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/system/idle")
                    .header(HOST, "localhost:1234")
                    .header(CONTENT_TYPE, "application/json")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))))
                    .body(Body::from(
                        json!({ "enable": true, "timeout_secs": 300 }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["enable"].as_bool(), Some(true));
        assert_eq!(v["timeout_secs"].as_u64(), Some(300));
        assert_eq!(
            state.idle_enabled.load(std::sync::atomic::Ordering::Relaxed),
            true
        );

        // 너무 짧은 timeout은 400 (기동 중인 모델을 중간에 내리지 않도록)
        let resp = create_main_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/system/idle")
                    .header(HOST, "localhost:1234")
                    .header(CONTENT_TYPE, "application/json")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))))
                    .body(Body::from(json!({ "timeout_secs": 10 }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        let _ = std::fs::remove_file(&path);
    }

    /// 유휴 엔드포인트도 컨트롤 플레인 가드 대상 (비루프백 거부)
    #[tokio::test]
    async fn test_idle_endpoint_is_loopback_only() {
        let (state, path) = state_with_temp_store();
        let resp = create_main_router(state)
            .oneshot(control_request(
                "/v1/system/idle",
                "203.0.113.7:54321",
                "localhost:1234",
                None,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let _ = std::fs::remove_file(&path);
    }

    // -------------------------------------------------------------------------
    // 프록시 CORS 테스트 (blocker C)
    // -------------------------------------------------------------------------

    const ACAO: &str = "access-control-allow-origin";

    /// 브라우저 preflight 요청 (Origin + Access-Control-Request-* 필수).
    fn preflight_request(uri: &str) -> Request<Body> {
        Request::builder()
            .method("OPTIONS")
            .uri(uri)
            .header(HOST, "localhost:1234")
            .header(ORIGIN, "http://localhost:3000")
            .header("access-control-request-method", "POST")
            .header("access-control-request-headers", "authorization,content-type")
            .body(Body::empty())
            .unwrap()
    }

    #[tokio::test]
    async fn test_main_proxy_preflight_answered_by_daemon_with_cors() {
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state);
        // 백엔드는 떠 있지 않다 — preflight가 백엔드로 전달되면 실패해야 정상이지만,
        // 데몬의 CorsLayer가 직접 응답해야 한다.
        let resp = app
            .oneshot(preflight_request("/v1/chat/completions"))
            .await
            .unwrap();
        assert!(
            resp.status().is_success(),
            "preflight must be answered by the daemon, got {}",
            resp.status()
        );
        assert!(
            resp.headers().contains_key(ACAO),
            "preflight response must carry {ACAO}"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_main_proxy_real_response_has_cors() {
        let (state, path) = state_with_temp_store();
        // 토큰을 발급해 프록시 인증 블록이 결정론적으로 401을 내게 한다
        // (백엔드 연결 없이도 CORS 헤더 검증 가능).
        let issue_resp = create_main_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/system/tokens")
                    .header(HOST, "localhost:1234")
                    .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 54321))))
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "name": "cors-test" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(issue_resp.status(), StatusCode::OK);

        let app = create_main_router(state);
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header(HOST, "localhost:1234")
                    .header(CONTENT_TYPE, "application/json")
                    .header(ORIGIN, "http://localhost:3000")
                    .body(Body::from(
                        json!({ "model": "test", "messages": [] }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert!(
            resp.headers().contains_key(ACAO),
            "proxy response must carry {ACAO} even on error paths"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_main_control_plane_has_no_cors_headers() {
        let (state, path) = state_with_temp_store();
        let app = create_main_router(state);
        // 합법 origin(localhost)이면 가드는 통과시키되, CORS 헤더는 절대 붙지 않는다.
        let resp = app
            .oneshot(control_request(
                "/v1/system/tokens",
                "127.0.0.1:54321",
                "localhost:1234",
                Some("http://localhost:3000"),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(
            !resp.headers().contains_key(ACAO),
            "control plane must never emit CORS headers"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn test_proxy_fallback_preflight_has_cors() {
        let state = setup_test_app();
        let app = create_main_router(state);
        let resp = app
            .oneshot(preflight_request("/v1/chat/completions"))
            .await
            .unwrap();
        assert!(resp.status().is_success());
        assert!(resp.headers().contains_key(ACAO));
    }
}

#[cfg(test)]
mod lock_tests {
    use super::lock_conflict;

    #[test]
    fn no_lock_no_conflict() {
        assert!(lock_conflict(&None, "main model request").is_none());
    }

    #[test]
    fn locked_reports_target_and_unlock_path() {
        let msg = lock_conflict(&Some("comfyui".to_string()), "TRELLIS start").unwrap();
        assert!(msg.contains("locked to comfyui"));
        assert!(msg.contains("TRELLIS start"));
        assert!(msg.contains("/v1/swap/unlock"));
    }
}
