import { invoke } from "./invoke";
import type { McpSettings, McpStatus } from "@/types/mcp";

export function getMcpStatus() {
  return invoke<McpStatus>("get_mcp_status");
}

export function saveMcpSettings(settings: McpSettings, rotateToken = false) {
  return invoke<McpStatus>("save_mcp_settings", { settings, rotateToken });
}

export function getMcpClientConfigs() {
  return invoke<{ claude: string; codex: string }>("get_mcp_client_configs");
}

export function replyMcpDesktop(reply: {
  requestId: string;
  result?: unknown;
  error?: string;
  errorCode?: string;
}) {
  return invoke<void>("reply_mcp_desktop", { reply });
}
