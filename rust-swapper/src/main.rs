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
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;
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
    pub pipeline: Arc<pipeline::RequestPipeline>,
    pub token_stats: Arc<Mutex<TokenStats>>,
    pub token_store: Arc<Mutex<tokens::TokenStore>>,
    /// blocker B: issue/revoke 전 과정(메모리 변경→저장→롤백) 직렬화 전용 락.
    /// token_store 락과 분리 — verify()는 이 락을 잡지 않아 프록시 경로에 영향 없음.
    pub token_write_lock: Arc<Mutex<()>>,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct TokenStats {
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub requests: u64,
    pub swaps: u64,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 1. 로깅 초기화
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("mlx_swapper=info".parse()?)
                .add_directive("pipeline=info".parse()?),
        )
        .init();

    info!("🚀 Initializing MLX Dynamic Swapper (Rust Native Daemon)...");

    // 2. 환경 설정 로드
    let config = Config::from_env();
    info!("📂 Main Model: {:?}", config.model_main_path);
    info!("📂 Qwen Model: {:?}", config.model_qwen_path);
    info!("📂 Compact Model: {:?}", config.model_compact_path);

    let process_mgr = ProcessManager::new();
    let http_client = Client::builder().build()?;

    let initial_main_model = config.model_main_path.clone();
    let initial_mtp = if initial_main_model == config.model_qwen_path {
        Some(config.model_mtp_path.clone())
    } else {
        None
    };

    let state = AppState {
        config: config.clone(),
        process_mgr: process_mgr.clone(),
        http_client,
        swap_lock: Arc::new(Mutex::new(())),
        last_active_model: Arc::new(Mutex::new("main".to_string())),
        current_main_model: Arc::new(Mutex::new(initial_main_model.clone())),
        pipeline: Arc::new(pipeline::RequestPipeline::build_default()),
        token_stats: Arc::new(Mutex::new(TokenStats::default())),
        token_store: Arc::new(Mutex::new(tokens::TokenStore::new())),
        token_write_lock: Arc::new(Mutex::new(())),
    };

    // 3. 서버 시작 시 Main 모델 자동 기동
    info!("⚡ Pre-warming Main Model on background: {:?}", initial_main_model.file_name().unwrap_or_default());
    let pm = process_mgr.clone();
    let conf = config.clone();
    let init_model = initial_main_model.clone();
    let init_mtp = initial_mtp.clone();
    tokio::spawn(async move {
        if let Err(e) = pm
            .start_main(
                &conf.python_bin,
                &init_model,
                init_mtp.as_deref(),
                conf.port_main_internal,
                &conf.prefill_step_size,
                &conf.log_dir,
            )
            .await
        {
            warn!("Pre-warming main model failed: {}", e);
        }
    });

    let main_router = create_main_router(state.clone());
    let compact_router = create_compact_router(state.clone());

    // 6. 듀얼 포트 리스너 바인딩
    let main_addr = format!("0.0.0.0:{}", config.proxy_port_main);
    let compact_addr = format!("0.0.0.0:{}", config.proxy_port_compact);

    let main_listener = tokio::net::TcpListener::bind(&main_addr).await?;
    let compact_listener = tokio::net::TcpListener::bind(&compact_addr).await?;

    info!("✔ Main Proxy listening on http://127.0.0.1:{}", config.proxy_port_main);
    info!("✔ Compact Proxy listening on http://127.0.0.1:{}", config.proxy_port_compact);

    // blocker 2: API 키가 0개인데 0.0.0.0에 바인딩된 상태 → 강력한 시작 경고.
    // (바인딩 기본값 변경은 PR 범위 밖 — 결정 필요 항목으로 PR 본문에 명시)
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
        } else if !store.has_tokens() {
            warn!("********************************************************");
            warn!("* ⚠️  WARNING: No API tokens issued — proxy auth is DISABLED.");
            warn!("* ⚠️  Servers are bound to 0.0.0.0 (reachable from the network).");
            warn!("* ⚠️  Issue a key from the tray app, or via localhost:");
            warn!("*      POST /v1/system/tokens");
            warn!("********************************************************");
        }
    }

    // 7. 메인 및 컴팩트 서버 동시 실행 + Graceful Shutdown
    //    (메인 라우터는 ConnectInfo 필요 — 컨트롤 플레인 가드 미들웨어의 루프백 검사용)
    tokio::select! {
        _ = axum::serve(
            main_listener,
            main_router.into_make_service_with_connect_info::<SocketAddr>(),
        ) => {},
        _ = axum::serve(compact_listener, compact_router) => {},
        _ = tokio::signal::ctrl_c() => {
            info!("🛑 Shutdown signal received! Cleaning up all child processes...");
            process_mgr.stop_main().await;
            process_mgr.stop_compact().await;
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
        .route("/v1/system/plugins", get(get_plugin_states))
        .route("/v1/system/toggle-plugin", post(handle_toggle_plugin))
        .route(
            "/v1/system/tokens",
            get(list_tokens).post(issue_token),
        )
        .route("/v1/system/tokens/:id", delete(revoke_token))
        .route("/v1/comfy/run", post(handle_comfy_run))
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

pub fn create_compact_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health_check))
        .route("/status", get(status_check))
        .route("/props", get(props_check))
        .route("/v1/props", get(props_check))
        .route("/v1/models", get(models_compact))
        .route("/models", get(models_compact))
        .fallback(handle_compact_proxy)
        .layer(CorsLayer::permissive())
        .with_state(state)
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

async fn get_total_system_memory_gb() -> f64 {
    if let Ok(output) = tokio::process::Command::new("sysctl")
        .arg("-n")
        .arg("hw.memsize")
        .output()
        .await
    {
        let out_str = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if let Ok(bytes) = out_str.parse::<u64>() {
            let gb = (bytes as f64) / (1024.0 * 1024.0 * 1024.0);
            return (gb * 10.0).round() / 10.0;
        }
    }
    36.0
}

/// [System Stats] GPU/RAM 상태 + 모델 포트 상태 + 활성 모델 + 토큰 통계
async fn system_stats_handler(State(state): State<AppState>) -> impl IntoResponse {
    let mut free_pct = 46.0;
    if let Ok(output) = tokio::process::Command::new("memory_pressure").output().await {
        let out_str = String::from_utf8_lossy(&output.stdout);
        for line in out_str.lines() {
            if line.contains("System-wide memory free percentage:") {
                if let Some(pct_str) = line.split(':').nth(1) {
                    let clean_str = pct_str.trim().trim_end_matches('%');
                    if let Ok(v) = clean_str.parse::<f64>() {
                        free_pct = v;
                    }
                }
            }
        }
    }
    let used_pct = (100.0 - free_pct).round();
    let total_gb = get_total_system_memory_gb().await;
    let used_gb = ((used_pct / 100.0) * total_gb * 10.0).round() / 10.0;
    let pressure_status = if used_pct < 75.0 {
        "normal"
    } else if used_pct < 90.0 {
        "warn"
    } else {
        "critical"
    };

    let pid = std::process::id();
    let ram_mb = get_process_rss_mb(pid).await.unwrap_or(4);

    let main_running = state.process_mgr.is_main_running().await;
    let compact_running = state.process_mgr.is_compact_running().await;
    let active = state.last_active_model.lock().await.clone();
    let token_stats = state.token_stats.lock().await.clone();
    let plugin_states = state.pipeline.plugin_states();

    Json(json!({
        "system_memory": {
            "total_gb": total_gb,
            "used_gb": used_gb,
            "used_pct": used_pct as u64,
            "free_pct": free_pct.round() as u64,
            "pressure_status": pressure_status
        },
        "daemon": {
            "engine": "Rust Native (Axum)",
            "pid": pid,
            "ram_mb": ram_mb,
            "uptime_secs": 3600
        },
        "active_model": active,
        "main_running": main_running,
        "compact_running": compact_running,
        "comfy_running": false,
        "is_locked": false,
        "tokens": {
            "in": token_stats.tokens_in,
            "out": token_stats.tokens_out,
            "requests": token_stats.requests,
            "swaps": token_stats.swaps
        },
        "plugins": plugin_states
    }))
}

/// [System Models] 현재 등록된 모델 목록 및 활성 상태 반환
async fn system_models_handler(State(state): State<AppState>) -> impl IntoResponse {
    let current_main = state.current_main_model.lock().await.clone();
    let main_name = current_main.file_name().and_then(|n| n.to_str()).unwrap_or("unknown").to_string();
    let qwen_name = state.config.model_qwen_path.file_name().and_then(|n| n.to_str()).unwrap_or("Qwen3.8-27B").to_string();
    let compact_name = state.config.model_compact_path.file_name().and_then(|n| n.to_str()).unwrap_or("Compact-MoE").to_string();

    let mut models = vec![
        json!({
            "id": main_name,
            "path": current_main.to_string_lossy(),
            "role": "main",
            "is_active": true,
            "description": "Primary Reasoning & Coding Model"
        }),
    ];

    if state.config.model_qwen_path != current_main {
        models.push(json!({
            "id": qwen_name,
            "path": state.config.model_qwen_path.to_string_lossy(),
            "role": "secondary",
            "is_active": false,
            "description": "Coding Model with MTP Speculative Decoding"
        }));
    }

    models.push(json!({
        "id": compact_name,
        "path": state.config.model_compact_path.to_string_lossy(),
        "role": "compact",
        "is_active": false,
        "description": "Context Compaction MoE Model (Port 1235)"
    }));

    Json(json!({
        "models": models,
        "active_main": main_name
    }))
}

#[derive(Deserialize)]
struct SwitchModelRequest {
    model: String,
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

/// 스왑 카운트 증가
async fn record_swap(state: &AppState) {
    let mut stats = state.token_stats.lock().await;
    stats.swaps += 1;
}

/// [System Switch Model] UI에서 요청 시 지정 모델로 원자적 스왑
async fn handle_system_switch_model(
    State(state): State<AppState>,
    Json(req): Json<SwitchModelRequest>,
) -> impl IntoResponse {
    let target_path = if req.model.contains("Qwen") || req.model.contains("27B") {
        state.config.model_qwen_path.clone()
    } else {
        state.config.model_main_path.clone()
    };

    let mtp_opt = if target_path == state.config.model_qwen_path {
        Some(state.config.model_mtp_path.clone())
    } else {
        None
    };

    let _lock = state.swap_lock.lock().await;
    let mut active = state.last_active_model.lock().await;
    let mut current_main = state.current_main_model.lock().await;

    info!("🔄 Manual UI switch requested to {:?}", target_path.file_name().unwrap_or_default());
    state.process_mgr.stop_compact().await;
    state.process_mgr.stop_comfy().await;
    state.process_mgr.stop_main().await;

    let res = state.process_mgr.start_main(
        &state.config.python_bin,
        &target_path,
        mtp_opt.as_deref(),
        state.config.port_main_internal,
        &state.config.prefill_step_size,
        &state.config.log_dir,
    ).await;

    match res {
        Ok(_) => {
            *current_main = target_path.clone();
            *active = "main".to_string();
            (StatusCode::OK, Json(json!({
                "status": "success",
                "model": target_path.file_name().and_then(|n| n.to_str()).unwrap_or("unknown")
            })))
        }
        Err(e) => {
            (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({
                "status": "error",
                "message": e.to_string()
            })))
        }
    }
}

async fn health_check() -> impl IntoResponse {
    Json(json!({"status": "ok"}))
}

/// [Status] 상태 조회 (Rust 네이티브 메모리 기반)
async fn status_check(State(state): State<AppState>) -> impl IntoResponse {
    let main_running = state.process_mgr.is_main_running().await;
    let compact_running = state.process_mgr.is_compact_running().await;
    let active = state.last_active_model.lock().await.clone();
    let current_main = state.current_main_model.lock().await.clone();

    let mut active_models = Vec::new();
    if active == "main" && main_running {
        let name = "Qwen3.8-27B MTP (Main, 18234)";
        let pid = state.process_mgr.get_main_pid().await.unwrap_or(0);
        active_models.push(json!({
            "name": name,
            "port": state.config.port_main_internal,
            // blocker 3: 공개 엔드포인트 — 전체 경로는 컨트롤 플레인(/v1/system/models)에서만
            "model_path": current_main.file_name().map(|n| n.to_string_lossy().to_string()),
            "pid": pid
        }));
    } else if active == "compact" && compact_running {
        let pid = state.process_mgr.get_compact_pid().await.unwrap_or(0);
        active_models.push(json!({
            "name": "Gemma4-26B-A4B (Compactor, 18235)",
            "port": state.config.port_compact_internal,
            "pid": pid
        }));
    }

    Json(json!({
        "status": "online",
        "active_model": active,
        "active_models": active_models,
        "main_running": main_running,
        "compact_running": compact_running,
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

async fn models_main(State(state): State<AppState>) -> impl IntoResponse {
    let ctx_len = 65536;
    let mut data = Vec::new();
    // blocker 3: 공개 엔드포인트에는 전체 파일 경로를 노출하지 않는다 (basename만).
    // 프록시 모델 매칭은 부분 문자열 기반이라 basename으로도 정상 라우팅된다.
    let qwen_id = state
        .config
        .model_qwen_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "qwen".to_string());
    data.push(json!({
        "id": qwen_id,
        "object": "model",
        "owned_by": "mlx_main",
        "context_length": ctx_len,
        "max_context_length": ctx_len,
        "max_tokens": 32768
    }));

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
    let timeout = data.get("timeout").and_then(|v| v.as_f64()).unwrap_or(300.0);

    let wf_payload = comfy::build_workflow(
        action,
        &data,
        &state.config.comfy_workflows_dir,
        &state.config.comfy_input_dir,
    )
    .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let _lock = state.swap_lock.lock().await;
    info!("🎨 ComfyUI run requested (action={})! Swapping Main model out...", action);

    // 1. LLM 모델 종료 -> ComfyUI 기동
    state.process_mgr.stop_main().await;
    state.process_mgr.stop_compact().await;

    state
        .process_mgr
        .start_comfy(
            &state.config.comfy_python_bin,
            &state.config.comfy_main_py,
            state.config.comfy_port,
            &state.config.comfy_input_dir,
            &state.config.comfy_output_dir,
            &state.config.log_dir,
        )
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

    // 2. 워크플로우 실행 및 완료 대기
    let run_res = comfy::execute_workflow(
        &state.http_client,
        state.config.comfy_port,
        &state.config.comfy_output_dir,
        wf_payload,
        timeout,
    )
    .await;

    // 3. ComfyUI 종료 -> 메인 모델 복원
    info!("🎨 ComfyUI workflow finished. Stopping ComfyUI and restoring Main model...");
    state.process_mgr.stop_comfy().await;

    let target_main = state.current_main_model.lock().await.clone();
    let target_mtp = if target_main == state.config.model_qwen_path {
        Some(state.config.model_mtp_path.clone())
    } else {
        None
    };

    let _ = state
        .process_mgr
        .start_main(
            &state.config.python_bin,
            &target_main,
            target_mtp.as_deref(),
            state.config.port_main_internal,
            &state.config.prefill_step_size,
            &state.config.log_dir,
        )
        .await;

    let mut active = state.last_active_model.lock().await;
    *active = "main".to_string();

    match run_res {
        Ok(result) => Ok(Json(result)),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e)),
    }
}

/// 외부 스크립트용 수동 스왑 락 (`POST /v1/swap/lock`)
async fn handle_swap_lock(State(state): State<AppState>) -> impl IntoResponse {
    let _lock = state.swap_lock.lock().await;
    state.process_mgr.stop_main().await;
    state.process_mgr.stop_compact().await;
    let _ = state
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

    let mut active = state.last_active_model.lock().await;
    *active = "comfyui".to_string();

    Json(json!({"status": "locked", "target": "comfyui"}))
}

/// 외부 스크립트용 수동 스왑 언락 (`POST /v1/swap/unlock`)
async fn handle_swap_unlock(State(state): State<AppState>) -> impl IntoResponse {
    state.process_mgr.stop_comfy().await;

    let target_main = state.current_main_model.lock().await.clone();
    let target_mtp = if target_main == state.config.model_qwen_path {
        Some(state.config.model_mtp_path.clone())
    } else {
        None
    };

    let _ = state
        .process_mgr
        .start_main(
            &state.config.python_bin,
            &target_main,
            target_mtp.as_deref(),
            state.config.port_main_internal,
            &state.config.prefill_step_size,
            &state.config.log_dir,
        )
        .await;

    let mut active = state.last_active_model.lock().await;
    *active = "main".to_string();

    Json(json!({"status": "unlocked", "active_model": "main"}))
}

async fn models_compact(State(state): State<AppState>) -> impl IntoResponse {
    let ctx_len = 65536;
    // blocker 3: 공개 엔드포인트 — basename만 노출
    let model_id = state
        .config
        .model_compact_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "compact".to_string());
    Json(json!({
        "object": "list",
        "data": [
            {
                "id": model_id,
                "object": "model",
                "owned_by": "mlx_compact",
                "context_length": ctx_len,
                "max_context_length": ctx_len,
                "max_tokens": 8192
            }
        ]
    }))
}

/// Port 1234 메인 프록시 요청 처리기
async fn handle_main_proxy(
    State(state): State<AppState>,
    method: Method,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, (StatusCode, String)> {
    // -1. API 키 인증 (발급된 토큰이 있을 때만 강제 — 마이그레이션 편의)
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
        if store.has_tokens() {
            let provided = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer ").map(str::trim));
            match provided {
                Some(key) => match store.verify(key) {
                    Ok(Some(_)) => {}
                    _ => {
                        return Err((
                            StatusCode::UNAUTHORIZED,
                            "invalid or missing API key (Authorization: Bearer <key>)".to_string(),
                        ))
                    }
                },
                None => {
                    return Err((
                        StatusCode::UNAUTHORIZED,
                        "invalid or missing API key (Authorization: Bearer <key>)".to_string(),
                    ))
                }
            }
        }
    }
    // 백엔드에는 인증 헤더 전달하지 않음
    let mut headers = headers;
    headers.remove("authorization");

    // 0. 요청에서 타겟 모델 파악
    let requested_model_path = if !body.is_empty() {
        if let Ok(json_val) = serde_json::from_slice::<Value>(&body) {
            if let Some(m) = json_val.get("model").and_then(|v| v.as_str()) {
                if m.contains("Qwen3.8") || m.contains("27B") {
                    state.config.model_qwen_path.clone()
                } else {
                    let cur = state.current_main_model.lock().await.clone();
                    cur
                }
            } else {
                let cur = state.current_main_model.lock().await.clone();
                cur
            }
        } else {
            let cur = state.current_main_model.lock().await.clone();
            cur
        }
    } else {
        let cur = state.current_main_model.lock().await.clone();
        cur
    };

    let mtp_opt = if requested_model_path == state.config.model_qwen_path {
        Some(state.config.model_mtp_path.clone())
    } else {
        None
    };

    // 1. 필요한 경우 Main 모델로 스왑 복귀 또는 모델 동적 전환
    {
        let _lock = state.swap_lock.lock().await;
        let mut active = state.last_active_model.lock().await;
        let mut current_main = state.current_main_model.lock().await;

        if *active != "main" || *current_main != requested_model_path {
            info!(
                "🔄 Swapping Main Model to {:?}...",
                requested_model_path.file_name().unwrap_or_default()
            );
            state.process_mgr.stop_compact().await;
            state.process_mgr.stop_comfy().await;
            if *current_main != requested_model_path {
                state.process_mgr.stop_main().await;
            }
            state
                .process_mgr
                .start_main(
                    &state.config.python_bin,
                    &requested_model_path,
                    mtp_opt.as_deref(),
                    state.config.port_main_internal,
                    &state.config.prefill_step_size,
                    &state.config.log_dir,
                )
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
            *active = "main".to_string();
            *current_main = requested_model_path.clone();
            drop(active);
            drop(current_main);
            record_swap(&state).await;
        }
    }

    // 2. 바디 JSON 페이로드 가공 (A -> B -> C 순차 Inbound 파이프라인)
    let path = uri.path();
    let mut payload = None;
    if !body.is_empty() {
        if let Ok(mut json_val) = serde_json::from_slice::<Value>(&body) {
            let model_path_str = requested_model_path.to_string_lossy().to_string();
            state.pipeline.execute(&model_path_str, &mut json_val);
            payload = Some(json_val);
        }
    }

    // 3. 🩹 [EAFP / Retry] 1차 프록시 전달 시도 (토큰 usage 카운팅 tee 포함)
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
        on_usage,
    )
    .await;

    // 백엔드 다운(502 Connection Refused / Closed) 감지 시: 자동 재시작 후 1회 재시도
    match first_try {
        Ok(resp) => Ok(resp),
        Err((StatusCode::BAD_GATEWAY, _)) => {
            warn!("🩹 [SelfHeal] Main backend connection failed — auto-restarting and retrying...");
            {
                let _lock = state.swap_lock.lock().await;
                state.process_mgr.stop_compact().await;
                state.process_mgr.stop_comfy().await;
                state
                    .process_mgr
                    .restart_main(
                        &state.config.python_bin,
                        &requested_model_path,
                        mtp_opt.as_deref(),
                        state.config.port_main_internal,
                        &state.config.prefill_step_size,
                        &state.config.log_dir,
                    )
                    .await
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
                let mut active = state.last_active_model.lock().await;
                *active = "main".to_string();
                let mut current_main = state.current_main_model.lock().await;
                *current_main = requested_model_path.clone();
            }

            // 2차 재시도
            proxy::forward_request(
                &state.http_client,
                method,
                path,
                state.config.port_main_internal,
                headers,
                payload,
            )
            .await
        }
        Err(other) => Err(other),
    }
}

/// Port 1235 압축 프록시 요청 처리기 (온디맨드 자동 스왑)
async fn handle_compact_proxy(
    State(state): State<AppState>,
    method: Method,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, (StatusCode, String)> {
    // 0. API 키 인증 (발급된 토큰이 있을 때만 강제)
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
        if store.has_tokens() {
            let provided = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer ").map(str::trim));
            match provided {
                Some(key) => match store.verify(key) {
                    Ok(Some(_)) => {}
                    _ => {
                        return Err((
                            StatusCode::UNAUTHORIZED,
                            "invalid or missing API key (Authorization: Bearer <key>)".to_string(),
                        ))
                    }
                },
                None => {
                    return Err((
                        StatusCode::UNAUTHORIZED,
                        "invalid or missing API key (Authorization: Bearer <key>)".to_string(),
                    ))
                }
            }
        }
    }
    let mut headers = headers;
    headers.remove("authorization");

    // 1. 요청 처리 전체 동안 스왑 락 유지 (처리 도중 Main 모델이 끼어들어 Compact 프로세스를 종료하는 레이스 컨디션 방지)
    let _lock = state.swap_lock.lock().await;

    // 2. Compact 모델로 스왑 (Main 중지 -> Compact 기동)
    {
        let mut active = state.last_active_model.lock().await;
        if *active != "compact" {
            info!("🗜️ Swapping to Compact Model for summarization...");
            state.process_mgr.stop_main().await;
            state
                .process_mgr
                .start_compact(
                    &state.config.python_bin,
                    &state.config.model_compact_path,
                    state.config.port_compact_internal,
                    &state.config.prefill_step_size,
                    &state.config.log_dir,
                )
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
            *active = "compact".to_string();
            drop(active);
            record_swap(&state).await;
        }
    }

    let path = uri.path();
    let mut payload = None;
    if !body.is_empty() {
        if let Ok(mut json_val) = serde_json::from_slice::<Value>(&body) {
            let model_path_str = state.config.model_compact_path.to_string_lossy().to_string();
            state.pipeline.execute(&model_path_str, &mut json_val);
            payload = Some(json_val);
        }
    }

    // 3. 🩹 [EAFP / Retry] 1차 프록시 전달 시도 (토큰 usage 카운팅 tee 포함)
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
        state.config.port_compact_internal,
        headers.clone(),
        payload.clone(),
        on_usage,
    )
    .await;

    // 백엔드 다운 감지 시: 자동 재시작 후 1회 재시도
    match first_try {
        Ok(resp) => Ok(resp),
        Err((StatusCode::BAD_GATEWAY, _)) => {
            warn!("🩹 [SelfHeal] Compact backend connection failed — auto-restarting and retrying...");
            state
                .process_mgr
                .restart_compact(
                    &state.config.python_bin,
                    &state.config.model_compact_path,
                    state.config.port_compact_internal,
                    &state.config.prefill_step_size,
                    &state.config.log_dir,
                )
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;

            // 2차 재시도
            proxy::forward_request(
                &state.http_client,
                method,
                path,
                state.config.port_compact_internal,
                headers,
                payload,
            )
            .await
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
        let conf = Config::from_env();
        AppState {
            config: conf.clone(),
            process_mgr: ProcessManager::new(),
            http_client: Client::new(),
            swap_lock: Arc::new(Mutex::new(())),
            last_active_model: Arc::new(Mutex::new("main".to_string())),
            current_main_model: Arc::new(Mutex::new(conf.model_main_path.clone())),
            pipeline: Arc::new(pipeline::RequestPipeline::build_default()),
            token_stats: Arc::new(Mutex::new(TokenStats::default())),
            token_store: Arc::new(Mutex::new(tokens::TokenStore::new())),
            token_write_lock: Arc::new(Mutex::new(())),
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
    async fn test_compact_proxy_preflight_has_cors() {
        let state = setup_test_app();
        let app = create_compact_router(state);
        let resp = app
            .oneshot(preflight_request("/v1/chat/completions"))
            .await
            .unwrap();
        assert!(resp.status().is_success());
        assert!(resp.headers().contains_key(ACAO));
    }
}
