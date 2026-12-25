use tauri::{
    image::Image,
    Manager,
    menu::{MenuBuilder, MenuItemBuilder},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    WebviewUrl,
    webview::WebviewWindowBuilder,
    PhysicalPosition, Position, WindowEvent, WebviewWindow,
};
use std::sync::{Arc, Mutex};
use std::process::Command;
use std::time::Duration;

// Embed the tray icon (PNG) at compile time. 64px source stays crisp when
// macOS scales it to the ~22pt menu bar height on Retina displays.
const TRAY_ICON_BYTES: &[u8] = include_bytes!("../icons/tray-64.png");

const DAEMON_BASE: &str = "http://127.0.0.1:1234";
const POPUP_LABEL: &str = "popup";
const POPUP_WIDTH: f64 = 360.0;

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

/// Dashboard payload consumed by the popup frontend (desktop/web/src/api.ts).
#[derive(Debug, Clone, serde::Serialize)]
pub struct Dashboard {
    pub running: bool,
    pub active_model: String,
    pub main_running: bool,
    pub compact_running: bool,
    pub trellis_running: bool,
    pub trellis_url: String,
    pub is_locked: bool,
    pub memory_used_gb: f64,
    pub memory_total_gb: f64,
    pub used_pct: u64,
    pub pressure_status: String,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub requests: u64,
    pub swaps: u64,
    pub plugins: PluginStates,
    pub daemon_pid: Option<u32>,
    pub daemon_ram_mb: Option<u64>,
}

impl Default for Dashboard {
    fn default() -> Self {
        Self {
            running: false,
            active_model: String::new(),
            main_running: false,
            compact_running: false,
            trellis_running: false,
            trellis_url: "http://127.0.0.1:7860".to_string(),
            is_locked: false,
            memory_used_gb: 0.0,
            memory_total_gb: 0.0,
            used_pct: 0,
            pressure_status: "normal".to_string(),
            tokens_in: 0,
            tokens_out: 0,
            requests: 0,
            swaps: 0,
            plugins: PluginStates::default(),
            daemon_pid: None,
            daemon_ram_mb: None,
        }
    }
}

fn http_client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap_or_default()
}

pub fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    log::info!("Setting up tray icon...");

    let status_item = MenuItemBuilder::with_id("status", "Status: Checking...")
        .enabled(false)
        .build(app)?;

    let model_item = MenuItemBuilder::with_id("model", "Model: --")
        .enabled(false)
        .build(app)?;

    let memory_item = MenuItemBuilder::with_id("memory", "Memory: --")
        .enabled(false)
        .build(app)?;

    let stats_item = MenuItemBuilder::with_id("stats", "Tokens: -- | Swaps: --")
        .enabled(false)
        .build(app)?;

    let restart_item = MenuItemBuilder::with_id("restart", "Restart Daemon")
        .build(app)?;

    let quit_item = MenuItemBuilder::with_id("quit", "Quit")
        .build(app)?;

    let menu = MenuBuilder::new(app)
        .item(&status_item)
        .item(&model_item)
        .item(&memory_item)
        .separator()
        .item(&stats_item)
        .separator()
        .item(&restart_item)
        .item(&quit_item)
        .build()?;

    let icon = Image::from_bytes(TRAY_ICON_BYTES)?;

    // Hidden popup window, shown when the tray icon is clicked.
    let popup = WebviewWindowBuilder::new(app, POPUP_LABEL, WebviewUrl::App("index.html".into()))
        .title("mlx-swapper")
        .inner_size(POPUP_WIDTH, 520.0)
        .resizable(false)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible(false)
        .build()?;

    // Hide the popup whenever it loses focus (click outside = dismiss).
    let popup_for_event = popup.clone();
    popup.on_window_event(move |event| {
        if let WindowEvent::Focused(false) = event {
            let _ = popup_for_event.hide();
        }
    });

    let popup_for_tray = popup.clone();
    let _tray = TrayIconBuilder::new()
        // Template image: macOS recolours the monochrome glyph to match the
        // menu bar appearance (black on light, white on dark) automatically.
        .icon_templated(icon)
        .tooltip("mlx-swapper")
        .menu(&menu)
        // 좌클릭에서는 메뉴를 띄우지 않는다(기본값 true면 메뉴가 클릭을 가로채
        // 대시보드 팝업이 영영 안 뜬다). 좌클릭 -> on_tray_icon_event -> 팝업,
        // 우클릭 -> 메뉴(show_menu_on_right_click 기본 true).
        .show_menu_on_left_click(false)
        .on_tray_icon_event(move |_tray, event| {
            if let TrayIconEvent::Click {
                rect,
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_popup(&popup_for_tray, rect);
            }
        })
        .on_menu_event(|_app, event| {
            match event.id().0.as_str() {
                "restart" => {
                    if let Err(e) = restart_daemon_internal() {
                        log::error!("daemon restart failed: {e}");
                    }
                }
                "quit" => {
                    std::process::exit(0);
                }
                _ => {}
            }
        })
        .build(app)?;

    log::info!("Tray icon created successfully");

    // Start polling thread to keep the tray menu items up to date.
    let status_arc = Arc::new(Mutex::new(Dashboard::default()));
    spawn_status_poller(
        status_arc,
        status_item.clone(),
        model_item.clone(),
        memory_item.clone(),
        stats_item.clone(),
    );

    Ok(())
}

/// Show/hide the popup, anchored below the tray icon.
fn toggle_popup(popup: &WebviewWindow, rect: tauri::Rect) {
    let visible = popup.is_visible().unwrap_or(false);
    if visible {
        let _ = popup.hide();
        return;
    }

    // Normalize rect to physical pixels (as f64).
    let scale = popup.scale_factor().unwrap_or(1.0);
    let (pos_x, pos_y) = match rect.position {
        tauri::Position::Physical(p) => (p.x as f64, p.y as f64),
        tauri::Position::Logical(l) => {
            let p = l.to_physical(scale);
            (p.x, p.y)
        }
    };
    let (size_w, size_h) = match rect.size {
        tauri::Size::Physical(s) => (s.width as f64, s.height as f64),
        tauri::Size::Logical(s) => {
            let s = s.to_physical(scale);
            (s.width, s.height)
        }
    };

    // Center the popup horizontally under the tray icon, clamped to the screen.
    let x = pos_x + (size_w / 2.0) - (POPUP_WIDTH / 2.0);
    let x = x.max(8.0);
    let y = pos_y + size_h + 4.0;

    let _ = popup.set_position(Position::Physical(PhysicalPosition::new(x as i32, y as i32)));
    let _ = popup.show();
    let _ = popup.set_focus();
}

fn spawn_status_poller(
    status: Arc<Mutex<Dashboard>>,
    status_item: tauri::menu::MenuItem<tauri::Wry>,
    model_item: tauri::menu::MenuItem<tauri::Wry>,
    memory_item: tauri::menu::MenuItem<tauri::Wry>,
    stats_item: tauri::menu::MenuItem<tauri::Wry>,
) {
    std::thread::spawn(move || {
        let client = http_client();
        loop {
            let mut dash = Dashboard::default();

            if let Ok(resp) = client.get(format!("{DAEMON_BASE}/v1/system/stats")).send() {
                if let Ok(json) = resp.json::<serde_json::Value>() {
                    dash.running = true;
                    dash.active_model = json["active_model"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    dash.main_running = json["main_running"].as_bool().unwrap_or(false);
                    dash.compact_running = json["compact_running"].as_bool().unwrap_or(false);
                    dash.is_locked = json["is_locked"].as_bool().unwrap_or(false);

                    if let Some(mem) = json["system_memory"].as_object() {
                        dash.memory_used_gb = mem["used_gb"].as_f64().unwrap_or(0.0);
                        dash.memory_total_gb = mem["total_gb"].as_f64().unwrap_or(0.0);
                        dash.used_pct = mem["used_pct"].as_u64().unwrap_or(0);
                        dash.pressure_status = mem["pressure_status"]
                            .as_str()
                            .unwrap_or("normal")
                            .to_string();
                    }
                    if let Some(tokens) = json["tokens"].as_object() {
                        dash.tokens_in = tokens["in"].as_u64().unwrap_or(0);
                        dash.tokens_out = tokens["out"].as_u64().unwrap_or(0);
                        dash.requests = tokens["requests"].as_u64().unwrap_or(0);
                        dash.swaps = tokens["swaps"].as_u64().unwrap_or(0);
                    }
                    if let Some(daemon) = json["daemon"].as_object() {
                        dash.daemon_pid = daemon["pid"].as_u64().map(|p| p as u32);
                        dash.daemon_ram_mb = daemon["ram_mb"].as_u64();
                    }
                    if let Some(plugins) = json["plugins"].as_object() {
                        dash.plugins = PluginStates {
                            tool_guard: plugins["tool_guard"].as_bool().unwrap_or(true),
                            anti_loop: plugins["anti_loop"].as_bool().unwrap_or(true),
                            compaction: plugins["compaction"].as_bool().unwrap_or(true),
                            thinking: plugins["thinking"].as_bool().unwrap_or(true),
                        };
                    }
                }
            }

            // Update the tray menu labels.
            let status_text = if dash.running { "Status: Online" } else { "Status: Offline" };
            let model_text = if dash.active_model.is_empty() {
                "Model: --".to_string()
            } else {
                format!("Model: {}", dash.active_model)
            };
            let memory_text = format!(
                "Memory: {:.1}/{:.1} GB ({}%)",
                dash.memory_used_gb, dash.memory_total_gb, dash.used_pct
            );
            let stats_text = format!(
                "Tokens: {} in / {} out | Swaps: {}",
                dash.tokens_in, dash.tokens_out, dash.swaps
            );

            let _ = status_item.set_text(status_text);
            let _ = model_item.set_text(model_text);
            let _ = memory_item.set_text(memory_text);
            let _ = stats_item.set_text(stats_text);

            if let Ok(mut current) = status.lock() {
                *current = dash;
            }

            std::thread::sleep(Duration::from_secs(2));
        }
    });
}

/// Restart the daemon, preferring launchd over ad-hoc process killing.
///
/// Primary: `launchctl kickstart -k gui/<uid>/ai.mlx.server` — launchd (which
/// owns the KeepAlive service) kills and restarts the daemon for us, so the
/// tray app never needs to know the daemon's pid.
///
/// Fallback (service not registered with launchd, e.g. manually started
/// daemon): read `daemon.pid` from the daemon's own stats endpoint, verify the
/// pid really is the installed `~/.mlx-server/bin/mlx-swapper` binary before
/// killing it (never kill an unrelated process), send SIGTERM, and respawn the
/// binary directly if launchd does not bring it back.
///
/// No `pkill -f`/`pkill -x` patterns: those also match this tray app (its
/// process name used to collide with the daemon's).
fn restart_daemon_internal() -> Result<(), String> {
    let uid = current_uid()?;
    let service = format!("gui/{uid}/ai.mlx.server");

    let out = Command::new("launchctl")
        .args(["kickstart", "-k", &service])
        .output()
        .map_err(|e| format!("failed to run launchctl: {e}"))?;

    if out.status.success() {
        log::info!("daemon restarted via launchctl kickstart ({service})");
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&out.stderr);
    log::warn!(
        "launchctl kickstart failed ({})",
        stderr.trim().lines().next().unwrap_or("unknown error")
    );

    // Fallback: verified-pid SIGTERM + respawn.
    let pid = fetch_daemon_pid()?;
    verify_daemon_pid(pid)?;

    let kill = Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .output()
        .map_err(|e| format!("failed to send SIGTERM to pid {pid}: {e}"))?;
    if !kill.status.success() {
        let msg = String::from_utf8_lossy(&kill.stderr);
        return Err(format!(
            "kill -TERM {pid} failed: {}",
            msg.trim().lines().next().unwrap_or("unknown error")
        ));
    }

    // Give launchd KeepAlive a chance to respawn it; if not, spawn directly.
    for _ in 0..10 {
        std::thread::sleep(Duration::from_millis(500));
        if fetch_daemon_pid().is_ok() {
            log::info!("daemon came back with a new pid (launchd KeepAlive)");
            return Ok(());
        }
    }

    spawn_installed_daemon()?;
    Ok(())
}

fn current_uid() -> Result<u32, String> {
    let out = Command::new("id")
        .arg("-u")
        .output()
        .map_err(|e| format!("failed to run `id -u`: {e}"))?;
    if !out.status.success() {
        return Err("`id -u` failed".to_string());
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u32>()
        .map_err(|e| format!("unexpected `id -u` output: {e}"))
}

/// Ask the running daemon for its own pid via the stats endpoint.
fn fetch_daemon_pid() -> Result<u32, String> {
    let client = http_client();
    let resp = client
        .get(format!("{DAEMON_BASE}/v1/system/stats"))
        .send()
        .map_err(|e| format!("daemon stats unreachable: {e}"))?;
    let json: serde_json::Value = resp
        .json()
        .map_err(|e| format!("daemon stats returned invalid JSON: {e}"))?;
    json["daemon"]["pid"]
        .as_u64()
        .map(|p| p as u32)
        .ok_or_else(|| "daemon stats missing daemon.pid".to_string())
}

/// Confirm `pid` is really the installed mlx-swapper binary before killing it.
fn verify_daemon_pid(pid: u32) -> Result<(), String> {
    let out = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .output()
        .map_err(|e| format!("failed to run `ps -p {pid}`: {e}"))?;
    if !out.status.success() {
        return Err(format!("pid {pid} does not exist"));
    }
    let exe = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let expected = installed_daemon_path();
    if exe != expected {
        return Err(format!(
            "pid {pid} is not the installed daemon (executable `{exe}`, expected `{expected}`); refusing to kill it"
        ));
    }
    Ok(())
}

fn installed_daemon_path() -> String {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/nonexistent".to_string());
    format!("{home}/.mlx-server/bin/mlx-swapper")
}

fn spawn_installed_daemon() -> Result<(), String> {
    let path = installed_daemon_path();
    if !std::path::Path::new(&path).exists() {
        return Err(format!(
            "daemon did not come back and `{path}` does not exist; install it first (install.sh)"
        ));
    }
    Command::new(&path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to spawn `{path}`: {e}"))?;
    log::info!("daemon respawned directly from {path}");
    Ok(())
}

// ---------------------------------------------------------------------------
// Tauri commands (invoked by the popup frontend)
// ---------------------------------------------------------------------------

/// Full dashboard snapshot for the popup UI.
#[tauri::command]
pub fn get_dashboard() -> Dashboard {
    let client = http_client();
    let Ok(resp) = client.get(format!("{DAEMON_BASE}/v1/system/stats")).send() else {
        return Dashboard::default();
    };
    let Ok(json) = resp.json::<serde_json::Value>() else {
        return Dashboard::default();
    };

    let mut dash = Dashboard::default();
    dash.running = true;
    dash.active_model = json["active_model"].as_str().unwrap_or("").to_string();
    dash.main_running = json["main_running"].as_bool().unwrap_or(false);
    dash.compact_running = json["compact_running"].as_bool().unwrap_or(false);
    dash.trellis_running = json["trellis_running"].as_bool().unwrap_or(false);
    dash.trellis_url = json["trellis_url"]
        .as_str()
        .unwrap_or("http://127.0.0.1:7860")
        .to_string();
    dash.is_locked = json["is_locked"].as_bool().unwrap_or(false);

    if let Some(mem) = json["system_memory"].as_object() {
        dash.memory_used_gb = mem["used_gb"].as_f64().unwrap_or(0.0);
        dash.memory_total_gb = mem["total_gb"].as_f64().unwrap_or(0.0);
        dash.used_pct = mem["used_pct"].as_u64().unwrap_or(0);
        dash.pressure_status = mem["pressure_status"].as_str().unwrap_or("normal").to_string();
    }
    if let Some(tokens) = json["tokens"].as_object() {
        dash.tokens_in = tokens["in"].as_u64().unwrap_or(0);
        dash.tokens_out = tokens["out"].as_u64().unwrap_or(0);
        dash.requests = tokens["requests"].as_u64().unwrap_or(0);
        dash.swaps = tokens["swaps"].as_u64().unwrap_or(0);
    }
    if let Some(daemon) = json["daemon"].as_object() {
        dash.daemon_pid = daemon["pid"].as_u64().map(|p| p as u32);
        dash.daemon_ram_mb = daemon["ram_mb"].as_u64();
    }
    if let Some(plugins) = json["plugins"].as_object() {
        dash.plugins = PluginStates {
            tool_guard: plugins["tool_guard"].as_bool().unwrap_or(true),
            anti_loop: plugins["anti_loop"].as_bool().unwrap_or(true),
            compaction: plugins["compaction"].as_bool().unwrap_or(true),
            thinking: plugins["thinking"].as_bool().unwrap_or(true),
        };
    }
    dash
}

/// Toggle a behavior plugin on the daemon; returns the new plugin states.
#[tauri::command]
pub fn toggle_plugin(name: String, enabled: bool) -> Result<PluginStates, String> {
    let client = http_client();
    let resp = client
        .post(format!("{DAEMON_BASE}/v1/system/toggle-plugin"))
        .json(&serde_json::json!({ "plugin": name, "enabled": enabled }))
        .send()
        .map_err(|e| format!("daemon unreachable: {e}"))?;

    let json: serde_json::Value = resp
        .json()
        .map_err(|e| format!("bad response: {e}"))?;

    if json["status"].as_str() != Some("success") {
        let msg = json["message"].as_str().unwrap_or("toggle failed");
        return Err(msg.to_string());
    }

    let plugins = json["plugins"].as_object().ok_or("missing plugins in response")?;
    Ok(PluginStates {
        tool_guard: plugins["tool_guard"].as_bool().unwrap_or(true),
        anti_loop: plugins["anti_loop"].as_bool().unwrap_or(true),
        compaction: plugins["compaction"].as_bool().unwrap_or(true),
        thinking: plugins["thinking"].as_bool().unwrap_or(true),
    })
}

/// Hide the popup (used by the frontend for explicit close buttons).
#[tauri::command]
pub fn hide_popup(app: tauri::AppHandle) -> Result<(), String> {
    let popup = app
        .get_webview_window(POPUP_LABEL)
        .ok_or("popup window not found")?;
    popup.hide().map_err(|e| e.to_string())
}

/// Restart the daemon process.
#[tauri::command]
pub fn restart_swapper() -> Result<(), String> {
    restart_daemon_internal()
}

/// Swap out Main LLM, start TRELLIS.2 Web UI with 512 preload, and open it in browser.
#[tauri::command]
pub async fn start_trellis() -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(45))
            .build()
            .map_err(|e| format!("http client error: {e}"))?;
        let resp = client
            .post(format!("{DAEMON_BASE}/v1/trellis/start"))
            .json(&serde_json::json!({}))
            .send()
            .map_err(|e| format!("daemon unreachable: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(format!("TRELLIS start failed (HTTP {status}): {body}"));
        }
        let json: serde_json::Value = resp
            .json()
            .map_err(|e| format!("bad response: {e}"))?;
        let url = json["url"]
            .as_str()
            .unwrap_or("http://127.0.0.1:7860")
            .to_string();
        let _ = Command::new("open").arg(&url).spawn();
        Ok(url)
    })
    .await
    .map_err(|e| format!("task join error: {e}"))?
}

/// Stop TRELLIS.2 Web UI and restore Main LLM.
#[tauri::command]
pub async fn stop_trellis() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(|| {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|e| format!("http client error: {e}"))?;
        let resp = client
            .post(format!("{DAEMON_BASE}/v1/trellis/stop"))
            .json(&serde_json::json!({}))
            .send()
            .map_err(|e| format!("daemon unreachable: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().unwrap_or_default();
            return Err(format!("TRELLIS stop failed (HTTP {status}): {body}"));
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("task join error: {e}"))?
}

/// `http://127.0.0.1[:port][/path]` 형태만 허용한다.
/// 번들 UI에서만 호출되지만, 임의 URL(외부 사이트, `open`이 여는 다른
/// 스킴/앱)을 여는 통로가 되지 않도록 허용목록으로 제한한다.
fn is_loopback_http_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://127.0.0.1") else {
        return false;
    };
    if rest.is_empty() || rest.starts_with('/') {
        return true;
    }
    if let Some(after_colon) = rest.strip_prefix(':') {
        let port_len = after_colon
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .map(|c| c.len_utf8())
            .sum::<usize>();
        if port_len == 0 {
            return false;
        }
        let tail = &after_colon[port_len..];
        return tail.is_empty() || tail.starts_with('/');
    }
    false
}

/// Open a local URL in the user's default browser.
#[tauri::command]
pub fn open_url(url: String) -> Result<(), String> {
    if !is_loopback_http_url(&url) {
        return Err(format!("refusing to open non-loopback URL: {url}"));
    }
    Command::new("open")
        .arg(&url)
        .spawn()
        .map_err(|e| format!("failed to open {url}: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod open_url_tests {
    use super::is_loopback_http_url;

    #[test]
    fn allows_loopback_http() {
        assert!(is_loopback_http_url("http://127.0.0.1"));
        assert!(is_loopback_http_url("http://127.0.0.1:7860"));
        assert!(is_loopback_http_url("http://127.0.0.1:1234/dashboard/"));
        assert!(is_loopback_http_url("http://127.0.0.1/dashboard"));
    }

    #[test]
    fn rejects_everything_else() {
        assert!(!is_loopback_http_url("https://127.0.0.1:7860"));
        assert!(!is_loopback_http_url("http://127.0.0.1.evil.com"));
        assert!(!is_loopback_http_url("http://127.0.0.1@evil.com"));
        assert!(!is_loopback_http_url("http://127.0.0.1:7860@evil.com"));
        assert!(!is_loopback_http_url("http://localhost:7860"));
        assert!(!is_loopback_http_url("file:///etc/passwd"));
        assert!(!is_loopback_http_url("http://127.0.0.1:abc"));
        assert!(!is_loopback_http_url(""));
    }
}

// ---------------------------------------------------------------------------
// Idle auto-unload (daemon /v1/system/idle)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize)]
pub struct IdleState {
    pub enable: bool,
    pub timeout_secs: u64,
    pub check_interval_secs: u64,
    pub idle_secs: u64,
    pub main_running: bool,
}

fn parse_idle_state(json: &serde_json::Value) -> Result<IdleState, String> {
    Ok(IdleState {
        enable: json["enable"].as_bool().unwrap_or(false),
        timeout_secs: json["timeout_secs"].as_u64().unwrap_or(1800),
        check_interval_secs: json["check_interval_secs"].as_u64().unwrap_or(30),
        idle_secs: json["idle_secs"].as_u64().unwrap_or(0),
        main_running: json["main_running"].as_bool().unwrap_or(false),
    })
}

/// Current idle auto-unload state from the daemon.
#[tauri::command]
pub fn get_idle() -> Result<IdleState, String> {
    let client = http_client();
    let resp = client
        .get(format!("{DAEMON_BASE}/v1/system/idle"))
        .send()
        .map_err(|e| format!("daemon unreachable: {e}"))?;
    let json: serde_json::Value = resp
        .json()
        .map_err(|e| format!("bad response: {e}"))?;
    parse_idle_state(&json)
}

/// Toggle idle auto-unload on the daemon (runtime only; config.toml is the
/// persistent default and is restored on daemon restart).
#[tauri::command]
pub fn set_idle(enable: bool, timeout_secs: Option<u64>) -> Result<IdleState, String> {
    let client = http_client();
    let resp = client
        .post(format!("{DAEMON_BASE}/v1/system/idle"))
        .json(&serde_json::json!({
            "enable": enable,
            "timeout_secs": timeout_secs,
        }))
        .send()
        .map_err(|e| format!("daemon unreachable: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().unwrap_or_default();
        return Err(format!("idle update failed (HTTP {status}): {body}"));
    }
    let json: serde_json::Value = resp
        .json()
        .map_err(|e| format!("bad response: {e}"))?;
    parse_idle_state(&json)
}

// ---------------------------------------------------------------------------
// API token management (daemon endpoints are localhost-only)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize)]
pub struct TokenMeta {
    pub id: String,
    pub name: String,
    pub key_prefix: String,
    pub created_at: u64,
    pub last_used_at: Option<u64>,
}

/// List issued API tokens (plaintext keys are never stored, so not returned).
#[tauri::command]
pub fn list_tokens() -> Result<Vec<TokenMeta>, String> {
    let client = http_client();
    let resp = client
        .get(format!("{DAEMON_BASE}/v1/system/tokens"))
        .send()
        .map_err(|e| format!("daemon unreachable: {e}"))?;
    let json: serde_json::Value = resp
        .json()
        .map_err(|e| format!("bad response: {e}"))?;
    let arr = json["tokens"].as_array().ok_or("missing tokens")?;
    let mut out = Vec::with_capacity(arr.len());
    for t in arr {
        out.push(TokenMeta {
            id: t["id"].as_str().unwrap_or("").to_string(),
            name: t["name"].as_str().unwrap_or("").to_string(),
            key_prefix: t["key_prefix"].as_str().unwrap_or("").to_string(),
            created_at: t["created_at"].as_u64().unwrap_or(0),
            last_used_at: t["last_used_at"].as_u64(),
        });
    }
    Ok(out)
}

/// Issue a new API token. The plaintext key is returned exactly once.
#[tauri::command]
pub fn issue_token(name: String) -> Result<(TokenMeta, String), String> {
    let client = http_client();
    let resp = client
        .post(format!("{DAEMON_BASE}/v1/system/tokens"))
        .json(&serde_json::json!({ "name": name }))
        .send()
        .map_err(|e| format!("daemon unreachable: {e}"))?;
    let json: serde_json::Value = resp
        .json()
        .map_err(|e| format!("bad response: {e}"))?;
    if json["status"].as_str() != Some("success") {
        let msg = json["message"].as_str().unwrap_or("issue failed");
        return Err(msg.to_string());
    }
    let plain = json["token"].as_str().ok_or("missing token")?.to_string();
    let t = &json["meta"];
    let meta = TokenMeta {
        id: t["id"].as_str().unwrap_or("").to_string(),
        name: t["name"].as_str().unwrap_or("").to_string(),
        key_prefix: t["key_prefix"].as_str().unwrap_or("").to_string(),
        created_at: t["created_at"].as_u64().unwrap_or(0),
        last_used_at: t["last_used_at"].as_u64(),
    };
    Ok((meta, plain))
}

/// Revoke a token by id.
#[tauri::command]
pub fn revoke_token(id: String) -> Result<(), String> {
    let client = http_client();
    let resp = client
        .delete(format!("{DAEMON_BASE}/v1/system/tokens/{id}"))
        .send()
        .map_err(|e| format!("daemon unreachable: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("revoke failed (HTTP {})", resp.status()));
    }
    Ok(())
}

/// Rename a token by id (display name only; the key itself is unchanged).
#[tauri::command]
pub fn rename_token(id: String, name: String) -> Result<(), String> {
    let client = http_client();
    let resp = client
        .patch(format!("{DAEMON_BASE}/v1/system/tokens/{id}"))
        .json(&serde_json::json!({ "name": name }))
        .send()
        .map_err(|e| format!("daemon unreachable: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("rename failed (HTTP {})", resp.status()));
    }
    Ok(())
}