import { Parser } from "acorn";

/**
 * 查询预求值 (pre-evaluation)
 *
 * MongoPilot 的后端执行器是 Rust 写的 shell 语法解析器, 不跑任意 JS.
 * 当用户在编辑器里定义了 helper 函数 (例如 base64 加解密) 并在查询参数里调用时,
 * 后端无法识别. 这里在发送给后端**之前**, 用 webview 自带的 JS 引擎:
 *   1. 注入 shell 类型 stub (ObjectId/ISODate/...) + 浏览器缺失的 Node 全局 (Buffer)
 *   2. 执行用户的 helper 定义
 *   3. 用一个 `db` 代理捕获 `db.coll.method(<JS表达式>)` 调用, 参数被 JS 求值
 *   4. 把求值后的参数 JSON 化, 重建一条纯 JSON 参数的等价语句发给后端
 *
 * 安全性: 这等价于对用户**自己写的**脚本做 eval. MongoPilot 是本地客户端,
 * 用户运行的是自己的代码, 不涉及不可信输入, 与 mongosh 行为一致.
 */

export type ScriptEnvironment = Record<string, string>;

/** shell 类型 / Node 全局的兼容层 —— 预求值和脚本模式共用 */
const TYPE_STUBS = `
// 每次执行使用独立快照; 不读取 webview/测试进程的全局 process, 也不修改宿主环境。
const process = { env: Object.assign(Object.create(null), __environment__) };
// 一律用 function 而不是箭头: mongosh 里 new 可有可无 (new ISODate() / new ObjectId()),
// 箭头函数不能当构造器, 会报 "is not a constructor"。
// 返回对象的构造器带不带 new 结果都一样; 返回数字的用 new.target 包一层 Number 对象
// (JSON.stringify 出来仍是裸数字)。
function ObjectId(x) {
  let hex;
  if (x === undefined || x === null) {
    const bytes = new Uint8Array(8);
    crypto.getRandomValues(bytes);
    hex = Math.floor(Date.now() / 1000).toString(16).padStart(8, '0') + Array.from(bytes, b => b.toString(16).padStart(2, '0')).join('');
  } else { hex = x && x.$oid ? x.$oid : String(x); }
  if (!/^[a-fA-F0-9]{24}$/.test(hex)) throw new Error('ObjectId 需要 24 位十六进制字符串');
  hex = hex.toLowerCase();
  const value = { $oid: hex };
  Object.defineProperties(value, {
    str: { value: hex }, toString: { value: () => hex },
    valueOf: { value: () => hex }, toHexString: { value: () => hex },
  });
  return value;
}
function ISODate(x) { return { $date: (x === undefined ? new Date() : new Date(x)).toISOString() }; }
function NumberLong(x) { return { $numberLong: String(x === undefined || x === null ? 0 : x) }; }
function NumberInt(x) { const n = Number(x === undefined || x === null ? 0 : x); return new.target ? Object(n) : n; }
function NumberDecimal(x) { return { $numberDecimal: String(x === undefined || x === null ? 0 : x) }; }
function Double(x) { const n = Number(x === undefined || x === null ? 0 : x); return new.target ? Object(n) : n; }
// mongosh 的 UUID(): 无参随机生成, 带 .hex() / .toString(); JSON 化时输出 {$uuid:...}
function UUID(x) {
  let hex;
  if (x === undefined || x === null) {
    hex = '';
    for (let i = 0; i < 32; i++) hex += Math.floor(Math.random() * 16).toString(16);
  } else {
    hex = String(x).replace(/-/g, '').toLowerCase();
  }
  const dashed = hex.replace(/^(.{8})(.{4})(.{4})(.{4})(.{12})$/, '$1-$2-$3-$4-$5');
  return { $uuid: dashed, hex: () => hex, toString: () => dashed };
}
// 浏览器没有 Node 的 Buffer; 给一个最小实现, 覆盖 utf8 / base64 / hex 互转
const Buffer = {
  from(input, encoding) {
    let bytes;
    if (encoding === 'base64') {
      const bin = atob(String(input));
      bytes = Uint8Array.from(bin, (c) => c.charCodeAt(0));
    } else if (encoding === 'hex') {
      const s = String(input);
      bytes = new Uint8Array(Math.floor(s.length / 2));
      for (let i = 0; i < bytes.length; i++) bytes[i] = parseInt(s.substr(i * 2, 2), 16);
    } else {
      bytes = new TextEncoder().encode(String(input));
    }
    return {
      toString(enc) {
        if (enc === 'base64') {
          let bin = '';
          for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
          return btoa(bin);
        }
        if (enc === 'hex') {
          let h = '';
          for (let i = 0; i < bytes.length; i++) h += bytes[i].toString(16).padStart(2, '0');
          return h;
        }
        return new TextDecoder().decode(bytes);
      },
    };
  },
};
`;

/**
 * `JSON.stringify`, 但把 Date 实例渲染成 BSON 的 `{"$date": ...}`。
 * 默认的 stringify 会先调 Date.prototype.toJSON 变成普通字符串, 回灌到后端就
 * 存成了 String —— `{$set: {t: new Date()}}` 写进去不是日期。
 */
function stringifyKeepDates(value: unknown): string {
  return JSON.stringify(value, function (this: Record<string, unknown>, key: string, val: unknown) {
    const raw = this[key];
    if (raw instanceof Date) return { $date: raw.toISOString() };
    if (raw instanceof RegExp)
      return { $regularExpression: { pattern: raw.source, options: raw.flags } };
    if (typeof raw === "bigint") return { $numberLong: String(raw) };
    return val;
  });
}

/** preEvaluateStatement 用的完整 prelude: 类型 stub + load/print/printjson 空操作 */
const PRELUDE = `
${TYPE_STUBS}
const load = () => true;
const print = () => undefined;
const printjson = () => undefined;
`;

/** 编辑器内容里是否存在 helper 定义 (function / const / let / var / class) */
export function hasHelperDefinitions(content: string): boolean {
  return (
    /(^|\n)[ \t]*(?:async[ \t]+)?function[ \t]/.test(content) ||
    /(^|\n)[ \t]*(?:const|let|var|class)[ \t]/.test(content)
  );
}

/** 提取内容里所有 load("...") / load('...') 调用的文件路径 (排除 foo.load() 这种方法调用) */
export function extractLoadPaths(content: string): string[] {
  try {
    const paths: string[] = [];
    const walk = (node: AstNode) => {
      if (
        node.type === "CallExpression" &&
        isAstNode(node.callee) &&
        node.callee.type === "Identifier" &&
        node.callee.name === "load"
      ) {
        const arg = (node.arguments as AstNode[])[0];
        if (arg?.type === "Literal" && typeof arg.value === "string") paths.push(arg.value);
      }
      for (const child of astChildren(node)) walk(child);
    };
    walk(parseScript(prepareShellScript(content)));
    return paths;
  } catch {
    // 用户仍在输入语法不完整的代码时保留原有的检测。
  }
  const paths: string[] = [];
  const re = /(?<![.\w$])load\s*\(\s*(['"])([^'"]+?)\1\s*\)/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(content)) !== null) {
    paths.push(m[2]);
  }
  return paths;
}

/** 是否需要走预求值: 有 helper 定义 或 有 load() 引用 */
export function needsPreEvaluation(content: string): boolean {
  return hasHelperDefinitions(content) || extractLoadPaths(content).length > 0;
}

/** 单行的括号净变化, 跳过字符串和行内 // 注释 */
function bracketDelta(line: string): number {
  let d = 0;
  let inStr = false;
  let strCh = "";
  for (let i = 0; i < line.length; i++) {
    const c = line[i];
    if (inStr) {
      if (c === "\\") {
        i++;
        continue;
      }
      if (c === strCh) inStr = false;
      continue;
    }
    if (c === '"' || c === "'") {
      inStr = true;
      strCh = c;
      continue;
    }
    if (c === "/" && line[i + 1] === "/") break;
    if (c === "(" || c === "{" || c === "[") d++;
    else if (c === ")" || c === "}" || c === "]") d--;
  }
  return d;
}

/** 去掉 fullContent 里所有 db.* / use 语句 (替换成空行保持行号), 只留 helper 定义 + 注释.
 *  能正确吞掉链式调用 (`.projection()` / `.sort()` 这种续行) 和语句内空行. */
function stripDbStatements(content: string): string {
  const lines = content.split("\n");
  const out: string[] = [];
  let depth = 0;
  let inStmt = false;

  const startStmt = (line: string) => {
    inStmt = true;
    depth = bracketDelta(line);
    out.push("");
  };

  for (const line of lines) {
    const trimmed = line.trim();
    if (!inStmt) {
      if (trimmed.startsWith("db.") || trimmed.startsWith("use ")) {
        startStmt(line);
      } else {
        out.push(line);
      }
      continue;
    }
    // inStmt 中
    if (trimmed === "") {
      out.push("");
      if (depth <= 0) inStmt = false;
      continue;
    }
    if (depth > 0 || trimmed.startsWith(".")) {
      // 续行: 括号未闭合, 或链式调用 .xxx()
      out.push("");
      depth += bracketDelta(line);
      continue;
    }
    // 不是续行 -> 上一条语句结束, 重新判定当前行
    inStmt = false;
    if (trimmed.startsWith("db.") || trimmed.startsWith("use ")) {
      startStmt(line);
    } else {
      out.push(line);
    }
  }
  return out.join("\n");
}

/**
 * 从一段文本里抽出所有顶层 db.* / use 语句 (含 `.projection()` 之类链式续行).
 * 与 stripDbStatements 是镜像逻辑: 那个把 db 语句抹掉, 这个把它们收集出来。
 * 用途: 用户选中了 "helper 函数 + 一条查询" 整段来执行时, 抽出真正要跑的查询语句。
 */
export function extractDbStatements(content: string): string[] {
  try {
    const ast = parseScript(content);
    return (ast.body as AstNode[])
      .filter((node) => node.type === "ExpressionStatement" && dbRoot(node.expression as AstNode))
      .map((node) => content.slice(node.start, node.end));
  } catch {
    // 保留对 use/show 等 shell 元命令的兼容。
  }
  const lines = content.split("\n");
  const statements: string[] = [];
  let current: string[] = [];
  let depth = 0;
  let inStmt = false;

  const startStmt = (line: string) => {
    inStmt = true;
    depth = bracketDelta(line);
    current = [line];
  };
  const endStmt = () => {
    const s = current.join("\n").trim();
    if (s) statements.push(s);
    current = [];
    inStmt = false;
  };

  for (const line of lines) {
    const trimmed = line.trim();
    if (!inStmt) {
      if (trimmed.startsWith("db.") || trimmed.startsWith("use ")) startStmt(line);
      continue;
    }
    if (trimmed === "") {
      if (depth <= 0) endStmt();
      else current.push(line);
      continue;
    }
    if (depth > 0 || trimmed.startsWith(".")) {
      // 续行: 括号未闭合, 或链式调用 .xxx()
      current.push(line);
      depth += bracketDelta(line);
      continue;
    }
    // 不是续行 -> 上一条结束, 重新判定当前行
    endStmt();
    if (trimmed.startsWith("db.") || trimmed.startsWith("use ")) startStmt(line);
  }
  if (inStmt) endStmt();
  return statements;
}

interface Captured {
  collRender: string;
  method: string;
  args: unknown[];
  chain: { method: string; args: unknown[] }[];
}

/**
 * 抽出脚本里**纯 helper 部分**: function 声明 + 不引用 db 的 var/let/const 赋值.
 *
 * 用途: 用户在 helper-rich 脚本里**选了一行非 db.* 代码**跑 (例如 `print(...)`),
 * 期望"只跑这一行, 但让 helper 函数和上面的字面量 var 可见"。直接用整段 tab.content
 * 跑会把整篇脚本的 print / 控制流全跑掉, 这里只留下声明类的行。
 *
 * 保留:
 *   - `function fn(...) { ... }` (整段)
 *   - `var/let/const X = <不含 db. 的表达式>;`
 * 转换:
 *   - `var X = db.xxx(...)` -> `var X;` (只声明不赋值, 给 selection 用 X 时是 undefined)
 * 丢弃:
 *   - 控制流 (if/for/while/try/...)
 *   - `db.xxx.method(...)` 独立调用
 *   - `print(...)` / 其它表达式语句
 *   - 注释 (整体保留行号意义不大, 直接清掉)
 */
export function extractPureHelpers(content: string): string {
  try {
    const ast = parseScript(stripUseStatements(content));
    return (ast.body as AstNode[])
      .flatMap((node) => {
        if (node.type === "FunctionDeclaration") return [content.slice(node.start, node.end)];
        if (node.type !== "VariableDeclaration") return [];
        return (node.declarations as AstNode[]).flatMap((decl) => {
          const init = decl.init;
          if (isAstNode(init) && !FUNC_TYPES.has(init.type) && containsDb(init)) return [];
          return [`${String(node.kind)} ${content.slice(decl.start, decl.end)};`];
        });
      })
      .join("\n");
  } catch {
    // 不完整的编辑器内容继续使用原有的行扫描逻辑。
  }
  const lines = content.split("\n");
  const out: string[] = [];
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    const trimmed = line.trim();
    // function 声明 (可能跨行) - 整段保留
    if (/^(?:async\s+)?function\s+[\w$]/.test(trimmed)) {
      const fnBuf = [line];
      let fnDepth = bracketDelta(line);
      while (fnDepth > 0 && i + 1 < lines.length) {
        i++;
        fnBuf.push(lines[i]);
        fnDepth += bracketDelta(lines[i]);
      }
      out.push(fnBuf.join("\n"));
      i++;
      continue;
    }
    // var/let/const X = ... - 看 RHS 有没有 db; 跨多行 (例如 `var p = { ... }`)
    // 要收集到 bracket 净深度归 0, 否则只截第一行会留下未闭合的 `{`/`[`/`(`, 整段拼
    // miniScript 时会引入语法错.
    const declMatch = trimmed.match(/^(?:var|let|const)\s+([\w$]+)\b/);
    if (declMatch) {
      const declBuf = [line];
      let depth = bracketDelta(line);
      while (depth > 0 && i + 1 < lines.length) {
        i++;
        declBuf.push(lines[i]);
        depth += bracketDelta(lines[i]);
      }
      const declFull = declBuf.join("\n");
      if (/\bdb\s*[.[]/.test(declFull)) {
        // RHS 引用了 db, 整段丢, 只保留声明, 让 selection 引用时是 undefined
        out.push(`var ${declMatch[1]};`);
      } else {
        // 字面量 / 调 helper 函数等纯计算, 整段保留
        out.push(declFull);
      }
      i++;
      continue;
    }
    // 其它一律丢
    i++;
  }
  return out.join("\n");
}

/**
 * 把 helperCode 改写成 "声明外提 + 执行体放进 IIFE 吃掉 return" 的形式.
 *
 *   var X = ...;            ->  let X; 在外层 + `X = ...;` 在 IIFE
 *   function fn(...) { .. } ->  整段外提到外层 (函数声明本身是安全的, 不会副作用)
 *   if (...) { return; }    ->  保留, return 只退出 IIFE, 不会把 target statement 截断
 *
 * 修复场景: 用户写的脚本通常是命令式的, 里面会有 `var p = db.player.findOne(...)`
 * 配合 `if (!p) { print(...); return; }` 这种早退. preEvaluateStatement 原本把整段
 * 当作 prelude 跑, 顶层 `return` 会把外层包装函数也一并退掉, target 语句根本没机会
 * 跑 -> holder.cap 为 null -> 返回原始未求值语句 -> 后端拿到裸标识符报 "expected value".
 */
function rewriteHelperForSafeEval(content: string): { hoisted: string; body: string } {
  const lines = content.split("\n");
  const hoistedNames = new Set<string>();
  const hoistedFunctions: string[] = [];
  const bodyLines: string[] = [];

  let inFn = false;
  let fnBuf: string[] = [];
  let fnDepth = 0;

  for (const line of lines) {
    if (inFn) {
      fnBuf.push(line);
      fnDepth += bracketDelta(line);
      bodyLines.push(""); // 占位保持行号
      if (fnDepth <= 0) {
        hoistedFunctions.push(fnBuf.join("\n"));
        fnBuf = [];
        inFn = false;
      }
      continue;
    }

    const trimmed = line.trim();

    // function 声明 (可能跨行)
    if (/^(?:async\s+)?function\s+[\w$]/.test(trimmed)) {
      inFn = true;
      fnBuf = [line];
      fnDepth = bracketDelta(line);
      bodyLines.push("");
      if (fnDepth <= 0) {
        hoistedFunctions.push(fnBuf.join("\n"));
        fnBuf = [];
        inFn = false;
      }
      continue;
    }

    // var/let/const X = ... -> 把 X 提到外层 let, 行内只留赋值
    const declMatch = line.match(/^(\s*)(?:var|let|const)\s+([\w$]+)\b/);
    if (declMatch) {
      hoistedNames.add(declMatch[2]);
      bodyLines.push(line.replace(/^(\s*)(?:var|let|const)\s+([\w$]+)/, "$1$2"));
      continue;
    }

    bodyLines.push(line);
  }
  // 没闭合的函数: 还是放进 hoisted, 让 new Function 编译时报错被外层 catch 吞
  if (inFn && fnBuf.length > 0) hoistedFunctions.push(fnBuf.join("\n"));

  const hoistedDecl = hoistedNames.size > 0 ? `let ${[...hoistedNames].join(", ")};` : "";
  return {
    hoisted: `${hoistedDecl}\n${hoistedFunctions.join("\n")}`,
    body: bodyLines.join("\n"),
  };
}

/**
 * 预求值: 返回参数已被求值成 JSON 字面量的等价语句.
 * 求值失败 / 语句不是 db.* 形式时, 原样返回 statement (让后端按原逻辑处理或报错).
 *
 * @param loadedHelpers  由 load("...") 引入的外部文件内容 (已读取好的拼接字符串).
 *                       会先于编辑器内的 helper 注入作用域, 模拟 mongosh load() 语义.
 */
export function preEvaluateStatement(
  fullContent: string,
  statement: string,
  loadedHelpers = "",
  environment: ScriptEnvironment = {},
): string {
  // load() 引入的文件也可能含 db.* 语句, 一并 strip 掉, 只留定义
  const loadedCode = loadedHelpers ? stripDbStatements(loadedHelpers) : "";
  const helperCode = `${loadedCode}\n${stripDbStatements(fullContent)}`;
  // 把 helperCode 改写: 声明外提, 执行体进 IIFE 吃掉早 return / 抛错
  const { hoisted, body: safeHelperBody } = rewriteHelperForSafeEval(helperCode);
  const holder: { cap: Captured | null } = { cap: null };

  const body = `
${PRELUDE}
${hoisted}
const __mkCursor__ = (cap) => new Proxy({}, {
  get(_, m) {
    return (...a) => { cap.chain.push({ method: String(m), args: a }); return __mkCursor__(cap); };
  },
});
const __mkColl__ = (render) => new Proxy({}, {
  get(_, m) {
    return (...a) => {
      const cap = { collRender: render, method: String(m), args: a, chain: [] };
      __onCapture__(cap);
      return __mkCursor__(cap);
    };
  },
});
const __mkDb__ = (render) => new Proxy({}, {
  get(_, prop) {
    if (prop === 'getCollection') {
      return (name) => __mkColl__(render + '.getCollection(' + JSON.stringify(String(name)) + ')');
    }
    if (prop === 'getSiblingDB') {
      return (name) => __mkDb__('db.getSiblingDB(' + JSON.stringify(String(name)) + ')');
    }
    return __mkColl__(render + '.' + String(prop));
  },
});
const db = __mkDb__('db');
/* helperCode 放进 IIFE: 顶层 return 只退出 IIFE; 抛错也被吞掉.
   vars 已经在上面 hoisted 里用 let 提到外层了, IIFE 里只是赋值, 退出后 target 还能读到. */
(() => {
  try {
    ${safeHelperBody}
  } catch (e) { /* helperCode 出错不影响 target statement 求值 */ }
})();
${statement}
`;

  try {
    // eslint-disable-next-line no-new-func
    const fn = new Function("__onCapture__", "__environment__", body);
    fn((c: Captured) => {
      holder.cap = c;
    }, environment);
  } catch (e) {
    // helperCode 解析/执行失败时 fallback 到原 statement, 同时把错误打到 DevTools.
    console.warn("[preEvaluateStatement] eval failed, falling back to raw statement:", e);
    return statement;
  }

  const c = holder.cap;
  if (!c) {
    return statement;
  }

  const renderArgs = (args: unknown[]) =>
    args.map((a) => (a === undefined ? "undefined" : stringifyKeepDates(a))).join(", ");

  let rebuilt = `${c.collRender}.${c.method}(${renderArgs(c.args)})`;
  for (const ch of c.chain) {
    rebuilt += `.${ch.method}(${renderArgs(ch.args)})`;
  }
  return rebuilt;
}

// ============================================================================
// 脚本模式: 整段命令式脚本 (load + var + for + 函数调用 + 读后写)
// 在 webview 里完整跑一遍:
//   - db **读**操作 (顶层的) 真去后端拿数据 —— read-then-write 脚本能拿到真实 _id 等;
//   - db **写**操作由 runWrite 按脚本顺序执行; 未传回调时仅收集进 ops;
//   - print()/printjson() 输出被捕获。
// awaitifyDbCalls 同时改写含 db 调用的函数及其调用点, 保证嵌套读写也逐条 await。
// ============================================================================

/** 脚本模式收集到的一个 db 写操作 */
export interface ScriptOp {
  /** 集合渲染前缀, 如 `db.dolls` 或 `db.getCollection("a.b")` */
  collRender: string;
  method: string;
  args: unknown[];
}

/** 脚本里 db 操作的执行器: 把重建好的 `db.coll.method(JSON...)` 语句发后端跑 */
export type ScriptReadRunner = (
  statement: string,
) => Promise<{ documents: Record<string, unknown>[]; count: number }>;

export type ScriptWriteRunner = ScriptReadRunner;

/** collectScriptOps 的结果 */
export interface ScriptRunResult {
  /** 收集到的写操作; 传入 runWrite 时已经执行, 不可重复提交 */
  ops: ScriptOp[];
  /** print() / printjson() 的输出 */
  output: string[];
  /** 脚本执行抛错时的信息; null 表示成功跑完 */
  error: string | null;
  /** 脚本最后一个表达式的值 (mongosh 里会被当结果显示); 没有则 undefined */
  value?: unknown;
}

/** 会改库的方法 —— 脚本模式交给写执行器, 未传执行器时仅收集 */
const WRITE_METHODS = new Set([
  "insertOne",
  "insertMany",
  "updateOne",
  "updateMany",
  "deleteOne",
  "deleteMany",
  "replaceOne",
  "save",
  "remove",
  "bulkWrite",
  "findOneAndUpdate",
  "findOneAndReplace",
  "findOneAndDelete",
  // 索引 DDL: 后端执行器现已支持, 脚本模式按写操作收集 (否则会被当成 find 误跑)
  "createIndex",
  "dropIndex",
]);

/** 去掉 mongosh 的 `use xxx` 行 (不是合法 JS), 换成空行保持行号 */
function stripUseStatements(content: string): string {
  return content
    .split("\n")
    .map((line) => (/^\s*use\s+\S/.test(line) ? " ".repeat(line.length) : line))
    .join("\n");
}

/** use 是 shell 元命令, 转成真正的数据库上下文切换, 保留字符串和注释原文。 */
function prepareShellScript(content: string): string {
  const protectedRanges: { start: number; end: number }[] = [];
  try {
    const tokenizer = Parser.tokenizer(content, {
      ecmaVersion: "latest",
      onComment: (_block, _text, start, end) => protectedRanges.push({ start, end }),
    });
    for (
      let token = tokenizer.getToken();
      token.type.label !== "eof";
      token = tokenizer.getToken()
    ) {
      if (["string", "template", "regexp"].includes(token.type.label)) protectedRanges.push(token);
    }
  } catch {
    return content;
  }
  return content.replace(
    /^[ \t]*use[ \t]+([^\s;]+)[ \t]*;?[ \t]*(?:\/\/[^\n]*)?$/gm,
    (line, raw: string, offset: number) => {
      if (protectedRanges.some((range) => range.start <= offset && offset < range.end)) return line;
      const name = raw.replace(/^['"]|['"]$/g, "");
      return `db = db.getSiblingDB(${JSON.stringify(name)});`;
    },
  );
}

/** 字符串/注释感知地收集所有**具名** function 声明/表达式的名字 (`function NAME`). */
function collectFunctionNames(code: string): Set<string> {
  const names = new Set<string>();
  const n = code.length;
  let i = 0;
  let inStr = false;
  let strCh = "";
  let inLine = false;
  let inBlock = false;
  const isIdent = (ch: string) => /[\w$]/.test(ch || "");
  while (i < n) {
    const c = code[i];
    const next = code[i + 1];
    if (inLine) {
      if (c === "\n") inLine = false;
      i++;
      continue;
    }
    if (inBlock) {
      if (c === "*" && next === "/") {
        i += 2;
        inBlock = false;
        continue;
      }
      i++;
      continue;
    }
    if (inStr) {
      if (c === "\\") {
        i += 2;
        continue;
      }
      if (c === strCh) inStr = false;
      i++;
      continue;
    }
    if (c === "/" && next === "/") {
      inLine = true;
      i++;
      continue;
    }
    if (c === "/" && next === "*") {
      inBlock = true;
      i++;
      continue;
    }
    if (c === '"' || c === "'" || c === "`") {
      inStr = true;
      strCh = c;
      i++;
      continue;
    }
    if (
      c === "f" &&
      code.startsWith("function", i) &&
      !isIdent(code[i - 1]) &&
      !isIdent(code[i + 8])
    ) {
      let j = i + 8;
      while (j < n && /\s/.test(code[j])) j++;
      let name = "";
      while (j < n && isIdent(code[j])) name += code[j++];
      if (name) names.add(name);
      i += 8;
      continue;
    }
    i++;
  }
  return names;
}

// ---------------------------------------------------------------------------
// awaitify —— 把 mongosh 的同步写法改写成沙箱里的 async/await
// ---------------------------------------------------------------------------

/** acorn 节点: 只用到 type/start/end, 其余子节点按需取 */
type AstNode = { type: string; start: number; end: number; [key: string]: unknown };

const FUNC_TYPES = new Set([
  "FunctionDeclaration",
  "FunctionExpression",
  "ArrowFunctionExpression",
]);

/**
 * 回调里有 db 调用时需要"逐个 await"的数组方法 -> 沙箱里的异步版助手。
 * 回调被改成 async 后原生 forEach/map 不会等它 (只会拿到一堆 Promise),
 * 必须换成串行版, 语义才和 mongosh 的同步写法一致。
 */
const ASYNC_ITER_HELPERS: Record<string, string> = {
  forEach: "__aForEach__",
  map: "__aMap__",
  filter: "__aFilter__",
  some: "__aSome__",
  every: "__aEvery__",
  find: "__aFind__",
  findIndex: "__aFindIndex__",
  flatMap: "__aFlatMap__",
  reduce: "__aReduce__",
};

interface SrcEdit {
  start: number;
  end: number;
  text: string;
  /** 同一位置的先后: 小的先输出 (return < async < 数组助手前缀 < await) */
  order: number;
  /** 同位置同 order 时覆盖范围大的先输出 —— 外层调用要包住内层 */
  span: number;
}

function isAstNode(v: unknown): v is AstNode {
  return typeof v === "object" && v !== null && typeof (v as { type?: unknown }).type === "string";
}

/** 泛型子节点遍历: 不依赖 estree 的节点字段表 */
function astChildren(node: AstNode): AstNode[] {
  const out: AstNode[] = [];
  for (const key of Object.keys(node)) {
    if (key === "type" || key === "start" || key === "end") continue;
    const v = node[key];
    if (Array.isArray(v)) {
      for (const c of v) if (isAstNode(c)) out.push(c);
    } else if (isAstNode(v)) {
      out.push(v);
    }
  }
  return out;
}

function parseScript(code: string): AstNode {
  return Parser.parse(code, {
    ecmaVersion: "latest",
    allowAwaitOutsideFunction: true,
    allowReturnOutsideFunction: true,
  }) as unknown as AstNode;
}

function dbRoot(node: AstNode): boolean {
  if (node.type === "Identifier") return node.name === "db";
  if (node.type === "CallExpression") return dbRoot(node.callee as AstNode);
  if (node.type === "MemberExpression") return dbRoot(node.object as AstNode);
  return false;
}

function containsDb(node: AstNode): boolean {
  return (node.type === "Identifier" && node.name === "db") || astChildren(node).some(containsDb);
}

/** Rust 接口只接受 BSON 字面量; JS 计算、模板字符串、正则等必须先在脚本引擎求值。 */
function isShellLiteral(node: AstNode): boolean {
  if (node.type === "Literal") return !node.regex && !node.bigint;
  if (node.type === "ObjectExpression")
    return (node.properties as AstNode[]).every(
      (prop) =>
        prop.type === "Property" &&
        !prop.computed &&
        !prop.method &&
        isShellLiteral(prop.value as AstNode),
    );
  if (node.type === "ArrayExpression")
    return (node.elements as (AstNode | null)[]).every(
      (item) => item !== null && isShellLiteral(item),
    );
  if (node.type === "UnaryExpression")
    return node.operator === "-" && isShellLiteral(node.argument as AstNode);
  if (node.type === "CallExpression" || node.type === "NewExpression") {
    const callee = node.callee as AstNode;
    const args = node.arguments as AstNode[];
    if (
      callee.type !== "Identifier" ||
      ![
        "ObjectId",
        "ISODate",
        "Date",
        "NumberLong",
        "NumberInt",
        "NumberDecimal",
        "Double",
        "UUID",
      ].includes(String(callee.name))
    )
      return false;
    if ((callee.name === "ObjectId" || callee.name === "UUID") && args.length === 0) return false;
    return args.every(isShellLiteral);
  }
  return false;
}

function compactShellStatement(statement: string): string {
  const tokenizer = Parser.tokenizer(statement, { ecmaVersion: "latest" });
  let result = "";
  let previousWord = false;
  for (let token = tokenizer.getToken(); token.type.label !== "eof"; token = tokenizer.getToken()) {
    const raw = statement.slice(token.start, token.end);
    const word = /^[\w$]/.test(raw);
    result += (previousWord && word ? " " : "") + raw;
    previousWord = /[\w$]$/.test(raw);
  }
  return result;
}

/** 只有独立的数据库调用才拆分; 任何 JS 声明、输出、控制流都完整执行。 */
export function directDbStatements(content: string): string[] | null {
  if (/^\s*show\s+\w+\s*;?\s*$/.test(content)) return [content.trim().replace(/;$/, "")];
  try {
    const ast = parseScript(content);
    const statements: string[] = [];
    const modifiers = new Set(["sort", "limit", "skip", "projection"]);
    for (const node of ast.body as AstNode[]) {
      if (node.type === "EmptyStatement") continue;
      const expr = node.expression as AstNode | undefined;
      if (
        node.type !== "ExpressionStatement" ||
        !expr ||
        expr.type !== "CallExpression" ||
        !dbRoot(expr)
      )
        return null;
      let call: AstNode = expr;
      let calls = 0;
      while (call.type === "CallExpression") {
        if (!(call.arguments as AstNode[]).every(isShellLiteral)) return null;
        const callee = call.callee as AstNode;
        if (callee.type !== "MemberExpression" || callee.computed) return null;
        const object = callee.object as AstNode;
        const method = String((callee.property as AstNode).name);
        if (object.type === "Identifier" && method === "getName") return null;
        if (
          object.type === "CallExpression" &&
          !["getCollection", "getSiblingDB"].includes(
            String(((object.callee as AstNode).property as AstNode)?.name),
          ) &&
          !modifiers.has(method)
        )
          return null;
        calls++;
        call = object;
      }
      if (!calls || !content.slice(node.start, node.end).startsWith("db.")) return null;
      statements.push(compactShellStatement(content.slice(node.start, node.end)));
    }
    return statements;
  } catch {
    return null;
  }
}

/** 选区外只注入 helper 声明, 排除选区本身, 避免 const/function 重复定义。 */
export function selectionScript(fullContent: string, selection: string): string {
  const start = fullContent.indexOf(selection);
  const context =
    start < 0
      ? fullContent
      : fullContent.slice(0, start) +
        selection.replace(/[^\n]/g, " ") +
        fullContent.slice(start + selection.length);
  return `${extractPureHelpers(context)}\n${selection}`;
}

/** 一个要插 `await ` 的位置 */
interface AwaitSite {
  pos: number;
  end: number;
  wrap: boolean;
  alreadyAwaited: boolean;
  /** 所在函数 (null = 顶层) */
  fn: AstNode | null;
  /** null = db.* 链, 恒定要 await; 否则是具名函数调用, 被调函数变 async 时才要 */
  calleeName: string | null;
  calleeFn?: AstNode;
}

/** 一个 `arr.forEach(cb)` 之类的调用点 */
interface IterSite {
  callStart: number;
  callEnd: number;
  objStart: number;
  objEnd: number;
  calleeEnd: number;
  helper: string;
  cbNode: AstNode | null;
  cbName: string | null;
  fn: AstNode | null;
}

/**
 * AST 版改写 (主路径)。相比字符扫描版:
 *   - 只把**真的含 db 调用**的函数改成 async (不再一刀切给所有具名函数加 async,
 *     那会让纯计算 helper 的调用点也被 await, 在非 async 的箭头回调里直接语法错);
 *   - 箭头函数/函数表达式也纳入作用域跟踪, 里面的 db 调用同样能 await;
 *   - 回调变 async 后, `arr.forEach(cb)` 换成 `await __aForEach__(arr, cb)`,
 *     否则原生 forEach 不等回调, 顺序和结果都是错的;
 *   - 顶层最后一条表达式语句改成 `return`, 让脚本的"最后一个表达式"成为结果。
 *
 * 解析不了 (mongosh 特有语法) 或改写后语法不合法时返回 null, 由调用方回退。
 */
function awaitifyViaAst(code: string): string | null {
  let ast: AstNode;
  try {
    ast = Parser.parse(code, {
      ecmaVersion: "latest",
      allowAwaitOutsideFunction: true,
      allowReturnOutsideFunction: true,
    }) as unknown as AstNode;
  } catch {
    return null;
  }

  const fnByName = new Map<string, AstNode>();
  const alreadyAsync = new Set<AstNode>();
  const asyncInsertPos = new Map<AstNode, number>();
  /** getter/setter 不能加 async */
  const unmarkable = new Set<AstNode>();
  const awaitSites: AwaitSite[] = [];
  const iterSites: IterSite[] = [];
  const cursorLoops: AstNode[] = [];

  // 工厂和游标链保持同步, 只 await 真正执行数据库操作的调用。
  // 同时追踪 const coll=db.c / const cursor=coll.find() 这样的常用别名。
  type DbKind = "db" | "collection" | "cursor" | "value";
  const aliases = new Map<string, DbKind>([["db", "db"]]);
  const cursorModifiers = new Set(["sort", "limit", "skip", "projection", "pretty", "close"]);
  const kindOf = (node: AstNode): DbKind | undefined => {
    if (node.type === "Identifier") return aliases.get(String(node.name));
    if (node.type === "MemberExpression") {
      return kindOf(node.object as AstNode) === "db" ? "collection" : undefined;
    }
    if (node.type !== "CallExpression") return undefined;
    const callee = node.callee as AstNode;
    if (callee.type !== "MemberExpression") return undefined;
    const objectKind = kindOf(callee.object as AstNode);
    const prop = callee.property as AstNode;
    const method = String(callee.computed ? prop.value : prop.name);
    if (objectKind === "db") {
      if (method === "getSiblingDB") return "db";
      if (method === "getCollection") return "collection";
      return "value";
    }
    if (objectKind === "collection")
      return method === "find" || method === "aggregate" ? "cursor" : "value";
    if (objectKind === "cursor") return cursorModifiers.has(method) ? "cursor" : "value";
    return undefined;
  };
  const collectAliases = (node: AstNode): void => {
    if (
      node.type === "VariableDeclarator" &&
      isAstNode(node.id) &&
      node.id.type === "Identifier" &&
      isAstNode(node.init)
    ) {
      const kind = kindOf(node.init);
      if (kind && kind !== "value") aliases.set(String(node.id.name), kind);
    }
    for (const child of astChildren(node)) collectAliases(child);
  };
  collectAliases(ast);
  const collectFunctions = (node: AstNode): void => {
    if (node.type === "FunctionDeclaration" && isAstNode(node.id))
      fnByName.set(String(node.id.name), node);
    if (node.type === "VariableDeclarator" && isAstNode(node.id) && isAstNode(node.init)) {
      if (FUNC_TYPES.has(node.init.type)) fnByName.set(String(node.id.name), node.init);
      if (node.init.type === "ObjectExpression") {
        for (const prop of node.init.properties as AstNode[]) {
          if (isAstNode(prop.value) && FUNC_TYPES.has(prop.value.type) && isAstNode(prop.key))
            fnByName.set(
              `${String(node.id.name)}.${String(prop.key.name ?? prop.key.value)}`,
              prop.value,
            );
        }
      }
    }
    for (const child of astChildren(node)) collectFunctions(child);
  };
  collectFunctions(ast);
  const functionKey = (callee: AstNode): string | null => {
    if (callee.type === "Identifier") return String(callee.name);
    if (
      callee.type === "MemberExpression" &&
      !callee.computed &&
      isAstNode(callee.object) &&
      callee.object.type === "Identifier" &&
      isAstNode(callee.property)
    )
      return `${String(callee.object.name)}.${String(callee.property.name)}`;
    return null;
  };
  const collectParameterAliases = (node: AstNode): void => {
    if (node.type === "CallExpression") {
      const key = functionKey(node.callee as AstNode);
      const fn = key ? fnByName.get(key) : undefined;
      if (fn) {
        (fn.params as AstNode[]).forEach((param, i) => {
          const arg = (node.arguments as AstNode[])[i];
          const kind = arg ? kindOf(arg) : undefined;
          if (param.type === "Identifier" && kind && kind !== "value")
            aliases.set(String(param.name), kind);
        });
      }
    }
    for (const child of astChildren(node)) collectParameterAliases(child);
  };
  collectParameterAliases(ast);
  const addAwait = (
    node: AstNode,
    parent: AstNode | null,
    fn: AstNode | null,
    calleeName: string | null,
  ) => {
    awaitSites.push({
      pos: node.start,
      end: node.end,
      fn,
      calleeName,
      wrap:
        parent?.type === "MemberExpression" ||
        (parent?.type === "CallExpression" && parent.callee === node),
      alreadyAwaited: parent?.type === "AwaitExpression",
    });
  };

  const walk = (node: AstNode, parent: AstNode | null, fn: AstNode | null): void => {
    if (
      node.type === "ForOfStatement" &&
      isAstNode(node.right) &&
      kindOf(node.right) === "cursor"
    ) {
      addAwait(node.right, node, fn, null);
      awaitSites[awaitSites.length - 1].alreadyAwaited = true;
      if (!node.await) cursorLoops.push(node);
    }
    if (node.type === "FunctionDeclaration") {
      const id = node.id;
      if (isAstNode(id) && typeof id.name === "string") fnByName.set(id.name, node);
    } else if (node.type === "VariableDeclarator") {
      const id = node.id;
      const init = node.init;
      if (
        isAstNode(id) &&
        id.type === "Identifier" &&
        typeof id.name === "string" &&
        isAstNode(init) &&
        FUNC_TYPES.has(init.type)
      ) {
        fnByName.set(id.name, init);
      }
    }

    if (FUNC_TYPES.has(node.type)) {
      if (node.async === true) alreadyAsync.add(node);
      let pos = node.start;
      if (parent && (parent.type === "Property" || parent.type === "MethodDefinition")) {
        const pv = parent.value;
        const key = parent.key;
        if (isAstNode(pv) && pv === node) {
          const kind = typeof parent.kind === "string" ? parent.kind : "";
          if (kind === "get" || kind === "set") unmarkable.add(node);
          // 方法简写 `foo() {}`: 节点从参数括号开始, async 要插在方法名前
          if ((parent.method === true || parent.type === "MethodDefinition") && isAstNode(key)) {
            pos = key.start;
          }
        }
      }
      asyncInsertPos.set(node, pos);
    }

    if (node.type === "CallExpression") {
      const callee = node.callee;
      if (kindOf(node) === "value") addAwait(node, parent, fn, null);
      const key = isAstNode(callee) ? functionKey(callee) : null;
      if (key && fnByName.has(key)) addAwait(node, parent, fn, key);
      if (isAstNode(callee) && FUNC_TYPES.has(callee.type)) {
        addAwait(node, parent, fn, null);
        awaitSites[awaitSites.length - 1].calleeFn = callee;
      }
      if (
        isAstNode(callee) &&
        callee.type === "MemberExpression" &&
        callee.computed !== true &&
        callee.optional !== true &&
        node.optional !== true
      ) {
        const prop = callee.property;
        const obj = callee.object;
        const args = Array.isArray(node.arguments) ? node.arguments.filter(isAstNode) : [];
        const helper =
          isAstNode(prop) && typeof prop.name === "string"
            ? ASYNC_ITER_HELPERS[prop.name]
            : undefined;
        if (helper && isAstNode(obj) && kindOf(obj) !== "cursor" && args.length > 0) {
          const first = args[0];
          iterSites.push({
            callStart: node.start,
            callEnd: node.end,
            objStart: obj.start,
            objEnd: obj.end,
            calleeEnd: callee.end,
            helper,
            cbNode: FUNC_TYPES.has(first.type) ? first : null,
            cbName:
              first.type === "Identifier" && typeof first.name === "string" ? first.name : null,
            fn,
          });
        }
      }
    }

    const nextFn = FUNC_TYPES.has(node.type) ? node : fn;
    for (const child of astChildren(node)) walk(child, node, nextFn);
  };
  walk(ast, null, null);

  // 谁必须变 async: 含 await 的函数 -> 它的调用点也要 await -> 再传染上去, 迭代到不动为止
  const asyncFns = new Set<AstNode>(alreadyAsync);
  const isAsyncName = (name: string): boolean => {
    const f = fnByName.get(name);
    return !!f && asyncFns.has(f);
  };
  const activeAwait = new Set<AwaitSite>();
  const activeIter = new Set<IterSite>();
  for (let guard = 0; guard < 64; guard++) {
    let changed = false;
    for (const site of awaitSites) {
      if (activeAwait.has(site)) continue;
      if (site.calleeFn && !asyncFns.has(site.calleeFn)) continue;
      if (site.calleeName !== null && !isAsyncName(site.calleeName)) continue;
      activeAwait.add(site);
      if (site.fn && !asyncFns.has(site.fn)) {
        asyncFns.add(site.fn);
        changed = true;
      }
    }
    for (const site of iterSites) {
      if (activeIter.has(site)) continue;
      const cb = site.cbNode ?? (site.cbName ? (fnByName.get(site.cbName) ?? null) : null);
      if (!cb || !asyncFns.has(cb)) continue;
      activeIter.add(site);
      if (site.fn && !asyncFns.has(site.fn)) {
        asyncFns.add(site.fn);
        changed = true;
      }
    }
    if (!changed) break;
  }

  const edits: SrcEdit[] = [];
  for (const loop of cursorLoops) {
    edits.push({ start: loop.start + 3, end: loop.start + 3, text: " await", order: 0, span: 0 });
  }
  for (const f of asyncFns) {
    if (alreadyAsync.has(f) || unmarkable.has(f)) continue;
    const pos = asyncInsertPos.get(f);
    if (pos === undefined) continue;
    edits.push({ start: pos, end: pos, text: "async ", order: 0, span: 0 });
  }
  for (const site of activeIter) {
    const parenPos = code.indexOf("(", site.calleeEnd);
    if (parenPos < 0) continue;
    // `OBJ.forEach(` -> `await __aForEach__(OBJ, `
    edits.push({
      start: site.objStart,
      end: site.objStart,
      text: `await ${site.helper}(`,
      order: 1,
      span: site.callEnd - site.callStart,
    });
    edits.push({ start: site.objEnd, end: parenPos + 1, text: ", ", order: 1, span: 0 });
  }
  for (const site of activeAwait) {
    if (site.alreadyAwaited || [...activeIter].some((iter) => iter.callStart === site.pos))
      continue;
    edits.push({
      start: site.pos,
      end: site.pos,
      text: site.wrap ? "(await " : "await ",
      order: 2,
      span: 0,
    });
    if (site.wrap) edits.push({ start: site.end, end: site.end, text: ")", order: -2, span: 0 });
  }
  // 顶层最后一条表达式语句 -> return, 脚本的"最后一个表达式"当结果显示
  const topBody = Array.isArray(ast.body) ? ast.body.filter(isAstNode) : [];
  const lastStmt = topBody.length > 0 ? topBody[topBody.length - 1] : null;
  if (lastStmt && lastStmt.type === "ExpressionStatement") {
    edits.push({ start: lastStmt.start, end: lastStmt.start, text: "return ", order: -1, span: 0 });
  }

  edits.sort((a, b) => a.start - b.start || a.order - b.order || b.span - a.span);
  let out = "";
  let cursor = 0;
  for (const e of edits) {
    if (e.start < cursor) return null; // 编辑区间重叠 (不该发生) -> 放弃 AST 版
    out += code.slice(cursor, e.start) + e.text;
    cursor = Math.max(cursor, e.end);
  }
  out += code.slice(cursor);

  // 保险: 改写后必须还是合法 JS, 否则宁可退回原策略
  try {
    Parser.parse(out, {
      ecmaVersion: "latest",
      allowAwaitOutsideFunction: true,
      allowReturnOutsideFunction: true,
    });
  } catch {
    return null;
  }
  return out;
}

/** 会把里面的 db 调用变成"依赖上下文"的语法结构 —— 这些里面的 db 语句不能单拎出来跑 */
const NESTING_TYPES = new Set([
  "FunctionDeclaration",
  "FunctionExpression",
  "ArrowFunctionExpression",
  "IfStatement",
  "ForStatement",
  "ForInStatement",
  "ForOfStatement",
  "WhileStatement",
  "DoWhileStatement",
  "TryStatement",
  "SwitchStatement",
  "BlockStatement",
  "LabeledStatement",
]);

/**
 * 内容里是否存在**嵌套**的 db 调用 (在函数体 / if / for / try / forEach 回调里)。
 *
 * 这种脚本必须整段走 script mode: 逐条抽出来单独执行会丢掉上下文 ——
 * `function ensure(coll){ db.getCollection(coll).createIndex(...) }` 被单拎出来时
 * `coll` 根本不存在, 而 `db.createCollection(c)` 这种 db 级方法拆出来后
 * 后端只会回 "格式错误, 需要 db.collection.method(...)"。
 *
 * 解析不了时退回一个保守的正则: 有缩进的 db. 行 + 同文件里有 function/if/for。
 */
export function hasNestedDbCall(content: string): boolean {
  const code = stripUseStatements(content);
  let ast: AstNode;
  try {
    ast = Parser.parse(code, {
      ecmaVersion: "latest",
      allowAwaitOutsideFunction: true,
      allowReturnOutsideFunction: true,
    }) as unknown as AstNode;
  } catch {
    return (
      /(^|\n)[ \t]+db\s*[.[]/.test(content) &&
      /\b(function|=>|if\s*\(|for\s*\(|forEach)\b/.test(content)
    );
  }

  let found = false;
  const walk = (node: AstNode, parent: AstNode | null, nested: boolean): void => {
    if (found) return;
    if (
      nested &&
      node.type === "Identifier" &&
      node.name === "db" &&
      parent &&
      parent.type === "MemberExpression"
    ) {
      const po = parent.object;
      if (isAstNode(po) && po === node) {
        found = true;
        return;
      }
    }
    const nextNested = nested || NESTING_TYPES.has(node.type);
    for (const child of astChildren(node)) walk(child, node, nextNested);
  };
  walk(ast, null, false);
  return found;
}

/**
 * 让 mongosh 那种同步写法在 webview 沙箱里成立: 把 db 读操作 await 成真正的后端查询。
 * 主路径是 AST 版 (awaitifyViaAst); 解析不了时退回下面的字符扫描版。
 */
export function awaitifyDbCalls(code: string): string {
  return awaitifyViaAst(code) ?? awaitifyDbCallsScan(code);
}

/**
 * 字符扫描版 (兜底): acorn 解析不了整段代码时用。
 *   1. 每个**具名** `function foo(){}` 改成 `async function foo(){}`;
 *   2. 函数体内 / 顶层的 db. / db[ 调用一律加 await;
 *   3. 对这些具名函数的**调用点**也加 await。
 * 只改具名 function + 顶层; 箭头函数体内不插 await (非 async 作用域里插会语法错)。
 */
function awaitifyDbCallsScan(code: string): string {
  const funcNames = collectFunctionNames(code);
  let out = "";
  let i = 0;
  const n = code.length;
  let inStr = false;
  let strCh = "";
  let inLine = false;
  let inBlock = false;
  let braceDepth = 0;
  // 每进入一个 function 体压入 { 该体的 braceDepth, 是否 async }
  const funcStack: { depth: number; isAsync: boolean }[] = [];
  let pendingFunc: { isAsync: boolean } | null = null; // 见到 function 关键字, 等它的 {
  let pendingAsyncModifier = false; // 见到 `async` 修饰, 下一个 function 已是 async
  const isIdent = (ch: string) => /[\w$]/.test(ch || "");
  const enclosingAsync = () =>
    funcStack.length === 0 ? true : funcStack[funcStack.length - 1].isAsync;

  while (i < n) {
    const c = code[i];
    const next = code[i + 1];

    if (inLine) {
      out += c;
      if (c === "\n") inLine = false;
      i++;
      continue;
    }
    if (inBlock) {
      out += c;
      if (c === "*" && next === "/") {
        out += next;
        i += 2;
        inBlock = false;
        continue;
      }
      i++;
      continue;
    }
    if (inStr) {
      out += c;
      if (c === "\\" && i + 1 < n) {
        out += next;
        i += 2;
        continue;
      }
      if (c === strCh) inStr = false;
      i++;
      continue;
    }
    if (c === "/" && next === "/") {
      inLine = true;
      out += c;
      i++;
      continue;
    }
    if (c === "/" && next === "*") {
      inBlock = true;
      out += c;
      i++;
      continue;
    }
    if (c === '"' || c === "'" || c === "`") {
      inStr = true;
      strCh = c;
      out += c;
      i++;
      continue;
    }
    // `async` 修饰符: 若紧跟 function, 记下让 function 分支别重复插 async
    if (
      c === "a" &&
      code.startsWith("async", i) &&
      !isIdent(code[i - 1]) &&
      code[i - 1] !== "." &&
      !isIdent(code[i + 5])
    ) {
      let j = i + 5;
      while (j < n && /\s/.test(code[j])) j++;
      if (code.startsWith("function", j)) pendingAsyncModifier = true;
      out += "async";
      i += 5;
      continue;
    }
    // function 关键字: 具名的改成 async, 并直接消费掉函数名 (避免被下方调用检测器误判)
    if (
      c === "f" &&
      code.startsWith("function", i) &&
      !isIdent(code[i - 1]) &&
      !isIdent(code[i + 8])
    ) {
      let j = i + 8;
      while (j < n && /\s/.test(code[j])) j++;
      let k = j;
      while (k < n && isIdent(code[k])) k++;
      const isNamed = k > j;
      const alreadyAsync = pendingAsyncModifier;
      pendingAsyncModifier = false;
      const willBeAsync = isNamed || alreadyAsync;
      if (isNamed && !alreadyAsync) out += "async ";
      out += code.slice(i, k); // "function" + 空白 + 名字
      i = k;
      pendingFunc = { isAsync: willBeAsync };
      continue;
    }
    if (c === "{") {
      braceDepth++;
      if (pendingFunc) {
        funcStack.push({ depth: braceDepth, isAsync: pendingFunc.isAsync });
        pendingFunc = null;
      }
      out += c;
      i++;
      continue;
    }
    if (c === "}") {
      if (funcStack.length && funcStack[funcStack.length - 1].depth === braceDepth) {
        funcStack.pop();
      }
      braceDepth--;
      out += c;
      i++;
      continue;
    }
    // db. / db[ -> 加 await (所处作用域是 async 时才加, 否则会是语法错)
    if (
      c === "d" &&
      next === "b" &&
      (code[i + 2] === "." || code[i + 2] === "[") &&
      !isIdent(code[i - 1]) &&
      code[i - 1] !== "."
    ) {
      out += enclosingAsync() ? "await db" : "db";
      i += 2;
      continue;
    }
    // 标识符: 若是"具名函数的调用" (紧跟 `(`), 在 async 作用域里加 await
    if (isIdent(c) && !isIdent(code[i - 1]) && code[i - 1] !== ".") {
      let k = i;
      let ident = "";
      while (k < n && isIdent(code[k])) ident += code[k++];
      if (funcNames.has(ident)) {
        let j = k;
        while (j < n && /\s/.test(code[j])) j++;
        // 排除 `new Foo()` (await new 不合法) 和非调用
        const isCall = code[j] === "(";
        const afterNew = /(^|[^\w$])new\s*$/.test(out);
        if (isCall && !afterNew && enclosingAsync()) out += "await ";
      }
      out += ident;
      i = k;
      continue;
    }
    out += c;
    i++;
  }
  return out;
}

/**
 * 在 webview JS 引擎里**完整执行**一段命令式脚本。
 * - db 读操作 (findOne/find().toArray()/countDocuments/...) 真的发后端查询拿真实数据;
 * - db 写操作交给 runWrite 立即执行, 后续语句可读取写入结果; 未传时仅收集;
 * - print()/printjson() 输出被捕获进 output。
 * 任意环节抛错 -> error 带信息, ops/output 给出错前已收集的部分。
 *
 * @param loadedHelpers  由 load("...") 引入的外部文件内容 (已拼接好)。
 * @param runRead        把重建好的 db 读语句发后端执行的回调。
 * @param runWrite       写操作执行回调; 返回真实结果, 抛错可被脚本的 try/catch 捕获。
 */
export async function collectScriptOps(
  fullContent: string,
  loadedHelpers: string,
  runRead: ScriptReadRunner,
  runWrite?: ScriptWriteRunner,
  database = "",
  environment: ScriptEnvironment = {},
): Promise<ScriptRunResult> {
  const merged = `${prepareShellScript(loadedHelpers)}\n${prepareShellScript(fullContent)}`;
  const code = awaitifyDbCalls(merged);

  const body = `
${TYPE_STUBS}
const load = () => true;
const __out__ = [];
const __ops__ = [];
const __fmt__ = (x) => (typeof x === 'object' && x !== null ? JSON.stringify(x) : String(x));
const print = (...a) => { __out__.push(a.map(__fmt__).join(' ')); };
const printjson = (x) => { __out__.push(JSON.stringify(x, null, 2)); };
// Date 实例要渲染成 {$date}, 否则 JSON.stringify 把它变成普通字符串, 查询条件就对不上了
const __keepDates__ = function (key, val) {
  const raw = this[key];
  if (raw instanceof Date) return { $date: raw.toISOString() };
  if (raw instanceof RegExp) return { $regularExpression: { pattern: raw.source, options: raw.flags } };
  if (typeof raw === 'bigint') return { $numberLong: String(raw) };
  return val;
};
const __renderArgs__ = (args) =>
  args.map((a) => (a === undefined ? 'undefined' : JSON.stringify(a, __keepDates__))).join(', ');
// 串行版数组方法: awaitify 把含 db 调用的 arr.forEach(cb) 改写成 await __aForEach__(arr, cb),
// 因为原生 forEach/map 不会等 async 回调 (顺序乱, 结果全是 Promise)。
const __aForEach__ = async (arr, fn, thisArg) => { const a = Array.from(await arr); for (let i = 0; i < a.length; i++) await fn.call(thisArg, a[i], i, a); };
const __aMap__ = async (arr, fn, thisArg) => { const a = Array.from(await arr); const r = []; for (let i = 0; i < a.length; i++) r.push(await fn.call(thisArg, a[i], i, a)); return r; };
const __aFilter__ = async (arr, fn, thisArg) => { const a = Array.from(await arr); const r = []; for (let i = 0; i < a.length; i++) { if (await fn.call(thisArg, a[i], i, a)) r.push(a[i]); } return r; };
const __aSome__ = async (arr, fn, thisArg) => { const a = Array.from(await arr); for (let i = 0; i < a.length; i++) { if (await fn.call(thisArg, a[i], i, a)) return true; } return false; };
const __aEvery__ = async (arr, fn, thisArg) => { const a = Array.from(await arr); for (let i = 0; i < a.length; i++) { if (!(await fn.call(thisArg, a[i], i, a))) return false; } return true; };
const __aFind__ = async (arr, fn, thisArg) => { const a = Array.from(await arr); for (let i = 0; i < a.length; i++) { if (await fn.call(thisArg, a[i], i, a)) return a[i]; } return undefined; };
const __aFindIndex__ = async (arr, fn, thisArg) => { const a = Array.from(await arr); for (let i = 0; i < a.length; i++) { if (await fn.call(thisArg, a[i], i, a)) return i; } return -1; };
const __aFlatMap__ = async (arr, fn, thisArg) => (await __aMap__(arr, fn, thisArg)).flat(1);
async function __aReduce__(arr, fn, ...rest) {
  const a = Array.from(await arr); let acc; let i = 0;
  if (!rest.length && !a.length) throw new TypeError('Reduce of empty array with no initial value');
  if (rest.length) acc = rest[0]; else { acc = a[0]; i = 1; }
  for (; i < a.length; i++) acc = await fn(acc, a[i], i, a);
  return acc;
}
const __ack__ = (method) => {
  if (method === 'insertOne') return { acknowledged: true, insertedId: { $oid: '0'.repeat(24) } };
  if (method === 'insertMany') return { acknowledged: true, insertedIds: {} };
  if (method === 'bulkWrite') return { acknowledged: true, insertedCount: 0, matchedCount: 0, modifiedCount: 0, deletedCount: 0, upsertedCount: 0 };
  if (method === 'findOneAndUpdate' || method === 'findOneAndReplace' || method === 'findOneAndDelete') return null;
  return { acknowledged: true, matchedCount: 0, modifiedCount: 0, deletedCount: 0, upsertedCount: 0 };
};
// __hydrate__: 把后端返回的 BSON Extended JSON ({$oid}/{$date}/{$numberLong}) 递归补上
// mongosh 风格的访问方法 (_id.str / date.getTime() 等), 让用户脚本能像 mongosh 一样写.
// 原 $xxx 字段保留, 不影响序列化回后端.
const __hydrate__ = (v) => {
  if (v === null || typeof v !== 'object') return v;
  if (Array.isArray(v)) { for (let i = 0; i < v.length; i++) v[i] = __hydrate__(v[i]); return v; }
  const keys = Object.keys(v);
  if (keys.length === 1 && typeof v.$oid === 'string') {
    const s = v.$oid;
    Object.defineProperty(v, 'str', { value: s, enumerable: false });
    v.toString = () => s;
    v.valueOf = () => s;
    return v;
  }
  if (keys.length === 1 && '$date' in v) {
    const raw = v.$date;
    let ms = NaN;
    if (typeof raw === 'string') ms = new Date(raw).getTime();
    else if (typeof raw === 'number') ms = raw;
    else if (raw && typeof raw.$numberLong === 'string') ms = parseInt(raw.$numberLong);
    if (!isNaN(ms)) {
      const d = new Date(ms);
      Object.defineProperty(v, 'getTime', { value: () => ms, enumerable: false });
      Object.defineProperty(v, 'toISOString', { value: () => d.toISOString(), enumerable: false });
      v.toString = () => d.toISOString();
      v.valueOf = () => ms;
    }
    return v;
  }
  if (keys.length === 1 && typeof v.$numberLong === 'string') {
    const n = v.$numberLong;
    v.toString = () => n;
    v.valueOf = () => Number(n);
    return v;
  }
  for (const k of keys) v[k] = __hydrate__(v[k]);
  return v;
};
const __write__ = async (render, method, args) => {
  __ops__.push({ collRender: render, method, args });
  if (!__runWrite__) {
    return render === 'db' ? { ok: 1 } : __ack__(method);
  }
  const r = await __runWrite__(render + '.' + method + '(' + __renderArgs__(args) + ')');
  return r.documents.length ? __hydrate__(r.documents[0]) : null;
};
// 把"最终解析为数组的 Promise"包装成既可 await、又能直接链式调用数组方法的对象,
// 让 mongosh 传统同步写法 db.coll.find().toArray().map(...).filter(...) 成立
// (toArray 实际是异步的, 直接 .map 会报 "map is not a function")。
const __bindThen__ = (p, k) => {
  const f = p[k];
  return typeof f === 'function' ? f.bind(p) : f;
};
// 成员包装: 既可以当方法调用 (x.indexOf('a')), 也可以直接 await 取属性 (x.length)
const __thenableMember__ = (p, m) => {
  const valueOf = () => p.then((arr) => (arr == null ? undefined : arr[m]));
  return new Proxy(function () {}, {
    get(_, k) {
      if (k === 'then' || k === 'catch' || k === 'finally') return __bindThen__(valueOf(), k);
      return __thenableMember__(valueOf(), k);
    },
    apply(_t, _this, args) {
      return __thenableArray__(
        p.then((arr) => {
          const v = arr == null ? undefined : arr[m];
          return typeof v === 'function' ? v.apply(arr, args) : v;
        }),
      );
    },
  });
};
const __thenableArray__ = (p) => new Proxy(function () {}, {
  get(_, m) {
    if (m === 'then' || m === 'catch' || m === 'finally') return __bindThen__(p, m);
    // 任意数组方法/属性: 解析后再应用, 结果继续包一层, 保持可链式 & 可 await
    return __thenableMember__(p, m);
  },
});
// 游标: 链式方法累积, 终结方法 (toArray/forEach/...) 才真去后端查
const __mkCursor__ = (render, baseMethod, baseArgs) => {
  const chain = [];
  let pending;
  let position = 0;
  const stmt = () => {
    let s = render + '.' + baseMethod + '(' + __renderArgs__(baseArgs) + ')';
    for (const ch of chain) s += '.' + ch.method + '(' + __renderArgs__(ch.args) + ')';
    return s;
  };
  const docs = () => pending ??= __runRead__(stmt()).then((r) => r.documents.map(__hydrate__));
  const cur = new Proxy(function () {}, {
    get(_, m) {
      if (m === Symbol.asyncIterator) return async function* () {
        const a = await docs();
        while (position < a.length) yield a[position++];
      };
      const mm = String(m);
      // 让游标本身可 await: await db.coll.find({}) 直接拿文档数组
      // (不实现 then 的话 await 会把它当 thenable 挂住, 永远不 resolve)
      if (mm === 'then' || mm === 'catch' || mm === 'finally') {
        const p = docs().then((a) => a.slice(position));
        const f = p[mm];
        return typeof f === 'function' ? f.bind(p) : f;
      }
      if (mm === 'toArray') return () => __thenableArray__((async () => { const a = await docs(); const remaining = a.slice(position); position = a.length; return remaining; })());
      if (mm === 'forEach') return async (fn) => { const a = await docs(); while (position < a.length) await fn(a[position++]); };
      if (mm === 'map') return (fn) => __thenableArray__((async () => { const a = await docs(); const out = []; while (position < a.length) out.push(await fn(a[position++])); return out; })());
      if (mm === 'count' || mm === 'size' || mm === 'itcount' || mm === 'length')
        return async () => (await docs()).length;
      if (mm === 'hasNext') return async () => position < (await docs()).length;
      if (mm === 'next' || mm === 'tryNext')
        return async () => { const a = await docs(); return position < a.length ? a[position++] : null; };
      if (mm === 'pretty') return () => cur;
      if (mm === 'close') return () => { pending = Promise.resolve([]); position = 0; };
      if (['sort', 'limit', 'skip', 'projection'].includes(mm)) return (...a) => {
        if (pending) throw new Error('游标已开始读取, 不能再修改 ' + mm);
        chain.push({ method: mm, args: a }); return cur;
      };
      throw new Error('不支持的游标方法: ' + mm);
    },
  });
  return cur;
};
const __mkColl__ = (render) => new Proxy({}, {
  get(_, m) {
    if (m === 'then' || m === 'catch' || m === 'finally' || typeof m === 'symbol') return undefined;
    const method = String(m);
    // find/aggregate 同步返回游标 (这样 .toArray() 能链上去再 await)
    if (method === 'find' || method === 'aggregate') {
      return (...args) => __mkCursor__(render, method, args);
    }
    // 索引巡检脚本常用: 走后端 listIndexes, 拿 mongosh 同款索引文档
    if (method === 'getIndexes' || method === 'listIndexes') {
      return () => __thenableArray__((async () =>
        (await __runRead__(render + '.getIndexes()')).documents.map(__hydrate__)
      )());
    }
    // distinct 返回数组: 用 thenableArray 让 .distinct(...).map(...) 也能链式
    if (method === 'distinct') {
      return (...args) => __thenableArray__((async () =>
        (await __runRead__(render + '.distinct(' + __renderArgs__(args) + ')')).documents.map((d) => __hydrate__(d && typeof d === 'object' && '_index' in d && 'value' in d ? d.value : d))
      )());
    }
    return async (...args) => {
      if (__WRITE__.has(method)) {
        return __write__(render, method, args);
      }
      if (method === 'findOne') {
        const r = await __runRead__(render + '.findOne(' + __renderArgs__(args) + ')');
        return r.documents.length ? __hydrate__(r.documents[0]) : null;
      }
      if (method === 'countDocuments' || method === 'count' || method === 'estimatedDocumentCount') {
        const r = await __runRead__(render + '.' + (method === 'count' ? 'countDocuments' : method) + '(' + __renderArgs__(args) + ')');
        return r.count;
      }
      throw new Error('不支持的集合方法: ' + method);
    };
  },
});
const __mkDb__ = (render, name) => new Proxy({}, {
  get(_, prop) {
    if (prop === 'then' || prop === 'catch' || prop === 'finally' || typeof prop === 'symbol') return undefined;
    if (prop === 'getCollection') {
      return (coll) => __mkColl__(render + '.getCollection(' + JSON.stringify(String(coll)) + ')');
    }
    if (prop === 'getSiblingDB') return (sibling) => __mkDb__('db.getSiblingDB(' + JSON.stringify(String(sibling)) + ')', String(sibling));
    if (prop === 'getName') return () => name;
    // 返回 thenableArray 而不是裸 Promise: awaitify 的 await 加在整条链最前面
    // (await db.getCollectionNames().indexOf(x)), 链式方法是在 await 之前调的,
    // 裸 Promise 上没有 indexOf/includes/map, 会报 "is not a function"。
    if (prop === 'getCollectionNames') {
      return () => __thenableArray__((async () =>
        (await __runRead__(render + '.getCollectionNames()')).documents.map((d) => d.name)
      )());
    }
    if (prop === 'getCollectionInfos') {
      return (...args) => __thenableArray__((async () =>
        (await __runRead__(render + '.getCollectionInfos(' + __renderArgs__(args) + ')')).documents
      )());
    }
    // db 级写操作和集合级写操作共用执行回调
    if (['createCollection', 'dropCollection', 'createUser', 'dropUser'].includes(prop)) {
      return (...args) => __write__(render, String(prop), args);
    }
    if (['getUser', 'getUsers', 'getRole', 'getRoles'].includes(prop)) return async (...args) => {
      const r = await __runRead__(render + '.' + prop + '(' + __renderArgs__(args) + ')');
      return prop === 'getUser' || prop === 'getRole' ? __hydrate__(r.documents[0] ?? null) : r.documents.map(__hydrate__);
    };
    return __mkColl__(/^[a-zA-Z_$][a-zA-Z0-9_$]*$/.test(String(prop))
      ? render + '.' + String(prop)
      : render + '.getCollection(' + JSON.stringify(String(prop)) + ')');
  },
});
let db = __mkDb__('db', __database__);
let __err__ = null;
let __value__ = undefined;
try {
  // 包一层 async IIFE: 用户脚本里的顶层 return; 只从这里返回, 不会跳过下面的收尾
  __value__ = await (async () => {
${code}
  })();
} catch (e) {
  __err__ = e && e.message ? String(e.message) : String(e);
}
return { ops: __ops__, output: __out__, error: __err__, value: __value__ };
`;

  try {
    const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor as new (
      ...args: string[]
    ) => (...a: unknown[]) => Promise<unknown>;
    // eslint-disable-next-line new-cap
    const fn = new AsyncFunction(
      "__WRITE__",
      "__runRead__",
      "__runWrite__",
      "__database__",
      "__environment__",
      body,
    );
    const result = (await fn(WRITE_METHODS, runRead, runWrite, database, environment)) as {
      ops?: unknown;
      output?: unknown;
      error?: unknown;
      value?: unknown;
    };
    const ops: ScriptOp[] = Array.isArray(result?.ops)
      ? result.ops.map((op) => {
          const o = op as ScriptOp;
          return {
            collRender: String(o.collRender),
            method: String(o.method),
            args: Array.isArray(o.args) ? o.args : [],
          };
        })
      : [];
    const output: string[] = Array.isArray(result?.output)
      ? result.output.map((s) => String(s))
      : [];
    const error = result?.error != null ? String(result.error) : null;
    return { ops, output, error, value: result?.value };
  } catch (e) {
    // 编译/运行失败时, 用 acorn (纯 JS parser) 重新解析 fullContent, 精确定位行列号.
    // V8 的 new AsyncFunction 编译错时不在 message 里带位置, acorn 的 SyntaxError 带
    // err.loc.{line,column}, 能直接告诉用户出错在 user code 的哪一行哪一列.
    let detail = String(e);
    try {
      // 先尝试解析原始 fullContent (用户编辑器里的内容, 不是 awaitifyDbCalls 处理后)
      // allowAwaitOutsideFunction 让顶层 await 不报错 (mongosh 风格脚本里常见)
      Parser.parse(fullContent, {
        ecmaVersion: "latest",
        sourceType: "script",
        allowAwaitOutsideFunction: true,
        allowReturnOutsideFunction: true,
      });
      // fullContent 本身合法; 再试试 loadedHelpers (load() 进来的)
      if (loadedHelpers) {
        Parser.parse(loadedHelpers, {
          ecmaVersion: "latest",
          sourceType: "script",
          allowAwaitOutsideFunction: true,
          allowReturnOutsideFunction: true,
        });
      }
      // 两部分都合法 -> 是 MongoPilot 包装层 (awaitifyDbCalls / body 拼接) 的 bug
      detail = `${String(e)} (MongoPilot 内部错误, 用户脚本本身可编译; 请把脚本贴给开发者)`;
    } catch (acornE) {
      const ae = acornE as Error & { loc?: { line: number; column: number }; pos?: number };
      const loc = ae.loc;
      if (loc) {
        // 抠出错附近 ±40 字符上下文
        const source = fullContent; // 先按 fullContent 计算; helpers 出错少见
        const lines = source.split("\n");
        const errLine = lines[loc.line - 1] ?? "";
        const ctxStart = Math.max(0, loc.column - 30);
        const ctxEnd = Math.min(errLine.length, loc.column + 30);
        const ctx = errLine.slice(ctxStart, ctxEnd);
        const marker = " ".repeat(loc.column - ctxStart) + "^";
        detail =
          `用户脚本语法错 @ 第${loc.line}行第${loc.column}列: ${ae.message}\n` +
          `  ${ctx}\n  ${marker}\n` +
          `(检查字符串内嵌引号是否成对、转义是否正确; 长字符串建议用 \` 模板字符串包)`;
      } else {
        detail = `用户脚本语法错: ${ae.message}`;
      }
    }
    // 同时把 webview 实际拿到的 user code (awaitifyDbCalls 处理后) 复制到剪贴板,
    // 方便用户直接粘贴给开发者诊断 (可能跟硬盘上的脚本文件不一致 — Monaco 是 in-memory).
    try {
      if (typeof navigator !== "undefined" && navigator.clipboard?.writeText) {
        await navigator.clipboard.writeText(
          `===== fullContent (Monaco editor 内容) =====\n${fullContent}\n\n===== loadedHelpers (load() 引入) =====\n${loadedHelpers}\n\n===== awaitifyDbCalls 处理后 =====\n${code}`,
        );
        detail += "\n(脚本完整内容已复制到剪贴板, 可粘贴给开发者诊断)";
      }
    } catch {
      /* 剪贴板权限可能被拒绝, 静默忽略 */
    }
    return { ops: [], output: [], error: detail };
  }
}

/** 把收集到的脚本操作渲染成后端能执行的 `db.coll.method(JSON...)` 语句 */
export function scriptOpToStatement(op: ScriptOp): string {
  const renderArgs = op.args
    .map((a) => (a === undefined ? "undefined" : stringifyKeepDates(a)))
    .join(", ");
  return `${op.collRender}.${op.method}(${renderArgs})`;
}
