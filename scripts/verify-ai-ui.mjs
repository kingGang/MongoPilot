// Uses a fake Tauri boundary and never accesses saved connections or paid APIs.
// Start Vite on port 1499, then run: node scripts/verify-ai-ui.mjs
import assert from "node:assert/strict";
import { mkdir } from "node:fs/promises";
import { chromium } from "@playwright/test";

const browser = await chromium.launch({ headless: true });
try {
  const page = await browser.newPage({ viewport: { width: 1440, height: 1040 } });
  const errors = [];
  page.on("pageerror", (error) => errors.push(error.message));
  await page.addInitScript(() => {
    const callbacks = new Map();
    const calls = [];
    let nextId = 1;
    let current = null;
    let settings = {
      provider: "custom",
      protocol: "chat_completions",
      apiKey: "",
      model: "mock-model",
      baseUrl: "http://127.0.0.1:1234/v1",
      maxOutputTokens: 4096,
      requestTimeoutSecs: 90,
    };
    window.__AI_TEST_CALLS__ = calls;
    window.__AI_EMIT__ = (event) => {
      if (!current) throw new Error("No running task");
      callbacks.get(current.channel.id)?.({
        index: current.index++,
        message: { ...event, runId: current.request.runId },
      });
    };
    window.__AI_FINISH__ = (status = "complete") => {
      window.__AI_EMIT__({ type: "complete", status });
      callbacks.get(current.channel.id)?.({ index: current.index, end: true });
      current.resolve({ status });
      current = null;
    };
    window.__TAURI_EVENT_PLUGIN_INTERNALS__ = { unregisterListener: () => {} };
    window.__TAURI_INTERNALS__ = {
      metadata: { currentWindow: { label: "main" }, currentWebview: { label: "main" } },
      transformCallback(callback) {
        const id = nextId++;
        callbacks.set(id, callback);
        return id;
      },
      unregisterCallback: (id) => callbacks.delete(id),
      invoke: async (command, args = {}) => {
        calls.push({ command, args });
        if (command === "plugin:event|listen") return nextId++;
        if (command === "get_ai_settings") return structuredClone(settings);
        if (command === "save_ai_settings") {
          settings = structuredClone(args.settings);
          return;
        }
        if (command === "get_ai_rules") return "目标规则";
        if (command === "list_ai_models")
          return [{ id: "model-from-service", name: "Service model" }];
        if (command === "test_ai_settings")
          return {
            protocol: settings.protocol,
            streaming: true,
            toolCalling: true,
            message: "连接、流式响应和工具调用均通过",
            usage: { inputTokens: 4, outputTokens: 2 },
          };
        if (command === "run_ai_agent")
          return new Promise((resolve) => {
            current = { request: args.request, channel: args.onEvent, index: 0, resolve };
            window.__AI_EMIT__({
              type: "message",
              position: 0,
              message: { role: "user", content: args.request.text },
            });
            window.__AI_EMIT__({ type: "state", phase: "model", step: 1, tool: null });
            window.__AI_EMIT__({
              type: "context",
              summary: {
                target: { connectionId: "shared", database: "shop", collection: "orders" },
                schemaLoaded: true,
                factCount: 2,
                rules: { global: true, connection: true },
                contextBytes: 1000,
              },
            });
          });
        if (command === "cancel_ai_agent") {
          if (current) {
            window.__AI_EMIT__({
              type: "message",
              position: 1,
              message: { role: "assistant", content: "已停止任务。" },
            });
            window.__AI_FINISH__("stopped");
          }
          return;
        }
        if (command === "list_connections")
          return [
            {
              id: "shared",
              name: "Test connection",
              host: "localhost",
              port: 27017,
              groupPath: "",
              readOnly: false,
            },
          ];
        if (command === "active_connections") return ["shared"];
        if (command === "list_databases")
          return [{ name: "shop", empty: false, sizeOnDisk: 0, collectionCount: 1 }];
        if (command === "count_database_collections") return { shop: 1 };
        if (command === "get_mcp_status")
          return {
            settings: {
              enabled: false,
              port: 17835,
              allowedConnectionIds: [],
              editorEnabled: false,
            },
            running: false,
            recentCalls: [],
          };
        if (command === "check_for_updates") return { currentVersion: "0.1.42", hasUpdate: false };
        if (command.startsWith("list_") || command === "get_ai_messages") return [];
        return null;
      },
    };
  });
  await page.goto("http://127.0.0.1:1499/", { waitUntil: "networkidle" });
  await page.getByText("Tools", { exact: true }).click();
  await page.getByText("AI Settings", { exact: true }).click();
  const dialog = page.getByRole("dialog");
  await dialog.waitFor();
  await dialog.getByRole("button", { name: "加载模型", exact: true }).click();
  await page.getByText("已加载 1 个模型，也可手动填写 ID", { exact: true }).waitFor();
  await dialog.getByRole("button", { name: "测试连接与工具能力", exact: true }).click();
  await dialog.getByText("连接、流式响应和工具调用均通过", { exact: true }).waitFor();
  assert.match(await dialog.innerText(), /OpenAI Chat Completions/);
  await mkdir("src-tauri/target/ui-verification", { recursive: true });
  await page.screenshot({ path: "src-tauri/target/ui-verification/ai-settings.png" });
  await dialog.getByRole("button", { name: "保存模型设置", exact: true }).click();
  await dialog.waitFor({ state: "hidden" });
  const saved = await page.evaluate(
    () => window.__AI_TEST_CALLS__.find((c) => c.command === "save_ai_settings").args.settings,
  );
  assert.equal(saved.apiKey, "");
  assert.equal(saved.protocol, "chat_completions");
  assert.equal(saved.temperature, undefined);

  await page.getByTitle("AI 助手", { exact: true }).click();
  const input = page.locator(".chat-input textarea");
  await input.fill("查询订单");
  await input.press("Enter");
  await page.locator(".agent-progress").waitFor();
  await page.evaluate(() => {
    window.__AI_EMIT__({ type: "text_delta", text: "正在检查字段和索引" });
    window.__AI_EMIT__({ type: "usage", usage: { inputTokens: 120, outputTokens: 24 } });
  });
  await page.getByText("正在检查字段和索引", { exact: true }).waitFor();
  await page
    .getByText(/shop\.orders/)
    .first()
    .waitFor();
  await page.screenshot({ path: "src-tauri/target/ui-verification/ai-streaming.png" });
  await page.getByTitle("停止 AI", { exact: true }).click();
  await page.getByText("已停止任务。", { exact: true }).waitFor();
  await page.locator(".agent-progress").waitFor({ state: "hidden" });
  const run = await page.evaluate(
    () => window.__AI_TEST_CALLS__.find((c) => c.command === "run_ai_agent").args.request,
  );
  assert.ok(run.uiTools.some((t) => t.name === "ask_user"));
  assert.ok(!run.uiTools.some((t) => t.name === "get_schema"));

  await input.fill("分析订单状态");
  await input.press("Enter");
  await page.locator(".agent-progress").waitFor();
  await page.evaluate(() => {
    window.__AI_EMIT__({ type: "state", phase: "waiting_user", step: 1, tool: "ask_user" });
    window.__AI_EMIT__({
      type: "ui_tool_request",
      call: {
        id: "question-1",
        name: "ask_user",
        input: { question: "订单状态的业务含义？", options: ["已完成", "待处理"] },
      },
      context: { tabId: null, editorContent: "", selection: "" },
    });
  });
  await page.getByRole("button", { name: "已完成", exact: true }).click();
  await page.waitForFunction(() =>
    window.__AI_TEST_CALLS__.some((c) => c.command === "reply_ai_tool"),
  );
  const reply = await page.evaluate(
    () => window.__AI_TEST_CALLS__.find((c) => c.command === "reply_ai_tool").args.reply,
  );
  assert.equal(reply.content, "已完成");
  assert.equal(reply.isError, false);
  await page.evaluate(() => {
    window.__AI_EMIT__({
      type: "message",
      position: 2,
      message: {
        role: "tool",
        toolName: "find_documents",
        isError: true,
        content: "SCHEMA_REQUIRED",
        toolCallId: "c",
      },
    });
    window.__AI_EMIT__({
      type: "message",
      position: 3,
      message: { role: "assistant", content: "请先确认字段类型。" },
    });
    window.__AI_FINISH__();
  });
  await page.locator(".tool-result.failed").waitFor();
  await page.getByText("请先确认字段类型。", { exact: true }).waitFor();
  assert.deepEqual(errors, []);
  console.log(
    "AI UI verification passed: model capabilities, streaming, cancellation, question replies and tool errors.",
  );
} finally {
  await browser.close();
}
