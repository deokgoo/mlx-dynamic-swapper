//! [Process Lifecycle & Metal VRAM Management Module]
//! 자식 프로세스(MLX 서버, ComfyUI)의 생성, 포트 헬스체크, 프로세스 그룹 단위 강제 종료(Metal VRAM 100% 반환)를 담당합니다.
//! 
//! 💡 [Python vs Rust 비교 학습]
//! - Python:
//!     proc = subprocess.Popen(cmd, preexec_fn=os.setsid)
//!     os.killpg(os.getpgid(proc.pid), signal.SIGTERM)
//!   -> Python에서는 전역 변수(process_main)에 보관하며, 다중 스레드/비동기 동시 접근 시 경쟁 상태(Race Condition)가 발생하기 쉽습니다.
//! - Rust:
//!     Arc<tokio::sync::Mutex<Option<ChildProcess>>>를 통해 멀티스레드 안전성(Thread-safety)을 컴파일 타임에 강제합니다.
//!     `nix::sys::signal::killpg`를 사용해 POSIX 레벨에서 프로세스 그룹 전체를 확실히 정리합니다.

use std::fs::OpenOptions;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use nix::sys::signal::{self, Signal};
use nix::unistd::Pid;
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tracing::{info, warn};

pub struct ManagedProcess {
    pub child: Child,
    pub pgid: i32,
    pub port: u16,
    /// TRELLIS 기동 시 실제 적용된 preload 값 (main/comfy는 None).
    /// already_running 응답이 요청값이 아닌 실제 적용값을 보고하기 위함이다.
    pub preload: Option<String>,
}

#[derive(Clone)]
pub struct ProcessManager {
    main_proc: Arc<Mutex<Option<ManagedProcess>>>,
    comfy_proc: Arc<Mutex<Option<ManagedProcess>>>,
    trellis_proc: Arc<Mutex<Option<ManagedProcess>>>,
}

/// oMLX `--model-dir` 안에 `model_path`가 보이도록 보장한다 (차단 2).
/// 신규 설치 시 수동 심링크에 의존하지 않도록 기동 전에 링크를 만들고,
/// 모델 원본이 없으면 명확한 에러로 실패한다.
pub fn ensure_omlx_model_link(models_dir: &Path, model_path: &Path) -> Result<PathBuf, String> {
    if !model_path.exists() {
        return Err(format!(
            "main model path does not exist: {} (check [models] main_path in config)",
            model_path.display()
        ));
    }
    let name = model_path
        .file_name()
        .ok_or_else(|| format!("main model path has no file name: {}", model_path.display()))?;
    std::fs::create_dir_all(models_dir)
        .map_err(|e| format!("failed to create oMLX model dir {}: {e}", models_dir.display()))?;
    let target = models_dir.join(name);
    let canonical_model = model_path
        .canonicalize()
        .unwrap_or_else(|_| model_path.to_path_buf());

    match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_symlink() => {
            // 이미 올바른 곳을 가리키면 그대로, 깨졌거나 다른 곳이면 교체한다.
            if target.canonicalize().ok().as_ref() == Some(&canonical_model) {
                return Ok(target);
            }
            std::fs::remove_file(&target).map_err(|e| {
                format!("failed to replace stale model symlink {}: {e}", target.display())
            })?;
        }
        Ok(_) => {
            // 사용자가 직접 둔 실제 디렉터리/파일은 검증만 하고 존중한다.
            return Ok(target);
        }
        Err(_) => {}
    }

    std::os::unix::fs::symlink(&canonical_model, &target).map_err(|e| {
        format!(
            "failed to link model {} -> {}: {e}",
            target.display(),
            canonical_model.display()
        )
    })?;
    info!(
        target: "process",
        "🔗 Linked oMLX model {} -> {}",
        target.display(),
        canonical_model.display()
    );
    Ok(target)
}

/// 슬롯의 자식이 이미 종료됐으면 슬롯을 비우고 false를 반환한다.
/// 죽은 자식을 running으로 보고하거나 재기동을 막지 않기 위함이다.
fn reap_if_dead(slot: &mut Option<ManagedProcess>) -> bool {
    let dead = match slot.as_mut() {
        None => return false,
        Some(proc) => match proc.child.try_wait() {
            Ok(Some(status)) => {
                warn!(
                    target: "process",
                    "⚠️ Managed process on port {} already exited: {:?}",
                    proc.port, status
                );
                true
            }
            Ok(None) => false,
            Err(e) => {
                warn!(target: "process", "⚠️ try_wait failed on port {}: {e}", proc.port);
                true
            }
        },
    };
    if dead {
        *slot = None;
        false
    } else {
        true
    }
}

/// TRELLIS 기동 전 경로 검증. 메인 모델을 내리기 전에 호출해야
/// 바이너리 누락 같은 설정 오류로 멀쩡한 main을 죽이지 않는다.
pub fn validate_trellis_paths(trellis_bin: &Path, work_dir: &Path) -> Result<(), String> {
    if !trellis_bin.is_file() {
        return Err(format!(
            "TRELLIS binary not found: {} (check [trellis] bin in config.toml)",
            trellis_bin.display()
        ));
    }
    if !work_dir.is_dir() {
        return Err(format!(
            "TRELLIS work_dir not found: {} (check [trellis] work_dir in config.toml)",
            work_dir.display()
        ));
    }
    Ok(())
}

/// TRELLIS 포트가 비어 있는지 확인한다. 남의 프로세스가 점유 중이면
/// 자식은 bind 실패로 죽는데 포트 접속만으로 READY로 오판해 거짓 성공이
/// 되므로, 스왑 전에 점유를 거부한다.
pub async fn check_trellis_port_free(port: u16) -> Result<(), String> {
    let addr: SocketAddr = format!("127.0.0.1:{}", port).parse().unwrap();
    if TcpStream::connect(addr).await.is_ok() {
        return Err(format!(
            "TRELLIS port {} is already in use by another process; not swapping",
            port
        ));
    }
    Ok(())
}

impl ProcessManager {
    pub fn new() -> Self {
        Self {
            main_proc: Arc::new(Mutex::new(None)),
            comfy_proc: Arc::new(Mutex::new(None)),
            trellis_proc: Arc::new(Mutex::new(None)),
        }
    }

    /// 포트가 열릴 때까지 비동기로 대기합니다 (Python의 wait_for_port() 대응)
    pub async fn wait_for_port(&self, port: u16, timeout_secs: f32) -> bool {
        let start = tokio::time::Instant::now();
        let timeout = Duration::from_secs_f32(timeout_secs);
        let addr: SocketAddr = format!("127.0.0.1:{}", port).parse().unwrap();

        while start.elapsed() < timeout {
            if TcpStream::connect(addr).await.is_ok() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    /// oMLX `/v1/models`에 대상 모델 id가 보일 때까지 대기합니다.
    /// 포트만 열리고 모델이 0개인 상태를 READY로 오판하지 않기 위함입니다.
    pub async fn wait_for_model(&self, port: u16, model_id: &str, timeout: Duration) -> bool {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let start = tokio::time::Instant::now();
        while start.elapsed() < timeout {
            let addr: SocketAddr = format!("127.0.0.1:{}", port).parse().unwrap();
            if let Ok(mut stream) = TcpStream::connect(addr).await {
                let req = format!(
                    "GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                );
                if stream.write_all(req.as_bytes()).await.is_ok() {
                    let mut buf = Vec::new();
                    let read = tokio::time::timeout(
                        Duration::from_secs(2),
                        stream.read_to_end(&mut buf),
                    )
                    .await;
                    if read.is_ok() {
                        let text = String::from_utf8_lossy(&buf);
                        if let Some(body) = text.split("\r\n\r\n").nth(1) {
                            if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
                                let found = v
                                    .get("data")
                                    .and_then(|d| d.as_array())
                                    .map(|arr| {
                                        arr.iter().any(|m| {
                                            m.get("id").and_then(|i| i.as_str()) == Some(model_id)
                                        })
                                    })
                                    .unwrap_or(false);
                                if found {
                                    return true;
                                }
                            }
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        false
    }

    /// 포트가 완전히 닫힐 때까지 대기합니다 (Python의 wait_for_port_release() 대응)
    pub async fn wait_for_port_release(&self, port: u16, timeout_secs: f32) -> bool {
        let start = tokio::time::Instant::now();
        let timeout = Duration::from_secs_f32(timeout_secs);
        let addr: SocketAddr = format!("127.0.0.1:{}", port).parse().unwrap();

        while start.elapsed() < timeout {
            if TcpStream::connect(addr).await.is_err() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    }

    /// 프로세스 그룹에 SIGTERM을 전송하고, 필요 시 SIGKILL로 확실하게 Metal 메모리를 반환합니다.
    pub async fn terminate_process(proc_opt: &mut Option<ManagedProcess>) {
        if let Some(mut proc) = proc_opt.take() {
            let pid = proc.child.id().unwrap_or(0) as i32;
            let pgid = proc.pgid;
            info!(target: "process", "🛑 Terminating process group pgid={} (port={})", pgid, proc.port);

            // 1. SIGTERM 전송
            let _ = signal::killpg(Pid::from_raw(pgid), Signal::SIGTERM);

            // 2. 최대 3초간 종료 대기
            let wait_future = proc.child.wait();
            match tokio::time::timeout(Duration::from_secs(3), wait_future).await {
                Ok(Ok(status)) => {
                    info!(target: "process", "✔ Process PID={} exited normally: {:?}", pid, status);
                }
                _ => {
                    // 타임아웃 시 SIGKILL 강제 종료
                    warn!(target: "process", "⚠️ Force killing process group pgid={}", pgid);
                    let _ = signal::killpg(Pid::from_raw(pgid), Signal::SIGKILL);
                    let _ = proc.child.wait().await;
                }
            }
        }
    }

    /// Main 모델 기동 (mlx_vlm + MTP 또는 mlx_dspark + DFlash2 선택 지원)
    pub async fn start_main(
        &self,
        python_bin: &Path,
        backend: &str,
        model_path: &Path,
        mtp_path: Option<&Path>,
        port: u16,
        prefill_step_size: &str,
        thinking_budget: &str,
        log_dir: &Path,
    ) -> Result<(), String> {
        let mut lock = self.main_proc.lock().await;
        if reap_if_dead(&mut lock) {
            return Ok(()); // 이미 실행 중 (죽은 자식은 슬롯에서 제거됨)
        }

        self.wait_for_port_release(port, 5.0).await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        info!(
            target: "process",
            "🚀 Starting Main Model ({:?}) via {} on port {}...",
            model_path.file_name().unwrap_or_default(),
            backend,
            port
        );

        // 로그 디렉토리 및 파일 설정
        let _ = std::fs::create_dir_all(log_dir);
        let out_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_dir.join("main.log"))
            .map_err(|e| e.to_string())?;
        let err_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_dir.join("main.error.log"))
            .map_err(|e| e.to_string())?;

        let mut cmd = Command::new(python_bin);
        if backend == "omlx" {
            let omlx_base_dir = log_dir.join("omlx");
            let omlx_models_dir = log_dir.join("omlx-models");
            let omlx_cache_dir = log_dir.join("omlx-cache");
            let _ = std::fs::create_dir_all(&omlx_base_dir);
            let _ = std::fs::create_dir_all(&omlx_cache_dir);
            // 신규 설치에서도 모델이 보이도록 링크를 보장한다 (없으면 명확히 실패).
            ensure_omlx_model_link(&omlx_models_dir, model_path)?;
            cmd.arg("serve")
                .arg("--model-dir")
                .arg(&omlx_models_dir)
                .arg("--base-path")
                .arg(&omlx_base_dir)
                .arg("--host")
                .arg("127.0.0.1")
                .arg("--port")
                .arg(port.to_string())
                .arg("--max-concurrent-requests")
                .arg("1")
                .arg("--memory-guard")
                .arg("aggressive")
                .arg("--paged-ssd-cache-dir")
                .arg(&omlx_cache_dir)
                .arg("--log-level")
                .arg("info")
                .arg("--headless");
        } else {
            cmd.arg("-m")
                .arg("mlx_vlm.server")
                .arg("--model")
                .arg(model_path)
                .arg("--port")
                .arg(port.to_string())
                .arg("--host")
                .arg("127.0.0.1")
                .arg("--prefill-step-size")
                .arg(prefill_step_size)
                .arg("--max-tokens")
                .arg("12288");

            if !thinking_budget.trim().is_empty() && thinking_budget != "0" && thinking_budget != "off" {
                info!(target: "process", "🧠 Thinking Budget Cap Applied: {} tokens", thinking_budget);
                cmd.arg("--thinking-budget").arg(thinking_budget);
            }

            if let Some(mtp) = mtp_path {
                if mtp.exists() {
                    info!(target: "process", "⚡ Speculative Decoding Enabled: {:?}", mtp.file_name().unwrap_or_default());
                    cmd.arg("--draft-model").arg(mtp);
                }
            }
        }

        cmd.stdout(out_file)
            .stderr(err_file);

        // 새 프로세스 세션/그룹 생성 (Python의 preexec_fn=os.setsid)
        unsafe {
            cmd.pre_exec(|| {
                nix::unistd::setsid().map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
                Ok(())
            });
        }

        let child = cmd.spawn().map_err(|e| format!("Failed to spawn main model: {}", e))?;
        let pid = child.id().unwrap_or(0) as i32;

        *lock = Some(ManagedProcess {
            child,
            pgid: pid, // setsid로 인해 pid가 pgid가 됩니다
            port,
            preload: None,
        });

        drop(lock);

        let timeout_secs = if backend == "omlx" { 60.0 } else { 30.0 };
        let deadline = tokio::time::Instant::now() + Duration::from_secs_f32(timeout_secs);
        let port_ready = self.wait_for_port(port, timeout_secs).await;
        // oMLX는 포트 오픈만으로 READY가 아니다: 대상 모델이 목록에 보여야 한다.
        let ready = if port_ready && backend == "omlx" {
            let model_id = model_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            self.wait_for_model(port, model_id, remaining).await
        } else {
            port_ready
        };
        if ready {
            info!(target: "process", "✔ Main model is READY on port {}", port);
            Ok(())
        } else {
            // 타임아웃한 자식을 슬롯에 남기면 다음 start가 "이미 실행 중"으로
            // 오판하므로 정리하고 실패를 반환한다.
            Self::terminate_if_pid(&self.main_proc, pid).await;
            Err(format!(
                "Main model timed out waiting for {} on port {}",
                if backend == "omlx" { "model to appear in /v1/models" } else { "port" },
                port
            ))
        }
    }

    /// 기동 타임아웃 시 방금 띄운 자식만 정리한다 (그 사이 교체된 프로세스는 건드리지 않음).
    async fn terminate_if_pid(slot: &Arc<Mutex<Option<ManagedProcess>>>, pid: i32) {
        let mut lock = slot.lock().await;
        let matches = lock
            .as_ref()
            .map(|p| p.child.id() == Some(pid as u32))
            .unwrap_or(false);
        if matches {
            Self::terminate_process(&mut *lock).await;
        }
    }

    /// Main 모델 중지
    pub async fn stop_main(&self) {
        let mut lock = self.main_proc.lock().await;
        Self::terminate_process(&mut *lock).await;
    }

    /// 🩹 [Self-Heal] Main 모델 재시작 (크래시/다운 시 기존 슬롯 정리 후 새로 기동)
    pub async fn restart_main(
        &self,
        python_bin: &Path,
        backend: &str,
        model_path: &Path,
        mtp_path: Option<&Path>,
        port: u16,
        prefill_step_size: &str,
        thinking_budget: &str,
        log_dir: &Path,
    ) -> Result<(), String> {
        self.stop_main().await;
        self.start_main(python_bin, backend, model_path, mtp_path, port, prefill_step_size, thinking_budget, log_dir).await
    }

    /// ComfyUI 백엔드 기동
    pub async fn start_comfy(
        &self,
        python_bin: &Path,
        main_py: &Path,
        port: u16,
        input_dir: &Path,
        output_dir: &Path,
        log_dir: &Path,
    ) -> Result<(), String> {
        let mut lock = self.comfy_proc.lock().await;
        if reap_if_dead(&mut lock) {
            return Ok(());
        }

        self.wait_for_port_release(port, 5.0).await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        info!(target: "process", "🎨 Starting ComfyUI Backend on port {}...", port);

        let _ = std::fs::create_dir_all(log_dir);
        let out_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_dir.join("comfyui.log"))
            .map_err(|e| e.to_string())?;
        let err_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_dir.join("comfyui.error.log"))
            .map_err(|e| e.to_string())?;

        let mut cmd = Command::new(python_bin);
        cmd.arg(main_py)
            .arg("--listen")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .arg("--input-directory")
            .arg(input_dir)
            .arg("--output-directory")
            .arg(output_dir)
            .stdout(out_file)
            .stderr(err_file);

        unsafe {
            cmd.pre_exec(|| {
                nix::unistd::setsid().map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
                Ok(())
            });
        }

        let child = cmd.spawn().map_err(|e| format!("Failed to spawn ComfyUI: {}", e))?;
        let pid = child.id().unwrap_or(0) as i32;

        *lock = Some(ManagedProcess {
            child,
            pgid: pid,
            port,
            preload: None,
        });

        drop(lock);

        if self.wait_for_port(port, 40.0).await {
            info!(target: "process", "✔ ComfyUI backend is READY on port {}", port);
            Ok(())
        } else {
            Self::terminate_if_pid(&self.comfy_proc, pid).await;
            Err(format!("ComfyUI backend timed out waiting for port {}", port))
        }
    }

    /// ComfyUI 백엔드 중지 (Metal VRAM 즉각 반환)
    pub async fn stop_comfy(&self) {
        let mut lock = self.comfy_proc.lock().await;
        Self::terminate_process(&mut *lock).await;
    }

    /// TRELLIS.2 3D Web UI 기동 (백그라운드 모델 프리로드 포함)
    pub async fn start_trellis(
        &self,
        trellis_bin: &Path,
        work_dir: &Path,
        port: u16,
        preload: &str,
        swapper_port: u16,
        log_dir: &Path,
    ) -> Result<(), String> {
        let mut lock = self.trellis_proc.lock().await;
        if reap_if_dead(&mut lock) {
            return Ok(());
        }

        validate_trellis_paths(trellis_bin, work_dir)?;

        // 포트가 안 풀리면 남의 프로세스 점유다. 무시하고 spawn하면 자식은
        // bind 실패로 죽고 포트 접속 성공만으로 거짓 READY가 된다.
        if !self.wait_for_port_release(port, 5.0).await {
            return Err(format!(
                "TRELLIS port {} is already in use by another process; not starting",
                port
            ));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;

        info!(
            target: "process",
            "🧊 Starting TRELLIS.2 Web UI on port {} (preload={:?})...",
            port, preload
        );

        let _ = std::fs::create_dir_all(log_dir);
        let out_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_dir.join("trellis.log"))
            .map_err(|e| e.to_string())?;
        let err_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_dir.join("trellis.error.log"))
            .map_err(|e| e.to_string())?;

        // 이전 실행이 남긴 stale busy 파일이 새 세션을 busy로 오판하지 않게 지운다.
        let _ = std::fs::remove_file(log_dir.join("trellis.busy"));

        let mut cmd = Command::new(trellis_bin);
        cmd.current_dir(work_dir)
            .arg("--port")
            .arg(port.to_string())
            .env("PYTHONUNBUFFERED", "1")
            .env("TRELLIS_PORT", port.to_string())
            .env("TRELLIS_BUSY_FILE", log_dir.join("trellis.busy"))
            .env("MLX_SWAPPER_URL", format!("http://127.0.0.1:{}", swapper_port))
            .stdout(out_file)
            .stderr(err_file);

        let preload_trimmed = preload.trim();
        if !preload_trimmed.is_empty() {
            cmd.arg("--preload")
                .arg(preload_trimmed)
                .env("TRELLIS_PRELOAD", preload_trimmed);
        }

        unsafe {
            cmd.pre_exec(|| {
                nix::unistd::setsid()
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
                Ok(())
            });
        }

        let child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn TRELLIS.2 Web UI: {}", e))?;
        let pid = child.id().unwrap_or(0) as i32;

        *lock = Some(ManagedProcess {
            child,
            pgid: pid,
            port,
            preload: Some(preload_trimmed.to_string()),
        });

        drop(lock);

        // 포트 접속 성공만으로는 부족하다: 남의 프로세스가 포트를 잡고 있으면
        // 우리 자식은 bind 실패로 죽어 있는데도 접속은 성공한다.
        // 대기 중 자식 사망을 감지하고, 포트 오픈 후에도 생존을 재확인한다.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let addr: SocketAddr = format!("127.0.0.1:{}", port).parse().unwrap();
        loop {
            if !self.is_trellis_child_alive(pid).await {
                return Err(
                    "TRELLIS.2 exited during startup (see trellis.error.log); \
                     the port may be held by another process"
                        .to_string(),
                );
            }
            if TcpStream::connect(addr).await.is_ok() {
                // bind 경합에서 진 자식이 뒤늦게 죽는 경우를 잡기 위한 짧은 정착 대기
                tokio::time::sleep(Duration::from_millis(300)).await;
                if self.is_trellis_child_alive(pid).await {
                    info!(target: "process", "✔ TRELLIS.2 Web UI is READY on port {}", port);
                    return Ok(());
                }
                return Err(
                    "TRELLIS.2 exited during startup (see trellis.error.log); \
                     the port may be held by another process"
                        .to_string(),
                );
            }
            if tokio::time::Instant::now() >= deadline {
                Self::terminate_if_pid(&self.trellis_proc, pid).await;
                return Err(format!("TRELLIS.2 Web UI timed out waiting for port {}", port));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// 슬롯의 자식이 지정 pid 그대로 살아있는지 확인한다 (죽었으면 슬롯 정리).
    async fn is_trellis_child_alive(&self, pid: i32) -> bool {
        let mut lock = self.trellis_proc.lock().await;
        let matches = lock
            .as_ref()
            .map(|p| p.child.id() == Some(pid as u32))
            .unwrap_or(false);
        matches && reap_if_dead(&mut lock)
    }

    /// TRELLIS.2 3D Web UI 중지 (Metal VRAM 즉각 반환)
    pub async fn stop_trellis(&self) {
        let mut lock = self.trellis_proc.lock().await;
        Self::terminate_process(&mut *lock).await;
    }

    /// 상태 조회 (죽은 자식은 슬롯에서 제거하고 false 보고)
    pub async fn is_main_running(&self) -> bool {
        reap_if_dead(&mut *self.main_proc.lock().await)
    }

    pub async fn is_comfy_running(&self) -> bool {
        reap_if_dead(&mut *self.comfy_proc.lock().await)
    }

    pub async fn is_trellis_running(&self) -> bool {
        reap_if_dead(&mut *self.trellis_proc.lock().await)
    }

    /// TRELLIS.2가 현재 실제 3D 생성 작업을 수행 중인지 확인한다.
    ///
    /// busy 파일 계약 (TRELLIS 쪽 구현과 공유):
    /// - 경로는 데몬이 `TRELLIS_BUSY_FILE` env로 전달한다 (기본 `<log_dir>/trellis.busy`).
    /// - 생성 중일 때만 파일이 존재해야 하고, 내용은 생성 프로세스 PID를
    ///   십진수 한 줄로 적는다. 생성이 끝나면 파일을 삭제한다.
    /// - 데몬은 파일이 존재하면 내용 해석 가능 여부와 무관하게 busy로 간주한다
    ///   (fail-safe). 형식이 어긋난 파일을 지우고 생성 중인 TRELLIS를 종료하는
    ///   쪽이 훨씬 위험하기 때문이다. stale 파일은 TRELLIS 재기동 시 지워지고,
    ///   TRELLIS가 실행 중이 아닐 때의 조회에서도 정리된다.
    pub async fn is_trellis_busy(&self, log_dir: &Path) -> bool {
        let busy_path = log_dir.join("trellis.busy");
        let running = {
            let mut lock = self.trellis_proc.lock().await;
            reap_if_dead(&mut lock)
        };
        if !running {
            let _ = std::fs::remove_file(&busy_path);
            return false;
        }
        match std::fs::read_to_string(&busy_path) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            // 읽을 수 없는 busy 파일도 busy로 간주한다 (fail-safe).
            Err(_) => true,
        }
    }

    /// 실행 중인 TRELLIS에 실제 적용된 preload 값.
    pub async fn get_trellis_preload(&self) -> Option<String> {
        let mut lock = self.trellis_proc.lock().await;
        if reap_if_dead(&mut lock) {
            lock.as_ref().and_then(|p| p.preload.clone())
        } else {
            None
        }
    }

    pub async fn get_main_pid(&self) -> Option<u32> {
        let mut lock = self.main_proc.lock().await;
        if reap_if_dead(&mut lock) {
            lock.as_ref().and_then(|p| p.child.id())
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mlx-process-test-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_ensure_omlx_model_link_creates_symlink() {
        let root = temp_dir("link");
        let model = root.join("Qwen4-35B-A3B-oQ4e-mtp");
        std::fs::create_dir_all(&model).unwrap();
        let models_dir = root.join("omlx-models");

        let target = ensure_omlx_model_link(&models_dir, &model).unwrap();
        assert_eq!(target, models_dir.join("Qwen4-35B-A3B-oQ4e-mtp"));
        assert_eq!(
            target.canonicalize().unwrap(),
            model.canonicalize().unwrap()
        );
        // 멱등: 다시 호출해도 그대로
        assert_eq!(ensure_omlx_model_link(&models_dir, &model).unwrap(), target);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_ensure_omlx_model_link_missing_model_errors() {
        let root = temp_dir("missing");
        let err = ensure_omlx_model_link(&root.join("omlx-models"), &root.join("no-such-model"))
            .unwrap_err();
        assert!(err.contains("does not exist"), "unexpected error: {err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_ensure_omlx_model_link_replaces_broken_symlink() {
        let root = temp_dir("broken");
        let model = root.join("ModelA");
        std::fs::create_dir_all(&model).unwrap();
        let models_dir = root.join("omlx-models");
        std::fs::create_dir_all(&models_dir).unwrap();
        std::os::unix::fs::symlink(root.join("gone"), models_dir.join("ModelA")).unwrap();

        let target = ensure_omlx_model_link(&models_dir, &model).unwrap();
        assert_eq!(target.canonicalize().unwrap(), model.canonicalize().unwrap());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_dead_child_reaped_and_not_reported_running() {
        let pm = ProcessManager::new();
        let child = Command::new("true").spawn().unwrap();
        let pid = child.id().unwrap() as i32;
        *pm.main_proc.lock().await = Some(ManagedProcess {
            child,
            pgid: pid,
            port: 0,
            preload: None,
        });
        // 자식 종료 대기
        for _ in 0..50 {
            if !pm.is_main_running().await {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!pm.is_main_running().await, "dead child must not report running");
        assert!(pm.main_proc.lock().await.is_none(), "slot must be cleared");
        assert_eq!(pm.get_main_pid().await, None);
    }

    #[test]
    fn test_validate_trellis_paths() {
        let root = temp_dir("trellis-paths");
        let bin = root.join("trellis-silicon-web");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        assert!(validate_trellis_paths(&bin, &root).is_ok());
        assert!(validate_trellis_paths(&root.join("nope"), &root).is_err());
        assert!(validate_trellis_paths(&bin, &root.join("nope")).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_check_trellis_port_free_rejects_occupied() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(check_trellis_port_free(port).await.is_err());
        drop(listener);
        // 해제 직후에는 병렬 테스트가 같은 임시 포트를 재사용할 수 있어 재시도한다.
        let mut free = false;
        for _ in 0..50 {
            if check_trellis_port_free(port).await.is_ok() {
                free = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(free, "released port must eventually report free");
    }

    fn write_executable(path: &Path, content: &str) {
        std::fs::write(path, content).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[tokio::test]
    async fn test_start_trellis_child_death_is_failure_not_timeout() {
        // 자식이 즉시 죽으면 30초 타임아웃을 기다리지 않고 실패해야 한다.
        let root = temp_dir("trellis-death");
        let bin = root.join("trellis-silicon-web");
        write_executable(&bin, "#!/bin/sh\nexit 1\n");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let pm = ProcessManager::new();
        let started = tokio::time::Instant::now();
        let res = pm
            .start_trellis(&bin, &root, port, "512", 1234, &root)
            .await;
        assert!(res.is_err(), "dead child must be a failure: {res:?}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "must fail fast on child death, took {:?}",
            started.elapsed()
        );
        assert!(!pm.is_trellis_running().await);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_start_trellis_success_with_live_child() {
        let root = temp_dir("trellis-ok");
        let bin = root.join("trellis-silicon-web");
        write_executable(
            &bin,
            "#!/usr/bin/env python3\n\
             import os, socket, time\n\
             s = socket.socket()\n\
             s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n\
             s.bind(('127.0.0.1', int(os.environ['TRELLIS_PORT'])))\n\
             s.listen(5)\n\
             while True:\n\
             \x20   conn, _ = s.accept()\n\
             \x20   conn.close()\n",
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let pm = ProcessManager::new();
        pm.start_trellis(&bin, &root, port, "512", 1234, &root)
            .await
            .expect("live child binding the port must succeed");
        assert!(pm.is_trellis_running().await);
        pm.stop_trellis().await;
        assert!(!pm.is_trellis_running().await);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_trellis_busy_file_is_fail_safe() {
        let root = temp_dir("trellis-busy");
        let pm = ProcessManager::new();
        // 살아있는 가짜 TRELLIS 자식 (sleep). 실제 기동과 동일하게 setsid로
        // 띄워야 stop_trellis의 killpg가 자식 그룹에만 닿는다.
        let mut cmd = Command::new("sleep");
        cmd.arg("30");
        unsafe {
            cmd.pre_exec(|| {
                nix::unistd::setsid()
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        let pid = child.id().unwrap() as i32;
        *pm.trellis_proc.lock().await = Some(ManagedProcess {
            child,
            pgid: pid,
            port: 0,
            preload: Some("512".to_string()),
        });
        assert_eq!(pm.get_trellis_preload().await.as_deref(), Some("512"));

        // 파일 없음 → not busy
        assert!(!pm.is_trellis_busy(&root).await);
        // 정상 PID 내용 → busy
        std::fs::write(root.join("trellis.busy"), format!("{pid}\n")).unwrap();
        assert!(pm.is_trellis_busy(&root).await);
        // 다른 PID(워커 프로세스일 수 있음) → busy로 간주
        std::fs::write(root.join("trellis.busy"), "999999\n").unwrap();
        assert!(pm.is_trellis_busy(&root).await);
        // 해석 불가 내용 → 파일을 지우지 않고 busy로 간주 (fail-safe)
        std::fs::write(root.join("trellis.busy"), "garbage").unwrap();
        assert!(pm.is_trellis_busy(&root).await);
        assert!(root.join("trellis.busy").exists(), "busy file must not be deleted");

        pm.stop_trellis().await;
        // 실행 중이 아니면 stale 파일을 정리하고 not busy
        assert!(!pm.is_trellis_busy(&root).await);
        assert!(!root.join("trellis.busy").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn test_wait_for_model_requires_model_in_list() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // /v1/models에 빈 목록만 주는 가짜 서버 → READY 아님
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"object":"list","data":[]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let pm = ProcessManager::new();
        assert!(
            !pm.wait_for_model(port, "Qwen4-35B-A3B-oQ4e-mtp", Duration::from_millis(600))
                .await,
            "empty model list must not be READY"
        );
        server.abort();

        // 대상 모델이 있는 목록 → READY
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"object":"list","data":[{"id":"Qwen4-35B-A3B-oQ4e-mtp"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        assert!(
            pm.wait_for_model(port, "Qwen4-35B-A3B-oQ4e-mtp", Duration::from_secs(2))
                .await
        );
        server.abort();
    }
}
