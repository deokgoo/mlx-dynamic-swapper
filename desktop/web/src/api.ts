import { invoke } from "@tauri-apps/api/core";

export interface PluginStates {
  tool_guard: boolean;
  anti_loop: boolean;
  compaction: boolean;
  thinking: boolean;
}

export interface Dashboard {
  running: boolean;
  active_model: string;
  main_running: boolean;
  compact_running: boolean;
  trellis_running: boolean;
  trellis_url: string;
  is_locked: boolean;
  memory_used_gb: number;
  memory_total_gb: number;
  used_pct: number;
  pressure_status: string;
  tokens_in: number;
  tokens_out: number;
  requests: number;
  swaps: number;
  plugins: PluginStates;
  daemon_pid: number | null;
  daemon_ram_mb: number | null;
}

export const PLUGIN_LABELS: Record<keyof PluginStates, string> = {
  tool_guard: "Tool Guard",
  anti_loop: "Anti-Loop",
  compaction: "Compaction",
  thinking: "Thinking",
};

export const PLUGIN_DESCS: Record<keyof PluginStates, string> = {
  tool_guard: "Auto-corrects tool call format",
  anti_loop: "Detects and blocks repeated loops",
  compaction: "Auto-compacts context",
  thinking: "Normalizes thinking tokens",
};

export function getDashboard(): Promise<Dashboard> {
  return invoke<Dashboard>("get_dashboard");
}

export function togglePlugin(name: string, enabled: boolean): Promise<PluginStates> {
  return invoke<PluginStates>("toggle_plugin", { name, enabled });
}

export function restartSwapper(): Promise<void> {
  return invoke<void>("restart_swapper");
}

export function hidePopup(): Promise<void> {
  return invoke<void>("hide_popup");
}

export function startTrellis(): Promise<string> {
  return invoke<string>("start_trellis");
}

export function stopTrellis(): Promise<void> {
  return invoke<void>("stop_trellis");
}

export function openUrl(url: string): Promise<void> {
  return invoke<void>("open_url", { url });
}

export interface IdleState {
  enable: boolean;
  timeout_secs: number;
  check_interval_secs: number;
  idle_secs: number;
  main_running: boolean;
}

export function getIdle(): Promise<IdleState> {
  return invoke<IdleState>("get_idle");
}

export function setIdle(enable: boolean, timeoutSecs?: number): Promise<IdleState> {
  return invoke<IdleState>("set_idle", { enable, timeoutSecs: timeoutSecs ?? null });
}

export interface TokenMeta {
  id: string;
  name: string;
  key_prefix: string;
  created_at: number;
  last_used_at: number | null;
}

export function listTokens(): Promise<TokenMeta[]> {
  return invoke<TokenMeta[]>("list_tokens");
}

export function issueToken(name: string): Promise<[TokenMeta, string]> {
  return invoke<[TokenMeta, string]>("issue_token", { name });
}

export function revokeToken(id: string): Promise<void> {
  return invoke<void>("revoke_token", { id });
}

export function renameToken(id: string, name: string): Promise<void> {
  return invoke<void>("rename_token", { id, name });
}