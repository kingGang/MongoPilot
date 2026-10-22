import { describe, it, expect } from "vitest";
import { collectScriptOps } from "../src/utils/query-preeval";

function runner(handler: (stmt: string) => Record<string, unknown>[]) {
  const seen: string[] = [];
  return {
    seen,
    run: async (stmt: string) => {
      seen.push(stmt);
      const documents = handler(stmt);
      return { documents, count: documents.length };
    },
  };
}

const COLLECTIONS = [{ name: "collectible_item" }, { name: "user" }];

describe("db 级/集合级数组返回值的链式调用", () => {
  it("db.getCollectionNames().indexOf(...) 能用 (以前是在 Promise 上调 indexOf)", async () => {
    const { run } = runner((stmt) => (stmt === "db.getCollectionNames()" ? COLLECTIONS : []));
    const script = `
var helper = 1;
if (db.getCollectionNames().indexOf("collectible_item") === -1) {
  print("missing");
} else {
  print("found");
}
`;
    const r = await collectScriptOps(script, "", run);
    expect(r.error).toBeNull();
    expect(r.output).toEqual(["found"]);
  });

  it("includes / filter / join / length 都能链式或直接 await", async () => {
    const { run } = runner((stmt) => (stmt === "db.getCollectionNames()" ? COLLECTIONS : []));
    const script = `
var helper = 1;
print(db.getCollectionNames().includes("user"));
print(db.getCollectionNames().length);
print(db.getCollectionNames().filter(function (n) { return n.indexOf("coll") === 0; }).join(","));
`;
    const r = await collectScriptOps(script, "", run);
    expect(r.error).toBeNull();
    expect(r.output).toEqual(["true", "2", "collectible_item"]);
  });

  it("getIndexes().length / .map(...) 同样可用", async () => {
    const { run } = runner((stmt) =>
      stmt.includes("getIndexes")
        ? [
            { name: "_id_", key: { _id: 1 } },
            { name: "openid_1", key: { openid: 1 }, unique: true },
          ]
        : [],
    );
    const script = `
var helper = 1;
print(db.collectible_item.getIndexes().length);
print(db.collectible_item.getIndexes().map(function (i) { return i.name; }).join("|"));
`;
    const r = await collectScriptOps(script, "", run);
    expect(r.error).toBeNull();
    expect(r.output).toEqual(["2", "_id_|openid_1"]);
  });

  it("迁移脚本整段跑通: 判断集合存在 -> count -> updateMany 收集", async () => {
    const { run } = runner((stmt) => {
      if (stmt === "db.getCollectionNames()") return COLLECTIONS;
      if (stmt.startsWith("db.collectible_item.countDocuments")) return [];
      return [];
    });
    const script = `
print("=== 迁移 0033 ===");
if (db.getCollectionNames().indexOf("collectible_item") === -1) {
  print("  · collectible_item 不存在, 跳过");
} else {
  var before = db.collectible_item.countDocuments({ stackable: { $ne: false } });
  print("  · 待处理: " + before + " 条");
  var res = db.collectible_item.updateMany(
    { stackable: { $ne: false } },
    { $set: { stackable: false, updated_at: new Date() } }
  );
  print("  ✓ 已置 false: " + res.modifiedCount + " 条");
}
print("=== 完成 ===");
`;
    const r = await collectScriptOps(script, "", run);
    expect(r.error).toBeNull();
    expect(r.ops).toHaveLength(1);
    expect(r.ops[0].method).toBe("updateMany");
    expect(r.output[0]).toBe("=== 迁移 0033 ===");
    expect(r.output[r.output.length - 1]).toBe("=== 完成 ===");
  });
});
