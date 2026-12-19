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

// Embed the tray icon (PNG) at compile time.
const TRAY_ICON_BYTES: &[u8] = include_bytes!("../icons/32x32.png");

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
        .icon(icon)
        .tooltip("mlx-swapper")
        .menu(&menu)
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
                    restart_daemon_internal();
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

fn restart_daemon_internal() {
    let _ = Command::new("pkill")
        .args(&["-f", "rust-swapper"])
        .output();

    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let _ = Command::new("mlx-dynamic-swapper")
            .spawn();
    });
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
    restart_daemon_internal();
    Ok(())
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