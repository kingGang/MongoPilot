import { Parser } from "acorn";
import type { EditorTab } from "@/types/database";
import type { McpDesktopRequest } from "@/types/mcp";

export interface DesktopEditor {
  tabs: EditorTab[];
  activeTabId: string | null;
  pendingEdits: Record<string, string>;
  getSelection(id: string): string;
  createTab(connectionId: string, database: string, collection?: string): string;
  setContent(id: string, content: string): void;
  proposeEdit(id: string, content: string): void;
  rejectEdit(id: string): void;
}

export class DesktopRequestError extends Error {
  constructor(
    public code: string,
    message: string,
  ) {
    super(message);
  }
}

export function createDesktopHandler(editor: DesktopEditor, isConnected: (id: string) => boolean) {
  const revisions = new Map<string, { signature: string; revision: string }>();
  const proposals = new Map<string, string>();

  function revision(tab: EditorTab) {
    const signature = JSON.stringify([tab.connectionId, tab.database, tab.collection, tab.content]);
    const previous = revisions.get(tab.id);
    if (previous?.signature === signature) return previous.revision;
    const token = crypto.randomUUID();
    revisions.set(tab.id, { signature, revision: token });
    return token;
  }

  function invalidateProposals() {
    for (const [id, expected] of proposals) {
      const tab = editor.tabs.find((t) => t.id === id);
      if (!tab || revision(tab) !== expected || editor.pendingEdits[id] === undefined) {
        editor.rejectEdit(id);
        proposals.delete(id);
      }
    }
    for (const id of revisions.keys()) {
      if (!editor.tabs.some((t) => t.id === id)) revisions.delete(id);
    }
  }

  function handle(request: McpDesktopRequest): unknown {
    if (Date.now() >= request.expiresAt)
      throw new DesktopRequestError("UI_ERROR", "Request expired before desktop execution");
    const args = request.arguments;
    if (request.action === "get_context") {
      const allowed = Array.isArray(args.allowedConnectionIds) ? args.allowedConnectionIds : [];
      const sharedTabs = editor.tabs.filter((tab) => allowed.includes(tab.connectionId));
      sharedTabs.sort(
        (a, b) => Number(b.id === editor.activeTabId) - Number(a.id === editor.activeTabId),
      );
      let remainingBytes = 512 * 1024;
      return {
        activeTabId: sharedTabs.some((t) => t.id === editor.activeTabId)
          ? editor.activeTabId
          : null,
        tabs: sharedTabs.slice(0, 40).map((tab) => {
          const snapshot = {
            id: tab.id,
            title: tab.title,
            connectionId: tab.connectionId,
            database: tab.database,
            collection: tab.collection,
            content: tab.content.slice(0, 10000),
            contentTruncated: tab.content.length > 10000,
            selection: editor.getSelection(tab.id).slice(0, 2000),
            revision: revision(tab),
          };
          const size = new TextEncoder().encode(JSON.stringify(snapshot)).length;
          if (size > remainingBytes) {
            snapshot.content = "";
            snapshot.selection = "";
            snapshot.contentTruncated = true;
          } else {
            remainingBytes -= size;
          }
          return snapshot;
        }),
        tabsTruncated: sharedTabs.length > 40,
        runtime:
          "MongoPilot supports a subset of mongosh syntax. Node.js require() is not available. MCP queries use structured Extended JSON.",
      };
    }
    const connectionId = String(args.connectionId ?? "");
    if (!isConnected(connectionId))
      throw new DesktopRequestError("UI_ERROR", "Connection is not open");
    const content = String(args.content ?? "");
    if (new TextEncoder().encode(content).length > 100000)
      throw new DesktopRequestError("UI_ERROR", "Editor content exceeds 100000 bytes");
    Parser.parse(content, {
      ecmaVersion: "latest",
      allowAwaitOutsideFunction: true,
      allowReturnOutsideFunction: true,
    });
    if (request.action === "open_query_tab") {
      const id = editor.createTab(
        connectionId,
        String(args.database ?? ""),
        args.collection ? String(args.collection) : undefined,
      );
      editor.setContent(id, content);
      const tab = editor.tabs.find((t) => t.id === id)!;
      return { tabId: id, revision: revision(tab), executed: false };
    }
    if (request.action === "propose_editor_edit") {
      const tab = editor.tabs.find((t) => t.id === args.tabId);
      if (!tab) throw new DesktopRequestError("TAB_NOT_FOUND", "Editor tab no longer exists");
      if (tab.connectionId !== connectionId || revision(tab) !== args.expectedRevision) {
        throw new DesktopRequestError(
          "REVISION_CONFLICT",
          "Tab changed; fetch get_app_context again before proposing an edit",
        );
      }
      if (editor.pendingEdits[tab.id] !== undefined)
        throw new DesktopRequestError("UI_ERROR", "Tab already has a pending proposal");
      proposals.set(tab.id, String(args.expectedRevision));
      editor.proposeEdit(tab.id, content);
      editor.activeTabId = tab.id;
      return { tabId: tab.id, proposed: true, applied: false, executed: false };
    }
    throw new DesktopRequestError("UI_ERROR", "Unknown desktop action");
  }

  return { handle, invalidateProposals };
}
