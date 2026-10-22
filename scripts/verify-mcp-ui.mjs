// Browser integration check with a fake Tauri boundary; never touches saved data.
// Start Vite on port 1499, then run: node scripts/verify-mcp-ui.mjs
import assert from "node:assert/strict";
import { mkdir } from "node:fs/promises";
import { chromium } from "@playwright/test";

const browser = await chromium.launch({ headless: true });
try {
  const page = await browser.newPage({ viewport: { width: 1280, height: 960 } });
  const errors = [];
  page.on("pageerror", (error) => errors.push(error.message));
  await page.addInitScript(() => {
    const callbacks = new Map();
    const listeners = new Map();
    const calls = [];
    let nextId = 1;
    let settings = { enabled: false, port: 17835, allowedConnectionIds: [], editorEnabled: false };
    const status = () => ({
      settings,
      running: settings.enabled,
      url: settings.enabled ? `http://127.0.0.1:${settings.port}/mcp` : null,
      error: null,
      recentCalls: [],
    });
    window.__MCP_TEST_CALLS__ = calls;
    window.__MCP_TEST_EMIT__ = (event, payload) => {
      for (const [id, listener] of listeners) {
        if (listener.event === event) callbacks.get(listener.handler)?.({ event, id, payload });
      }
    };
    window.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
      unregisterListener: (_, id) => listeners.delete(id),
    };
    window.__TAURI_INTERNALS__ = {
      metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
      transformCallback: (callback) => {
        const id = nextId++;
        callbacks.set(id, callback);
        return id;
      },
      unregisterCallback: (id) => callbacks.delete(id),
      invoke: async (command, args = {}) => {
        calls.push({ command, args });
        if (command === "plugin:event|listen") {
          const id = nextId++;
          listeners.set(id, args);
          return id;
        }
        if (command === "plugin:event|unlisten") {
          listeners.delete(args.eventId);
          return;
        }
        if (command === "get_mcp_status") return structuredClone(status());
        if (command === "save_mcp_settings") {
          settings = structuredClone(args.settings);
          return structuredClone(status());
        }
        if (command === "get_mcp_client_configs")
          return {
            claude:
              '{"mcpServers":{"mongopilot":{"type":"http","url":"http://127.0.0.1:17835/mcp"}}}',
            codex: '[mcp_servers.mongopilot]\nurl = "http://127.0.0.1:17835/mcp"',
          };
        if (command === "list_connections")
          return [
            {
              id: "shared",
              name: "MCP Test",
              groupPath: "",
              host: "localhost",
              port: 27017,
              readOnly: false,
              color: null,
            },
          ];
        if (command === "active_connections") return ["shared"];
        if (command === "list_databases")
          return [{ name: "shop", sizeOnDisk: 0, empty: false, collectionCount: 1 }];
        if (command === "count_database_collections") return { shop: 1 };
        if (command === "list_collections")
          return [{ name: "orders", collectionType: "collection", count: 3, size: 128 }];
        if (command === "analyze_collection_schema")
          return { collection: "orders", sampleCount: 0, fields: [] };
        if (command === "get_ai_settings") return null;
        if (command === "get_ai_rules") return "";
        if (command === "check_for_updates") return { currentVersion: "0.1.42", hasUpdate: false };
        if (command.startsWith("list_") || command === "get_ai_messages") return [];
        return null;
      },
    };
  });
  await page.goto("http://127.0.0.1:1499/", { waitUntil: "networkidle" });
  await page.getByText("Tools", { exact: true }).click();
  await page.getByText("MCP · 外部 AI 接入", { exact: true }).click();
  const dialog = page.getByRole("dialog");
  await dialog.waitFor();
  await dialog.getByRole("switch").click();
  await dialog.locator(".n-select").click();
  await page.getByText("MCP Test · 已连接", { exact: true }).click();
  await dialog.getByText("MCP · 外部 AI 接入", { exact: true }).click();
  await dialog.getByRole("checkbox").click();
  await dialog.getByRole("button", { name: "保存并启动", exact: true }).click();
  await dialog.getByText("运行中", { exact: true }).waitFor();
  await dialog.getByRole("button", { name: "生成接入配置", exact: true }).click();
  await dialog.getByRole("button", { name: "复制 Claude 配置", exact: true }).waitFor();
  await mkdir("src-tauri/target/ui-verification", { recursive: true });
  await page.screenshot({ path: "src-tauri/target/ui-verification/mcp-settings.png" });
  const saved = await page.evaluate(
    () =>
      window.__MCP_TEST_CALLS__.find((call) => call.command === "save_mcp_settings").args.settings,
  );
  assert.deepEqual(saved, {
    enabled: true,
    port: 17835,
    allowedConnectionIds: ["shared"],
    editorEnabled: true,
  });
  await dialog.getByText("Codex", { exact: true }).click();
  assert.match(await dialog.getByRole("textbox").last().inputValue(), /mcp_servers\.mongopilot/);
  await page.keyboard.press("Escape");

  async function desktop(action, args) {
    const requestId = crypto.randomUUID();
    await page.evaluate(
      ({ requestId, action, args }) =>
        window.__MCP_TEST_EMIT__("mcp:desktop-request", {
          requestId,
          action,
          arguments: args,
          expiresAt: Date.now() + 4000,
        }),
      { requestId, action, args },
    );
    await page.waitForFunction(
      (id) =>
        window.__MCP_TEST_CALLS__.some(
          (call) => call.command === "reply_mcp_desktop" && call.args.reply.requestId === id,
        ),
      requestId,
    );
    return page.evaluate(
      (id) =>
        window.__MCP_TEST_CALLS__.find(
          (call) => call.command === "reply_mcp_desktop" && call.args.reply.requestId === id,
        ).args.reply,
      requestId,
    );
  }
  const opened = await desktop("open_query_tab", {
    connectionId: "shared",
    database: "shop",
    collection: "orders",
    content: "db.orders.find({})",
  });
  assert.equal(opened.result.executed, false);
  const context = await desktop("get_context", { allowedConnectionIds: ["shared"] });
  const tab = context.result.tabs.find((tab) => tab.id === opened.result.tabId);
  assert.ok(tab.revision);
  const proposed = await desktop("propose_editor_edit", {
    connectionId: "shared",
    tabId: tab.id,
    expectedRevision: tab.revision,
    content: "db.orders.find({active:true})",
  });
  assert.equal(proposed.result.applied, false);
  await page.getByRole("button", { name: "应用修改", exact: true }).waitFor();
  await page.getByRole("button", { name: "应用修改", exact: true }).click();
  const stale = await desktop("propose_editor_edit", {
    connectionId: "shared",
    tabId: tab.id,
    expectedRevision: tab.revision,
    content: "db.orders.find({stale:true})",
  });
  assert.equal(stale.errorCode, "REVISION_CONFLICT");
  const resultEvent = {
    tool: "find_documents",
    arguments: { connectionId: "shared", database: "shop", collection: "orders" },
    data: { documents: [{ n: { $numberInt: "1" } }], returnedCount: 1, hasMore: false },
    executionTimeMs: 3,
  };
  await page.evaluate((event) => {
    window.__MCP_TEST_EMIT__("mcp:query-result", event);
    window.__MCP_TEST_EMIT__("mcp:query-result", event);
  }, resultEvent);
  const afterResults = await desktop("get_context", { allowedConnectionIds: ["shared"] });
  assert.equal(afterResults.result.tabs.filter((t) => t.title.startsWith("MCP ·")).length, 1);
  assert.equal(afterResults.result.tabs.find((t) => t.id === tab.id).content, "db.orders.find({active:true})");
  await page.evaluate((event) => window.__MCP_TEST_EMIT__("mcp:query-result", event), {
    ...resultEvent, tool: "explain", data: { queryPlanner: { winningPlan: { stage: "COLLSCAN" } } },
  });
  await page.getByText("MCP · shop.orders", { exact: true }).click();
  await page.getByText("Query Plan · 未执行统计", { exact: true }).waitFor();
  await page.getByText("STAGE: COLLSCAN", { exact: true }).waitFor();
  assert.deepEqual(errors, []);
  console.log(
    "MCP UI verified: settings, client configs, acknowledged tab creation, Diff acceptance and revision conflict.",
  );
} finally {
  await browser.close();
}
