<script setup lang="ts">
import { ref, computed, onMounted, onBeforeUnmount, watch, nextTick } from "vue";
import * as monaco from "monaco-editor";
// 显式导入语言支持（防止 Vite/esbuild tree-shaking 丢弃 side-effect imports）
import "monaco-editor/esm/vs/basic-languages/javascript/javascript.contribution";
import "monaco-editor/esm/vs/language/typescript/monaco.contribution";
import { registerMongoCompletions } from "@/utils/mongo-completions";
import type { FieldCompletionInfo } from "@/utils/mongo-completions";
import {
  registerMongoLanguage,
  registerMongoTheme,
  MONGO_LANGUAGE_ID,
  MONGO_THEME_LIGHT,
} from "@/utils/mongo-language";
import { useEditorStore } from "@/stores/editor";
import { useDatabaseStore } from "@/stores/database";
import * as aiApi from "@/api/ai";
import { formatMongoShell } from "@/utils/mongo-format";
import { editorSettings } from "@/utils/editor-settings";
import { needsPreEvaluation } from "@/utils/query-preeval";
import { Parser } from "acorn";

const props = defineProps<{
  modelValue: string;
  language?: string;
  /** 每次递增时触发执行当前语句 */
  runTrigger?: number;
  /** 每次递增时触发格式化 (工具栏 Format 按钮) */
  formatTrigger?: number;
  /** 所属编辑器 tab id —— AI 提议编辑的 diff 确认需要它 */
  tabId?: string;
}>();

const emit = defineEmits<{
  "update:modelValue": [value: string];
  run: [statement: string];
  /** 运行编辑器里所有语句 (Ctrl+Shift+Enter / 工具栏 Run All) */
  runAll: [];
  /** 右键 "AI 分析选中代码" —— 选区已写入 editorStore, 父组件打开 AI 面板并触发 agent */
  aiAnalyze: [];
}>();

const editorRef = ref<HTMLDivElement>();
let editor: monaco.editor.IStandaloneCodeEditor | null = null;
let statementDecorations: monaco.editor.IEditorDecorationsCollection | null = null;

const editorStore = useEditorStore();

// ---- AI 提议编辑: diff 确认 ----
const diffRef = ref<HTMLDivElement>();
let diffEditor: monaco.editor.IStandaloneDiffEditor | null = null;
let diffModels: { original: monaco.editor.ITextModel; modified: monaco.editor.ITextModel } | null =
  null;

/** 当前 tab 是否有 AI 提议的、未确认的编辑 */
const pendingContent = computed(() =>
  props.tabId ? editorStore.pendingEdits[props.tabId] : undefined,
);
const hasPendingEdit = computed(() => pendingContent.value !== undefined);

/** 建 / 更新 diff 编辑器: 左=当前内容, 右=AI 提议内容 (只读) */
function setupDiff(modified: string) {
  if (!diffRef.value) return;
  if (!diffEditor) {
    diffEditor = monaco.editor.createDiffEditor(diffRef.value, {
      readOnly: true,
      automaticLayout: true,
      minimap: { enabled: false },
      fontSize: 14,
      renderSideBySide: true,
      theme: MONGO_THEME_LIGHT,
      scrollBeyondLastLine: false,
    });
  }
  const old = diffModels;
  diffModels = {
    original: monaco.editor.createModel(props.modelValue, MONGO_LANGUAGE_ID),
    modified: monaco.editor.createModel(modified, MONGO_LANGUAGE_ID),
  };
  diffEditor.setModel(diffModels);
  if (old) {
    old.original.dispose();
    old.modified.dispose();
  }
}

function onAcceptEdit() {
  if (props.tabId) editorStore.acceptEdit(props.tabId);
}
function onRejectEdit() {
  if (props.tabId) editorStore.rejectEdit(props.tabId);
}

/** 把编辑器当前选区文本同步进 editorStore, 供 AI 工具 get_editor_selection 读取 */
function syncSelection() {
  if (!editor || !props.tabId) return;
  const sel = editor.getSelection();
  const text = sel && !sel.isEmpty() ? editor.getModel()?.getValueInRange(sel) ?? "" : "";
  editorStore.setSelection(props.tabId, text);
}

watch(pendingContent, async (val) => {
  if (val === undefined) return;
  await nextTick();
  setupDiff(val);
});
const dbStore = useDatabaseStore();

// ---- Schema 缓存 ----
const schemaCache = new Map<string, { fields: FieldCompletionInfo[]; ts: number }>();
const CACHE_TTL = 5 * 60 * 1000; // 5 分钟

async function getFieldNames(collection: string): Promise<FieldCompletionInfo[]> {
  const tab = editorStore.activeTab;
  if (!tab) return [];

  const cacheKey = `${tab.connectionId}:${tab.database}:${collection}`;
  const cached = schemaCache.get(cacheKey);
  if (cached && Date.now() - cached.ts < CACHE_TTL) {
    return cached.fields;
  }

  try {
    const schema = await aiApi.analyzeSchema(tab.connectionId, tab.database, collection, 50);
    const fields: FieldCompletionInfo[] = schema.fields.map((f) => ({
      name: f.name,
      types: f.fieldTypes.map((t) => t.bsonType).join(", "),
      collection,
    }));
    schemaCache.set(cacheKey, { fields, ts: Date.now() });
    return fields;
  } catch {
    return [];
  }
}

// 关闭 Monaco 内置 JS/TS 语法检查（与 mongosh 语法不兼容, 例如顶层 db.xxx /
// load() / use 都不是合法 JS, trailing comma in arg list 在某些 lib 配置下也被
// 标 hint）. noSuggestionDiagnostics 关掉 "可能是 trailing comma" 这类 hint 级
// 飘红 (image 里 `})` 下面那个红波浪线就来自这里).
monaco.languages.typescript.javascriptDefaults.setDiagnosticsOptions({
  noSemanticValidation: true,
  noSyntaxValidation: true,
  noSuggestionDiagnostics: true,
});
monaco.languages.typescript.typescriptDefaults.setDiagnosticsOptions({
  noSemanticValidation: true,
  noSyntaxValidation: true,
  noSuggestionDiagnostics: true,
});

// 注册自定义 mongosh 语言 (Monarch tokenizer + brackets config) 和配套主题
registerMongoLanguage();
registerMongoTheme();

// 注册 MongoDB 自动补全（全局只注册一次；对 JS 和 mongosh 两个 language id 都挂）
registerMongoCompletions({
  collectionNames: () => {
    const tab = editorStore.activeTab;
    if (!tab) return [];
    const colls = dbStore.getCollections(tab.connectionId, tab.database);
    return colls.map((c) => c.name);
  },
  getFieldNames,
  currentCollection: () => editorStore.activeTab?.collection || "",
});

// ---- 语句解析 ----

interface StatementRange {
  startLine: number;
  endLine: number;
  text: string;
}

/** 标记哪些行是注释（包括多行块注释） */
function buildCommentSet(lines: string[]): Set<number> {
  const set = new Set<number>();
  let inBlock = false;
  for (let i = 0; i < lines.length; i++) {
    const trimmed = lines[i].trim();
    if (inBlock) {
      set.add(i);
      if (trimmed.includes("*/")) inBlock = false;
    } else if (trimmed.startsWith("//")) {
      set.add(i);
    } else if (trimmed.startsWith("/*")) {
      set.add(i);
      if (!trimmed.includes("*/")) inBlock = true;
    }
  }
  return set;
}

/** 单行的 ( { [ - ) } ] 净变化, 跳过字符串和行内 // 块/行注释. */
function bracketDelta(line: string): number {
  let d = 0;
  let inStr = false;
  let strCh = "";
  let i = 0;
  const n = line.length;
  while (i < n) {
    const ch = line[i];
    if (inStr) {
      if (ch === "\\" && i + 1 < n) { i += 2; continue; }
      if (ch === strCh) inStr = false;
      i++;
      continue;
    }
    if (ch === '"' || ch === "'") { inStr = true; strCh = ch; i++; continue; }
    // 行注释截断: 后面的全部忽略
    if (ch === "/" && line[i + 1] === "/") break;
    // 行内块注释 /* ... */
    if (ch === "/" && line[i + 1] === "*") {
      i += 2;
      while (i + 1 < n && !(line[i] === "*" && line[i + 1] === "/")) i++;
      i = Math.min(i + 2, n);
      continue;
    }
    if (ch === "(" || ch === "{" || ch === "[") d++;
    else if (ch === ")" || ch === "}" || ch === "]") d--;
    i++;
  }
  return d;
}

/** 检测 top-level JS 代码块 (function / const / let / var / class / if / for / while / import / export):
 *  返回这些块所覆盖的编辑器行号集合 (1-indexed), lint 不再报"无法识别"
 */
function buildJsCodeBlocks(lines: string[], commentLines: Set<number>): Set<number> {
  const covered = new Set<number>();
  let inBlock = false;
  let depth = 0;
  const starterRe =
    /^(async\s+)?function\b|^const\b|^let\b|^var\b|^class\b|^export\b|^import\b|^if\s*\(|^for\s*\(|^while\s*\(|^try\b|^switch\s*\(|^[a-zA-Z_$][\w$]*\s*\(/;
  for (let i = 0; i < lines.length; i++) {
    if (commentLines.has(i)) {
      if (inBlock) covered.add(i + 1);
      continue;
    }
    const trimmed = lines[i].trim();
    if (!inBlock) {
      if (!trimmed) continue;
      if (
        trimmed.startsWith("db.") ||
        trimmed.startsWith("use ") ||
        trimmed.startsWith("show ")
      ) {
        continue;
      }
      if (starterRe.test(trimmed)) {
        inBlock = true;
        depth = bracketDelta(lines[i]);
        covered.add(i + 1);
        if (depth <= 0) inBlock = false; // 单行声明: const foo = 1;
      }
    } else {
      covered.add(i + 1);
      depth += bracketDelta(lines[i]);
      if (depth <= 0) inBlock = false;
    }
  }
  return covered;
}

function parseStatements(content: string): StatementRange[] {
  const lines = content.split("\n");
  const commentLines = buildCommentSet(lines);
  const statements: StatementRange[] = [];
  let current: { startLine: number; lines: string[] } | null = null;
  /** 当前累积语句的括号净深度. > 0 表示语句未闭合 */
  let depth = 0;

  const flush = () => {
    if (!current) return;
    statements.push({
      startLine: current.startLine,
      endLine: current.startLine + current.lines.length - 1,
      text: current.lines.join("\n"),
    });
    current = null;
    depth = 0;
  };

  for (let i = 0; i < lines.length; i++) {
    // 注释行
    if (commentLines.has(i)) {
      if (current && depth > 0) {
        // 语句未闭合, 注释当作语句体的一部分保持行号对齐, 不参与括号计算
        current.lines.push(lines[i]);
      } else if (current) {
        flush();
      }
      continue;
    }

    const line = lines[i];
    const trimmed = line.trim();

    if (
      trimmed.startsWith("db.") ||
      trimmed.startsWith("use ") ||
      trimmed.startsWith("show ")
    ) {
      // 新语句开头之前先收尾旧的
      flush();
      current = { startLine: i + 1, lines: [line] };
      depth = bracketDelta(line);
    } else if (current && trimmed.startsWith(".")) {
      // 链式调用续行 (例如格式化后的 .projection({}) 单独成行, 即便上一行已闭合也算续行)
      current.lines.push(line);
      depth += bracketDelta(line);
    } else if (current && (trimmed !== "" || depth > 0)) {
      // 续行: 非空, 或语句未闭合 (允许语句中间出现空行)
      current.lines.push(line);
      depth += bracketDelta(line);
    } else if (current && trimmed === "" && depth === 0) {
      // 空行: 若下一非空非注释行是 .xxx (链式), 视为续行, 不 flush
      let nextNonEmpty = -1;
      for (let k = i + 1; k < lines.length; k++) {
        if (commentLines.has(k)) continue;
        if (lines[k].trim()) { nextNonEmpty = k; break; }
      }
      if (nextNonEmpty >= 0 && lines[nextNonEmpty].trim().startsWith(".")) {
        current.lines.push(line);
      } else {
        flush();
      }
    }
    // !current && trimmed === "" → 直接忽略
  }

  flush();
  return statements;
}

// ---- 运行目标追踪 ----
// 始终缓存"当前应执行的语句"，按钮点击导致的失焦不会覆盖它
let _runTarget = "";
let _selClearTimer: ReturnType<typeof setTimeout> | null = null;

/** 根据光标位置计算应执行的语句（无选区时） */
function getStatementByCursor(): string {
  if (!editor) return props.modelValue;
  const position = editor.getPosition();
  if (!position) return props.modelValue;

  const content = editor.getValue();
  const statements = parseStatements(content);

  for (const stmt of statements) {
    if (position.lineNumber >= stmt.startLine && position.lineNumber <= stmt.endLine) {
      return stmt.text;
    }
  }

  if (statements.length === 1) return statements[0].text;
  if (statements.length === 0) return content;

  let closest = statements[0];
  let minDist = Infinity;
  for (const stmt of statements) {
    const dist = Math.min(
      Math.abs(position.lineNumber - stmt.startLine),
      Math.abs(position.lineNumber - stmt.endLine),
    );
    if (dist < minDist) { minDist = dist; closest = stmt; }
  }
  return closest.text;
}

/** 选区/光标变化时更新 _runTarget */
function updateRunTarget() {
  if (!editor) return;
  const sel = editor.getSelection();

  if (sel && !sel.isEmpty()) {
    // 有选区 → 立即更新
    const text = editor.getModel()?.getValueInRange(sel) ?? "";
    if (text.trim()) {
      if (_selClearTimer) { clearTimeout(_selClearTimer); _selClearTimer = null; }
      _runTarget = text;
      return;
    }
  }

  if (editor.hasTextFocus()) {
    // 编辑器仍有焦点，说明用户主动取消选区或移动了光标 → 立即切到当前光标语句
    if (_selClearTimer) { clearTimeout(_selClearTimer); _selClearTimer = null; }
    _runTarget = getStatementByCursor();
    return;
  }

  // 失焦引起的选区变化（可能是点击工具栏 Run 按钮）→ 短暂延迟后再刷新，让 handleRun 先取到旧值
  if (_selClearTimer) clearTimeout(_selClearTimer);
  _selClearTimer = setTimeout(() => {
    _runTarget = getStatementByCursor();
    _selClearTimer = null;
  }, 250);
}

// 监听 runTrigger 变化 → 用缓存的 _runTarget 执行
watch(() => props.runTrigger, () => {
  handleRun();
}, { flush: "sync" });

function updateStatementHighlight() {
  if (!editor) return;

  const position = editor.getPosition();
  if (!position) return;

  const content = editor.getValue();
  const statements = parseStatements(content);

  if (statements.length <= 1) {
    statementDecorations?.clear();
    return;
  }

  let activeStmt: StatementRange | null = null;
  for (const stmt of statements) {
    if (position.lineNumber >= stmt.startLine && position.lineNumber <= stmt.endLine) {
      activeStmt = stmt;
      break;
    }
  }

  if (!activeStmt) {
    statementDecorations?.clear();
    return;
  }

  const decorations: monaco.editor.IModelDeltaDecoration[] = [{
    range: new monaco.Range(activeStmt.startLine, 1, activeStmt.endLine, 1),
    options: {
      isWholeLine: true,
      className: "current-statement-highlight",
      overviewRuler: {
        color: "#3875d755",
        position: monaco.editor.OverviewRulerLane.Full,
      },
    },
  }];

  if (statementDecorations) {
    statementDecorations.clear();
    statementDecorations.set(decorations);
  }
}

// ---- 语法检查 ----

let lintTimer: ReturnType<typeof setTimeout> | null = null;

/** 把普通字符串字面量内部的原始换行替换成空格 (等长).
 *  acorn 按 JS 语法拒绝多行 "..." 字符串, 但执行器接受 (粘贴多行文本很常见);
 *  等长替换保证 acorn 报错的 pos 能按原文偏移直接映射回编辑器. 模板串换行合法, 不动. */
function maskStringNewlines(text: string): string {
  const out = text.split("");
  let inString = false;
  let strChar = "";
  for (let i = 0; i < text.length; i++) {
    const ch = text[i];
    if (inString) {
      if (ch === "\\") { i++; continue; }
      if (ch === strChar) { inString = false; continue; }
      if ((ch === "\n" || ch === "\r") && strChar !== "`") out[i] = " ";
      continue;
    }
    if (ch === '"' || ch === "'" || ch === "`") { inString = true; strChar = ch; }
  }
  return out.join("");
}

/**
 * 从语句中提取所有方法调用的参数文本（括号内的内容）。
 * 返回 [{text, startLine, startCol}]
 */
function extractMethodArgs(
  stmtText: string,
  stmtStartLine: number,
): { argText: string; line: number; col: number }[] {
  const results: { argText: string; line: number; col: number }[] = [];
  const lines = stmtText.split("\n");

  // 找方法名后的 ( 及其匹配的 )
  let inString = false;
  let strChar = "";
  let parenStart: { lineIdx: number; colIdx: number } | null = null;
  let depth = 0;

  for (let li = 0; li < lines.length; li++) {
    const line = lines[li];
    for (let ci = 0; ci < line.length; ci++) {
      const ch = line[ci];
      if (inString) {
        // 先跳过转义对, 否则 "C:\\" 结尾的字符串会误判成未闭合
        if (ch === "\\") { ci++; continue; }
        if (ch === strChar) inString = false;
        continue;
      }
      if (ch === '"' || ch === "'" || ch === "`") { inString = true; strChar = ch; continue; }
      if (ch === "(") {
        depth++;
        if (depth === 1) {
          parenStart = { lineIdx: li, colIdx: ci };
        }
      } else if (ch === ")") {
        depth--;
        if (depth === 0 && parenStart) {
          // 提取括号内的文本
          const argText = extractRange(lines, parenStart.lineIdx, parenStart.colIdx + 1, li, ci);
          if (argText.trim()) {
            results.push({
              // 不 trim: 保持与 line/col 的原文对齐, acorn 报错的 loc 才能直接映射回编辑器
              argText,
              line: stmtStartLine + parenStart.lineIdx,
              col: parenStart.colIdx + 2,
            });
          }
          parenStart = null;
        }
      }
    }
  }
  return results;
}

function extractRange(
  lines: string[],
  startLine: number,
  startCol: number,
  endLine: number,
  endCol: number,
): string {
  if (startLine === endLine) return lines[startLine].substring(startCol, endCol);
  const parts = [lines[startLine].substring(startCol)];
  for (let i = startLine + 1; i < endLine; i++) parts.push(lines[i]);
  parts.push(lines[endLine].substring(0, endCol));
  return parts.join("\n");
}

/** `use x` / `show y` 不是合法 JS, 换成空行 (保持行号) 再交给 acorn */
function maskMongoshLines(content: string): string {
  return content
    .split("\n")
    .map((line) => (/^\s*(use|show)\s+\S/.test(line) ? "" : line))
    .join("\n");
}

/** 整段按 JS 解析: 合法返回 null, 否则返回 acorn 的 SyntaxError (带 loc/pos) */
function parseWholeScript(content: string): (Error & { loc?: { line: number; column: number } }) | null {
  try {
    Parser.parse(maskMongoshLines(content), {
      ecmaVersion: "latest",
      allowAwaitOutsideFunction: true,
      allowReturnOutsideFunction: true,
    });
    return null;
  } catch (e) {
    return e as Error & { loc?: { line: number; column: number } };
  }
}

function lintContent() {
  if (!editor) return;
  const model = editor.getModel();
  if (!model) return;

  // 当前 tab 标记了 skipLint (例如 "查看索引" 展示型 tab), 清掉所有 marker 直接返回
  if (editorStore.activeTab?.skipLint) {
    monaco.editor.setModelMarkers(model, "mongo-lint", []);
    return;
  }

  const content = editor.getValue();
  const lines = content.split("\n");
  const markers: monaco.editor.IMarkerData[] = [];

  // 检查空内容
  if (!content.trim()) {
    monaco.editor.setModelMarkers(model, "mongo-lint", []);
    return;
  }

  // 整段本来就是合法 JS (单条 db 语句 / 整段脚本都算) -> acorn 都过了就没什么可挑的。
  // 下面那套行级启发式 ("必须以 db. 开头") 遇到真实脚本 (Object.keys(x).forEach(...) /
  // 嵌套回调 / 多行字符串) 会满屏误报, 所以先短路掉。
  const scriptErr = parseWholeScript(content);
  if (!scriptErr) {
    monaco.editor.setModelMarkers(model, "mongo-lint", []);
    return;
  }
  // 脚本模式 (有 function/const/... 或 load()): 只报 acorn 指出的那一处真语法错,
  // 不做"必须以 db. 开头"的行级判定 —— 脚本里绝大多数行本来就不是 db 语句。
  if (needsPreEvaluation(content)) {
    const line = scriptErr.loc?.line ?? lines.length;
    const col = (scriptErr.loc?.column ?? 0) + 1;
    const lineText = lines[line - 1] ?? "";
    monaco.editor.setModelMarkers(model, "mongo-lint", [
      {
        severity: monaco.MarkerSeverity.Error,
        message: `语法错误: ${scriptErr.message.replace(/\s*\(\d+:\d+\)$/, "")}`,
        startLineNumber: line,
        startColumn: col,
        endLineNumber: line,
        endColumn: Math.max(col + 1, lineText.length + 1),
      },
    ]);
    return;
  }

  // 先检查非语句行（不以 db./use 开头且不是续行）
  const statements = parseStatements(content);

  // 标记哪些行属于某个语句或注释
  const coveredLines = new Set<number>();
  for (const stmt of statements) {
    for (let l = stmt.startLine; l <= stmt.endLine; l++) coveredLines.add(l);
  }
  const commentLines = buildCommentSet(lines);
  // top-level JS 代码块 (function / const / let / var 等), 也算"已覆盖"不报错
  const jsBlockLines = buildJsCodeBlocks(lines, commentLines);
  // 非空行如果不属于任何语句/注释/JS 块, 才标记为"无法识别"
  for (let i = 0; i < lines.length; i++) {
    if (
      lines[i].trim() &&
      !coveredLines.has(i + 1) &&
      !commentLines.has(i) &&
      !jsBlockLines.has(i + 1)
    ) {
      markers.push({
        severity: monaco.MarkerSeverity.Error,
        message: "无法识别的语句，需要以 db. 开头",
        startLineNumber: i + 1,
        startColumn: 1,
        endLineNumber: i + 1,
        endColumn: lines[i].length + 1,
      });
    }
  }

  for (const stmt of statements) {
    const text = stmt.text.trim();
    if (!text) continue;

    // 1. 检查括号 / 花括号 / 方括号匹配
    let parenDepth = 0;
    let braceDepth = 0;
    let bracketDepth = 0;
    let inString = false;
    let strChar = "";
    let unclosedStringLine = -1;
    let unclosedStringCol = -1;

    for (let li = stmt.startLine - 1; li <= stmt.endLine - 1 && li < lines.length; li++) {
      const line = lines[li];
      for (let ci = 0; ci < line.length; ci++) {
        const ch = line[ci];
        if (inString) {
          // 先跳过转义对, 否则 "C:\\" 结尾的字符串会误判成未闭合
          if (ch === "\\") { ci++; continue; }
          if (ch === strChar) inString = false;
          continue;
        }
        if (ch === '"' || ch === "'" || ch === "`") {
          inString = true;
          strChar = ch;
          unclosedStringLine = li;
          unclosedStringCol = ci;
          continue;
        }
        if (ch === "(") parenDepth++;
        else if (ch === ")") {
          parenDepth--;
          if (parenDepth < 0) {
            markers.push({
              severity: monaco.MarkerSeverity.Error,
              message: "多余的 )",
              startLineNumber: li + 1, startColumn: ci + 1,
              endLineNumber: li + 1, endColumn: ci + 2,
            });
            parenDepth = 0;
          }
        } else if (ch === "{") braceDepth++;
        else if (ch === "}") {
          braceDepth--;
          if (braceDepth < 0) {
            markers.push({
              severity: monaco.MarkerSeverity.Error,
              message: "多余的 }",
              startLineNumber: li + 1, startColumn: ci + 1,
              endLineNumber: li + 1, endColumn: ci + 2,
            });
            braceDepth = 0;
          }
        } else if (ch === "[") bracketDepth++;
        else if (ch === "]") {
          bracketDepth--;
          if (bracketDepth < 0) {
            markers.push({
              severity: monaco.MarkerSeverity.Error,
              message: "多余的 ]",
              startLineNumber: li + 1, startColumn: ci + 1,
              endLineNumber: li + 1, endColumn: ci + 2,
            });
            bracketDepth = 0;
          }
        }
      }
    }

    // 未关闭的字符串
    if (inString && unclosedStringLine >= 0) {
      markers.push({
        severity: monaco.MarkerSeverity.Error,
        message: `未关闭的字符串 ${strChar}`,
        startLineNumber: unclosedStringLine + 1,
        startColumn: unclosedStringCol + 1,
        endLineNumber: unclosedStringLine + 1,
        endColumn: lines[unclosedStringLine].length + 1,
      });
    }

    const lastLine = stmt.endLine;
    const lastLineText = lines[lastLine - 1] || "";
    if (parenDepth > 0) {
      markers.push({
        severity: monaco.MarkerSeverity.Error,
        message: `缺少 ${parenDepth} 个 )`,
        startLineNumber: lastLine, startColumn: lastLineText.length,
        endLineNumber: lastLine, endColumn: lastLineText.length + 1,
      });
    }
    if (braceDepth > 0) {
      markers.push({
        severity: monaco.MarkerSeverity.Error,
        message: `缺少 ${braceDepth} 个 }`,
        startLineNumber: lastLine, startColumn: lastLineText.length,
        endLineNumber: lastLine, endColumn: lastLineText.length + 1,
      });
    }
    if (bracketDepth > 0) {
      markers.push({
        severity: monaco.MarkerSeverity.Error,
        message: `缺少 ${bracketDepth} 个 ]`,
        startLineNumber: lastLine, startColumn: lastLineText.length,
        endLineNumber: lastLine, endColumn: lastLineText.length + 1,
      });
    }

    // 2. 括号匹配才继续检查参数内容
    if (parenDepth === 0 && braceDepth === 0 && bracketDepth === 0 && !inString) {
      const args = extractMethodArgs(stmt.text, stmt.startLine);
      for (const arg of args) {
        // 参数按 JS 表达式解析 (acorn), 而不是改写成 JSON 再 JSON.parse:
        // mongosh 参数本来就是 JS —— 正则/模板串/ObjectId()/表达式/注释都合法,
        // 任何 token 级改写都会制造误报 (曾误报 "LHT-S" / NaN / 除法 / 中文 key).
        // 包一层 [] 兼容多参数 (filter, update); ] 前加 \n 防止参数结尾的行注释吞掉它.
        try {
          Parser.parseExpressionAt(`[${maskStringNewlines(arg.argText)}\n]`, 0, {
            ecmaVersion: "latest",
          });
        } catch (e) {
          const err = e as Error & { pos?: number };
          // err.pos 相对包装文本 `[masked\n]` 的绝对偏移, -1 扣掉开头的 [;
          // 掩码等长, 偏移与原始 argText 一致, 直接换算行列.
          const argLines = arg.argText.split("\n");
          let errLine = arg.line;
          let errCol = arg.col;
          if (typeof err.pos === "number") {
            const off = Math.min(Math.max(err.pos - 1, 0), arg.argText.length);
            const before = arg.argText.slice(0, off);
            const lineIdx = (before.match(/\n/g) || []).length;
            const colInLine = off - (before.lastIndexOf("\n") + 1);
            errLine = arg.line + lineIdx;
            errCol = lineIdx === 0 ? arg.col + colInLine : colInLine + 1;
          }
          // 标记从出错位置到参数结尾（方便用户看到）
          const argEndLine = arg.line + argLines.length - 1;
          const argLastLineText = argLines[argLines.length - 1];
          const argEndCol = argLines.length === 1
            ? arg.col + argLastLineText.length
            : argLastLineText.length + 1;

          markers.push({
            severity: monaco.MarkerSeverity.Error,
            message: `语法错误: ${err.message.replace(/\s*\(\d+:\d+\)$/, "")}`,
            startLineNumber: errLine,
            startColumn: Math.max(1, errCol),
            endLineNumber: argEndLine,
            endColumn: argEndCol,
          });
        }
      }
    }

    // 3. 检查 db.xxx 格式是否正确
    const dbDotMatch = text.match(/^db\s*\.\s*(\w+)/);
    if (dbDotMatch) {
      const afterColl = text.substring(dbDotMatch[0].length).trim();
      if (afterColl && !afterColl.startsWith(".") && !afterColl.startsWith("(")) {
        markers.push({
          severity: monaco.MarkerSeverity.Error,
          message: `"${dbDotMatch[1]}" 后面应该是 .method()`,
          startLineNumber: stmt.startLine,
          startColumn: dbDotMatch[0].length + 1,
          endLineNumber: stmt.startLine,
          endColumn: lines[stmt.startLine - 1].length + 1,
        });
      }
    }
  }

  monaco.editor.setModelMarkers(model, "mongo-lint", markers);
}

function scheduleLint() {
  if (lintTimer) clearTimeout(lintTimer);
  lintTimer = setTimeout(lintContent, 300);
}

/** 格式化: 有选区只格式化选区, 否则格式化全文 */
function formatEditor() {
  if (!editor) return;
  const model = editor.getModel();
  if (!model) return;
  const sel = editor.getSelection();
  if (sel && !sel.isEmpty()) {
    const text = model.getValueInRange(sel);
    editor.executeEdits("mongo-format", [{ range: sel, text: formatMongoShell(text) }]);
  } else {
    editor.executeEdits("mongo-format", [
      { range: model.getFullModelRange(), text: formatMongoShell(model.getValue()) },
    ]);
  }
}

function handleRun() {
  // 1. 有非空选区直接执行选区
  if (editor) {
    const sel = editor.getSelection();
    if (sel && !sel.isEmpty()) {
      const text = editor.getModel()?.getValueInRange(sel) ?? "";
      if (text.trim()) {
        emit("run", text);
        return;
      }
    }
    // 2. 编辑器聚焦时（如 Ctrl+Enter / 刚修改完代码），实时取光标所在语句，不用缓存
    if (editor.hasTextFocus()) {
      const current = getStatementByCursor();
      _runTarget = current;
      emit("run", current);
      return;
    }
  }
  // 3. 点击工具栏按钮导致失焦 → 使用缓存的 _runTarget
  emit("run", _runTarget || getStatementByCursor());
}

onMounted(() => {
  if (!editorRef.value) return;
  editor = monaco.editor.create(editorRef.value, {
    value: props.modelValue,
    language: props.language || MONGO_LANGUAGE_ID,
    theme: MONGO_THEME_LIGHT,
    minimap: { enabled: editorSettings.minimap },
    fontSize: editorSettings.fontSize,
    lineNumbers: "on",
    scrollBeyondLastLine: false,
    automaticLayout: true,
    tabSize: 2,
    wordWrap: editorSettings.wordWrap ? "on" : "off",
    suggestOnTriggerCharacters: true,
    // 显式开启全部三个上下文 (字符串里 / 注释里 / 普通代码里) 都允许 quick suggestions.
    // 之前 `quickSuggestions: true` 在某些 Monaco 版本里会被解释成只在 "other" 上下文激活,
    // 脚本 tab 里若光标恰好被认成在字符串/注释里, 补全 widget 就不会弹.
    quickSuggestions: { other: "on", comments: "off", strings: "on" },
    snippetSuggestions: "inline",
    // 关闭 word-based 提示, 避免和我们的 provider 抢 suggest widget 的排序
    wordBasedSuggestions: "off",
    // 关键: suggest widget / hover / param-hints 用 fixed 定位挂到 body, 不会被
    // 父容器 (.split-pane { overflow: hidden }) 裁掉. 脚本 tab 内容很长, 光标到底
    // 部时, 默认 absolute 定位的弹窗会被 split 边界吃掉 -> 用户看不到补全.
    fixedOverflowWidgets: true,
  });

  // 关闭浏览器的原生拼写检查: 整个容器 + inputarea <textarea> 都设 spellcheck=false,
  // 避免 Chrome 对 Mongo shell 代码 / 中文字符串画红色波浪线.
  editorRef.value.setAttribute("spellcheck", "false");
  const inputArea = editorRef.value.querySelector<HTMLTextAreaElement>(
    "textarea.inputarea",
  );
  if (inputArea) {
    inputArea.spellcheck = false;
    inputArea.setAttribute("autocorrect", "off");
    inputArea.setAttribute("autocapitalize", "off");
  }

  statementDecorations = editor.createDecorationsCollection([]);

  editor.onDidChangeModelContent((e) => {
    emit("update:modelValue", editor?.getValue() || "");
    updateStatementHighlight();
    if (_selClearTimer) { clearTimeout(_selClearTimer); _selClearTimer = null; }
    _runTarget = getStatementByCursor();
    scheduleLint();
    // 用户敲触发字符 -> 强制弹补全, 防止 Monaco 在某些状态下 suggestOnTriggerCharacters
    // 失活 (例如多 tab 切换 / HMR 后) 导致 `db.user.` 后没提示.
    for (const ch of e.changes) {
      if (ch.text === "." || ch.text === "$" || ch.text === "{") {
        // setTimeout 0 让 Monaco 先处理完模型变更再触发, 否则上下文 textBefore 还没包含新字符
        setTimeout(() => editor?.trigger("mongopilot", "editor.action.triggerSuggest", {}), 0);
        break;
      }
    }
  });

  // 初始化
  scheduleLint();
  _runTarget = getStatementByCursor();

  editor.onDidChangeCursorPosition(() => {
    updateStatementHighlight();
    updateRunTarget();
  });

  editor.onDidChangeCursorSelection(() => {
    updateRunTarget();
    syncSelection();
  });

  editor.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyCode.Enter, () => handleRun());
  // Ctrl+Shift+Enter -> 运行所有语句
  editor.addCommand(
    monaco.KeyMod.CtrlCmd | monaco.KeyMod.Shift | monaco.KeyCode.Enter,
    () => emit("runAll"),
  );
  // Ctrl+/ -> 注释/取消注释 (mongosh 语言已配 comments, 这里显式绑定确保生效)
  editor.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyCode.Slash, () => {
    editor?.getAction("editor.action.commentLine")?.run();
  });

  // 右键菜单: 格式化
  editor.addAction({
    id: "mongopilot.format",
    label: "格式化 (Beautify)",
    keybindings: [monaco.KeyMod.CtrlCmd | monaco.KeyMod.Alt | monaco.KeyCode.KeyL],
    contextMenuGroupId: "1_modification",
    contextMenuOrder: 1.5,
    run: () => formatEditor(),
  });

  // 右键菜单: AI 分析选中代码 (仅在有选区时出现)
  editor.addAction({
    id: "mongopilot.ai-analyze-selection",
    label: "✦ AI 分析选中代码",
    precondition: "editorHasSelection",
    contextMenuGroupId: "navigation",
    contextMenuOrder: 0,
    run: () => {
      syncSelection();
      emit("aiAnalyze");
    },
  });
});

// 工具栏 Format 按钮 -> 触发格式化
watch(
  () => props.formatTrigger,
  () => formatEditor(),
);

// 编辑器外观设置变化 -> 实时应用到所有编辑器实例
watch(
  editorSettings,
  (s) => {
    editor?.updateOptions({
      fontSize: s.fontSize,
      wordWrap: s.wordWrap ? "on" : "off",
      minimap: { enabled: s.minimap },
    });
  },
  { deep: true },
);

watch(() => props.modelValue, (newVal) => {
  if (editor && editor.getValue() !== newVal) editor.setValue(newVal);
});

onBeforeUnmount(() => {
  if (_selClearTimer) { clearTimeout(_selClearTimer); _selClearTimer = null; }
  if (lintTimer) { clearTimeout(lintTimer); lintTimer = null; }
  editor?.dispose();
  editor = null;
  diffEditor?.dispose();
  diffEditor = null;
  diffModels?.original.dispose();
  diffModels?.modified.dispose();
  diffModels = null;
});
</script>

<template>
  <div class="monaco-wrap">
    <div
      v-show="!hasPendingEdit"
      ref="editorRef"
      class="monaco-editor-container"
      spellcheck="false"
    />
    <div v-show="hasPendingEdit" class="diff-wrap">
      <div class="diff-bar">
        <span class="diff-bar-label">✦ AI 提议修改 —— 确认后才会应用到编辑器</span>
        <div class="diff-bar-actions">
          <button class="diff-btn reject" @click="onRejectEdit">放弃</button>
          <button class="diff-btn accept" @click="onAcceptEdit">应用修改</button>
        </div>
      </div>
      <div ref="diffRef" class="diff-container" />
    </div>
  </div>
</template>

<style>
.monaco-wrap { width: 100%; height: 100%; min-height: 200px; }
.monaco-editor-container { width: 100%; height: 100%; min-height: 200px; }
/* 当前语句高亮（浅色主题） */
.current-statement-highlight {
  background: rgba(56, 117, 215, 0.08) !important;
  border-left: 2px solid #3875d7 !important;
}
/* 补全弹窗里代码片段图标染成橙色, 跟方法 (紫色六边形) / 字段 / 关键字明显区分 */
.monaco-editor .suggest-widget .codicon-symbol-snippet,
.monaco-editor .suggest-widget .codicon-symbol-snippet::before {
  color: #e8a838 !important;
}
.monaco-editor .suggest-widget .monaco-icon-label.snippet > .monaco-icon-label-container::before {
  color: #e8a838 !important;
}
/* AI 提议编辑的 diff 视图 */
.diff-wrap {
  width: 100%;
  height: 100%;
  display: flex;
  flex-direction: column;
}
.diff-bar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 5px 10px;
  background: #f0f7ff;
  border-bottom: 1px solid #cfe3fb;
  flex-shrink: 0;
}
.diff-bar-label {
  font-size: 12px;
  color: #2b6cb0;
  font-weight: 500;
}
.diff-bar-actions {
  display: flex;
  gap: 6px;
}
.diff-btn {
  font-size: 12px;
  padding: 3px 12px;
  border-radius: 4px;
  border: 1px solid transparent;
  cursor: pointer;
  font: inherit;
}
.diff-btn.accept {
  background: #2080f0;
  color: #fff;
}
.diff-btn.accept:hover {
  background: #4098fc;
}
.diff-btn.reject {
  background: #fff;
  color: #666;
  border-color: #d0d0d0;
}
.diff-btn.reject:hover {
  background: #f5f5f5;
}
.diff-container {
  flex: 1;
  min-height: 0;
}
</style>
