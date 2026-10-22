import { afterEach, describe, expect, it, vi } from "vitest";
import { createWriteApprovalQueue } from "@/utils/write-approval";
import type { McpDesktopRequest } from "@/types/mcp";

const request = (id: string, expiresAt = Date.now() + 120000): McpDesktopRequest => ({
  requestId: id,
  action: "authorize_write",
  expiresAt,
  arguments: {
    connectionId: "production",
    database: "shop",
    operation: "updateOne",
    details: { filter: { _id: 1 }, update: { $set: { status: 2 } } },
  },
});
afterEach(() => vi.useRealTimers());

describe("database write authorization", () => {
  it("binds a decision to exactly one request and never reuses it", async () => {
    const queue = createWriteApprovalQueue();
    const first = queue.request(request("first"));
    const second = queue.request(request("second"));
    queue.settle("unknown", true);
    expect(queue.pending.value).toHaveLength(2);
    queue.settle("first", true);
    expect(await first).toEqual({ reviewed: true });
    queue.settle("first", true);
    expect(queue.pending.value[0].requestId).toBe("second");
    queue.denyAll();
    expect(await second).toEqual({ reviewed: false });
  });

  it("refuses expired requests and late approval", async () => {
    vi.useFakeTimers();
    const queue = createWriteApprovalQueue();
    expect(await queue.request(request("old", Date.now() - 1))).toEqual({ reviewed: false });
    const pending = queue.request(request("late", Date.now() + 1000));
    vi.advanceTimersByTime(1001);
    queue.settle("late", true);
    expect(await pending).toEqual({ reviewed: false });
    const expiring = queue.request(request("timeout", Date.now() + 1000));
    vi.advanceTimersByTime(1001);
    queue.expire();
    expect(await expiring).toEqual({ reviewed: false });
  });

  it("rejects duplicate IDs and non-authorization actions without settling an active decision", async () => {
    const queue = createWriteApprovalQueue();
    const pending = queue.request(request("one"));
    expect(await queue.request(request("one"))).toEqual({ reviewed: false });
    expect(await queue.request({ ...request("other"), action: "open_query_tab" })).toEqual({
      reviewed: false,
    });
    queue.settle("one", false);
    expect(await pending).toEqual({ reviewed: false });
  });
});
