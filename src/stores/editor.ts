import { defineStore, acceptHMRUpdate } from "pinia";
import { ref, computed, watch } from "vue";
import type { ConsoleEntry, EditorTab, ResultTab, ResultTabKind, TabExecutor } from "@/types/database";
import * as queryApi from "@/api/query";
import * as collApi from "@/api/collectionMgmt";
import { invoke } from "@/api/invoke";
import { listen } from "@tauri-apps/api/event";
import { useConnectionStore } from "@/stores/connection";
import {
  collectScriptOps,
  directDbStatements,
  extractLoadPaths,
  selectionScript,
  extractPureHelpers,
  needsPreEvaluation,
  preEvaluateStatement,
  type ScriptEnvironment,
} from "@/utils/query-preeval";

async function resolveScriptEnvironment(...sources: string[]): Promise<ScriptEnvironment> {
  if (!sources.some((source) => /\bprocess\b/.test(source))) return {};
  // Failure must stop execution rather than silently selecting a fallback database.
  return invoke<ScriptEnvironment>("get_script_environment");
}

/** load("...") 引用是不是绝对文件系统路径 (Windows 盘符 / UNC / Unix 绝对路径) */
function isFilesystemPath(p: string): boolean {
  return /^[a-zA-Z]:[\\/]/.test(p) || p.startsWith("\\\\") || p.startsWith("/");
}

/**
 * 解析单个 load("...") 引用的内容.
 * 绝对路径 -> 读文件系统; 其它 -> 当成脚本库引用 (文件夹/脚本名). 任一失败时再试另一边.
 */
async function resolveLoadContent(path: string): Promise<string | null> {
  const fromFs = () => invoke<string>("read_import_file", { path });
  const fromScript = () => invoke<string>("resolve_script_ref", { reference: path });
  const looksFs = isFilesystemPath(path);
  try {
    return looksFs ? await fromFs() : await fromScript();
  } catch {
    try {
      return looksFs ? await fromScript() : await fromFs();
    } catch {
      return null;
    }
  }
}

/** 递归读取 load("...") 引用的内容 (文件系统或脚本库); 带 visited 防环 + 深度上限 */
async function readLoadedHelpers(
  content: string,
  visited: Set<string>,
  depth: number,
): Promise<string> {
  if (depth > 5) throw new Error("load() 引用层级超过 5 层");
  let acc = "";
  for (const path of extractLoadPaths(content)) {
    const norm = path.replace(/\\/g, "/");
    if (visited.has(norm)) continue;
    visited.add(norm);
    const fileContent = await resolveLoadContent(path);
    if (fileContent == null) throw new Error(`无法加载脚本: ${path}`);
    // 先递归处理被引入文件里的 load()
    const nested = await readLoadedHelpers(fileContent, visited, depth + 1);
    acc += `${nested}\n// ===== loaded: ${path} =====\n${fileContent}\n`;
  }
  return acc;
}

/**
 * 编辑器里有 helper 定义 / load() 引用时, 把语句参数里的函数调用在 webview JS 引擎里
 * 求值成纯 JSON. 求值失败时退回原文.
 */
async function resolveQueryText(fullContent: string, statement: string): Promise<string> {
  if (!needsPreEvaluation(fullContent)) return statement;
  try {
    const loadedHelpers = await readLoadedHelpers(fullContent, new Set(), 0);
    const environment = await resolveScriptEnvironment(fullContent, statement, loadedHelpers);
    return preEvaluateStatement(fullContent, statement, loadedHelpers, environment);
  } catch {
    return statement;
  }
}

const MAX_RESULT_TABS = 10;

/** 剥掉 //... 行注释 与 /* ... *\/ 块注释 (字符串内同样写法保留) */
function stripJsCommentsInline(text: string): string {
  let out = "";
  const n = text.length;
  let i = 0;
  while (i < n) {
    const c = text[i];
    if (c === '"' || c === "'") {
      const quote = c;
      out += c;
      i++;
      while (i < n) {
        const sc = text[i];
        out += sc;
        i++;
        if (sc === "\\" && i < n) {
          out += text[i];
          i++;
        } else if (sc === quote) {
          break;
        }
      }
      continue;
    }
    if (c === "/" && text[i + 1] === "/") {
      i += 2;
      while (i < n && text[i] !== "\n") i++;
      continue;
    }
    if (c === "/" && text[i + 1] === "*") {
      i += 2;
      while (i + 1 < n && !(text[i] === "*" && text[i + 1] === "/")) i++;
      i = Math.min(i + 2, n);
      continue;
    }
    out += c;
    i++;
  }
  return out;
}

export const useEditorStore = defineStore("editor", () => {
  const tabs = ref<EditorTab[]>([]);
  const activeTabId = ref<string | null>(null);

  /** AI 提议但未确认的编辑: tabId -> 提议的新内容. 编辑器里以 diff 展示, 用户 Accept 才应用 */
  const pendingEdits = ref<Record<string, string>>({});

  /** 每个 tab 当前在编辑器里选中的文本 (MonacoEditor 实时写入, AI 工具读取) */
  const selectionByTab = ref<Record<string, string>>({});
  function setSelection(id: string, text: string) {
    // 选区频繁变化, 只在真正变了时才写, 避免无谓的响应式触发
    if (selectionByTab.value[id] === text) return;
    selectionByTab.value = { ...selectionByTab.value, [id]: text };
  }
  function getSelection(id: string): string {
    return selectionByTab.value[id] ?? "";
  }

  const activeTab = computed(() => tabs.value.find((t) => t.id === activeTabId.value) ?? null);

  /** 当前编辑器 tab 激活的结果 tab */
  const activeResultTab = computed<ResultTab | null>(() => {
    const t = activeTab.value;
    if (!t) return null;
    return t.resultTabs.find((r) => r.id === t.activeResultTabId) ?? null;
  });

  function getHostLabel(connectionId: string): string {
    try {
      const connStore = useConnectionStore();
      const cfg = connStore.connections.find((c) => c.id === connectionId);
      if (cfg) return cfg.name || `${cfg.host}:${cfg.port}`;
    } catch {
      /* store not ready */
    }
    return "";
  }

  function createTab(connectionId: string, database: string, collection?: string) {
    const id = crypto.randomUUID();
    const host = getHostLabel(connectionId);
    let baseTitle: string;
    if (collection) {
      baseTitle = host ? `${database}:${collection}@${host}` : `${database}:${collection}`;
    } else {
      baseTitle = host ? `Query@${host}` : "Query";
    }
    // 去重：如果已存在同名 tab，加编号
    const existing = tabs.value.filter(
      (t) => t.title === baseTitle || t.title.startsWith(`${baseTitle} (`),
    ).length;
    const title = existing > 0 ? `${baseTitle} (${existing + 1})` : baseTitle;
    const tab: EditorTab = {
      id,
      title,
      connectionId,
      database,
      collection: collection || "",
      content: "",
      resultTabs: [],
      activeResultTabId: null,
      consoleEntries: [],
      consoleSeq: 0,
      activeConsoleEntryId: null,
      showConsole: false,
      hasUnreadConsole: false,
    };
    tabs.value.push(tab);
    activeTabId.value = id;
    return id;
  }

  function setTabExecutor(id: string, executor: TabExecutor | undefined) {
    const tab = tabs.value.find((t) => t.id === id);
    if (tab) tab.executor = executor;
  }

  function setTabSkipLint(id: string, skip: boolean) {
    const tab = tabs.value.find((t) => t.id === id);
    if (tab) tab.skipLint = skip;
  }

  function abortResultTab(rt: ResultTab) {
    if (rt.loading) {
      rt.aborted = true;
      rt.loading = false;
    }
  }

  function closeTab(id: string) {
    const idx = tabs.value.findIndex((t) => t.id === id);
    if (idx === -1) return;
    const [closed] = tabs.value.splice(idx, 1);
    closed.resultTabs.forEach(abortResultTab);
    delete selectionByTab.value[id];
    rejectEdit(id); // 连带丢弃未确认的 AI 提议
    if (activeTabId.value === id) {
      activeTabId.value = tabs.value[Math.min(idx, tabs.value.length - 1)]?.id ?? null;
    }
  }

  function closeOtherTabs(id: string) {
    const keep = tabs.value.find((t) => t.id === id);
    if (!keep) return;
    for (const t of tabs.value) {
      if (t.id !== id) {
        t.resultTabs.forEach(abortResultTab);
        delete selectionByTab.value[t.id];
        rejectEdit(t.id);
      }
    }
    tabs.value = [keep];
    activeTabId.value = id;
  }

  function closeLeftOfTab(id: string) {
    const idx = tabs.value.findIndex((t) => t.id === id);
    if (idx <= 0) return;
    for (let i = 0; i < idx; i++) {
      tabs.value[i].resultTabs.forEach(abortResultTab);
      delete selectionByTab.value[tabs.value[i].id];
      rejectEdit(tabs.value[i].id);
    }
    tabs.value.splice(0, idx);
    if (activeTabId.value && !tabs.value.some((t) => t.id === activeTabId.value)) {
      activeTabId.value = id;
    }
  }

  function closeRightOfTab(id: string) {
    const idx = tabs.value.findIndex((t) => t.id === id);
    if (idx < 0 || idx === tabs.value.length - 1) return;
    for (let i = idx + 1; i < tabs.value.length; i++) {
      tabs.value[i].resultTabs.forEach(abortResultTab);
      delete selectionByTab.value[tabs.value[i].id];
      rejectEdit(tabs.value[i].id);
    }
    tabs.value.splice(idx + 1);
    if (activeTabId.value && !tabs.value.some((t) => t.id === activeTabId.value)) {
      activeTabId.value = id;
    }
  }

  function closeAllTabs() {
    for (const t of tabs.value) {
      t.resultTabs.forEach(abortResultTab);
      rejectEdit(t.id);
    }
    selectionByTab.value = {};
    tabs.value = [];
    activeTabId.value = null;
  }

  function setContent(id: string, content: string) {
    const tab = tabs.value.find((t) => t.id === id);
    if (tab) tab.content = content;
  }

  // ---- AI 提议编辑 (pending edit) ----
  /** AI 提议把某个 tab 的内容替换成 content; 不立即生效, 等用户在 diff 里确认 */
  function proposeEdit(id: string, content: string) {
    if (!tabs.value.some((t) => t.id === id)) return;
    pendingEdits.value = { ...pendingEdits.value, [id]: content };
  }
  /** 接受提议: 应用新内容并清掉 pending */
  function acceptEdit(id: string) {
    const content = pendingEdits.value[id];
    if (content === undefined) return;
    setContent(id, content);
    rejectEdit(id);
  }
  /** 拒绝提议: 丢弃 pending, 不改内容 */
  function rejectEdit(id: string) {
    if (pendingEdits.value[id] === undefined) return;
    const next = { ...pendingEdits.value };
    delete next[id];
    pendingEdits.value = next;
  }

  // ---- 结果 tab 管理 ----
  function buildResultTitle(kind: ResultTabKind, existing: ResultTab[]): string {
    const base = kind === "find" ? "Find" : kind === "explain" ? "Explain" : "Console";
    const same = existing.filter((r) => r.kind === kind).length;
    return same === 0 ? base : `${base} (${same + 1})`;
  }

  function newResultTab(kind: ResultTabKind, queryText: string, existing: ResultTab[]): ResultTab {
    return {
      id: crypto.randomUUID(),
      kind,
      title: buildResultTitle(kind, existing),
      queryText,
      result: null,
      explainResult: null,
      error: null,
      loading: true,
      currentQueryId: null,
      currentPage: 1,
      pageSize: 50,
      createdAt: Date.now(),
      aborted: false,
      consoleLines: kind === "console" ? [] : undefined,
    };
  }

  const MAX_CONSOLE_ENTRIES = 30;

  /** 把 print()/printjson() 输出记为一条独立的 Console 运行记录（不混入 Find/Explain 结果页） */
  function appendConsole(tab: EditorTab, lines: string[]) {
    if (lines.length === 0) return;
    tab.consoleSeq += 1;
    const entry: ConsoleEntry = {
      id: crypto.randomUUID(),
      runNumber: tab.consoleSeq,
      timestamp: new Date().toLocaleTimeString(),
      lines: [...lines],
    };
    tab.consoleEntries.push(entry);
    while (tab.consoleEntries.length > MAX_CONSOLE_ENTRIES) {
      tab.consoleEntries.shift();
    }
    tab.activeConsoleEntryId = entry.id;
    tab.hasUnreadConsole = !tab.showConsole;
  }

  function toggleConsole(editorTabId: string) {
    const tab = tabs.value.find((t) => t.id === editorTabId);
    if (!tab) return;
    tab.showConsole = !tab.showConsole;
    if (tab.showConsole) {
      tab.hasUnreadConsole = false;
      if (!tab.activeConsoleEntryId && tab.consoleEntries.length > 0) {
        tab.activeConsoleEntryId = tab.consoleEntries[tab.consoleEntries.length - 1].id;
      }
    }
  }

  function openConsole(editorTabId: string, entryId?: string) {
    const tab = tabs.value.find((t) => t.id === editorTabId);
    if (!tab) return;
    tab.showConsole = true;
    tab.hasUnreadConsole = false;
    if (entryId) {
      tab.activeConsoleEntryId = entryId;
    } else if (!tab.activeConsoleEntryId && tab.consoleEntries.length > 0) {
      tab.activeConsoleEntryId = tab.consoleEntries[tab.consoleEntries.length - 1].id;
    }
  }

  function closeConsole(editorTabId: string) {
    const tab = tabs.value.find((t) => t.id === editorTabId);
    if (tab) tab.showConsole = false;
  }

  function selectConsoleEntry(editorTabId: string, entryId: string) {
    const tab = tabs.value.find((t) => t.id === editorTabId);
    if (tab) tab.activeConsoleEntryId = entryId;
  }

  function clearConsole(editorTabId: string) {
    const tab = tabs.value.find((t) => t.id === editorTabId);
    if (!tab) return;
    tab.consoleEntries = [];
    tab.activeConsoleEntryId = null;
    tab.hasUnreadConsole = false;
  }

  /** 新增 result tab 并 set active; 超过上限就淘汰最早那个 */
  function pushResultTab(editorTab: EditorTab, rt: ResultTab) {
    editorTab.resultTabs.push(rt);
    while (editorTab.resultTabs.length > MAX_RESULT_TABS) {
      const removed = editorTab.resultTabs.shift();
      if (removed) {
        abortResultTab(removed);
        if (editorTab.activeResultTabId === removed.id) {
          editorTab.activeResultTabId = editorTab.resultTabs[0]?.id ?? null;
        }
      }
    }
    editorTab.activeResultTabId = rt.id;
    editorTab.showConsole = false;
  }

  function activateResultTab(editorTabId: string, resultTabId: string) {
    const tab = tabs.value.find((t) => t.id === editorTabId);
    if (tab && tab.resultTabs.some((r) => r.id === resultTabId)) {
      tab.activeResultTabId = resultTabId;
      tab.showConsole = false;
    }
  }

  function closeResultTab(editorTabId: string, resultTabId: string) {
    const tab = tabs.value.find((t) => t.id === editorTabId);
    if (!tab) return;
    const idx = tab.resultTabs.findIndex((r) => r.id === resultTabId);
    if (idx === -1) return;
    const [removed] = tab.resultTabs.splice(idx, 1);
    abortResultTab(removed);
    if (tab.activeResultTabId === resultTabId) {
      const nextIdx = Math.min(idx, tab.resultTabs.length - 1);
      tab.activeResultTabId = nextIdx >= 0 ? tab.resultTabs[nextIdx].id : null;
    }
  }

  function closeOtherResultTabs(editorTabId: string, keepId: string) {
    const tab = tabs.value.find((t) => t.id === editorTabId);
    if (!tab) return;
    for (const r of tab.resultTabs) {
      if (r.id !== keepId) abortResultTab(r);
    }
    tab.resultTabs = tab.resultTabs.filter((r) => r.id === keepId);
    tab.activeResultTabId = tab.resultTabs[0]?.id ?? null;
  }

  function closeLeftOfResultTab(editorTabId: string, resultTabId: string) {
    const tab = tabs.value.find((t) => t.id === editorTabId);
    if (!tab) return;
    const idx = tab.resultTabs.findIndex((r) => r.id === resultTabId);
    if (idx <= 0) return;
    const removed = tab.resultTabs.splice(0, idx);
    removed.forEach(abortResultTab);
    tab.activeResultTabId = resultTabId;
  }

  function closeRightOfResultTab(editorTabId: string, resultTabId: string) {
    const tab = tabs.value.find((t) => t.id === editorTabId);
    if (!tab) return;
    const idx = tab.resultTabs.findIndex((r) => r.id === resultTabId);
    if (idx < 0) return;
    const removed = tab.resultTabs.splice(idx + 1);
    removed.forEach(abortResultTab);
    tab.activeResultTabId = resultTabId;
  }

  function closeAllResultTabs(editorTabId: string) {
    const tab = tabs.value.find((t) => t.id === editorTabId);
    if (!tab) return;
    tab.resultTabs.forEach(abortResultTab);
    tab.resultTabs = [];
    tab.activeResultTabId = null;
  }

  // ---- 执行查询 ----
  /** push 一个新结果 tab 并返回它在 reactive 数组里的代理引用 */
  function spawnResultTab(
    tab: EditorTab,
    kind: ResultTabKind,
    queryText: string,
  ): ResultTab | null {
    const draft = newResultTab(kind, queryText, tab.resultTabs);
    draft.currentQueryId = crypto.randomUUID();
    pushResultTab(tab, draft);
    // 关键: push 后从数组里按 id 捞回 reactive 代理, 直接改 draft 不会触发响应式更新
    return tab.resultTabs.find((r) => r.id === draft.id) ?? null;
  }

  /** 执行查询 —— 每次追加一个 Find 结果 tab */
  async function executeQuery(editorTabId: string, queryText?: string) {
    const tab = tabs.value.find((t) => t.id === editorTabId);
    if (!tab) return;
    const text = (queryText ?? tab.content).trim();
    if (!text) return;

    // 特殊执行通道: tab.executor 指定的命令
    if (tab.executor?.kind === "indexInfo") {
      const rt = spawnResultTab(tab, "find", text);
      if (!rt) return;
      const start = Date.now();
      try {
        const doc = await collApi.getIndexInfo(
          tab.connectionId,
          tab.database,
          tab.executor.collection,
          tab.executor.indexName,
        );
        if (rt.aborted) return;
        rt.result = {
          documents: [doc],
          count: 1,
          totalCount: 1,
          executionTimeMs: Date.now() - start,
        };
      } catch (e) {
        if (rt.aborted) return;
        rt.error = friendlyError(e);
      } finally {
        if (!rt.aborted) rt.loading = false;
      }
      return;
    }

    if (tab.executor?.kind === "collectionIndexes") {
      const rt = spawnResultTab(tab, "find", text);
      if (!rt) return;
      const start = Date.now();
      try {
        const docs = await collApi.getCollectionIndexes(
          tab.connectionId,
          tab.database,
          tab.executor.collection,
        );
        if (rt.aborted) return;
        rt.result = {
          documents: docs,
          count: docs.length,
          totalCount: docs.length,
          executionTimeMs: Date.now() - start,
        };
      } catch (e) {
        if (rt.aborted) return;
        rt.error = friendlyError(e);
      } finally {
        if (!rt.aborted) rt.loading = false;
      }
      return;
    }

    // 剥掉注释后仍没有可执行内容 (例如纯注释 tab) 直接跳过, 不触发执行器
    const stripped = stripJsCommentsInline(text).trim();
    if (!stripped) return;

    // 数据库未选时 namespace 会变成 ".collection" -> 提前给友好提示, 不打后端.
    // (show dbs / show databases 不依赖当前库, 放行)
    const isShowDbs = /^show\s+(dbs|databases)\b/.test(stripped);
    if (!tab.database && !isShowDbs) {
      const rt = spawnResultTab(tab, "find", text);
      if (rt) {
        rt.error = "请先选择数据库 (工具栏右侧的数据库下拉)";
        rt.loading = false;
      }
      return;
    }

    // Run 和 Run All 使用同一套 AST 判断: 纯数据库调用才逐条执行。
    // 任何声明、输出、控制流或嵌套表达式都交给脚本引擎, 不再抽取并丢弃其它代码。
    const statements = directDbStatements(text);
    const selectionNeedsHelpers = queryText !== undefined && needsPreEvaluation(tab.content);
    if (statements === null || selectionNeedsHelpers) {
      const code =
        queryText !== undefined && text !== tab.content.trim()
          ? selectionScript(tab.content, text)
          : text;
      await executeScript(tab, text, code);
      return;
    }
    if (statements.length === 0) return;
    if (statements.length > 1) {
      for (const statement of statements) {
        await executeQuery(editorTabId, statement);
        if (
          tab.resultTabs.some(
            (result) => result.id === tab.activeResultTabId && (result.error || result.aborted),
          )
        )
          break;
      }
      return;
    }
    const runText = statements[0];

    // 预求值: helper 函数调用 / load() 引入 -> 纯 JSON 参数. resolved 同时存进 result tab,
    // 翻页时直接复用 resolved 文本, 无需重复求值.
    const resolved = await resolveQueryText(tab.content, runText);

    const rt = spawnResultTab(tab, "find", resolved);
    if (!rt) return;

    const reqId = rt.currentQueryId ?? undefined;
    try {
      const res = await queryApi.runQuery(
        tab.connectionId,
        tab.database,
        resolved,
        0,
        rt.pageSize,
        reqId,
      );
      if (rt.aborted || rt.currentQueryId !== reqId) return;
      if (reqId && pendingCounts.has(reqId)) {
        res.totalCount = pendingCounts.get(reqId)!;
        pendingCounts.delete(reqId);
      }
      rt.result = res;
    } catch (e) {
      if (rt.aborted || rt.currentQueryId !== reqId) return;
      rt.error = friendlyError(e);
    } finally {
      if (!rt.aborted && rt.currentQueryId === reqId) rt.loading = false;
    }
  }

  /**
   * 脚本最后一个表达式 -> 结果文档列表; undefined 表示没有返回值。
   * 对象数组直接当文档; 单个对象包成一条; 标量数组包成 `{ value }`。
   */
  function scriptValueDocs(value: unknown): Record<string, unknown>[] | null {
    if (value === undefined) return null;
    if (value === null) return [{ value: null }];
    if (Array.isArray(value)) {
      return value.map((v) =>
        v !== null && typeof v === "object" && !Array.isArray(v)
          ? (v as Record<string, unknown>)
          : { value: v },
      );
    }
    if (typeof value === "object") return [value as Record<string, unknown>];
    return [{ value }];
  }

  /**
   * 脚本模式执行: 命令式脚本在 webview JS 引擎里跑一遍 ——
   * db 读写操作按脚本顺序发后端执行, print() 输出捕获展示。
   *
   * @param execCode 实际丢给 collectScriptOps 跑的代码; 不传则用 tab.content 整段.
   *                 用户选了非 db.* 行 (例如 `print(...)`) 跑时, executeQuery 会传
   *                 "纯 helper + 选区" 的迷你脚本进来, 避免把整段脚本里其它 print /
   *                 控制流也跑掉, 让用户看到一堆不期望的输出。
   */
  async function executeScript(tab: EditorTab, text: string, execCode?: string) {
    const rt = spawnResultTab(tab, "find", text);
    if (!rt) return;
    const { connectionId, database, content: sourceContent } = tab;
    const codeToRun = execCode ?? text;
    const start = Date.now();
    try {
      const loaded = await readLoadedHelpers(sourceContent, new Set(), 0);
      const loadedHelpers =
        text.trim() === sourceContent.trim() ? loaded : extractPureHelpers(loaded);
      const environment = await resolveScriptEnvironment(codeToRun, loadedHelpers);
      // 每次调用前检查取消, 防止 Stop 后继续发送后续读写。
      const runRead = async (statement: string) => {
        if (rt.aborted) throw new Error("已取消");
        try {
          const res = await queryApi.runQuery(connectionId, database, statement);
          return { documents: res.documents, count: res.count };
        } catch (e) {
          throw new Error(friendlyError(e));
        }
      };
      const summary = { total: 0, ok: 0, failed: 0, firstError: null as string | null };
      const runWrite = async (statement: string) => {
        if (rt.aborted) throw new Error("已取消");
        if (useConnectionStore().isReadOnly(connectionId))
          throw new Error("只读连接: 不允许执行写操作");
        summary.total++;
        rt.scriptProgress = { done: summary.ok + summary.failed, ...summary };
        try {
          const res = await queryApi.runQuery(connectionId, database, statement);
          summary.ok++;
          return { documents: res.documents, count: res.count };
        } catch (e) {
          summary.failed++;
          summary.firstError ??= friendlyError(e);
          throw new Error(friendlyError(e));
        } finally {
          rt.scriptProgress = { done: summary.ok + summary.failed, ...summary };
        }
      };
      const { output, error, value } = await collectScriptOps(
        codeToRun,
        loadedHelpers,
        runRead,
        runWrite,
        database,
        environment,
      );
      if (rt.aborted) return;

      // 即使脚本出错, 也保留错误前的输出和已执行写操作数量。
      if (output.length > 0) appendConsole(tab, output);
      if (error) {
        rt.error = `脚本执行出错: ${error}`;
        if (summary.total > 0) {
          rt.error += `\n写操作: ${summary.ok} 成功 / ${summary.failed} 失败 (共 ${summary.total}); 已成功的写入不会自动回滚。`;
        }
        tab.activeResultTabId = rt.id;
        return;
      }

      // 脚本最后一个表达式的值 (mongosh 习惯: 末尾写 `results;` 就把它当结果看) ->
      // 直接当结果文档展示, 比只给一句"写操作 0 条"有用得多
      const valueDocs = scriptValueDocs(value);
      if (valueDocs) {
        rt.localDocuments = valueDocs;
        const pageDocs = valueDocs.slice(0, rt.pageSize);
        rt.result = {
          documents: pageDocs,
          count: pageDocs.length,
          totalCount: valueDocs.length,
          executionTimeMs: Date.now() - start,
        };
        tab.activeResultTabId = rt.id;
        return;
      }

      // 结果文档: 写操作汇总
      const doc: Record<string, unknown> = {};
      if (summary.total > 0) {
        doc["写操作"] = `${summary.ok} 成功 / ${summary.failed} 失败 (共 ${summary.total})`;
        if (summary.firstError) doc["首个错误"] = summary.firstError;
      } else {
        doc["写操作"] = "无 (脚本只有读操作, 或写操作被注释掉了)";
      }
      if (output.length > 0) doc["脚本输出"] = `${output.length} 行 -> 见右侧 Console 面板`;
      else if (summary.total === 0) doc["提示"] = "脚本跑完了, 但既没有写操作也没有 print 输出。";

      rt.result = {
        documents: [doc],
        count: 1,
        totalCount: 1,
        executionTimeMs: Date.now() - start,
      };
      tab.activeResultTabId = rt.id;
      if (output.length > 0) {
        tab.showConsole = true;
        tab.hasUnreadConsole = false;
      }
    } catch (e) {
      if (rt.aborted) return;
      rt.error = friendlyError(e);
    } finally {
      rt.scriptProgress = undefined;
      if (!rt.aborted) rt.loading = false;
    }
  }

  /**
   * 运行编辑器里的**全部**语句 —— 顺序执行每一条 db.xxx 语句, 各自产生一个结果 tab。
   * 没有可拆分的 db 语句、但有 helper/load -> 退回脚本模式整体跑。
   */
  async function executeAll(editorTabId: string) {
    await executeQuery(editorTabId);
  }

  /**
   * 用一个**外部**已经拿到的单文档结果填充一个新 result tab.
   * 不走 run_query 执行器, 用于 "查看索引" 等场景: 后端复合命令直接返回一个 doc.
   */
  function pushExternalResult(
    editorTabId: string,
    queryText: string,
    doc: Record<string, unknown>,
  ) {
    const tab = tabs.value.find((t) => t.id === editorTabId);
    if (!tab) return;
    const rt = spawnResultTab(tab, "find", queryText);
    if (!rt) return;
    rt.result = {
      documents: [doc],
      count: 1,
      totalCount: 1,
      executionTimeMs: 0,
    };
    rt.loading = false;
  }

  /** Explain —— 每次追加一个 Explain 结果 tab */
  async function executeExplain(editorTabId: string, queryText?: string) {
    const tab = tabs.value.find((t) => t.id === editorTabId);
    if (!tab) return;
    const text = (queryText ?? tab.content).trim();
    if (!text) return;
    const stripped = stripJsCommentsInline(text).trim();
    if (!stripped) return;

    if (!tab.database) {
      const rt = spawnResultTab(tab, "explain", text);
      if (rt) {
        rt.error = "请先选择数据库 (工具栏右侧的数据库下拉)";
        rt.loading = false;
      }
      return;
    }

    const resolved = await resolveQueryText(tab.content, text);

    const rt = spawnResultTab(tab, "explain", resolved);
    if (!rt) return;

    try {
      const res = await invoke<Record<string, unknown>>("explain_shell_query", {
        connectionId: tab.connectionId,
        database: tab.database,
        queryText: resolved,
      });
      if (rt.aborted) return;
      rt.explainResult = res;
    } catch (e) {
      if (rt.aborted) return;
      rt.error = friendlyError(e);
    } finally {
      if (!rt.aborted) rt.loading = false;
    }
  }

  /** 翻页 —— 在指定结果 tab 上重跑查询 */
  async function fetchPage(
    editorTabId: string,
    resultTabId: string,
    page: number,
    pageSize?: number,
  ) {
    const tab = tabs.value.find((t) => t.id === editorTabId);
    // 这里 find 返回的是 Pinia 的 reactive 代理, 后续修改会触发更新
    const rt = tab?.resultTabs.find((r) => r.id === resultTabId);
    if (!tab || !rt || !rt.queryText) return;

    if (pageSize !== undefined) rt.pageSize = pageSize;
    rt.currentPage = page;
    if (rt.localDocuments) {
      const documents = rt.localDocuments.slice((page - 1) * rt.pageSize, page * rt.pageSize);
      rt.result = {
        documents,
        count: documents.length,
        totalCount: rt.localDocuments.length,
        executionTimeMs: rt.result?.executionTimeMs ?? 0,
      };
      return;
    }
    const reqId = crypto.randomUUID();
    rt.loading = true;
    rt.aborted = false;
    rt.currentQueryId = reqId;

    const skip = (page - 1) * rt.pageSize;
    try {
      const res = await queryApi.runQuery(
        tab.connectionId,
        tab.database,
        rt.queryText,
        skip,
        rt.pageSize,
        reqId,
      );
      if (rt.aborted || rt.currentQueryId !== reqId) return;
      if (pendingCounts.has(reqId)) {
        res.totalCount = pendingCounts.get(reqId)!;
        pendingCounts.delete(reqId);
      }
      rt.result = res;
      rt.error = null;
    } catch (e) {
      if (rt.aborted || rt.currentQueryId !== reqId) return;
      rt.error = friendlyError(e);
    } finally {
      if (!rt.aborted && rt.currentQueryId === reqId) rt.loading = false;
    }
  }

  /** 停止当前在途查询 (前端侧 abort —— 后端无法真正取消, 仅丢弃即将回来的结果) */
  function stopResultTab(editorTabId: string, resultTabId: string) {
    const tab = tabs.value.find((t) => t.id === editorTabId);
    const rt = tab?.resultTabs.find((r) => r.id === resultTabId);
    if (!rt || !rt.loading) return;
    rt.aborted = true;
    rt.loading = false;
    rt.error = "已取消";
  }

  // 缓存先于 run_query 返回到达的异步 count_documents 结果
  const pendingCounts = new Map<string, number>();

  // 监听后端脚本写操作进度事件, 按 runId 找到对应 result tab 更新进度条
  listen<{ runId: string; done: number; total: number; ok: number; failed: number }>(
    "script:progress",
    (e) => {
      const { runId, done, total, ok, failed } = e.payload;
      for (const t of tabs.value) {
        const rt = t.resultTabs.find((r) => r.currentScriptRunId === runId);
        if (rt) {
          rt.scriptProgress = { done, total, ok, failed };
          return;
        }
      }
    },
  ).catch(() => {
    /* 非 Tauri 环境静默 */
  });

  // 监听后端异步计数事件, 在所有 tab 的所有 result tab 中按 queryId 定位.
  listen<{ queryId: string; totalCount: number }>("query:count-ready", (e) => {
    const { queryId, totalCount } = e.payload;
    if (totalCount === -2) return; // 计数失败, 保留 -1
    for (const t of tabs.value) {
      const rt = t.resultTabs.find((r) => r.currentQueryId === queryId);
      if (rt) {
        if (rt.result) {
          rt.result = { ...rt.result, totalCount };
        } else {
          pendingCounts.set(queryId, totalCount);
          if (pendingCounts.size > 50) {
            const oldest = pendingCounts.keys().next().value;
            if (oldest !== undefined) pendingCounts.delete(oldest);
          }
        }
        return;
      }
    }
    pendingCounts.set(queryId, totalCount);
    if (pendingCounts.size > 50) {
      const oldest = pendingCounts.keys().next().value;
      if (oldest !== undefined) pendingCounts.delete(oldest);
    }
  }).catch(() => {
    /* 非 Tauri 环境静默 */
  });

  /** 将原始错误转为友好提示（已由后端格式化的中文诊断直接保留详情） */
  function friendlyError(e: unknown): string {
    const s = String(e);
    const formattedPrefixes = [
      "服务端版本",
      "认证失败：",
      "权限不足：",
      "目标",
      "连接超时",
      "连接副本集",
      "连接被拒绝",
      "连接已断开",
      "连接已关闭",
      "连接配置",
      "连接池已重置",
      "连接 MongoDB",
      "网络连接",
      "网络通信超时",
      "网络 I/O 错误",
      "域名解析",
      "DNS 解析",
      "TLS ",
      "SSH ",
      "写入失败：",
      "写入确认失败",
      "批量插入失败",
      "批量写入失败",
      "更新失败：",
      "查询执行超时：",
      "查询超出内存限制：",
      "索引操作失败：",
      "语法或参数错误：",
      "命令执行失败",
      "当前节点不是可写主节点",
      "数据库名大小写冲突：",
      "BSON 数据",
      "事务执行失败：",
      "JSON 解析失败",
      "输入无效",
    ];
    if (formattedPrefixes.some((p) => s.includes(p))) return s;
    if (s.includes("E11000")) return "写入失败: 重复键值 (duplicate key)";
    if (s.includes("Authentication failed")) return "认证失败: 用户名或密码错误";
    if (s.includes("not authorized")) return "权限不足: 当前用户没有执行此操作的权限";
    if (s.includes("timed out")) return "连接超时: 无法连接到 MongoDB 服务器";
    if (s.includes("connection refused") || s.includes("Connection refused"))
      return "连接被拒绝: 请检查主机地址和端口";
    if (s.includes("ns not found")) return "集合不存在或已被删除";
    if (s.includes("10054") || s.includes("强迫关闭") || s.includes("forcibly closed"))
      return "连接已断开: 服务器关闭了连接，请重试或重新连接";
    if (s.includes("broken pipe") || s.includes("reset by peer"))
      return "连接已断开: 网络中断，请重试";
    return s;
  }

  // ---- 编辑器 tab 持久化 (localStorage): 关闭 / 重启后自动恢复打开的 tab ----
  // 只存轻量身份字段 + content; resultTabs / loading 等运行态不存 (恢复后为空).
  const TABS_PERSIST_KEY = "mongopilot:editor:open-tabs:v1";

  interface PersistedTab {
    id: string;
    title: string;
    connectionId: string;
    database: string;
    collection: string;
    content: string;
    executor?: TabExecutor;
    skipLint?: boolean;
  }

  function serializeOpenTabs(): string {
    const payload = {
      tabs: tabs.value.map<PersistedTab>((t) => ({
        id: t.id,
        title: t.title,
        connectionId: t.connectionId,
        database: t.database,
        collection: t.collection,
        content: t.content,
        executor: t.executor,
        skipLint: t.skipLint,
      })),
      activeTabId: activeTabId.value,
    };
    return JSON.stringify(payload);
  }

  function loadPersistedTabs() {
    let raw: string | null = null;
    try {
      raw = localStorage.getItem(TABS_PERSIST_KEY);
    } catch {
      return; // localStorage 不可用 -> 放弃恢复
    }
    if (!raw) return;
    try {
      const parsed = JSON.parse(raw) as { tabs?: PersistedTab[]; activeTabId?: string | null };
      if (!parsed || !Array.isArray(parsed.tabs) || parsed.tabs.length === 0) return;
      tabs.value = parsed.tabs
        .filter((t) => t && typeof t.id === "string")
        .map((t) => ({
          id: t.id,
          title: String(t.title ?? "Query"),
          connectionId: String(t.connectionId ?? ""),
          database: String(t.database ?? ""),
          collection: String(t.collection ?? ""),
          content: String(t.content ?? ""),
          resultTabs: [],
          activeResultTabId: null,
          consoleEntries: [],
          consoleSeq: 0,
          activeConsoleEntryId: null,
          showConsole: false,
          hasUnreadConsole: false,
          executor: t.executor,
          skipLint: t.skipLint,
        }));
      const wanted = parsed.activeTabId;
      activeTabId.value =
        wanted && tabs.value.some((t) => t.id === wanted) ? wanted : (tabs.value[0]?.id ?? null);
    } catch {
      /* 解析失败 -> 保持空, 不阻断启动 */
    }
  }

  // 启动时恢复上次打开的 tab
  loadPersistedTabs();

  // tab 身份 / 内容 / 激活项变化 -> 防抖写回 localStorage.
  // 用 computed 只读取轻量字段, 依赖不含 resultTabs —— 查询结果变化不触发持久化.
  const openTabsSignature = computed(() => serializeOpenTabs());
  let persistTimer: ReturnType<typeof setTimeout> | null = null;
  watch(openTabsSignature, (sig) => {
    if (persistTimer) clearTimeout(persistTimer);
    persistTimer = setTimeout(() => {
      try {
        localStorage.setItem(TABS_PERSIST_KEY, sig);
      } catch {
        /* 配额满 / 不可用 -> 忽略 */
      }
    }, 400);
  });

  return {
    tabs,
    activeTabId,
    activeTab,
    activeResultTab,
    pendingEdits,
    proposeEdit,
    acceptEdit,
    rejectEdit,
    selectionByTab,
    setSelection,
    getSelection,
    createTab,
    closeTab,
    closeOtherTabs,
    closeLeftOfTab,
    closeRightOfTab,
    closeAllTabs,
    setContent,
    executeQuery,
    executeAll,
    executeExplain,
    appendConsole,
    toggleConsole,
    openConsole,
    closeConsole,
    selectConsoleEntry,
    clearConsole,
    pushExternalResult,
    setTabExecutor,
    setTabSkipLint,
    fetchPage,
    activateResultTab,
    closeResultTab,
    closeOtherResultTabs,
    closeLeftOfResultTab,
    closeRightOfResultTab,
    closeAllResultTabs,
    stopResultTab,
  };
});

// Vite HMR: 让 editor store 改动能干净热替换, 不再触发整页 reload / 旧代码残留
if (import.meta.hot) {
  import.meta.hot.accept(acceptHMRUpdate(useEditorStore, import.meta.hot));
}
