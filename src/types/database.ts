export interface DatabaseInfo {
  name: string;
  sizeOnDisk: number;
  empty: boolean;
  collectionCount: number;
}

export interface CollectionInfo {
  name: string;
  collectionType: string;
  count: number;
  size: number;
}

export interface QueryResult {
  documents: Record<string, unknown>[];
  /** 本次返回的文档数 */
  count: number;
  /** 匹配条件的总文档数（不受 limit 限制） */
  totalCount: number;
  executionTimeMs: number;
}

export interface HistoryEntry {
  id: number;
  connectionId: string;
  databaseName: string;
  collectionName: string | null;
  queryText: string;
  queryType: string;
  executionTimeMs: number | null;
  resultCount: number | null;
  errorMessage: string | null;
  createdAt: string;
}

export type ResultTabKind = "find" | "explain" | "console";

/** 一次查询执行产生的结果 tab —— 承载所有执行态数据.
 *  每次 Run / Explain 追加一个, 每个编辑器 tab 内最多保留 10 个 (FIFO 淘汰). */
export interface ResultTab {
  id: string;
  kind: ResultTabKind;
  /** 显示标题: "Find" / "Find (2)" / "Explain" / "Explain (3)" */
  title: string;
  /** 产生该结果的查询文本 (用于翻页重放) */
  queryText: string;
  result: QueryResult | null;
  /** 脚本已执行得到的完整结果; 翻页时本地切片, 不重新执行脚本。 */
  localDocuments?: Record<string, unknown>[];
  /** Explain 原始 executionStats JSON (kind === "explain" 时用) */
  explainResult: Record<string, unknown> | null;
  error: string | null;
  loading: boolean;
  /** 当前在途查询的 UUID —— 匹配 `query:count-ready` 事件 */
  currentQueryId: string | null;
  currentPage: number;
  pageSize: number;
  /** 创建时间戳 (ms) —— 排序用 */
  createdAt: number;
  /** 用户点 Stop 后置 true, 后续 await 回来的结果会被丢弃 (后端查询无法真正取消,
   *  但 UI 立刻停止转圈). */
  aborted: boolean;
  /** kind === "console" 时: print()/printjson() 累积的输出行 */
  consoleLines?: string[];
  /** 脚本模式下当前在跑的 run_script_ops UUID, 用于 `script:progress` 事件按 ID 匹配 */
  currentScriptRunId?: string | null;
  /** 脚本模式下的写操作进度 (run_script_ops 串行执行时由 `script:progress` 事件填). */
  scriptProgress?: {
    done: number;
    total: number;
    ok: number;
    failed: number;
  };
}

/** 特殊执行路径: 设置后, Run 不走通用 run_query 执行器, 改走对应后端命令. */
export type TabExecutor =
  | { kind: "indexInfo"; collection: string; indexName: string }
  | { kind: "collectionIndexes"; collection: string };

export interface ConsoleEntry {
  id: string;
  runNumber: number;
  timestamp: string;
  lines: string[];
}

export interface EditorTab {
  id: string;
  title: string;
  connectionId: string;
  database: string;
  collection: string;
  content: string;
  /** 结果 tab 列表 (Find/Explain). 上限 10, 超限淘汰最早一个. */
  resultTabs: ResultTab[];
  activeResultTabId: string | null;
  /** 独立于查询结果的 Console 输出记录（每次执行一条，按运行序号累计） */
  consoleEntries: ConsoleEntry[];
  consoleSeq: number;
  activeConsoleEntryId: string | null;
  showConsole: boolean;
  hasUnreadConsole: boolean;
  /** 自定义执行通道 (例如 "查看索引" tab) */
  executor?: TabExecutor;
  /** 跳过编辑器 lint (展示型脚本, 例如 mongosh 等效脚本) */
  skipLint?: boolean;
}
