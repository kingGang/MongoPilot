import { onMounted, onBeforeUnmount, watch } from "vue";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { useEditorStore } from "@/stores/editor";
import { useConnectionStore } from "@/stores/connection";
import { replyMcpDesktop } from "@/api/mcp";
import { logClientError } from "@/api/invoke";
import { createDesktopHandler, DesktopRequestError } from "@/utils/mcp-desktop";
import type { McpDesktopRequest, McpQueryResult } from "@/types/mcp";
import type { ResultTab } from "@/types/database";
import { writeApprovals } from "@/utils/write-approval";

export function useMcpDesktopBridge() {
  const editor = useEditorStore();
  const connections = useConnectionStore();
  const handler = createDesktopHandler(editor, (id) => connections.isActive(id));
  const listeners: UnlistenFn[] = [];
  const resultTabs = new Map<string, { id: string; content: string }>();
  let disposed = false;

  watch(
    () => editor.tabs.map((t) => [t.id, t.connectionId, t.database, t.collection, t.content]),
    () => handler.invalidateProposals(),
    { flush: "sync" },
  );

  function showResult(event: McpQueryResult) {
    const args = event.arguments;
    const source = event.source === "ai" ? "AI" : "MCP";
    const previousTab = editor.activeTabId;
    // Reuse a dedicated result tab, but never overwrite content edited by the user.
    const key = JSON.stringify([source, args.connectionId, args.database, args.collection]);
    const previous = resultTabs.get(key);
    let tab = previous
      ? editor.tabs.find(
          (t) =>
            t.id === previous.id &&
            t.content === previous.content &&
            editor.pendingEdits[t.id] === undefined,
        )
      : undefined;
    if (!tab) {
      const id = editor.createTab(args.connectionId, args.database, args.collection);
      tab = editor.tabs.find((t) => t.id === id)!;
      tab.title = `${source} · ${args.database}.${args.collection}`;
    }
    const collection = `db.getCollection(${JSON.stringify(args.collection)})`;
    const query = args.pipeline
      ? `${collection}.aggregate(${JSON.stringify(args.pipeline, null, 2)})`
      : `${collection}.find(${JSON.stringify(args.filter ?? {}, null, 2)}${args.projection ? `, ${JSON.stringify(args.projection)}` : ""})${args.sort ? `.sort(${JSON.stringify(args.sort)})` : ""}.limit(${args.limit ?? 50}).skip(${args.skip ?? 0})`;
    const note = event.data.hasMore
      ? `// ${source} 预览有更多结果；下次调用使用 skip=${event.data.nextOffset}。\n`
      : "";
    editor.setContent(tab.id, note + query);
    resultTabs.set(key, { id: tab.id, content: note + query });
    const documents = event.data.documents ?? [];
    const rt: ResultTab = {
      id: crypto.randomUUID(),
      kind: event.tool === "explain" ? "explain" : "find",
      title:
        event.tool === "explain"
          ? `${source} Explain`
          : `${source}${event.data.hasMore ? " (有更多结果)" : ""}`,
      queryText: query,
      result:
        event.tool === "explain"
          ? null
          : {
              documents,
              count: documents.length,
              totalCount: documents.length,
              executionTimeMs: event.executionTimeMs,
            },
      explainResult: event.tool === "explain" ? event.data : null,
      error: null,
      loading: false,
      currentQueryId: null,
      currentPage: 1,
      pageSize: Math.max(50, documents.length),
      createdAt: Date.now(),
      aborted: false,
    };
    tab.resultTabs.push(rt);
    if (tab.resultTabs.length > 10) tab.resultTabs.shift();
    tab.activeResultTabId = rt.id;
    if (previousTab) editor.activeTabId = previousTab;
  }

  onMounted(async () => {
    try {
      const requests = await listen<McpDesktopRequest>(
        "mcp:desktop-request",
        async ({ payload }) => {
          try {
            const result = payload.action === "authorize_write"
              ? await writeApprovals.request(payload)
              : handler.handle(payload);
            await replyMcpDesktop({ requestId: payload.requestId, result });
          } catch (error) {
            await replyMcpDesktop({
              requestId: payload.requestId,
              error: String(error),
              errorCode: error instanceof DesktopRequestError ? error.code : "UI_ERROR",
            }).catch(() => {});
          }
        },
      );
      if (disposed) {
        requests();
        return;
      }
      listeners.push(requests);
      const results = await listen<McpQueryResult>("mcp:query-result", ({ payload }) =>
        showResult(payload),
      );
      if (disposed) results();
      else listeners.push(results);
    } catch (error) {
      logClientError(`MCP desktop bridge: ${String(error)}`);
    }
  });

  onBeforeUnmount(() => {
    disposed = true;
    writeApprovals.denyAll();
    listeners.splice(0).forEach((unlisten) => unlisten());
  });
}
