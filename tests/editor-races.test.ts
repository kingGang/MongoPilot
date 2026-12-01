import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { useEditorStore } from "@/stores/editor";
import { runQuery } from "@/api/query";
import type { QueryResult } from "@/types/database";

const eventHandlers = vi.hoisted(
  () => new Map<string, (e: { payload: unknown }) => void>(),
);

vi.mock("@/api/query", () => ({ runQuery: vi.fn() }));
vi.mock("@/api/invoke", () => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn(async (event: string, cb: (e: { payload: unknown }) => void) => {
    eventHandlers.set(event, cb);
    return () => {
      eventHandlers.delete(event);
    };
  }),
}));
vi.mock("@/stores/connection", () => ({
  useConnectionStore: () => ({ connections: [], isReadOnly: () => false }),
}));

function makeResult(docs: Record<string, unknown>[], totalCount = -1): QueryResult {
  return { documents: docs, count: docs.length, totalCount, executionTimeMs: 5 };
}

function deferred<T>() {
  let resolve!: (val: T) => void;
  let reject!: (err: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

beforeEach(() => {
  localStorage.clear();
  eventHandlers.clear();
  setActivePinia(createPinia());
  vi.clearAllMocks();
});

describe("editor store abort and race protection", () => {
  it("closing a result tab marks an in-flight query as aborted", async () => {
    const store = useEditorStore();
    const tabId = store.createTab("conn-1", "app_db", "users");
    const pending = deferred<QueryResult>();
    vi.mocked(runQuery).mockReturnValueOnce(pending.promise);

    const runPromise = store.executeQuery(tabId, "db.users.find({})");
    const tab = store.tabs[0];
    await vi.waitFor(() => expect(tab.resultTabs).toHaveLength(1));
    const rt = tab.resultTabs[0];
    expect(rt.loading).toBe(true);
    expect(rt.aborted).toBe(false);

    store.closeResultTab(tabId, rt.id);
    expect(rt.aborted).toBe(true);
    expect(rt.loading).toBe(false);
    expect(tab.resultTabs).toHaveLength(0);

    pending.resolve(makeResult([{ _id: "1" }], 1));
    await runPromise;
    expect(rt.result).toBeNull();
  });

  it("closing an editor tab marks all running result tabs as aborted", async () => {
    const store = useEditorStore();
    const tabId = store.createTab("conn-1", "app_db", "users");
    const pending = deferred<QueryResult>();
    vi.mocked(runQuery).mockReturnValueOnce(pending.promise);

    const runPromise = store.executeQuery(tabId, "db.users.find({})");
    await vi.waitFor(() => expect(store.tabs[0].resultTabs).toHaveLength(1));
    const rt = store.tabs[0].resultTabs[0];
    expect(rt.loading).toBe(true);

    store.closeTab(tabId);
    expect(rt.aborted).toBe(true);
    expect(rt.loading).toBe(false);
    expect(store.tabs).toHaveLength(0);

    pending.resolve(makeResult([{ _id: "1" }], 1));
    await runPromise;
    expect(rt.result).toBeNull();
  });

  it("fetchPage ignores stale out-of-order responses", async () => {
    const store = useEditorStore();
    const tabId = store.createTab("conn-1", "app_db", "users");
    vi.mocked(runQuery).mockResolvedValueOnce(makeResult([{ page: 1 }], 30));

    await store.executeQuery(tabId, "db.users.find({})");
    const rt = store.tabs[0].resultTabs[0];
    expect(rt.result?.documents).toEqual([{ page: 1 }]);

    const page2 = deferred<QueryResult>();
    const page3 = deferred<QueryResult>();
    vi.mocked(runQuery)
      .mockReturnValueOnce(page2.promise)
      .mockReturnValueOnce(page3.promise);

    const p2 = store.fetchPage(tabId, rt.id, 2);
    const p3 = store.fetchPage(tabId, rt.id, 3);

    // Page 3 resolves first
    page3.resolve(makeResult([{ page: 3 }], 30));
    await p3;
    expect(rt.result?.documents).toEqual([{ page: 3 }]);
    expect(rt.loading).toBe(false);

    // Late Page 2 resolves afterward — must NOT overwrite Page 3
    page2.resolve(makeResult([{ page: 2 }], 30));
    await p2;
    expect(rt.result?.documents).toEqual([{ page: 3 }]);
    expect(rt.currentPage).toBe(3);
    expect(rt.loading).toBe(false);
  });

  it("buffers query:count-ready when count arrives before runQuery resolves", async () => {
    const store = useEditorStore();
    const tabId = store.createTab("conn-1", "app_db", "users");
    const pending = deferred<QueryResult>();
    let capturedQueryId = "";
    vi.mocked(runQuery).mockImplementationOnce(async (_c, _d, _q, _s, _l, queryId) => {
      capturedQueryId = queryId ?? "";
      return pending.promise;
    });

    const runPromise = store.executeQuery(tabId, "db.users.find({})");
    await vi.waitFor(() => expect(capturedQueryId).not.toBe(""));

    const countHandler = eventHandlers.get("query:count-ready");
    expect(countHandler).toBeDefined();
    countHandler!({ payload: { queryId: capturedQueryId, totalCount: 42 } });

    pending.resolve(makeResult([{ _id: "1" }], -1));
    await runPromise;

    expect(store.tabs[0].resultTabs[0].result?.totalCount).toBe(42);
  });
});
