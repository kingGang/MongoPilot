import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { useEditorStore } from "@/stores/editor";
import { runQuery } from "@/api/query";
import { invoke } from "@/api/invoke";
import type { EditorTab, QueryResult } from "@/types/database";

const connection = vi.hoisted(() => ({ readOnly: false }));
vi.mock("@/api/query", () => ({ runQuery: vi.fn() }));
vi.mock("@/api/invoke", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock("@/stores/connection", () => ({
  useConnectionStore: () => ({ connections: [], isReadOnly: () => connection.readOnly }),
}));

function result(documents: Record<string, unknown>[] = [], count = documents.length): QueryResult {
  return { documents, count, totalCount: count, executionTimeMs: 1 };
}

function editor(script: string) {
  const store = useEditorStore();
  const id = store.createTab("test-connection", "mall_db");
  store.setContent(id, script);
  return { store, id, tab: store.tabs[0] };
}

function consoleOutput(tab: EditorTab) {
  return tab.resultTabs
    .find((t) => t.kind === "console")
    ?.consoleLines?.filter((line) => !/^--- .* ---$/.test(line));
}

const migration = `
for (const name of ["page_display_config", "page_display_history"]) {
  if (!db.getCollectionNames().includes(name)) db.createCollection(name);
}
const count = db.page_display_config.countDocuments({kind:"section",deleted:false});
if (count > 20) throw new Error("more than 20 sections; review existing CMS data before migration");
db.page_display_config.createIndex({kind:1,deleted:1,published_sort:-1,_id:1},{name:"idx_display_public"});
db.page_display_history.createIndex({resource_id:1,"document.version":-1},{name:"uniq_display_history_version",unique:true});
db.page_display_config.updateOne({_id:"section_capacity"},{$setOnInsert:{count:count}},{upsert:true});
const capacity = db.page_display_config.findOne({_id:"section_capacity"});
if (capacity.count !== count) throw new Error("section capacity mismatch; review CMS history before continuing");
print("0056: page display and mall section schema ready; no sample content or business changes");
`;

beforeEach(() => {
  localStorage.clear();
  setActivePinia(createPinia());
  vi.clearAllMocks();
  vi.mocked(runQuery).mockReset();
  vi.mocked(invoke).mockReset();
  connection.readOnly = false;
});

describe("editor script execution", () => {
  it.each([
    [{}, "mall_db"],
    [{ MALL_DB: "business" }, "business"],
    [{ MALL_CMS_DB: "cms", MALL_DB: "business" }, "cms"],
    [{ MALL_ADMIN_DB: "admin", MALL_CMS_DB: "cms", MALL_DB: "business" }, "admin"],
  ])("环境变量迁移脚本使用实际目标库: %j", async (environment, target) => {
    vi.mocked(invoke).mockResolvedValue(environment);
    vi.mocked(runQuery).mockImplementation(async (_connection, _database, stmt) => {
      if (stmt.includes("getCollectionNames()")) return result([]);
      return result([{ ok: 1 }]);
    });
    const { store, id, tab } = editor(`
const exportDBName = process.env.MALL_ADMIN_DB || process.env.MALL_CMS_DB || process.env.MALL_DB || "mall_db";
const exportDB = db.getSiblingDB(exportDBName);
for (const name of ["export_task", "order_export_file"]) {
  if (!exportDB.getCollectionNames().includes(name)) exportDB.createCollection(name);
}
exportDB.export_task.createIndex({task_id:1}, {unique:true, name:"uk_task_id"});
exportDB.export_task.createIndex({task_type:1,status:1,created_at:1,_id:1}, {name:"idx_export_pending"});
exportDB.export_task.createIndex({task_type:1,status:1,lease_until:1}, {name:"idx_export_lease"});
exportDB.export_task.createIndex({admin_id:1,created_at:-1,_id:-1}, {name:"idx_export_owner_created"});
exportDB.order_export_file.createIndex({expires_at:1}, {expireAfterSeconds:0, name:"ttl_order_export_file"});
print("0057: order export schema ready; no business data or historical task status changed");
`);
    await store.executeQuery(id);
    expect(invoke).toHaveBeenCalledWith("get_script_environment");
    expect(tab.resultTabs.find((result) => result.kind === "find")?.error).toBeNull();
    const statements = vi.mocked(runQuery).mock.calls.map((call) => call[2]);
    expect(statements).toHaveLength(9);
    expect(statements.every((stmt) => stmt.startsWith(`db.getSiblingDB("${target}")`))).toBe(true);
    expect(statements.filter((stmt) => stmt.includes("createCollection("))).toHaveLength(2);
    expect(statements.filter((stmt) => stmt.includes("createIndex("))).toHaveLength(5);
    expect(statements.at(-1)).toContain('"expireAfterSeconds":0');
    expect(consoleOutput(tab)).toEqual([
      "0057: order export schema ready; no business data or historical task status changed",
    ]);
  });

  it("环境变量读取失败时停止, 不把写操作发到默认数据库", async () => {
    vi.mocked(invoke).mockRejectedValue(new Error("environment unavailable"));
    const { store, id, tab } = editor(
      'const target = process.env.MALL_DB || "mall_db"; db.getSiblingDB(target).c.insertOne({});',
    );
    await store.executeQuery(id);
    expect(tab.resultTabs[0].error).toContain("environment unavailable");
    expect(runQuery).not.toHaveBeenCalled();
  });

  it.each(["executeQuery", "executeAll"] as const)("%s 保留同一行的每条语句", async (action) => {
    vi.mocked(runQuery).mockResolvedValue(result([{ acknowledged: true }]));
    const { store, id } = editor("db.c.insertOne({_id:1}); db.c.insertOne({_id:2});");
    await store[action](id);
    expect(runQuery).toHaveBeenCalledTimes(2);
  });

  it.each(["executeQuery", "executeAll"] as const)(
    "%s 不丢失混合脚本里的 print 和条件判断",
    async (action) => {
      vi.mocked(runQuery).mockResolvedValue(result([{ acknowledged: true }]));
      const { store, id, tab } = editor(
        'print("before"); db.c.insertOne({_id:1}); if (true) print("after");',
      );
      await store[action](id);
      expect(consoleOutput(tab)).toEqual(["before", "after"]);
      expect(runQuery).toHaveBeenCalledTimes(1);
    },
  );

  it.each([
    "if (true) { db.c.insertOne({_id:2}); }",
    'const selected = db.c.insertOne({_id:2}); print("selected");',
  ])("运行选区不会执行选区外的写入: %s", async (selection) => {
    vi.mocked(runQuery).mockResolvedValue(result([{ acknowledged: true }]));
    const { store, id } = editor(
      `db.c.insertOne({_id:1});\n${selection}\ndb.c.insertOne({_id:3});`,
    );
    await store.executeQuery(id, selection);
    expect(runQuery).toHaveBeenCalledTimes(1);
    expect(vi.mocked(runQuery).mock.calls[0][2]).toContain('"_id":2');
  });

  it("独立 print(db...) 走脚本执行", async () => {
    vi.mocked(runQuery).mockResolvedValue(result([{ count: 3 }], 3));
    const { store, id, tab } = editor("print(db.c.countDocuments({}));");
    await store.executeQuery(id);
    expect(consoleOutput(tab)).toEqual(["3"]);
  });

  it("脚本读取不受结果面板的 1000 条上限截断", async () => {
    vi.mocked(runQuery).mockImplementation(async (_c, _d, _s, skip, pageSize) => {
      expect(skip).toBeUndefined();
      expect(pageSize).toBeUndefined();
      return result(Array.from({ length: 1001 }, (_, _id) => ({ _id })));
    });
    const { store, id, tab } = editor("const docs = db.c.find({}).toArray(); print(docs.length);");
    await store.executeQuery(id);
    expect(tab.resultTabs[0].error).toBeNull();
    expect(consoleOutput(tab)).toEqual(["1001"]);
  });

  it("只读连接允许执行只含读操作的巡检脚本", async () => {
    connection.readOnly = true;
    vi.mocked(runQuery).mockResolvedValue(result([{ count: 3 }], 3));
    const { store, id, tab } = editor("const count = db.c.countDocuments({}); print(count);");
    await store.executeQuery(id);
    expect(tab.resultTabs[0].error).toBeNull();
    expect(consoleOutput(tab)).toEqual(["3"]);
  });

  it("选区复用纯 helper, 不重复声明选区变量或执行选区外的读取", async () => {
    vi.mocked(runQuery).mockResolvedValue(result([{ acknowledged: true }]));
    const selection = 'const selected = db.c.insertOne({n:twice(base)}); print("selected");';
    const { store, id, tab } = editor(
      `const base = 2;\nfunction twice(n) { return n * 2; }\nconst ignored = db.c.findOne({});\n${selection}`,
    );
    await store.executeQuery(id, selection);
    expect(tab.resultTabs[0].error).toBeNull();
    expect(vi.mocked(runQuery).mock.calls.map((call) => call[2])).toEqual([
      'db.c.insertOne({"n":4})',
    ]);
  });

  it("独立语句序列遇到错误后停止", async () => {
    vi.mocked(runQuery).mockRejectedValueOnce("first failed");
    const { store, id } = editor("db.c.insertOne({_id:1}); db.c.insertOne({_id:2});");
    await store.executeAll(id);
    expect(runQuery).toHaveBeenCalledTimes(1);
  });

  it("load 失败明确报错并停止后续写入", async () => {
    vi.mocked(invoke).mockRejectedValue("missing file");
    const { store, id, tab } = editor('load("missing.js"); db.c.insertOne({_id:1});');
    await store.executeQuery(id);
    expect(tab.resultTabs[0].error).toContain("无法加载脚本: missing.js");
    expect(runQuery).not.toHaveBeenCalled();
  });

  it("脚本返回标量时展示真实结果", async () => {
    const { store, id, tab } = editor("const n = 1 + 2; n;");
    await store.executeQuery(id);
    expect(tab.resultTabs[0].result?.documents).toEqual([{ value: 3 }]);
  });

  it("脚本结果翻页使用本地数据, 不重新执行写入", async () => {
    vi.mocked(runQuery).mockImplementation(async (_c, _d, statement) =>
      result(
        statement.includes("insertOne")
          ? [{ acknowledged: true }]
          : Array.from({ length: 1001 }, (_, _id) => ({ _id })),
      ),
    );
    const { store, id, tab } = editor("db.c.insertOne({_id:1}); db.c.find({}).toArray();");
    await store.executeQuery(id);
    const rt = tab.resultTabs[0];
    expect(rt.result?.totalCount).toBe(1001);
    expect(rt.result?.documents).toHaveLength(rt.pageSize);
    await store.fetchPage(id, rt.id, 21, 50);
    expect(rt.result?.documents).toEqual([{ _id: 1000 }]);
    expect(runQuery).toHaveBeenCalledTimes(2);
  });

  it("执行过程中切换编辑器数据库不会改变在运行脚本的目标库", async () => {
    const { store, id, tab } = editor(
      "const n = db.c.countDocuments({}); db.c.insertOne({n}); print(db.getName());",
    );
    vi.mocked(runQuery).mockImplementation(async () => {
      tab.database = "other";
      return result([{ count: 3 }], 3);
    });
    await store.executeQuery(id);
    expect(vi.mocked(runQuery).mock.calls.map((call) => call[1])).toEqual(["mall_db", "mall_db"]);
    expect(consoleOutput(tab)).toEqual(["mall_db"]);
  });

  it("运行选区时 load 文件里的非 helper 写入不会被执行", async () => {
    vi.mocked(invoke).mockResolvedValue(
      "function twice(n) { return n * 2; }\ndb.c.insertOne({_id:99});",
    );
    vi.mocked(runQuery).mockResolvedValue(result([{ acknowledged: true }]));
    const selection = "db.c.insertOne({n:twice(2)});";
    const { store, id, tab } = editor(`load("helpers.js");\n${selection}`);
    await store.executeQuery(id, selection);
    expect(tab.resultTabs[0].error).toBeNull();
    expect(vi.mocked(runQuery).mock.calls.map((call) => call[2])).toEqual([
      'db.c.insertOne({"n":4})',
    ]);
  });

  it("迁移脚本按顺序建集合、建索引、upsert 再读取, Run 和 Run All 重跑均成功", async () => {
    const names = new Set<string>();
    let capacity: Record<string, unknown> | null = null;
    const seen: string[] = [];
    vi.mocked(runQuery).mockImplementation(async (connectionId, database, stmt) => {
      expect(connectionId).toBe("test-connection");
      expect(database).toBe("mall_db");
      await Promise.resolve();
      seen.push(stmt);
      if (stmt === "db.getCollectionNames()") return result([...names].map((name) => ({ name })));
      if (stmt.startsWith("db.createCollection(")) {
        names.add(JSON.parse(stmt.slice(stmt.indexOf("(") + 1, -1)));
        return result([{ ok: 1 }]);
      }
      if (stmt.includes(".countDocuments(")) return result([], 3);
      if (stmt.includes(".createIndex(")) {
        expect(names.size).toBe(2);
        return result([{ ok: 1 }]);
      }
      if (stmt.includes(".updateOne(")) {
        expect(stmt).toBe(
          'db.page_display_config.updateOne({"_id":"section_capacity"}, {"$setOnInsert":{"count":3}}, {"upsert":true})',
        );
        capacity ??= { _id: "section_capacity", count: 3 };
        return result([{ acknowledged: true, upsertedCount: 1, upsertedId: "section_capacity" }]);
      }
      if (stmt.includes(".findOne(")) return result(capacity ? [{ ...capacity }] : []);
      throw new Error(`Unexpected statement: ${stmt}`);
    });
    const { store, id, tab } = editor(migration);
    await store.executeQuery(id);
    await store.executeAll(id);

    expect(tab.resultTabs.filter((t) => t.kind === "find").map((t) => t.error)).toEqual([
      null,
      null,
    ]);
    expect(tab.resultTabs.filter((t) => t.kind === "console")).toHaveLength(1);
    expect(consoleOutput(tab)).toEqual([
      "0056: page display and mall section schema ready; no sample content or business changes",
      "0056: page display and mall section schema ready; no sample content or business changes",
    ]);
    expect(seen.filter((s) => s.startsWith("db.createCollection("))).toHaveLength(2);
    expect(seen.findIndex((s) => s.includes(".updateOne("))).toBeLessThan(
      seen.findIndex((s) => s.includes(".findOne(")),
    );
    expect(invoke).not.toHaveBeenCalled(); // 已执行的写操作不能再批量重放
  });

  it("写结果保留真实计数和 BSON ID, findOneAndUpdate 返回真实文档", async () => {
    vi.mocked(runQuery).mockImplementation(async (_c, _d, stmt) => {
      if (stmt.includes(".insertOne("))
        return result([{ acknowledged: true, insertedId: { $oid: "507f1f77bcf86cd799439011" } }]);
      if (stmt.includes(".findOneAndUpdate(")) return result([{ _id: 1, count: 8 }]);
      return result([{ acknowledged: true, matchedCount: 7, modifiedCount: 5 }]);
    });
    const { store, id, tab } = editor(`
const inserted = db.c.insertOne({});
print(inserted.insertedId.str);
const updated = db.c.updateMany({}, {$set:{active:true}});
print(updated.modifiedCount);
const doc = db.c.findOneAndUpdate({_id:1}, {$inc:{count:1}}, {returnDocument:"after"});
print(doc.count);
`);
    await store.executeQuery(id);
    expect(consoleOutput(tab)).toEqual(["507f1f77bcf86cd799439011", "5", "8"]);
    expect(runQuery).toHaveBeenCalledTimes(3);
    expect(tab.resultTabs[0].error).toBeNull();
  });

  it("未捕获的写错误停止后续操作, 保留已有输出及成功写入数量", async () => {
    vi.mocked(runQuery)
      .mockResolvedValueOnce(result([{ acknowledged: true }]))
      .mockRejectedValueOnce(new Error("index build failed"));
    const { store, id, tab } = editor(`
const inserted = db.c.insertOne({_id:1});
print("inserted");
db.c.createIndex({code:1},{unique:true});
db.c.insertOne({_id:2});
`);
    await store.executeQuery(id);
    expect(runQuery).toHaveBeenCalledTimes(2);
    expect(tab.resultTabs[0].error).toContain("index build failed");
    expect(tab.resultTabs[0].error).toContain("1 成功 / 1 失败");
    expect(tab.resultTabs[0].scriptProgress).toBeUndefined();
    expect(consoleOutput(tab)).toEqual(["inserted"]);
    expect(tab.activeResultTabId).toBe(tab.resultTabs[0].id);
  });

  it("脚本的 try/catch 能处理真实写入失败并继续执行", async () => {
    vi.mocked(runQuery)
      .mockRejectedValueOnce("index exists")
      .mockResolvedValueOnce(result([{ acknowledged: true }]));
    const { store, id, tab } = editor(`
try { db.c.createIndex({code:1}); } catch (e) { print(e.message); }
db.c.insertOne({_id:2});
print("done");
`);
    await store.executeQuery(id);
    expect(runQuery).toHaveBeenCalledTimes(2);
    expect(tab.resultTabs[0].error).toBeNull();
    expect(tab.resultTabs[0].result?.documents[0]["写操作"]).toBe("1 成功 / 1 失败 (共 2)");
    expect(consoleOutput(tab)).toEqual(["index exists", "done"]);
  });

  it("Stop 后不会再发送后续读写", async () => {
    let finishWrite!: (r: QueryResult) => void;
    let started!: () => void;
    const writing = new Promise<void>((resolve) => {
      started = resolve;
    });
    vi.mocked(runQuery).mockImplementationOnce(() => {
      started();
      return new Promise<QueryResult>((resolve) => {
        finishWrite = resolve;
      });
    });
    const { store, id, tab } = editor(`
const inserted = db.c.insertOne({_id:1});
const doc = db.c.findOne({_id:1});
db.c.insertOne({_id:2});
`);
    const execution = store.executeQuery(id);
    await writing;
    store.stopResultTab(id, tab.resultTabs[0].id);
    finishWrite(result([{ acknowledged: true }]));
    await execution;
    expect(runQuery).toHaveBeenCalledTimes(1);
    expect(tab.resultTabs[0].error).toBe("已取消");
    expect(tab.resultTabs[0].scriptProgress).toBeUndefined();
  });

  it("只读连接在脚本第一次写入前被拦截", async () => {
    connection.readOnly = true;
    vi.mocked(runQuery).mockResolvedValue(result([]));
    const { store, id, tab } = editor(migration);
    await store.executeQuery(id);
    expect(vi.mocked(runQuery).mock.calls.map((call) => call[2])).toEqual([
      "db.getCollectionNames()",
    ]);
    expect(tab.resultTabs[0].error).toContain("只读连接");
  });
});
