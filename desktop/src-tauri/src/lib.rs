mod tray;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
  tauri::Builder::default()
    .setup(|app| {
      if cfg!(debug_assertions) {
        app.handle().plugin(
          tauri_plugin_log::Builder::default()
            .level(log::LevelFilter::Info)
            .build(),
        )?;
      }

      tray::setup_tray(app)?;

      Ok(())
    })
    .invoke_handler(tauri::generate_handler![
      tray::get_dashboard,
      tray::toggle_plugin,
      tray::hide_popup,
      tray::restart_swapper,
      tray::start_trellis,
      tray::stop_trellis,
      tray::open_url,
      tray::get_idle,
      tray::set_idle,
      tray::list_tokens,
      tray::issue_token,
      tray::revoke_token
    ])
    .run(tauri::generate_context!())
    .expect("error while building tauri application");
}