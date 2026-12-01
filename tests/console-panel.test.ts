import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { useEditorStore } from "@/stores/editor";

vi.mock("@/api/query", () => ({ runQuery: vi.fn() }));
vi.mock("@/api/invoke", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock("@/stores/connection", () => ({
  useConnectionStore: () => ({ connections: [], isReadOnly: () => false }),
}));

beforeEach(() => {
  localStorage.clear();
  setActivePinia(createPinia());
  vi.clearAllMocks();
});

describe("console panel isolation and per-run entries", () => {
  it("records each run as a separate clean entry without polluting resultTabs", () => {
    const store = useEditorStore();
    const tabId = store.createTab("conn-1", "app_db", "users");
    const tab = store.tabs[0];

    store.appendConsole(tab, ['{"a": 1}']);
    store.appendConsole(tab, ['{"b": 2}', '{"c": 3}']);

    expect(tab.resultTabs).toHaveLength(0);
    expect(tab.consoleEntries).toHaveLength(2);
    expect(tab.consoleEntries[0].runNumber).toBe(1);
    expect(tab.consoleEntries[0].lines).toEqual(['{"a": 1}']);
    expect(tab.consoleEntries[1].runNumber).toBe(2);
    expect(tab.consoleEntries[1].lines).toEqual(['{"b": 2}', '{"c": 3}']);
    expect(tab.activeConsoleEntryId).toBe(tab.consoleEntries[1].id);
    expect(tab.hasUnreadConsole).toBe(true);
  });

  it("closing all query result tabs preserves console entries", () => {
    const store = useEditorStore();
    const tabId = store.createTab("conn-1", "app_db", "users");
    const tab = store.tabs[0];

    store.appendConsole(tab, ["hello"]);
    store.pushExternalResult(tabId, "Find", {
      documents: [{ _id: "1" }],
      count: 1,
      totalCount: 1,
      executionTimeMs: 1,
    });
    expect(tab.resultTabs).toHaveLength(1);
    expect(tab.showConsole).toBe(false);

    store.closeAllResultTabs(tabId);
    expect(tab.resultTabs).toHaveLength(0);
    expect(tab.consoleEntries).toHaveLength(1);
    expect(tab.consoleEntries[0].lines).toEqual(["hello"]);
  });

  it("toggling console clears unread state and activating a result tab hides console", () => {
    const store = useEditorStore();
    const tabId = store.createTab("conn-1", "app_db", "users");
    const tab = store.tabs[0];

    store.pushExternalResult(tabId, "Find", {
      documents: [{ _id: "1" }],
      count: 1,
      totalCount: 1,
      executionTimeMs: 1,
    });
    const rtId = tab.resultTabs[0].id;
    store.appendConsole(tab, ["out"]);
    expect(tab.hasUnreadConsole).toBe(true);

    store.toggleConsole(tabId);
    expect(tab.showConsole).toBe(true);
    expect(tab.hasUnreadConsole).toBe(false);

    store.activateResultTab(tabId, rtId);
    expect(tab.showConsole).toBe(false);

    store.clearConsole(tabId);
    expect(tab.consoleEntries).toHaveLength(0);
    expect(tab.activeConsoleEntryId).toBeNull();
  });
});
