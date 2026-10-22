// UI verification using simulated Tauri commands; no database or model calls.
import assert from "node:assert/strict";
import { mkdir } from "node:fs/promises";
import { chromium } from "@playwright/test";
const browser = await chromium.launch({ headless: true });
try {
  const page = await browser.newPage({ viewport: { width: 1440, height: 1040 } });
  const errors = [];
  page.on("pageerror", (error) => errors.push(error.message));
  await page.addInitScript(() => {
    const callbacks = new Map(),
      listeners = new Map(),
      calls = [];
    let sequence = 0;
    window.__PREFLIGHT_EXECUTED__ = false;
    window.__PREFLIGHT_CALLS__ = calls;
    window.__OPEN_PREFLIGHT_TAB__ = (content) => {
      for (const [id, listener] of listeners)
        if (listener.event === "mcp:desktop-request")
          callbacks.get(listener.handler)?.({
            event: listener.event,
            id,
            payload: {
              requestId: crypto.randomUUID(),
              action: "open_query_tab",
              expiresAt: Date.now() + 4000,
              arguments: {
                connectionId: "shared",
                database: "shop",
                collection: "orders",
                content,
              },
            },
          });
    };
    window.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
      unregisterListener: (_, id) => listeners.delete(id),
    };
    window.__TAURI_INTERNALS__ = {
      metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
      transformCallback(callback) {
        const id = ++sequence;
        callbacks.set(id, callback);
        return id;
      },
      unregisterCallback: (id) => callbacks.delete(id),
      invoke: async (command, args = {}) => {
        calls.push({ command, args });
        if (command === "plugin:event|listen") {
          const id = ++sequence;
          listeners.set(id, args);
          return id;
        }
        if (command === "list_connections")
          return [
            {
              id: "shared",
              name: "预估测试连接",
              groupPath: "",
              host: "localhost",
              port: 27017,
              readOnly: true,
            },
          ];
        if (command === "active_connections") return ["shared"];
        if (command === "list_databases")
          return [{ name: "shop", sizeOnDisk: 0, empty: false, collectionCount: 1 }];
        if (command === "count_database_collections") return { shop: 1 };
        if (command === "list_collections")
          return [{ name: "orders", collectionType: "collection", count: 137, size: 0 }];
        if (command === "get_ai_settings") return null;
        if (command === "get_ai_rules") return "";
        if (command === "check_for_updates") return { hasUpdate: false, currentVersion: "0.1.42" };
        if (command === "probe_shell_filters")
          return args.probes.map((p) => ({
            id: p.id,
            matched: 137,
            atLeast: false,
            stages: ["COLLSCAN"],
            indexes: [],
            notes: [],
            checkedAt: Date.now(),
          }));
        if (command.startsWith("list_")) return [];
        return null;
      },
    };
  });
  await page.goto("http://127.0.0.1:1499", { waitUntil: "networkidle" });
  await page.evaluate(() =>
    window.__OPEN_PREFLIGHT_TAB__(
      'globalThis.__PREFLIGHT_EXECUTED__=true; const c=db.getSiblingDB("archive").getCollection("orders"); c.updateMany({tenant:7},{$set:{active:true}},{upsert:true});',
    ),
  );
  await page.getByRole("button", { name: "执行预估", exact: true }).click();
  const dialog = page.getByRole("dialog");
  await dialog.getByText("执行前预估", { exact: true }).waitFor();
  await dialog.getByText(/只读连接：写入将被拒绝/).waitFor();
  await dialog.getByText(/archive.orders/).waitFor();
  assert.equal(await page.evaluate(() => window.__PREFLIGHT_EXECUTED__), false);
  assert.equal(
    await page.evaluate(() =>
      window.__PREFLIGHT_CALLS__.some(
        (c) => c.command === "probe_shell_filters" || c.command === "run_query",
      ),
    ),
    false,
  );
  await dialog.getByRole("button", { name: "只读检查匹配数量与计划", exact: true }).click();
  await dialog.getByText(/当前筛选匹配 137 条/).waitFor();
  await dialog.getByText(/筛选计划包含集合扫描/).waitFor();
  const probe = await page.evaluate(
    () => window.__PREFLIGHT_CALLS__.find((c) => c.command === "probe_shell_filters").args,
  );
  assert.deepEqual(probe.probes[0], {
    id: "0",
    database: "archive",
    collection: "orders",
    filter: { tenant: 7 },
  });
  assert.equal(
    await page.evaluate(() =>
      window.__PREFLIGHT_CALLS__.some(
        (c) => c.command === "run_query" || c.command === "run_script_ops",
      ),
    ),
    false,
  );
  await mkdir("src-tauri/target/ui-verification", { recursive: true });
  await page.screenshot({
    path: "src-tauri/target/ui-verification/shell-preflight.png",
    animations: "disabled",
  });
  assert.deepEqual(errors, []);
  console.log(
    "Shell preflight UI passed: no script execution, static cross-database bounds, read-only count/plan, COLLSCAN warning, no write/Run calls.",
  );
} finally {
  await browser.close();
}
