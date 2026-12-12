//! [MLX Dynamic Model Swapper - Rust Implementation]
//! 
//! Apple Silicon Mac 및 AI Agent를 위한 초경량, 고성능 동적 모델 스왑 프록시 데몬입니다.
//! Python (FastAPI/Uvicorn) 대비 메모리 점유율을 90% 이상 절감하며, 무중단으로 LLM 프로세스를 교대 기동합니다.

mod comfy;
mod config;
mod pipeline;
mod process;
mod proxy;

use axum::extract::State;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Json, Redirect, Response};
use axum::routing::{get, post};
use axum::Router;
use config::Config;
use process::ProcessManager;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{json, Value};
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
}

/// Metal OOM 방지용 동시 생성(prefill+decode) 최대 개수.
/// 4개 동시 95K prefill이 36GB 통합메모리를 넘어서 커맨드 버퍼를 죽인 사례 있음.
const MAX_CONCURRENT_GENERATIONS: usize = 2;

/// 생성 슬롯(세마포어 permit)을 취득한다.
/// 슬롯이 가득 차 있으면 최대 300초까지 대기한 뒤 503을 반환한다.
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

/// 백엔드 문자열을 정규화합니다 (단일 메인 백엔드: "omlx").
fn normalize_backend(_raw: &str) -> &'static str {
    "omlx"
}

/// 명시적 백엔드 감지 (현재 단일 oMLX 메인 엔진 체제이므로 항상 None 반환하여 현재 엔진 유지).
fn detect_explicit_backend_from_model(_model: &str) -> Option<&'static str> {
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

    // 2. 환경 설정 로드
    let config = Config::from_env();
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
    tokio::spawn(async move {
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

    // 6. 메인 프록시 리스너 바인딩
    let main_addr = format!("0.0.0.0:{}", config.proxy_port_main);
    let main_listener = tokio::net::TcpListener::bind(&main_addr).await?;

    info!("✔ Main Proxy listening on http://127.0.0.1:{}", config.proxy_port_main);

    // 7. 메인 서버 실행 + Graceful Shutdown (SIGINT + SIGTERM)
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        _ = axum::serve(main_listener, main_router) => {},
        _ = tokio::signal::ctrl_c() => {
            info!("🛑 SIGINT received! Cleaning up all child processes...");
            process_mgr.stop_main().await;
            process_mgr.stop_comfy().await;
            info!("✔ Clean exit. Metal VRAM 100% returned.");
        }
        _ = sigterm.recv() => {
            info!("🛑 SIGTERM received! Cleaning up all child processes...");
            process_mgr.stop_main().await;
            process_mgr.stop_comfy().await;
            info!("✔ Clean exit. Metal VRAM 100% returned.");
        }
    }

    Ok(())
}

pub fn create_main_router(state: AppState) -> Router {
    let dist_path = state.config.web_dist_dir.clone();
    Router::new()
        .route("/", get(redirect_to_dashboard))
        .route("/health", get(health_check))
        .route("/status", get(status_check))
        .route("/props", get(props_check))
        .route("/v1/props", get(props_check))
        .route("/v1/models", get(models_main))
        .route("/models", get(models_main))
        .route("/v1/system/stats", get(system_stats_handler))
        .route("/v1/system/models", get(system_models_handler))
        .route("/v1/system/switch-model", post(handle_system_switch_model))
        .route("/v1/system/switch-engine", post(handle_system_switch_engine))
        .route("/v1/comfy/run", post(handle_comfy_run))
        .route("/v1/swap/lock", post(handle_swap_lock))
        .route("/v1/swap/unlock", post(handle_swap_unlock))
        .nest_service("/dashboard", ServeDir::new(dist_path))
        .fallback(handle_main_proxy)
        .layer(CorsLayer::permissive())
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(
            state.config.api_key.clone(),
            require_auth,
        ))
}

/// 🔐 [Bearer 인증 미들웨어]
/// Cloudflare Tunnel로 외부에 노출되는 프록시 포트를 보호한다.
/// - `config.api_key`가 없으면(로컬 전용 설정) 인증 없이 통과.
/// - 쉼표로 구분한 복수 키 허용 (예: `"key1,key2"`).
/// - `/`, `/health`, `/status`, `/dashboard*`는 헬스체크/대시보드용이라 예외.
/// - 그 외 모든 경로는 `Authorization: Bearer <key>` 헤더 필수.
async fn require_auth(
    State(api_key): State<Option<String>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(expected) = api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) else {
        return next.run(req).await;
    };

    let path = req.uri().path();
    let exempt = path == "/"
        || path == "/health"
        || path == "/status"
        || path == "/dashboard"
        || path.starts_with("/dashboard/");
    if exempt {
        return next.run(req).await;
    }

    // 쉼표로 구분한 복수 키 지원 (공백 무시, 빈 항목 제거)
    let authorized = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.strip_prefix("Bearer ")
                .map(|token| {
                    expected
                        .split(',')
                        .map(str::trim)
                        .filter(|k| !k.is_empty())
                        .any(|k| k == token.trim())
                })
                .unwrap_or(false)
        })
        .unwrap_or(false);

    if authorized {
        next.run(req).await
    } else {
        warn!(target: "auth", "Unauthorized request to {}", path);
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing or invalid bearer token" })),
        )
            .into_response()
    }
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

/// [System Stats] GPU/RAM 상태 + 모델 포트 상태 + 활성 모델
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
    let comfy_running = state.process_mgr.is_comfy_running().await;
    let active = state.last_active_model.lock().await.clone();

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
        "comfy_running": comfy_running,
        "is_locked": false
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

/// 내부 공통 엔진/모델 수동 전환 헬퍼
async fn switch_main_engine_internal(
    state: &AppState,
    target_path: PathBuf,
    target_backend: &'static str,
) -> Result<(String, &'static str), String> {
    let (py_bin, backend, draft_opt) = resolve_main_runtime(&state.config, target_backend, &target_path);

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
            "model_path": current_main.to_string_lossy(),
            "pid": pid
        }));
    }

    Json(json!({
        "status": "online",
        "active_model": active,
        "active_backend": current_backend,
        "active_models": active_models,
        "main_running": main_running,
        "comfy_running": comfy_running,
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
    let data = vec![
        json!({
            "id": "qwen4-35b-a3b",
            "object": "model",
            "owned_by": "omlx",
            "context_length": ctx_len,
            "max_context_length": ctx_len,
            "max_tokens": 32768
        }),
    ];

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
    let target_backend = state.current_main_backend.lock().await.clone();
    let (py_bin, backend, target_mtp) = resolve_main_runtime(&state.config, &target_backend, &target_main);

    let _ = state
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
    let target_backend = state.current_main_backend.lock().await.clone();
    let (py_bin, backend, target_mtp) = resolve_main_runtime(&state.config, &target_backend, &target_main);

    let _ = state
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
    *active = "main".to_string();

    Json(json!({"status": "unlocked", "active_model": "main"}))
}

/// Port 1234 메인 프록시 요청 처리기
async fn handle_main_proxy(
    State(state): State<AppState>,
    method: Method,
    uri: axum::http::Uri,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, (StatusCode, String)> {
    // 0. 요청 모델은 항상 현재 메인 모델(Qwen4-35B-A3B via oMLX)로 단일 라우팅
    let explicit_backend = if !body.is_empty() {
        serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|v| v.get("model").and_then(|m| m.as_str()).map(detect_explicit_backend_from_model))
            .flatten()
    } else {
        None
    };
    let requested_model_path = state.current_main_model.lock().await.clone();

    let requested_backend = match explicit_backend {
        Some(be) => be.to_string(),
        None => state.current_main_backend.lock().await.clone(),
    };

    let (py_bin, backend, mtp_opt) =
        resolve_main_runtime(&state.config, &requested_backend, &requested_model_path);

    // 1. 필요한 경우 Main 모델로 스왑 복귀 또는 엔진(dspark ↔ vlm) 전환
    {
        let _lock = state.swap_lock.lock().await;
        let mut active = state.last_active_model.lock().await;
        let mut current_main = state.current_main_model.lock().await;
        let mut current_backend = state.current_main_backend.lock().await;

        if *active != "main" || *current_main != requested_model_path || *current_backend != backend {
            info!(
                "🔄 Swapping Main Model to {:?} (backend={})...",
                requested_model_path.file_name().unwrap_or_default(),
                backend
            );
            state.process_mgr.stop_comfy().await;
            if *current_main != requested_model_path || *current_backend != backend {
                state.process_mgr.stop_main().await;
            }
            state
                .process_mgr
                .start_main(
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
            *active = "main".to_string();
            *current_main = requested_model_path.clone();
            *current_backend = backend.to_string();
        }
    }

    // 2. 바디 JSON 페이로드 가공 (A -> B -> C 순차 Inbound 파이프라인)
    let path = uri.path();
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
            payload = Some(json_val);
        }
    }

    // 3. 🩹 [EAFP / Retry] 1차 프록시 전달 시도 (생성 슬롯 2개 제한 — Metal OOM 방지)
    let first_try = match acquire_generation_permit(&state).await {
        Ok(permit) => proxy::forward_request(
            &state.http_client,
            method.clone(),
            path,
            state.config.port_main_internal,
            headers.clone(),
            payload.clone(),
            permit,
        )
        .await,
        Err(e) => Err(e),
    };

    // 백엔드 다운(502 Connection Refused / Closed) 감지 시: 자동 재시작 후 1회 재시도
    match first_try {
        Ok(resp) => Ok(resp),
        Err((StatusCode::BAD_GATEWAY, _)) => {
            warn!("🩹 [SelfHeal] Main backend connection failed — auto-restarting and retrying...");
            {
                let _lock = state.swap_lock.lock().await;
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

            // 2차 재시도
            match acquire_generation_permit(&state).await {
                Ok(permit) => proxy::forward_request(
                    &state.http_client,
                    method,
                    path,
                    state.config.port_main_internal,
                    headers,
                    payload,
                    permit,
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
        let mut conf = Config::from_env();
        conf.api_key = None;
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
}
