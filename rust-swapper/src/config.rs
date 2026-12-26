//! [Config Module]
//! Configuration loader for mlx-dynamic-swapper.
//! Supports `config.toml`, environment variables, and sensible defaults.

use serde::Deserialize;
use std::path::{Path, PathBuf};
use tracing::{info, warn};

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct TomlConfig {
    pub server: Option<ServerSection>,
    pub models: Option<ModelsSection>,
    pub comfyui: Option<ComfySection>,
    pub trellis: Option<TrellisSection>,
    pub paths: Option<PathsSection>,
    pub cjk_penalty: Option<CjkPenaltySection>,
    pub idle: Option<IdleSection>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ServerSection {
    pub proxy_port_main: Option<u16>,
    pub port_main_internal: Option<u16>,
    pub prefill_step_size: Option<String>,
    pub thinking_budget: Option<String>,
    pub main_backend: Option<String>,
    /// Bearer 인증 키. 문자열 배열이 정식 형태이며, 단일 문자열도 받는다
    /// (하위호환, 문자열은 콤마 구분도 허용). None/빈 값이면 인증 비활성(로컬 전용).
    pub api_key: Option<ApiKeyValue>,
}

/// TOML `[server] api_key` 값: 단일 문자열 또는 문자열 배열.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum ApiKeyValue {
    Single(String),
    Multiple(Vec<String>),
}

impl ApiKeyValue {
    /// 키 목록으로 정규화한다. 배열 항목은 그대로(trim/빈 항목 제거만),
    /// 단일 문자열은 콤마 구분 다중 키도 허용한다(기존 설정 마이그레이션).
    pub fn into_keys(self) -> Vec<String> {
        match self {
            ApiKeyValue::Single(raw) => parse_api_keys(Some(&raw)),
            ApiKeyValue::Multiple(keys) => keys
                .iter()
                .map(|key| key.trim())
                .filter(|key| !key.is_empty())
                .map(str::to_string)
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ModelsSection {
    pub main_path: Option<String>,
    pub qwen4_path: Option<String>,
    /// 요청 `model` 값 → 모델 디렉터리 경로. 요청이 이 별칭 중 하나면 해당 모델로 스왑한다.
    /// 예: [models.aliases]  glimmer = "~/.mlx-models/Muse-Glimmer-1.5-30B-oQ4e"
    #[serde(default)]
    pub aliases: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ComfySection {
    pub python_bin: Option<String>,
    pub main_py: Option<String>,
    pub port: Option<u16>,
    pub input_dir: Option<String>,
    pub output_dir: Option<String>,
    pub workflows_dir: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct TrellisSection {
    pub bin: Option<String>,
    pub work_dir: Option<String>,
    pub port: Option<u16>,
    pub preload: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PathsSection {
    pub python_bin: Option<String>,
    /// config.example.toml에 있는 항목. 현재 데몬이 직접 쓰지 않지만
    /// deny_unknown_fields 때문에 스키마에는 있어야 한다.
    #[allow(dead_code)]
    pub dspark_python_bin: Option<String>,
    pub omlx_bin: Option<String>,
    pub log_dir: Option<String>,
    pub web_dist_dir: Option<String>,
}

/// oMLX CJK 소프트 페널티 설정 (패치 모듈 `omlx/cjk_soft_penalty.py` 환경변수와 매핑)
/// - enable: false면 페널티 완전 비활성(OMLX_CJK_SOFT_PENALTY=0)
/// - mode: "multi"(한자 2연속+가나만 penalty, 일본어 유지) | "all"(모든 한자+가나 penalty)
/// - delta: 페널티 강도(음수 float, 기본 -5.0)
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CjkPenaltySection {
    pub enable: Option<bool>,
    pub mode: Option<String>,
    pub delta: Option<String>,
}

/// 유휴 자동 언로드 설정: 지정 시간 동안 프록시 요청이 없으면 메인 모델을
/// 종료해 Metal VRAM을 반환한다. 다음 프록시 요청이 들어오면 자동으로 재기동된다.
/// 런타임에는 GET/POST /v1/system/idle(데스크톱 앱 토글)로 즉시 변경 가능하다.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct IdleSection {
    pub enable: Option<bool>,
    pub timeout_secs: Option<u64>,
    pub check_interval_secs: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub python_bin: PathBuf,
    pub omlx_bin: PathBuf,
    pub main_backend: String,
    pub model_main_path: PathBuf,
    pub model_qwen4_path: PathBuf,
    /// 소문자 별칭 → 모델 경로 (요청 model 기반 라우팅)
    pub model_aliases: Vec<(String, PathBuf)>,

    pub port_main_internal: u16,

    pub proxy_port_main: u16,

    pub comfy_python_bin: PathBuf,
    pub comfy_main_py: PathBuf,
    pub comfy_port: u16,
    pub comfy_input_dir: PathBuf,
    pub comfy_output_dir: PathBuf,
    pub comfy_workflows_dir: PathBuf,

    pub trellis_bin: PathBuf,
    pub trellis_work_dir: PathBuf,
    pub trellis_port: u16,
    pub trellis_preload: String,

    pub log_dir: PathBuf,
    pub prefill_step_size: String,
    pub thinking_budget: String,
    pub web_dist_dir: PathBuf,

    pub cjk_penalty_enabled: bool,
    pub cjk_penalty_mode: String,
    pub cjk_penalty_delta: String,

    /// 유휴 자동 언로드: enable이면 timeout_secs 동안 프록시 요청이 없을 때
    /// 메인 모델을 내리고, 다음 요청 시 자동 재기동한다.
    pub idle_enable: bool,
    pub idle_timeout_secs: u64,
    pub idle_check_interval_secs: u64,

    /// Bearer 인증 키 목록 (env `SWAPPER_API_KEY` > toml `[server] api_key`).
    /// toml은 문자열 배열이 정식 형태, env는 콤마 구분. trim된 형태로 보관한다.
    /// 비어 있지 않으면 발급 토큰과 동등하게 프록시 인증에 사용된다.
    /// 비어 있고 발급 토큰도 없을 때만 인증이 비활성이다.
    pub api_keys: Vec<String>,
}

/// 콤마 구분 api_key 원본 값을 키 목록으로 분할한다.
/// 각 항목은 trim하고 빈 항목은 버린다. 전부 빈 항목이면 빈 목록(미설정 취급).
pub fn parse_api_keys(raw: Option<&str>) -> Vec<String> {
    raw.map(|value| {
        value
            .split(',')
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_string)
            .collect()
    })
    .unwrap_or_default()
}

/// idle timeout 허용 범위 (초). 하한은 oMLX 기동(최대 60s) 중 언로드를 막고,
/// 상한은 하루다. POST /v1/system/idle과 config/env 로딩이 같은 범위를 쓴다.
pub const IDLE_TIMEOUT_MIN_SECS: u64 = 60;
pub const IDLE_TIMEOUT_MAX_SECS: u64 = 86_400;
pub const IDLE_TIMEOUT_DEFAULT_SECS: u64 = 1800;
/// idle 모니터 확인 주기 허용 범위 (초). 거대값이면 모니터가 사실상 영원히 잔다.
pub const IDLE_CHECK_INTERVAL_MIN_SECS: u64 = 5;
pub const IDLE_CHECK_INTERVAL_MAX_SECS: u64 = 3600;
pub const IDLE_CHECK_INTERVAL_DEFAULT_SECS: u64 = 30;

/// IDLE_UNLOAD_ENABLE env 값 해석. trim+소문자 후 true/1/on/yes만 true,
/// false/0/off/no는 false, 그 외(빈 문자열 포함)는 None(무효 — 호출자가
/// false로 처리하고 경고를 남긴다). "no"처럼 끄려고 쓴 값이 켜지는
/// fail-open을 막기 위함이다.
pub fn parse_idle_enable_env(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "on" | "yes" => Some(true),
        "false" | "0" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// idle timeout을 허용 범위로 클램프한다 (범위 밖이면 경고 로그).
pub fn validate_idle_timeout_secs(value: u64, source: &str) -> u64 {
    let clamped = value.clamp(IDLE_TIMEOUT_MIN_SECS, IDLE_TIMEOUT_MAX_SECS);
    if clamped != value {
        warn!(
            "⚠️ [idle] timeout_secs={} from {} is outside {}..={}; clamped to {}",
            value, source, IDLE_TIMEOUT_MIN_SECS, IDLE_TIMEOUT_MAX_SECS, clamped
        );
    }
    clamped
}

/// idle 확인 주기를 허용 범위로 클램프한다 (범위 밖이면 경고 로그).
pub fn validate_idle_check_interval_secs(value: u64, source: &str) -> u64 {
    let clamped = value.clamp(
        IDLE_CHECK_INTERVAL_MIN_SECS,
        IDLE_CHECK_INTERVAL_MAX_SECS,
    );
    if clamped != value {
        warn!(
            "⚠️ [idle] check_interval_secs={} from {} is outside {}..={}; clamped to {}",
            value,
            source,
            IDLE_CHECK_INTERVAL_MIN_SECS,
            IDLE_CHECK_INTERVAL_MAX_SECS,
            clamped
        );
    }
    clamped
}

/// u64 env 값을 읽는다. 설정됐지만 파싱 불가면 경고 후 None(다음 우선순위 사용).
fn env_u64(name: &str) -> Option<u64> {
    match std::env::var(name) {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(v) => Some(v),
            Err(_) => {
                warn!("⚠️ {}={:?} is not a valid non-negative integer; ignoring", name, raw);
                None
            }
        },
        Err(_) => None,
    }
}

/// `[models.aliases]` 원본을 라우팅용 목록으로 정규화한다 (B2).
/// - 키/값 앞뒤 공백 trim, 빈 키·빈 경로는 경고 후 제외
/// - 대소문자만 다른 중복 키는 먼저 등록된 쪽만 유지하고 경고
///   (조용히 첫 매치가 이기던 동작을 명시적으로 만든다)
/// - 별칭 키가 다른 모델의 디렉터리 이름과 충돌하면 경고한다.
///   라우팅에서는 명시적 별칭 키가 디렉터리 이름보다 우선한다.
/// - 존재하지 않는 경로는 기동 시 크게 경고한다. 목록에는 남겨 두어
///   요청 시 500으로 실패하게 하되(현재 모델 무손상), `/v1/models`
///   광고에서는 제외된다. 기동 거부까지는 하지 않는다: 별칭 하나가
///   깨져도 나머지 모델 서빙은 계속돼야 하기 때문이다.
pub fn normalize_model_aliases(
    aliases: &std::collections::BTreeMap<String, String>,
    home: &Path,
) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = Vec::new();
    for (raw_key, raw_value) in aliases {
        let key = raw_key.trim().to_lowercase();
        let value = raw_value.trim();
        if key.is_empty() {
            warn!("⚠️ [models.aliases] empty alias key ignored (path: {raw_value:?})");
            continue;
        }
        if value.is_empty() {
            warn!("⚠️ [models.aliases] alias '{key}' has an empty path; ignoring it");
            continue;
        }
        if out.iter().any(|(k, _)| *k == key) {
            warn!(
                "⚠️ [models.aliases] duplicate alias '{key}' (keys are case-insensitive); keeping the first registration"
            );
            continue;
        }
        let path = expand_tilde(value, home);
        if !path.exists() {
            warn!("********************************************************");
            warn!("* 🚨 WARNING: [models.aliases] alias '{key}' points to a path that does not exist:");
            warn!("* 🚨   {}", path.display());
            warn!("* 🚨 It is excluded from /v1/models and requests for it will");
            warn!("* 🚨 fail with 500 without unloading the current model.");
            warn!("* 🚨 Fix [models.aliases] in config.toml and restart the daemon.");
            warn!("********************************************************");
        }
        out.push((key, path));
    }
    // 별칭 키 ↔ 다른 모델 디렉터리 이름 충돌 / 디렉터리 이름 중복 경고
    for (key, path) in &out {
        for (other_key, other_path) in &out {
            if key == other_key {
                continue;
            }
            let other_dir = other_path
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.to_lowercase());
            if other_dir.as_deref() == Some(key.as_str()) && path != other_path {
                warn!(
                    "⚠️ [models.aliases] alias '{key}' collides with the directory name of alias '{other_key}'; the explicit alias key wins when routing"
                );
            }
        }
    }
    out
}

fn expand_tilde(path_str: &str, home: &Path) -> PathBuf {
    if path_str == "~" {
        home.to_path_buf()
    } else if let Some(stripped) = path_str.strip_prefix("~/") {
        home.join(stripped)
    } else {
        PathBuf::from(path_str)
    }
}

/// config.toml 후보를 순서대로 찾는다. 파일이 있는데 읽거나 파싱하지
/// 못하면 에러다(fail-closed): 오타 하나로 전체 설정이 버려지면
/// [server] api_key까지 사라져 프록시 인증이 조용히 꺼지기 때문이다.
/// 명시적으로 지정된 경로(MLX_CONFIG_PATH)가 없으면 그것도 에러다.
/// 후보가 하나도 없으면 기본값으로 기동한다(로컬 전용 사용).
/// 알 수 없는 키도 파싱 에러다(deny_unknown_fields): api_kye 같은
/// 오타가 조용히 무시되는 것도 같은 fail-open이다.
pub fn load_toml_config(candidates: &[(PathBuf, bool)]) -> Result<TomlConfig, String> {
    for (candidate, required) in candidates {
        if !candidate.exists() {
            if *required {
                return Err(format!(
                    "config file specified by MLX_CONFIG_PATH does not exist: {}",
                    candidate.display()
                ));
            }
            continue;
        }
        let content = std::fs::read_to_string(candidate).map_err(|e| {
            format!("failed to read config {}: {e}", candidate.display())
        })?;
        let parsed = toml::from_str::<TomlConfig>(&content).map_err(|e| {
            format!(
                "failed to parse config {}: {e}\n                 Refusing to start: ignoring the file would silently drop                  [server] api_key and disable proxy auth. Fix the config and restart.",
                candidate.display()
            )
        })?;
        info!("📄 Loaded configuration from {:?}", candidate);
        return Ok(parsed);
    }
    Ok(TomlConfig::default())
}

impl Config {
    /// Load configuration with priority:
    /// 1. Environment variables (highest priority)
    /// 2. `config.toml` (from $MLX_CONFIG_PATH, ~/.mlx-server/config.toml, or ./config.toml)
    /// 3. Sensible defaults based on $HOME
    pub fn from_env() -> Result<Self, String> {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        let home_path = PathBuf::from(&home);

        // Find optional config.toml. A file that exists but cannot be
        // read or parsed is a startup error, never silently ignored.
        let mut config_candidates: Vec<(PathBuf, bool)> = Vec::new();
        if let Ok(explicit) = std::env::var("MLX_CONFIG_PATH") {
            config_candidates.push((PathBuf::from(explicit), true));
        }
        config_candidates.push((home_path.join(".mlx-server/config.toml"), false));
        config_candidates.push((PathBuf::from("./config.toml"), false));
        let toml_cfg = load_toml_config(&config_candidates)?;

        let srv = toml_cfg.server.unwrap_or_default();
        let mdl = toml_cfg.models.unwrap_or_default();
        let cmf = toml_cfg.comfyui.unwrap_or_default();
        let trl = toml_cfg.trellis.unwrap_or_default();
        let pts = toml_cfg.paths.unwrap_or_default();
        let cjk = toml_cfg.cjk_penalty.unwrap_or_default();

        // 1. Python Binary & Backend Mode
        let python_bin = std::env::var("PYTHON_BIN")
            .ok()
            .map(PathBuf::from)
            .or_else(|| pts.python_bin.map(|p| expand_tilde(&p, &home_path)))
            .unwrap_or_else(|| home_path.join(".mlx-server/bin/python"));

        let omlx_bin = std::env::var("OMLX_BIN")
            .ok()
            .map(PathBuf::from)
            .or_else(|| pts.omlx_bin.map(|p| expand_tilde(&p, &home_path)))
            .unwrap_or_else(|| PathBuf::from("/opt/homebrew/opt/omlx/bin/omlx"));

        let main_backend = std::env::var("MAIN_BACKEND")
            .ok()
            .or(srv.main_backend)
            .unwrap_or_else(|| "omlx".to_string());

        // 2. Models
        let model_qwen4_path = std::env::var("MODEL_QWEN4_PATH")
            .ok()
            .map(PathBuf::from)
            .or_else(|| mdl.qwen4_path.map(|p| expand_tilde(&p, &home_path)))
            .unwrap_or_else(|| home_path.join(".mlx-models/Qwen4-35B-A3B-oQ4e-mtp"));

        let model_main_path = std::env::var("MODEL_MAIN_PATH")
            .ok()
            .map(PathBuf::from)
            .or_else(|| mdl.main_path.map(|p| expand_tilde(&p, &home_path)))
            .unwrap_or_else(|| model_qwen4_path.clone());

        let model_aliases = normalize_model_aliases(&mdl.aliases, &home_path);

        // 3. Ports
        let port_main_internal = std::env::var("PORT_MAIN_INTERNAL")
            .ok()
            .and_then(|v| v.parse().ok())
            .or(srv.port_main_internal)
            .unwrap_or(18234);

        let proxy_port_main = std::env::var("PROXY_PORT_MAIN")
            .ok()
            .and_then(|v| v.parse().ok())
            .or(srv.proxy_port_main)
            .unwrap_or(1234);

        // 4. ComfyUI
        let comfy_python_bin = std::env::var("COMFY_PYTHON_BIN")
            .ok()
            .map(PathBuf::from)
            .or_else(|| cmf.python_bin.map(|p| expand_tilde(&p, &home_path)))
            .unwrap_or_else(|| home_path.join("ComfyUI-Installs/ComfyUI/ComfyUI/.venv/bin/python3"));

        let comfy_main_py = std::env::var("COMFY_MAIN_PY")
            .ok()
            .map(PathBuf::from)
            .or_else(|| cmf.main_py.map(|p| expand_tilde(&p, &home_path)))
            .unwrap_or_else(|| home_path.join("ComfyUI-Installs/ComfyUI/ComfyUI/main.py"));

        let comfy_port = std::env::var("COMFY_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .or(cmf.port)
            .unwrap_or(8188);

        let comfy_input_dir = std::env::var("COMFY_INPUT_DIR")
            .ok()
            .map(PathBuf::from)
            .or_else(|| cmf.input_dir.map(|p| expand_tilde(&p, &home_path)))
            .unwrap_or_else(|| home_path.join("ComfyUI-Shared/input"));

        let comfy_output_dir = std::env::var("COMFY_OUTPUT_DIR")
            .ok()
            .map(PathBuf::from)
            .or_else(|| cmf.output_dir.map(|p| expand_tilde(&p, &home_path)))
            .unwrap_or_else(|| home_path.join("ComfyUI-Shared/output"));

        let comfy_workflows_dir = std::env::var("COMFY_WORKFLOWS_DIR")
            .ok()
            .map(PathBuf::from)
            .or_else(|| cmf.workflows_dir.map(|p| expand_tilde(&p, &home_path)))
            .unwrap_or_else(|| home_path.join("ComfyUI/workflows"));

        // 4b. TRELLIS.2 3D Web UI
        let trellis_work_dir = std::env::var("TRELLIS_WORK_DIR")
            .ok()
            .map(PathBuf::from)
            .or_else(|| trl.work_dir.map(|p| expand_tilde(&p, &home_path)))
            .unwrap_or_else(|| home_path.join("Documents/develop/trellis-silicon"));

        let trellis_bin = std::env::var("TRELLIS_BIN")
            .ok()
            .map(PathBuf::from)
            .or_else(|| trl.bin.map(|p| expand_tilde(&p, &home_path)))
            .unwrap_or_else(|| trellis_work_dir.join(".venv/bin/trellis-silicon-web"));

        let trellis_port = std::env::var("TRELLIS_PORT")
            .ok()
            .and_then(|v| v.parse().ok())
            .or(trl.port)
            .unwrap_or(7860);

        let trellis_preload = std::env::var("TRELLIS_PRELOAD")
            .ok()
            .or(trl.preload)
            .unwrap_or_else(|| "512".to_string());

        // 5. System / Logs
        let log_dir = std::env::var("MLX_LOG_DIR")
            .ok()
            .map(PathBuf::from)
            .or_else(|| pts.log_dir.map(|p| expand_tilde(&p, &home_path)))
            .unwrap_or_else(|| home_path.join(".mlx-server"));

        let prefill_step_size = std::env::var("PREFILL_STEP_SIZE")
            .ok()
            .or(srv.prefill_step_size)
            .unwrap_or_else(|| "1024".to_string());

        let thinking_budget = std::env::var("THINKING_BUDGET")
            .ok()
            .or(srv.thinking_budget)
            .unwrap_or_else(|| "off".to_string());

        let web_dist_dir = std::env::var("WEB_DIST_DIR")
            .ok()
            .map(PathBuf::from)
            .or_else(|| pts.web_dist_dir.map(|p| expand_tilde(&p, &home_path)))
            .unwrap_or_else(|| home_path.join("Documents/develop/mlx-dynamic-swapper/web/dist"));

        // 6. CJK Soft Penalty (oMLX 패치 모듈 제어)
        let cjk_penalty_enabled = std::env::var("CJK_PENALTY_ENABLE")
            .ok()
            .map(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "off"))
            .or(cjk.enable)
            .unwrap_or(true);

        let cjk_penalty_mode = std::env::var("CJK_PENALTY_MODE")
            .ok()
            .or(cjk.mode)
            .unwrap_or_else(|| "multi".to_string());

        let cjk_penalty_delta = std::env::var("CJK_PENALTY_DELTA")
            .ok()
            .or(cjk.delta)
            .unwrap_or_else(|| "-5.0".to_string());

        // 6b. 유휴 자동 언로드 (기본 비활성 — 명시적으로 켤 때만 동작)
        // POST /v1/system/idle과 같은 검증을 config/env 경로에도 적용한다.
        // 검증이 없으면 timeout=0에서 언로드 스래싱이 나고,
        // IDLE_UNLOAD_ENABLE=no가 true로 해석되는 fail-open이 된다.
        let idle = toml_cfg.idle.unwrap_or_default();
        let idle_enable = match std::env::var("IDLE_UNLOAD_ENABLE") {
            Ok(raw) => match parse_idle_enable_env(&raw) {
                Some(v) => v,
                None => {
                    warn!(
                        "⚠️ IDLE_UNLOAD_ENABLE={:?} is not a recognized boolean \
                         (true/1/on/yes); treating as false",
                        raw
                    );
                    false
                }
            },
            Err(_) => idle.enable.unwrap_or(false),
        };

        let idle_timeout_secs = validate_idle_timeout_secs(
            env_u64("IDLE_TIMEOUT_SECS")
                .or(idle.timeout_secs)
                .unwrap_or(IDLE_TIMEOUT_DEFAULT_SECS),
            "config/env",
        );

        let idle_check_interval_secs = validate_idle_check_interval_secs(
            env_u64("IDLE_CHECK_INTERVAL_SECS")
                .or(idle.check_interval_secs)
                .unwrap_or(IDLE_CHECK_INTERVAL_DEFAULT_SECS),
            "config/env",
        );

        // 7. Bearer 인증 키 (터널 외부 노출 방지용).
        // toml은 문자열 배열이 정식 형태(단일 문자열 하위호환),
        // env는 문자열일 수밖에 없어 콤마 구분을 쓴다.
        // env가 설정돼 있으면 toml보다 우선한다(전부 빈 항목이어도 마찬가지).
        // 빈 항목만 있으면 미설정 취급.
        let api_keys = match std::env::var("SWAPPER_API_KEY") {
            Ok(raw) => parse_api_keys(Some(&raw)),
            Err(_) => srv.api_key.clone().map(|value| value.into_keys()).unwrap_or_default(),
        };

        Ok(Self {
            python_bin,
            omlx_bin,
            main_backend,
            model_main_path,
            model_qwen4_path,
            model_aliases,
            port_main_internal,
            proxy_port_main,
            comfy_python_bin,
            comfy_main_py,
            comfy_port,
            comfy_input_dir,
            comfy_output_dir,
            comfy_workflows_dir,
            trellis_bin,
            trellis_work_dir,
            trellis_port,
            trellis_preload,
            log_dir,
            prefill_step_size,
            thinking_budget,
            web_dist_dir,
            cjk_penalty_enabled,
            cjk_penalty_mode,
            cjk_penalty_delta,
            idle_enable,
            idle_timeout_secs,
            idle_check_interval_secs,
            api_keys,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        load_toml_config, normalize_model_aliases, parse_api_keys, parse_idle_enable_env,
        validate_idle_check_interval_secs, validate_idle_timeout_secs, TomlConfig,
    };
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    fn toml_api_keys(content: &str) -> Vec<String> {
        let parsed: TomlConfig = toml::from_str(content).expect("toml must parse");
        parsed
            .server
            .and_then(|server| server.api_key)
            .map(|value| value.into_keys())
            .unwrap_or_default()
    }

    #[test]
    fn toml_api_key_array() {
        assert_eq!(
            toml_api_keys("[server]\napi_key = [\"key1\", \"key2\"]\n"),
            vec!["key1", "key2"]
        );
        assert_eq!(
            toml_api_keys("[server]\napi_key = [\" key1 \", \"\", \"key2\"]\n"),
            vec!["key1", "key2"]
        );
        assert!(toml_api_keys("[server]\napi_key = []\n").is_empty());
        assert!(toml_api_keys("[server]\napi_key = [\"\", \" \"]\n").is_empty());
    }

    #[test]
    fn toml_api_key_single_string_backward_compat() {
        assert_eq!(
            toml_api_keys("[server]\napi_key = \"only-key\"\n"),
            vec!["only-key"]
        );
        // 기존 콤마 구분 문자열 설정도 계속 동작한다(마이그레이션).
        assert_eq!(
            toml_api_keys("[server]\napi_key = \"key1, key2\"\n"),
            vec!["key1", "key2"]
        );
        assert!(toml_api_keys("[server]\n").is_empty());
    }

    #[test]
    fn parse_api_keys_single() {
        assert_eq!(parse_api_keys(Some("only-key")), vec!["only-key"]);
        assert_eq!(parse_api_keys(Some("  only-key  ")), vec!["only-key"]);
    }

    #[test]
    fn parse_api_keys_comma_separated() {
        assert_eq!(parse_api_keys(Some("key1,key2")), vec!["key1", "key2"]);
        assert_eq!(parse_api_keys(Some("key1, key2")), vec!["key1", "key2"]);
        assert_eq!(
            parse_api_keys(Some(" key1 ,, key2 ,")),
            vec!["key1", "key2"]
        );
    }

    #[test]
    fn parse_api_keys_empty_is_unset() {
        assert!(parse_api_keys(None).is_empty());
        assert!(parse_api_keys(Some("")).is_empty());
        assert!(parse_api_keys(Some(",, ,")).is_empty());
    }

    #[test]
    fn idle_enable_env_only_explicit_true_enables() {
        for v in ["true", "TRUE", "1", "on", "yes", " true "] {
            assert_eq!(parse_idle_enable_env(v), Some(true), "{v:?}");
        }
        for v in ["false", "0", "off", "no", "False ", " NO"] {
            assert_eq!(parse_idle_enable_env(v), Some(false), "{v:?}");
        }
        // 끄려고 쓴 값/빈 값이 켜지는 fail-open 금지: 무효 → 호출자가 false 처리
        for v in ["", " ", "maybe", "2", "enabled"] {
            assert_eq!(parse_idle_enable_env(v), None, "{v:?}");
        }
    }

    #[test]
    fn idle_timeout_clamped_to_range() {
        assert_eq!(validate_idle_timeout_secs(0, "test"), 60);
        assert_eq!(validate_idle_timeout_secs(10, "test"), 60);
        assert_eq!(validate_idle_timeout_secs(59, "test"), 60);
        assert_eq!(validate_idle_timeout_secs(60, "test"), 60);
        assert_eq!(validate_idle_timeout_secs(1800, "test"), 1800);
        assert_eq!(validate_idle_timeout_secs(86_400, "test"), 86_400);
        assert_eq!(validate_idle_timeout_secs(999_999, "test"), 86_400);
        assert_eq!(validate_idle_timeout_secs(u64::MAX, "test"), 86_400);
    }

    #[test]
    fn idle_check_interval_clamped_to_range() {
        assert_eq!(validate_idle_check_interval_secs(0, "test"), 5);
        assert_eq!(validate_idle_check_interval_secs(30, "test"), 30);
        assert_eq!(validate_idle_check_interval_secs(3600, "test"), 3600);
        // 거대값이면 모니터가 영원히 자므로 상한으로 클램프
        assert_eq!(validate_idle_check_interval_secs(u64::MAX, "test"), 3600);
    }

    /// B2: 별칭 정규화 — 값 trim, 빈 경로 제외, 대소문자 중복 키는 첫 등록 유지.
    #[test]
    fn normalize_aliases_trims_and_dedupes() {
        let mut raw = BTreeMap::new();
        raw.insert("Glimmer".to_string(), "  /m/Glimmer  ".to_string());
        raw.insert("glimmer".to_string(), "/m/Other".to_string());
        raw.insert("empty".to_string(), "   ".to_string());
        raw.insert("  qwen4 ".to_string(), "~/models/Qwen".to_string());
        let out = normalize_model_aliases(&raw, Path::new("/home/test"));
        assert_eq!(
            out,
            vec![
                ("qwen4".to_string(), PathBuf::from("/home/test/models/Qwen")),
                ("glimmer".to_string(), PathBuf::from("/m/Glimmer")),
            ]
        );
    }

    #[test]
    fn toml_idle_section_parses() {
        let parsed: TomlConfig = toml::from_str(
            "[idle]\nenable = true\ntimeout_secs = 600\ncheck_interval_secs = 15\n",
        )
        .expect("toml must parse");
        let idle = parsed.idle.expect("idle section");
        assert_eq!(idle.enable, Some(true));
        assert_eq!(idle.timeout_secs, Some(600));
        assert_eq!(idle.check_interval_secs, Some(15));

        // 섹션이 없으면 None (기본값은 Config::from_env에서 적용)
        let parsed: TomlConfig = toml::from_str("[server]\n").unwrap();
        assert!(parsed.idle.is_none());
    }

    fn temp_config(name: &str, content: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "mlx-swapper-test-{}-{name}.toml",
            std::process::id()
        ));
        std::fs::write(&path, content).expect("write temp config");
        path
    }

    /// fail-closed: 파일이 있는데 파싱이 깨지면 기동 에러다.
    /// 예전에는 전체 설정이 버려져 api_key까지 사라졌다.
    #[test]
    fn load_toml_config_rejects_broken_file() {
        let path = temp_config("broken", "[server\napi_key = [\"k\"]\n");
        let err = load_toml_config(&[(path.clone(), false)])
            .expect_err("broken config must be an error");
        assert!(err.contains("Refusing to start"), "{err}");
        std::fs::remove_file(path).ok();
    }

    /// fail-closed: api_kye 같은 오타 키도 조용히 무시되지 않는다.
    #[test]
    fn load_toml_config_rejects_unknown_key() {
        let path = temp_config("typo", "[server]\napi_kye = [\"k\"]\n");
        let err = load_toml_config(&[(path.clone(), false)])
            .expect_err("unknown key must be an error");
        assert!(err.contains("api_kye"), "{err}");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn load_toml_config_missing_optional_is_default_missing_explicit_is_error() {
        let missing = PathBuf::from("/nonexistent/mlx-swapper-test-config.toml");
        assert!(load_toml_config(&[(missing.clone(), false)]).is_ok());
        assert!(load_toml_config(&[(missing, true)]).is_err());
    }

    /// 배포되는 예시 파일은 스키마와 항상 일치해야 한다.
    #[test]
    fn example_config_parses() {
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../config.example.toml");
        let parsed = load_toml_config(&[(example, true)])
            .expect("config.example.toml must parse");
        assert!(parsed.server.is_some());
    }
}
