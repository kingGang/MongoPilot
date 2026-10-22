import { describe, expect, it } from "vitest";
import {
  collectScriptOps,
  directDbStatements,
  preEvaluateStatement,
  type ScriptReadRunner,
} from "@/utils/query-preeval";

function backend() {
  const seen: string[] = [];
  const run: ScriptReadRunner = async (stmt) => {
    seen.push(stmt);
    await Promise.resolve();
    if (stmt.includes("distinct("))
      return {
        documents: [
          { _index: 0, value: "a" },
          { _index: 1, value: "b" },
        ],
        count: 2,
      };
    if (stmt.includes("countDocuments(")) return { documents: [{ count: 3 }], count: 3 };
    if (stmt.includes("getCollectionNames(")) return { documents: [{ name: "c" }], count: 1 };
    if (stmt.includes("insertOne("))
      return { documents: [{ insertedId: { $oid: "507f1f77bcf86cd799439011" } }], count: 1 };
    return {
      documents: [
        { _id: 1, n: 7 },
        { _id: 2, n: 8 },
      ],
      count: 2,
    };
  };
  return { run, seen };
}

describe("script compatibility regressions", () => {
  it("process.env 使用独立快照, 缺失变量为 undefined 且不读取宿主 process", async () => {
    const { run } = backend();
    const environment = { MALL_DB: "archive" };
    const script =
      'print(process.env.MALL_DB); print(process.env.MONGOPILOT_MISSING ?? "fallback"); process.env.MALL_DB = "changed";';
    const first = await collectScriptOps(script, "", run, undefined, "", environment);
    const second = await collectScriptOps(
      "print(process.env.MALL_DB);",
      "",
      run,
      undefined,
      "",
      environment,
    );
    expect(first.error).toBeNull();
    expect(first.output).toEqual(["archive", "fallback"]);
    expect(second.output).toEqual(["archive"]);
    expect(environment.MALL_DB).toBe("archive");
    const empty = await collectScriptOps("print(process.env.PATH === undefined);", "", run);
    expect(empty.output).toEqual(["true"]);
  });

  it("预求值和 load helper 共用传入的 process.env", async () => {
    const environment = { MALL_DB: "archive" };
    expect(
      preEvaluateStatement(
        'const name = process.env.MALL_DB || "mall_db";',
        "db.getSiblingDB(name).c.find({})",
        "",
        environment,
      ),
    ).toBe('db.getSiblingDB("archive").c.find({})');
    const { run, seen } = backend();
    const result = await collectScriptOps(
      "db.getSiblingDB(name).c.findOne({});",
      'const name = process.env.MALL_DB || "mall_db";',
      run,
      undefined,
      "",
      environment,
    );
    expect(result.error).toBeNull();
    expect(seen).toEqual(['db.getSiblingDB("archive").c.findOne({})']);
  });

  it.each([
    ["print(db.c.findOne({}).n);", ["7"]],
    ["print(db.c.insertOne({}).insertedId.str);", ["507f1f77bcf86cd799439011"]],
    ['const c = db.getCollection("c"); const doc = c.findOne({}); print(doc.n);', ["7"]],
    ["const c = db.c; const doc = c.findOne({}); print(doc.n);", ["7"]],
    ["const count = await db.c.countDocuments({}); print(count);", ["3"]],
    ['const xs = db.c.distinct("k"); print(xs.join(","));', ["a,b"]],
    ['print(db.getCollectionNames().includes("c"));', ["true"]],
    ['const xs = db.c.find({}).toArray().map(d => d.n); print(xs.join(","));', ["7,8"]],
    [
      'const xs = db.c.find({}).toArray().map(d => db.c.countDocuments({_id:d._id})); print(xs.join(","));',
      ["3,3"],
    ],
    [
      "const cursor = db.c.find({}); print(cursor.next().n); print(cursor.next().n); print(cursor.hasNext());",
      ["7", "8", "false"],
    ],
    ["function read(coll) { return coll.findOne({}); } print(read(db.c).n);", ["7"]],
    ["const helper = { read() { return db.c.findOne({}); } }; print(helper.read().n);", ["7"]],
    ["const doc = (() => db.c.findOne({}))(); print(doc.n);", ["7"]],
    [
      "const cursor = db.c.find({}); cursor.forEach(d => { db.c.insertOne({_id:d._id}); }); print(cursor.hasNext());",
      ["false"],
    ],
  ])("%s", async (script, output) => {
    const { run } = backend();
    const r = await collectScriptOps(script, "", run, run);
    expect(r.error).toBeNull();
    expect(r.output).toEqual(output);
  });

  it("跨库调用保留目标数据库", async () => {
    const { run, seen } = backend();
    const r = await collectScriptOps(
      'const other = db.getSiblingDB("archive"); other.c.insertOne({_id:1});',
      "",
      run,
      run,
    );
    expect(r.error).toBeNull();
    expect(seen).toEqual(['db.getSiblingDB("archive").c.insertOne({"_id":1})']);
  });

  it("不支持的方法明确报错, 不会变成 find 查询", async () => {
    const { run, seen } = backend();
    const r = await collectScriptOps("db.c.unsupportedMethod({});", "", run, run);
    expect(r.error).toContain("unsupportedMethod");
    expect(seen).toEqual([]);
  });

  it("use 切换实际目标库, 字符串里的 use 保持原样", async () => {
    const { run, seen } = backend();
    const r = await collectScriptOps(
      "const text = `line\nuse untouched\nend`;\nuse archive\nprint(db.getName()); db.c.insertOne({text});",
      "",
      run,
      run,
      "main",
    );
    expect(r.error).toBeNull();
    expect(r.output).toEqual(["archive"]);
    expect(seen).toEqual([
      'db.getSiblingDB("archive").c.insertOne({"text":"line\\nuse untouched\\nend"})',
    ]);
  });

  it("生成 ObjectId 唯一且支持 str / toHexString", async () => {
    const { run } = backend();
    const r = await collectScriptOps(
      "const a = ObjectId(), b = new ObjectId(); print(a.str === a.toHexString()); print(a.str !== b.str);",
      "",
      run,
    );
    expect(r.error).toBeNull();
    expect(r.output).toEqual(["true", "true"]);
  });

  it("复杂参数进入脚本模式并正确序列化正则和 BigInt", async () => {
    const { run, seen } = backend();
    const script = "db.c.insertOne({n:1+2, text:`value ${3}`, filter:/a,b/i, big:123n});";
    expect(directDbStatements(script)).toBeNull();
    const r = await collectScriptOps(script, "", run, run);
    expect(r.error).toBeNull();
    expect(seen).toEqual([
      'db.c.insertOne({"n":3,"text":"value 3","filter":{"$regularExpression":{"pattern":"a,b","options":"i"}},"big":{"$numberLong":"123"}})',
    ]);
  });

  it("预求值保留跨库查询的目标", () => {
    expect(
      preEvaluateStatement("const id = 1;", 'db.getSiblingDB("archive").c.find({_id:id})'),
    ).toBe('db.getSiblingDB("archive").c.find({"_id":1})');
  });

  it("独立语句接受方法名和参数之间的空白", () => {
    expect(directDbStatements("db.c.find ({n: 1}) .sort ({_id:-1});")).toEqual([
      "db.c.find({n:1}).sort({_id:-1});",
    ]);
  });

  it.each([
    'const cursor = db.c.find({}); const ids=[]; for (const doc of cursor) ids.push(doc._id); print(ids.join(",")); print(cursor.hasNext());',
    'const ids=[]; for (const doc of db.c.find({})) ids.push(doc._id); print(ids.join(",")); print(false);',
    'function inspect() { const ids=[]; for (const doc of db.c.find({})) ids.push(doc._id); return ids; } print(inspect().join(",")); print(false);',
  ])("游标 for...of 正确等待并消费结果: %s", async (script) => {
    const { run, seen } = backend();
    const r = await collectScriptOps(script, "", run, run);
    expect(r.error).toBeNull();
    expect(r.output).toEqual(["1,2", "false"]);
    expect(seen).toHaveLength(1);
  });
});
