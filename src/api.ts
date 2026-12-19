export const CODEY_API_COMMANDS = [
  "load_codey_config",
  "save_codey_config",
  "sync_current_provider",
  "fetch_route_models",
  "save_selected_models",
  "save_default_model",
  "list_channels",
  "set_channel_default_model",
  "select_channel",
  "list_official_accounts",
  "import_current_codex_login",
  "import_official_account_credential",
  "export_official_account_credential",
  "start_official_account_login",
  "poll_official_account_login",
  "submit_official_account_login_callback",
  "cancel_official_account_login",
  "set_default_official_account",
  "remove_official_account",
  "query_official_account_usage",
  "query_official_account_subscription",
  "store_official_account_usage",
  "save_official_route_models",
  "runtime_status",
  "open_route_request_logs",
  "query_route_request_logs",
  "query_route_request_log_stats",
  "clear_route_request_logs",
  "restart_codey",
  "codey_router_session_diagnosis",
  "migrate_codey_router_sessions",
  "test_notification_channel",
  "start_wechat_claw_login",
  "poll_wechat_claw_login",
  "optimize_prompt",
  "test_prompt_optimization",
  "fetch_prompt_optimization_models",
  "plugin_marketplace_status",
  "repair_plugin_marketplace",
  "codex_extensions",
  "subagent_runtime_overview",
  "scan_storage_cleanup",
  "cancel_storage_cleanup_scan",
  "get_storage_cleanup_scan_progress",
  "execute_storage_cleanup",
  "reveal_storage_cleanup_path",
  "check_codex_config",
  "repair_codex_config",
] as const;

export type CodeyApiCommand = (typeof CODEY_API_COMMANDS)[number];

const codeyApiCommandSet = new Set<string>(CODEY_API_COMMANDS);

export function isCodeyApiCommand(command: string): command is CodeyApiCommand {
  return codeyApiCommandSet.has(command);
}

export function codeyApiPath(command: string): `/api/${CodeyApiCommand}` {
  if (!isCodeyApiCommand(command)) {
    throw new Error(`不允许的 Codey API 命令：${command}`);
  }
  return `/api/${command}`;
}

declare global {
  interface Window {
    __codeyInvokeApi?: (
      command: CodeyApiCommand,
      args: Record<string, unknown>,
    ) => Promise<unknown>;
  }
}

export async function invoke<T>(
  command: CodeyApiCommand,
  args: Record<string, unknown> = {},
): Promise<T> {
  if (typeof window.__codeyInvokeApi !== "function") {
    throw new Error("Codey bridge 尚未连接，请退出 Codex 后重新启动 Codey");
  }
  const value = await window.__codeyInvokeApi(command, args) as { status?: string; message?: string };
  if (value?.status === "failed") throw new Error(value.message || "Codey bridge 请求失败");
  return value as T;
}
