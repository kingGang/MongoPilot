import { describe, it, expect } from "vitest";
import { hasNestedDbCall, collectScriptOps, scriptOpToStatement } from "../src/utils/query-preeval";

describe("hasNestedDbCall", () => {
  it("函数体 / if / forEach 回调里的 db 调用都算嵌套", () => {
    expect(
      hasNestedDbCall(`function ensure(c) { db.getCollection(c).createIndex({a:1}); }`),
    ).toBe(true);
    expect(hasNestedDbCall(`if (x) { db.a.insertOne({}); }`)).toBe(true);
    expect(hasNestedDbCall(`["a"].forEach(function (c) { db.createCollection(c); });`)).toBe(true);
    expect(hasNestedDbCall(`for (const c of list) { db.a.deleteOne({ c }); }`)).toBe(true);
    expect(hasNestedDbCall(`try { db.a.drop(); } catch (e) {}`)).toBe(true);
  });

  it("顶层的独立 db 语句不算 (保持逐条执行 + 每条一个结果页)", () => {
    expect(hasNestedDbCall(`db.user.find({})`)).toBe(false);
    expect(hasNestedDbCall(`db.a.find({});\ndb.b.find({});`)).toBe(false);
    expect(hasNestedDbCall(`const id = "x";\ndb.user.find({ _id: id })`)).toBe(false);
    // 函数里没有 db 调用 -> 不影响
    expect(hasNestedDbCall(`function norm(s) { return s.trim(); }\ndb.a.find({})`)).toBe(false);
  });

  it("语法错误时退回保守正则, 不抛异常", () => {
    expect(typeof hasNestedDbCall(`function f( { db.a.find({})`)).toBe("boolean");
  });
});

describe("db 级写操作", () => {
  it("db.createCollection(name) 被收集成写操作并渲染成可执行语句", async () => {
    const run = async () => ({ documents: [{ name: "other" }], count: 1 });
    const script = `
["benefit_code", "benefit_log"].forEach(function (c) {
  if (db.getCollectionNames().indexOf(c) === -1) {
    db.createCollection(c);
    print("创建 " + c);
  }
});
`;
    const r = await collectScriptOps(script, "", run);
    expect(r.error).toBeNull();
    expect(r.output).toEqual(["创建 benefit_code", "创建 benefit_log"]);
    expect(r.ops.map(scriptOpToStatement)).toEqual([
      'db.createCollection("benefit_code")',
      'db.createCollection("benefit_log")',
    ]);
  });

  it("迁移脚本: helper 里的 createIndex + 集合创建一起收集", async () => {
    const run = async () => ({ documents: [] as Record<string, unknown>[], count: 0 });
    const script = `
function ensure(coll, spec, opts) {
  try {
    db.getCollection(coll).createIndex(spec, opts);
    print("  ✓ " + coll + "." + opts.name);
  } catch (e) {
    print("  · " + coll + "." + opts.name + " 跳过: " + e.message);
  }
}
["benefit_code"].forEach(function (c) {
  if (db.getCollectionNames().indexOf(c) === -1) db.createCollection(c);
});
ensure("benefit_code", { code: 1 }, { name: "uk_code", unique: true });
`;
    const r = await collectScriptOps(script, "", run);
    expect(r.error).toBeNull();
    const stmts = r.ops.map(scriptOpToStatement);
    expect(stmts[0]).toBe('db.createCollection("benefit_code")');
    expect(stmts[1]).toContain('db.getCollection("benefit_code").createIndex(');
    expect(stmts[1]).toContain('"unique":true');
    expect(r.output).toEqual(["  ✓ benefit_code.uk_code"]);
  });
});
