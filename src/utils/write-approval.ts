import { ref } from "vue";
import type { McpDesktopRequest } from "@/types/mcp";

export function createWriteApprovalQueue() {
  const pending = ref<McpDesktopRequest[]>([]);
  const decisions = new Map<string, (result: { reviewed: boolean }) => void>();
  function settle(id: string, approved: boolean) {
    const request = pending.value.find((item) => item.requestId === id);
    decisions.get(id)?.({ reviewed: approved && !!request && Date.now() < request.expiresAt });
    decisions.delete(id);
    pending.value = pending.value.filter((item) => item.requestId !== id);
  }
  function request(request: McpDesktopRequest) {
    if (
      request.action !== "authorize_write" ||
      request.expiresAt <= Date.now() ||
      decisions.size >= 8 ||
      decisions.has(request.requestId)
    ) {
      return Promise.resolve({ reviewed: false });
    }
    return new Promise<{ reviewed: boolean }>((resolve) => {
      decisions.set(request.requestId, resolve);
      pending.value.push(request);
    });
  }
  function expire() {
    pending.value
      .filter((item) => item.expiresAt <= Date.now())
      .forEach((item) => settle(item.requestId, false));
  }
  function denyAll() {
    [...decisions.keys()].forEach((id) => settle(id, false));
  }
  return { pending, request, settle, expire, denyAll };
}

export const writeApprovals = createWriteApprovalQueue();
