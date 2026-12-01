import { describe, it, expect } from "vitest";
import { createDesktopHandler, type DesktopEditor } from "@/utils/mcp-desktop";
import type { EditorTab } from "@/types/database";
import type { McpDesktopRequest } from "@/types/mcp";

function fixture() {
  const tab: EditorTab = {
    id: "tab",
    title: "Orders",
    connectionId: "shared",
    database: "shop",
    collection: "orders",
    content: "db.orders.find({})",
    resultTabs: [],
    activeResultTabId: null,
    consoleEntries: [],
    consoleSeq: 0,
    activeConsoleEntryId: null,
    showConsole: false,
    hasUnreadConsole: false,
  };
  const editor: DesktopEditor = {
    tabs: [tab, { ...tab, id: "private-tab", connectionId: "private", content: "PRIVATE_SCRIPT" }],
    activeTabId: "tab",
    pendingEdits: {},
    getSelection: () => "db.orders",
    createTab(connectionId, database, collection) {
      const id = crypto.randomUUID();
      this.tabs.push({
        ...tab,
        id,
        connectionId,
        database,
        collection: collection ?? "",
        content: "",
      });
      this.activeTabId = id;
      return id;
    },
    setContent(id, content) {
      this.tabs.find((t) => t.id === id)!.content = content;
    },
    proposeEdit(id, content) {
      this.pendingEdits[id] = content;
    },
    rejectEdit(id) {
      delete this.pendingEdits[id];
    },
  };
  const handler = createDesktopHandler(editor, (id) => id === "shared");
  const request = (action: string, args: Record<string, unknown>): McpDesktopRequest => ({
    requestId: "request",
    action,
    arguments: args,
    expiresAt: Date.now() + 4000,
  });
  const context = () =>
    handler.handle(request("get_context", { allowedConnectionIds: ["shared"] })) as {
      tabs: { id: string; revision: string; content: string }[];
      activeTabId: string | null;
    };
  return { editor, handler, request, context };
}

describe("MCP desktop bridge", () => {
  it("shares only allowed tabs and never leaks a private active tab", () => {
    const f = fixture();
    f.editor.activeTabId = "private-tab";
    expect(f.context().tabs.map((t) => t.id)).toEqual(["tab"]);
    expect(f.context().activeTabId).toBeNull();
    expect(JSON.stringify(f.context())).not.toContain("PRIVATE_SCRIPT");
  });

  it("rejects stale content and context changes before proposing", () => {
    const f = fixture();
    const revision = f.context().tabs[0].revision;
    f.editor.tabs[0].database = "another";
    expect(() =>
      f.handler.handle(
        f.request("propose_editor_edit", {
          connectionId: "shared",
          tabId: "tab",
          expectedRevision: revision,
          content: "db.orders.find({n:1})",
        }),
      ),
    ).toThrow(/Tab changed/);
    expect(f.editor.pendingEdits).toEqual({});
  });

  it("proposes a Diff without applying, protects existing proposals and invalidates after editing", () => {
    const f = fixture();
    const revision = f.context().tabs[0].revision;
    const request = f.request("propose_editor_edit", {
      connectionId: "shared",
      tabId: "tab",
      expectedRevision: revision,
      content: "db.orders.find({n:1})",
    });
    expect(f.handler.handle(request)).toMatchObject({ applied: false, executed: false });
    expect(f.editor.tabs[0].content).toBe("db.orders.find({})");
    expect(() => f.handler.handle(request)).toThrow(/pending proposal/);
    f.editor.tabs[0].content = "db.orders.find({userEdit:true})";
    f.handler.invalidateProposals();
    expect(f.editor.pendingEdits).toEqual({});
  });

  it("does not mutate the desktop for expired requests or invalid syntax", () => {
    const f = fixture();
    const expired = f.request("open_query_tab", {
      connectionId: "shared",
      database: "shop",
      content: "db.x.find({})",
    });
    expired.expiresAt = Date.now() - 1;
    expect(() => f.handler.handle(expired)).toThrow(/expired/);
    expect(() =>
      f.handler.handle(
        f.request("open_query_tab", {
          connectionId: "shared",
          database: "shop",
          content: "db.x.find({",
        }),
      ),
    ).toThrow();
    expect(f.editor.tabs).toHaveLength(2);
  });
});
