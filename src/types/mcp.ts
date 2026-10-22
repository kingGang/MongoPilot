export interface McpSettings {
  enabled: boolean;
  port: number;
  allowedConnectionIds: string[];
  editorEnabled: boolean;
}

export interface McpCallRecord {
  tool: string;
  connectionId: string | null;
  executionTimeMs: number;
  timestamp: number;
  errorCode: string | null;
}

export interface McpStatus {
  settings: McpSettings;
  running: boolean;
  url: string | null;
  error: string | null;
  recentCalls: McpCallRecord[];
}

export interface McpDesktopRequest {
  requestId: string;
  action: string;
  arguments: Record<string, unknown>;
  expiresAt: number;
}

export interface McpQueryResult {
  source?: "mcp" | "ai";
  tool: "find_documents" | "aggregate" | "explain";
  arguments: {
    connectionId: string;
    database: string;
    collection: string;
    filter?: unknown;
    projection?: unknown;
    sort?: unknown;
    pipeline?: unknown[];
    limit?: number;
    skip?: number;
  };
  data: {
    documents?: Record<string, unknown>[];
    returnedCount?: number;
    hasMore?: boolean;
    truncated?: boolean;
    nextOffset?: number | null;
    [key: string]: unknown;
  };
  executionTimeMs: number;
}
