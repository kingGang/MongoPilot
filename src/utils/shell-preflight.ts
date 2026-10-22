import { Parser } from "acorn";

export interface ShellBoundary {
  id: string;
  line: number;
  database: string | null;
  collection: string | null;
  method: string;
  write: boolean;
  conditional: boolean;
  filter?: Record<string, unknown>;
  upsert: boolean | null;
  single: boolean;
  insertCount?: number;
  destinations: string[];
  notes: string[];
  source: string;
}
export interface ShellPreflight {
  operations: ShellBoundary[];
  warnings: string[];
  complete: boolean;
}
// This module interprets AST shapes only. It never evaluates editor JavaScript,
// helpers, load(), database reads, or a simulated write result.
const unknown = Symbol("dynamic");
type Value = unknown;
type Env = Map<string, Value>;
type Node = any;
interface Target {
  tag: "database" | "collection";
  database: string;
  collection?: string;
}
const target = (v: any): v is Target => v && (v.tag === "database" || v.tag === "collection");
const reads = new Set([
  "find",
  "findOne",
  "count",
  "countDocuments",
  "estimatedDocumentCount",
  "distinct",
  "aggregate",
  "getIndexes",
  "listIndexes",
  "getCollectionNames",
  "getCollectionInfos",
  "getUser",
  "getUsers",
  "getRole",
  "getRoles",
]);
const writes = new Set([
  "insertOne",
  "insertMany",
  "updateOne",
  "updateMany",
  "replaceOne",
  "deleteOne",
  "deleteMany",
  "findOneAndUpdate",
  "findOneAndReplace",
  "findOneAndDelete",
  "createIndex",
  "dropIndex",
  "createCollection",
  "dropCollection",
  "drop",
  "dropDatabase",
  "renameCollection",
  "createUser",
  "dropUser",
  "bulkWrite",
  "findAndModify",
]);
const terminals = new Set([
  "sort",
  "limit",
  "skip",
  "projection",
  "hint",
  "collation",
  "let",
  "toArray",
  "next",
  "hasNext",
  "forEach",
  "map",
  "explain",
]);

export function analyzeShell(source: string, database: string): ShellPreflight {
  const report: ShellPreflight = { operations: [], warnings: [], complete: true };
  const warn = (text: string) => {
    report.complete = false;
    if (!report.warnings.includes(text)) report.warnings.push(text);
  };
  if (source.length > 200000)
    return { operations: [], warnings: ["脚本超过 200000 字符，未分析。"], complete: false };
  let tree: Node;
  try {
    tree = Parser.parse(source, {
      ecmaVersion: "latest",
      allowAwaitOutsideFunction: true,
      allowReturnOutsideFunction: true,
      locations: true,
    });
  } catch (error) {
    return {
      operations: [],
      warnings: [`语法无法静态解析：${String(error)}。show/use 元命令和 load 内容需单独审阅。`],
      complete: false,
    };
  }
  const env: Env = new Map([["db", { tag: "database", database }]]);
  const ownObject = (v: any): v is Record<string, unknown> =>
    v !== unknown && v !== null && typeof v === "object" && !Array.isArray(v) && !target(v);
  function value(n: Node, scope: Env, depth = 0): Value {
    if (!n || depth > 40) return unknown;
    const v = (node: Node) => value(node, scope, depth + 1);
    if (n.type === "Literal")
      return typeof n.value === "number" && !Number.isFinite(n.value)
        ? unknown
        : n.regex
          ? { $regularExpression: { pattern: n.regex.pattern, options: n.regex.flags } }
          : typeof n.value === "bigint"
            ? { $numberLong: String(n.value) }
            : n.value;
    if (n.type === "Identifier") return scope.has(n.name) ? scope.get(n.name) : unknown;
    if (n.type === "AwaitExpression" || n.type === "ChainExpression")
      return v(n.argument ?? n.expression);
    if (n.type === "ArrayExpression") {
      const a = n.elements.map(v);
      return a.includes(unknown) ? unknown : a;
    }
    if (n.type === "ObjectExpression") {
      const out = Object.create(null);
      for (const p of n.properties) {
        if (p.type !== "Property" || p.kind !== "init" || p.method) return unknown;
        const key = p.computed ? v(p.key) : (p.key.name ?? p.key.value);
        const val = v(p.value);
        if ((typeof key !== "string" && typeof key !== "number") || val === unknown) return unknown;
        out[String(key)] = val;
      }
      return out;
    }
    if (n.type === "TemplateLiteral") {
      const parts = n.expressions.map(v);
      if (parts.some((x: any) => !["string", "number", "boolean"].includes(typeof x)))
        return unknown;
      return n.quasis
        .map((q: any, i: number) => q.value.cooked + (i < parts.length ? String(parts[i]) : ""))
        .join("");
    }
    if (n.type === "UnaryExpression") {
      const a = v(n.argument);
      if (typeof a !== "number" && typeof a !== "boolean") return unknown;
      return n.operator === "-"
        ? -Number(a)
        : n.operator === "+"
          ? Number(a)
          : n.operator === "!"
            ? !a
            : unknown;
    }
    if (n.type === "BinaryExpression") {
      const a = v(n.left),
        b = v(n.right);
      if (
        !["number", "string", "boolean"].includes(typeof a) ||
        !["number", "string", "boolean"].includes(typeof b)
      )
        return unknown;
      if (n.operator === "+")
        return typeof a === "string" || typeof b === "string"
          ? String(a) + String(b)
          : Number(a) + Number(b);
      if (n.operator === "===") return a === b;
      if (n.operator === "!==") return a !== b;
      if (typeof a === "number" && typeof b === "number") {
        if (n.operator === "-") return a - b;
        if (n.operator === "*") return a * b;
        if (n.operator === "<") return a < b;
        if (n.operator === ">") return a > b;
      }
      return unknown;
    }
    if (n.type === "MemberExpression") {
      const object: any = v(n.object),
        key = n.computed ? v(n.property) : n.property.name;
      if (target(object) && object.tag === "database" && typeof key === "string")
        return { tag: "collection", database: object.database, collection: key };
      if (
        (ownObject(object) || Array.isArray(object)) &&
        (typeof key === "string" || typeof key === "number") &&
        Object.prototype.hasOwnProperty.call(object, key)
      )
        return (object as any)[key];
      return unknown;
    }
    if (n.type === "CallExpression" || n.type === "NewExpression") {
      const args = n.arguments.map(v);
      if (n.callee.type === "MemberExpression") {
        const object = v(n.callee.object),
          method = n.callee.computed ? v(n.callee.property) : n.callee.property.name;
        if (target(object) && object.tag === "database" && typeof args[0] === "string") {
          if (method === "getSiblingDB") return { tag: "database", database: args[0] };
          if (method === "getCollection")
            return { tag: "collection", database: object.database, collection: args[0] };
        }
      }
      const name = n.callee.type === "Identifier" ? n.callee.name : "";
      if (!scope.has(name) && args.length === 1 && typeof args[0] === "string") {
        if (name === "ObjectId" && /^[a-f\d]{24}$/i.test(args[0])) return { $oid: args[0] };
        if (["ISODate", "Date"].includes(name)) {
          const date = new Date(args[0]);
          return Number.isNaN(date.getTime()) ? unknown : { $date: date.toISOString() };
        }
        if (name === "NumberLong" && /^-?\d+$/.test(args[0])) return { $numberLong: args[0] };
        if (name === "NumberDecimal") return { $numberDecimal: args[0] };
      }
      if (
        !scope.has(name) &&
        name === "NumberInt" &&
        args.length === 1 &&
        typeof args[0] === "number"
      )
        return args[0];
    }
    return unknown;
  }
  function invalidate(n: Node, scope: Env, depth = 0) {
    if (!n || typeof n !== "object") return;
    if (depth > 80) {
      for (const name of scope.keys()) scope.set(name, unknown);
      warn("变量依赖超过分析深度，绑定值保持未知。");
      return;
    }
    if (n.type === "VariableDeclarator" && n.id.type === "Identifier")
      scope.set(n.id.name, unknown);
    if (
      (n.type === "AssignmentExpression" || n.type === "UpdateExpression") &&
      (n.left ?? n.argument)?.type === "Identifier"
    )
      scope.set((n.left ?? n.argument).name, unknown);
    if (n.type === "AssignmentExpression" || n.type === "UpdateExpression") {
      let root = n.left ?? n.argument;
      while (root?.type === "MemberExpression") root = root.object;
      if (root?.type === "Identifier") {
        const previous = scope.get(root.name);
        for (const [name, item] of scope)
          if (name === root.name || (previous !== unknown && item === previous))
            scope.set(name, unknown);
      }
    }
    for (const child of Object.values(n))
      if (Array.isArray(child)) child.forEach((x) => invalidate(x, scope, depth + 1));
      else if (child && typeof child === "object") invalidate(child, scope, depth + 1);
  }
  let visited = 0;
  function walk(n: Node, scope: Env, conditional = false, depth = 0): void {
    if (!n || typeof n !== "object") return;
    if (++visited > 20000 || depth > 80 || report.operations.length >= 200) {
      warn("分析达到复杂度上限，剩余操作与边界未知。");
      return;
    }
    const descend = (node: Node, next = scope, maybe = conditional) =>
      walk(node, next, maybe, depth + 1);
    if (n.type === "VariableDeclaration") {
      for (const d of n.declarations) {
        descend(d.init);
        if (d.id.type === "Identifier") scope.set(d.id.name, value(d.init, scope));
        else warn(`第 ${n.loc.start.line} 行：解构绑定未解析。`);
      }
      return;
    }
    if (n.type === "AssignmentExpression") {
      descend(n.right);
      invalidate(n, scope);
      return;
    }
    if (n.type === "UpdateExpression") {
      invalidate(n, scope);
      return;
    }
    if (n.type === "ClassDeclaration" && n.id?.name) {
      scope.set(n.id.name, unknown);
      warn(`第 ${n.loc.start.line} 行：自定义类的构造和副作用未知。`);
    }
    if (
      n.type === "NewExpression" &&
      (n.callee.type !== "Identifier" ||
        scope.has(n.callee.name) ||
        !["Date", "ObjectId", "NumberLong", "NumberInt", "NumberDecimal", "Error"].includes(
          n.callee.name,
        ))
    ) {
      warn(`第 ${n.loc.start.line} 行：自定义构造器未执行，副作用未知。`);
      n.arguments.forEach((a: Node) => descend(a));
      for (const name of scope.keys()) scope.set(name, unknown);
      return;
    }
    if (n.type === "WithStatement") {
      warn(`第 ${n.loc.start.line} 行：with 改变绑定作用域，目标未知。`);
      for (const name of scope.keys()) scope.set(name, unknown);
    }
    if (["FunctionDeclaration", "FunctionExpression", "ArrowFunctionExpression"].includes(n.type)) {
      if (n.id?.name) scope.set(n.id.name, unknown);
      warn(`第 ${n.loc.start.line} 行：函数调用次数和参数未知，函数体仅列出潜在操作。`);
      const inner = new Map(scope);
      for (const p of n.params) if (p.type === "Identifier") inner.set(p.name, unknown);
      descend(n.body, inner, true);
      return;
    }
    if (n.type === "ForOfStatement") {
      descend(n.right);
      const values = value(n.right, scope);
      if (Array.isArray(values) && values.length <= 50) {
        const name =
          n.left.type === "VariableDeclaration" ? n.left.declarations[0]?.id?.name : n.left.name;
        for (const item of values) {
          const inner = new Map(scope);
          if (name) inner.set(name, item);
          descend(n.body, inner, true);
        }
      } else {
        warn(`第 ${n.loc.start.line} 行：循环集合或次数未知。`);
        const inner = new Map(scope);
        const name =
          n.left.type === "VariableDeclaration" ? n.left.declarations[0]?.id?.name : n.left.name;
        if (name) inner.set(name, unknown);
        descend(n.body, inner, true);
      }
      invalidate(n.body, scope);
      return;
    }
    if (["ForStatement", "ForInStatement", "WhileStatement", "DoWhileStatement"].includes(n.type)) {
      warn(`第 ${n.loc.start.line} 行：循环次数没有可靠上限。`);
      const inner = new Map(scope);
      invalidate(n, inner);
      for (const key of ["init", "test", "update", "right", "body"])
        descend(n[key], new Map(inner), true);
      invalidate(n, scope);
      return;
    }
    if (n.type === "IfStatement" || n.type === "ConditionalExpression") {
      descend(n.test);
      const condition = value(n.test, scope);
      if (condition === true) descend(n.consequent);
      else if (condition === false) descend(n.alternate);
      else {
        warn(`第 ${n.loc.start.line} 行：分支依赖动态值，仅列出可能路径。`);
        descend(n.consequent, new Map(scope), true);
        descend(n.alternate, new Map(scope), true);
      }
      invalidate(n, scope);
      return;
    }
    if (n.type === "CallExpression") {
      if (n.callee.type === "MemberExpression") {
        const method = n.callee.computed ? value(n.callee.property, scope) : n.callee.property.name;
        const object = value(n.callee.object, scope);
        if (target(object) && ["getCollection", "getSiblingDB"].includes(String(method))) {
          n.arguments.forEach((a: Node) => descend(a));
          return;
        }
        if (
          target(object) &&
          method !== "getCollection" &&
          method !== "getSiblingDB" &&
          typeof method === "string"
        ) {
          add(n, scope, object, method, conditional);
          n.arguments.forEach((a: Node) => descend(a));
          return;
        }
        if (typeof method === "string" && terminals.has(method)) {
          if (["limit", "skip", "sort", "hint", "projection", "explain"].includes(method))
            warn(
              `第 ${n.loc.start.line} 行：游标修饰符仅作提示，匹配计数按原始筛选条件，不代表最终返回数量。`,
            );
          const before = report.operations.length;
          descend(n.callee.object);
          n.arguments.forEach((a: Node) => descend(a));
          if (["collation", "let"].includes(method)) {
            for (const op of report.operations) {
              op.filter = undefined;
              op.notes.push("游标 collation/let 未建模，匹配数量未知。");
            }
            warn("游标 collation/let 可能改变筛选语义，未发送匹配计数。");
          }
          for (const op of report.operations.slice(before))
            if (op.write) op.notes.push("游标或结果分页修饰符不构成数据库写入条数限制。");
          return;
        }
        warn(
          `第 ${n.loc.start.line} 行：动态调用或别名无法确定目标：${source.slice(n.start, Math.min(n.end, n.start + 90))}`,
        );
        n.arguments.forEach((a: Node) => descend(a));
        descend(n.callee.object);
        for (const name of scope.keys()) scope.set(name, unknown);
        return;
      } else if (
        n.callee.type === "Identifier" &&
        (scope.has(n.callee.name) ||
          ![
            "print",
            "printjson",
            "ObjectId",
            "ISODate",
            "NumberLong",
            "NumberInt",
            "NumberDecimal",
            "Date",
            "Error",
          ].includes(n.callee.name))
      ) {
        warn(`第 ${n.loc.start.line} 行：${n.callee.name}() 未执行，返回值及其副作用未知。`);
        n.arguments.forEach((a: Node) => descend(a));
        for (const name of scope.keys()) scope.set(name, unknown);
        return;
      }
    }
    if (
      [
        "ReturnStatement",
        "ThrowStatement",
        "BreakStatement",
        "ContinueStatement",
        "TryStatement",
        "SwitchStatement",
        "LogicalExpression",
      ].includes(n.type)
    )
      warn(`第 ${n.loc.start.line} 行：控制流可能提前结束或跳过操作，不保证后续语句执行。`);
    for (const [key, child] of Object.entries(n)) {
      if (["loc", "start", "end", "type"].includes(key)) continue;
      if (Array.isArray(child)) child.forEach((item) => descend(item));
      else if (child && typeof child === "object") descend(child);
    }
  }
  function add(n: Node, scope: Env, receiver: Target, method: string, conditional: boolean) {
    const args = n.arguments.map((a: Node) => value(a, scope));
    const notes: string[] = [],
      destinations: string[] = [];
    let write = !reads.has(method),
      collection = receiver.collection ?? null;
    let filter: Record<string, unknown> | undefined;
    let upsert: boolean | null = false;
    if (!reads.has(method) && !writes.has(method))
      warn(`第 ${n.loc.start.line} 行：方法 ${method} 不在静态分析支持范围，按潜在写操作处理。`);
    if (receiver.tag === "database" && ["createCollection", "dropCollection"].includes(method))
      collection = typeof args[0] === "string" ? args[0] : null;
    const filtered = [
      "find",
      "findOne",
      "count",
      "countDocuments",
      "updateOne",
      "updateMany",
      "replaceOne",
      "deleteOne",
      "deleteMany",
      "findOneAndUpdate",
      "findOneAndReplace",
      "findOneAndDelete",
    ].includes(method);
    if (filtered) {
      const arg = args.length
        ? args[0]
        : ["find", "findOne", "count", "countDocuments"].includes(method)
          ? {}
          : unknown;
      if (ownObject(arg)) filter = arg;
      else {
        notes.push("筛选条件依赖动态值，影响条数未知。");
        warn(`第 ${n.loc.start.line} 行：筛选条件无法确定。`);
      }
      if (filter && Object.keys(filter).length === 0)
        notes.push(
          write ? "空筛选条件：可能影响整个集合。" : "无筛选条件：读取整个集合的匹配范围。",
        );
      const optionIndex = ["deleteOne", "deleteMany", "count", "countDocuments"].includes(method)
        ? 1
        : 2;
      if (
        args.length > optionIndex &&
        (args[optionIndex] === unknown ||
          (ownObject(args[optionIndex]) &&
            ("collation" in args[optionIndex] || "let" in args[optionIndex])))
      ) {
        filter = undefined;
        notes.push("筛选选项包含动态值、collation 或 let，匹配语义未建模，数量未知。");
        warn(`第 ${n.loc.start.line} 行：筛选选项无法用于可靠计数。`);
      }
    }
    if (
      ["updateOne", "updateMany", "replaceOne", "findOneAndUpdate", "findOneAndReplace"].includes(
        method,
      )
    ) {
      const option = args.length < 3 ? {} : args[2];
      upsert = ownObject(option)
        ? option.upsert === undefined
          ? false
          : typeof option.upsert === "boolean"
            ? option.upsert
            : null
        : null;
      if (upsert !== false)
        notes.push("upsert 可能新增文档；唯一键、校验规则及实际修改结果仍需执行时确定。");
    }
    if (method === "aggregate") {
      if (Array.isArray(args[0])) {
        for (const stage of args[0])
          if (ownObject(stage)) {
            for (const key of ["$out", "$merge"])
              if (Object.prototype.hasOwnProperty.call(stage, key)) {
                write = true;
                const out: any = stage[key];
                const dest = typeof out === "string" ? out : key === "$merge" ? out?.into : out;
                if (typeof dest === "string") destinations.push(`${receiver.database}.${dest}`);
                else if (dest && typeof dest === "object" && typeof dest.coll === "string")
                  destinations.push(`${dest.db ?? receiver.database}.${dest.coll}`);
                else {
                  destinations.push("动态输出目标");
                  warn(`第 ${n.loc.start.line} 行：聚合输出目标未知。`);
                }
              }
          }
      } else {
        write = true;
        notes.push("动态聚合管道可能包含写入或跨集合读取，边界未知。");
        warn(`第 ${n.loc.start.line} 行：聚合管道动态。`);
      }
      notes.push("聚合输出条数、lookup/unionWith 跨集合读取和扩张倍率未计算；需审阅完整管道。");
      warn(`第 ${n.loc.start.line} 行：聚合基数和完整依赖范围尚未解析。`);
    }
    if (args.includes(unknown)) notes.push("部分参数包含动态表达式，未执行求值。");
    if (report.operations.some((op) => op.write))
      notes.push("前序可能已写入数据；当前计数不能表示执行到这里时的匹配量，实际影响上限未知。");
    if (["drop", "dropDatabase", "dropCollection", "renameCollection"].includes(method))
      notes.push("结构或全量数据操作，不能用匹配文档数表示完整影响。");
    if (method === "bulkWrite" || method === "findAndModify") {
      notes.push("批量子操作或复合命令尚未拆解，影响范围未知。");
      warn(`第 ${n.loc.start.line} 行：复合写操作需要单独审阅。`);
    }
    report.operations.push({
      id: String(report.operations.length),
      line: n.loc.start.line,
      database: receiver.database || null,
      collection,
      method,
      write,
      conditional,
      filter,
      upsert,
      single: [
        "updateOne",
        "deleteOne",
        "replaceOne",
        "findOneAndUpdate",
        "findOneAndReplace",
        "findOneAndDelete",
        "findOne",
        "insertOne",
      ].includes(method),
      insertCount:
        method === "insertOne"
          ? 1
          : method === "insertMany" && Array.isArray(args[0])
            ? args[0].length
            : undefined,
      destinations,
      notes,
      source: source.slice(n.start, n.end),
    });
  }
  walk(tree, env);
  if (!report.operations.length) warn("未识别到明确数据库操作，不能据此判断脚本没有副作用。");
  return report;
}
