//! [Config Module]
//! Configuration loader for mlx-dynamic-swapper.
//! Supports `config.toml`, environment variables, and sensible defaults.

use serde::Deserialize;
use std::path::{Path, PathBuf};
use tracing::info;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct TomlConfig {
    pub server: Option<ServerSection>,
    pub models: Option<ModelsSection>,
    pub comfyui: Option<ComfySection>,
    pub paths: Option<PathsSection>,
    pub cjk_penalty: Option<CjkPenaltySection>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ServerSection {
    pub proxy_port_main: Option<u16>,
    pub port_main_internal: Option<u16>,
    pub prefill_step_size: Option<String>,
    pub thinking_budget: Option<String>,
    pub main_backend: Option<String>,
    /// Bearer 인증 키. None/빈 문자열이면 인증 비활성(로컬 전용).
    pub api_key: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ModelsSection {
    pub main_path: Option<String>,
    pub qwen4_path: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ComfySection {
    pub python_bin: Option<String>,
    pub main_py: Option<String>,
    pub port: Option<u16>,
    pub input_dir: Option<String>,
    pub output_dir: Option<String>,
    pub workflows_dir: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct PathsSection {
    pub python_bin: Option<String>,
    pub omlx_bin: Option<String>,
    pub log_dir: Option<String>,
    pub web_dist_dir: Option<String>,
}

/// oMLX CJK 소프트 페널티 설정 (패치 모듈 `omlx/cjk_soft_penalty.py` 환경변수와 매핑)
/// - enable: false면 페널티 완전 비활성(OMLX_CJK_SOFT_PENALTY=0)
/// - mode: "multi"(한자 2연속+가나만 penalty, 일본어 유지) | "all"(모든 한자+가나 penalty)
/// - delta: 페널티 강도(음수 float, 기본 -5.0)
#[derive(Debug, Clone, Deserialize, Default)]
pub struct CjkPenaltySection {
    pub enable: Option<bool>,
    pub mode: Option<String>,
    pub delta: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub python_bin: PathBuf,
    pub omlx_bin: PathBuf,
    pub main_backend: String,
    pub model_main_path: PathBuf,
    pub model_qwen4_path: PathBuf,

    pub port_main_internal: u16,

    pub proxy_port_main: u16,

    pub comfy_python_bin: PathBuf,
    pub comfy_main_py: PathBuf,
    pub comfy_port: u16,
    pub comfy_input_dir: PathBuf,
    pub comfy_output_dir: PathBuf,
    pub comfy_workflows_dir: PathBuf,

    pub log_dir: PathBuf,
    pub prefill_step_size: String,
    pub thinking_budget: String,
    pub web_dist_dir: PathBuf,

    pub cjk_penalty_enabled: bool,
    pub cjk_penalty_mode: String,
    pub cjk_penalty_delta: String,

    /// Bearer 인증 키 (env `SWAPPER_API_KEY` > toml `[server] api_key`).
    /// 설정돼 있으면 발급 토큰과 동등하게 프록시 인증에 사용된다.
    /// None이고 발급 토큰도 없을 때만 인증이 비활성이다.
    pub api_key: Option<String>,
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

impl Config {
    /// Load configuration with priority:
    /// 1. Environment variables (highest priority)
    /// 2. `config.toml` (from $MLX_CONFIG_PATH, ~/.mlx-server/config.toml, or ./config.toml)
    /// 3. Sensible defaults based on $HOME
    pub fn from_env() -> Self {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        let home_path = PathBuf::from(&home);

        // Find optional config.toml
        let config_candidates = vec![
            std::env::var("MLX_CONFIG_PATH").ok().map(PathBuf::from),
            Some(home_path.join(".mlx-server/config.toml")),
            Some(PathBuf::from("./config.toml")),
        ];

        let mut toml_cfg = TomlConfig::default();
        for candidate in config_candidates.into_iter().flatten() {
            if candidate.exists() {
                if let Ok(content) = std::fs::read_to_string(&candidate) {
                    if let Ok(parsed) = toml::from_str::<TomlConfig>(&content) {
                        info!("📄 Loaded configuration from {:?}", candidate);
                        toml_cfg = parsed;
                        break;
                    }
                }
            }
        }

        let srv = toml_cfg.server.unwrap_or_default();
        let mdl = toml_cfg.models.unwrap_or_default();
        let cmf = toml_cfg.comfyui.unwrap_or_default();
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

        // 7. Bearer 인증 키 (터널 외부 노출 방지용). 빈 문자열은 미설정 취급.
        let api_key = std::env::var("SWAPPER_API_KEY")
            .ok()
            .or_else(|| srv.api_key.clone())
            .map(|k| k.trim().to_string())
            .filter(|k| !k.is_empty());

        Self {
            python_bin,
            omlx_bin,
            main_backend,
            model_main_path,
            model_qwen4_path,
            port_main_internal,
            proxy_port_main,
            comfy_python_bin,
            comfy_main_py,
            comfy_port,
            comfy_input_dir,
            comfy_output_dir,
            comfy_workflows_dir,
            log_dir,
            prefill_step_size,
            thinking_budget,
            web_dist_dir,
            cjk_penalty_enabled,
            cjk_penalty_mode,
            cjk_penalty_delta,
            api_key,
        }
    }
}
