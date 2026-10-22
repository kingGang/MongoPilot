// Simulated Tauri boundary. No database or model account is contacted.
// Start Vite on port 1499 before running this script.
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
    let sequence = 0;
    window.__WRITE_CALLS__ = calls;
    window.__WRITE_EMIT__ = (payload) => {
      for (const [id, listener] of listeners) {
        if (listener.event === "mcp:desktop-request")
          callbacks.get(listener.handler)?.({ event: listener.event, id, payload });
      }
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
        if (command === "get_ai_settings") return null;
        if (command === "get_ai_rules") return "";
        if (command === "check_for_updates") return { hasUpdate: false, currentVersion: "0.1.42" };
        if (
          command === "active_connections" ||
          command.startsWith("list_") ||
          command === "get_ai_messages"
        )
          return [];
        return null;
      },
    };
  });
  await page.goto("http://127.0.0.1:1499/", { waitUntil: "networkidle" });
  async function emit(id, operation, ttl = 120000) {
    await page.evaluate(
      ({ id, operation, ttl }) =>
        window.__WRITE_EMIT__({
          requestId: id,
          action: "authorize_write",
          expiresAt: Date.now() + ttl,
          arguments: {
            connectionId: "production-id",
            connectionName: "生产环境",
            database: "shop",
            operation,
            details: { statement: 'db.orders.updateOne({_id:42},{$set:{status:"approved"}})' },
          },
        }),
      { id, operation, ttl },
    );
  }
  async function reply(id) {
    await page.waitForFunction(
      (id) =>
        window.__WRITE_CALLS__.some(
          (c) => c.command === "reply_mcp_desktop" && c.args.reply.requestId === id,
        ),
      id,
    );
    return page.evaluate(
      (id) =>
        window.__WRITE_CALLS__.find(
          (c) => c.command === "reply_mcp_desktop" && c.args.reply.requestId === id,
        ).args.reply.result,
      id,
    );
  }
  await emit("denied", "更新单条订单");
  const dialog = page.getByRole("dialog");
  await dialog.getByText("审阅数据库写操作", { exact: true }).waitFor();
  assert.match(await dialog.textContent(), /production-id/);
  assert.match(await dialog.textContent(), /shop/);
  assert.match(await dialog.textContent(), /_id:42/);
  await page.keyboard.press("Escape");
  assert.equal(await dialog.isVisible(), true);
  assert.equal(
    await page.evaluate(() =>
      window.__WRITE_CALLS__.some((c) => c.command === "reply_mcp_desktop"),
    ),
    false,
  );
  await mkdir("src-tauri/target/ui-verification", { recursive: true });
  await page.screenshot({
    path: "src-tauri/target/ui-verification/write-approval.png",
    animations: "disabled",
  });
  await dialog.getByRole("button", { name: "拒绝", exact: true }).click();
  assert.deepEqual(await reply("denied"), { reviewed: false });

  await emit("approved", "授权操作一");
  await emit("separate", "需要独立授权的操作二");
  await dialog.getByRole("button", { name: "继续授权", exact: true }).click();
  assert.deepEqual(await reply("approved"), { reviewed: true });
  await dialog.getByText(/需要独立授权的操作二/).waitFor();
  await dialog.getByRole("button", { name: "拒绝", exact: true }).click();
  assert.deepEqual(await reply("separate"), { reviewed: false });
  await emit("expired", "等待超时的操作", 150);
  assert.deepEqual(await reply("expired"), { reviewed: false });
  await dialog.waitFor({ state: "hidden" });
  assert.deepEqual(errors, []);
  console.log(
    "Write approval UI passed: target/statement review, explicit deny/approve, independent requests, timeout, Escape protection.",
  );
} finally {
  await browser.close();
}
