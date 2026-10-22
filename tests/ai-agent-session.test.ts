import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { flushPromises } from "@vue/test-utils";
import { reactive } from "vue";
import { createAgentSession } from "@/ai/agent-session";
import { executeTool, editorSignature } from "@/ai/tools";
import { useEditorStore } from "@/stores/editor";
import { useConnectionStore } from "@/stores/connection";
import type { AiConversation } from "@/stores/ai";
import { useAiStore } from "@/stores/ai";
import type { AgentEvent } from "@/types/ai";
import * as api from "@/api/ai";

vi.mock("@/api/ai", () => ({
  runAiAgent: vi.fn(),
  cancelAiAgent: vi.fn(),
  replyAiTool: vi.fn(),
  getAiMessages: vi.fn(),
  analyzeSchema: vi.fn(),
  getAiRules: vi.fn(),
  saveAiRules: vi.fn(),
}));
vi.mock("@/api/invoke", () => ({ invoke: vi.fn(async () => []) }));

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}
function fixture(hydrated = true) {
  const editor = useEditorStore();
  const pinned = editor.createTab("target", "shop", "orders");
  editor.setContent(pinned, "db.orders.find({})");
  const other = editor.createTab("other", "private", "records");
  editor.setContent(other, "db.records.find({})");
  editor.activeTabId = pinned;
  const conversation = reactive<AiConversation>({
    id: "conversation",
    title: "Test",
    messages: [],
    messagesHydrated: hydrated,
    nextPosition: 0,
    createdAt: 1,
    updatedAt: 1,
  });
  const interactions = {
    conversation: () => conversation,
    askUser: vi.fn(async () => "shop"),
    answerQuestion: vi.fn(),
    rememberFact: vi.fn(async () => {}),
    forgetFact: vi.fn(async () => {}),
    proposeRule: vi.fn(async () => ({ saved: false })),
    declineRuleProposal: vi.fn(),
  };
  const session = createAgentSession(interactions);
  return { editor, pinned, other, conversation, interactions, session };
}
beforeEach(() => {
  localStorage.clear();
  setActivePinia(createPinia());
  vi.resetAllMocks();
  vi.mocked(api.cancelAiAgent).mockResolvedValue();
  vi.mocked(api.replyAiTool).mockResolvedValue();
  vi.mocked(api.analyzeSchema).mockResolvedValue({
    collection: "orders",
    fields: [],
    sampleCount: 0,
  });
});

describe("AI task lifecycle", () => {
  it("appends proposed rules to persisted rules and tolerates stopping during save", async () => {
    const ai = useAiStore();
    const task = deferred<{ status: string }>();
    let emit!: (event: AgentEvent) => void;
    vi.mocked(api.runAiAgent).mockImplementation((_, callback) => {
      emit = callback;
      return task.promise;
    });
    vi.mocked(api.getAiRules).mockResolvedValue("EXISTING_RULE");
    const saving = deferred<void>();
    vi.mocked(api.saveAiRules).mockReturnValue(saving.promise);
    const running = ai.runAgent("保存业务规则");
    const request = vi.mocked(api.runAiAgent).mock.calls[0][0];
    emit({
      type: "ui_tool_request",
      runId: request.runId,
      call: {
        id: "rule",
        name: "propose_rule",
        input: { scope: "connection", content: "NEW_RULE", reason: "测试" },
      },
      context: { ...request.context, connectionId: "target" },
    });
    const accepting = ai.acceptRuleProposal("conn:target", "NEW_RULE");
    await flushPromises();
    expect(api.saveAiRules).toHaveBeenCalledWith("conn:target", "EXISTING_RULE\nNEW_RULE");
    const stopping = ai.stopAgent();
    await flushPromises();
    saving.resolve();
    await accepting;
    task.resolve({ status: "stopped" });
    await Promise.all([running, stopping]);
    expect(ai.pendingRuleProposal).toBeNull();
  });
  it("stopping during history hydration never starts a model request and waits for cleanup", async () => {
    const history = deferred<[]>();
    vi.mocked(api.getAiMessages).mockReturnValue(history.promise);
    const f = fixture(false);
    const running = f.session.runAgent("查询订单");
    const stopping = f.session.stopAgent();
    expect(f.session.cancelling.value).toBe(true);
    history.resolve([]);
    await Promise.all([running, stopping]);
    expect(api.runAiAgent).not.toHaveBeenCalled();
    expect(f.session.loading.value).toBe(false);
    expect(f.session.agentPhase.value).toBe("stopped");
  });

  it("streams to the original conversation and reads its pinned tab after the user changes focus", async () => {
    const pending = deferred<{ status: string }>();
    let emit!: (event: AgentEvent) => void;
    vi.mocked(api.runAiAgent).mockImplementation((_, callback) => {
      emit = callback;
      return pending.promise;
    });
    const f = fixture();
    const running = f.session.runAgent("分析订单");
    const request = vi.mocked(api.runAiAgent).mock.calls[0][0];
    f.editor.activeTabId = f.other;
    emit({ type: "text_delta", runId: request.runId, text: "正在分析" });
    expect(f.session.streamingText.value).toBe("正在分析");
    emit({
      type: "ui_tool_request",
      runId: request.runId,
      call: { id: "c1", name: "get_editor_content", input: {} },
      context: request.context,
    });
    await flushPromises();
    const reply = vi.mocked(api.replyAiTool).mock.calls[0][0];
    expect(reply.content).toContain("db.orders.find");
    expect(reply.content).not.toContain("db.records.find");
    expect(reply.context?.tabId).toBe(f.pinned);
    expect(f.editor.activeTabId).toBe(f.other);
    const event: AgentEvent = {
      type: "message",
      runId: request.runId,
      position: 0,
      message: { role: "assistant", content: "完成" },
    };
    emit(event);
    emit(event);
    expect(f.conversation.messages).toHaveLength(1);
    expect(f.session.streamingText.value).toBe("");
    pending.resolve({ status: "complete" });
    await running;
    emit({ type: "text_delta", runId: request.runId, text: "迟到事件" });
    expect(f.session.streamingText.value).toBe("");
  });

  it("rejects stale editor changes and invalidates a Diff when the user edits the target", async () => {
    const f = fixture();
    const tab = f.editor.tabs.find((t) => t.id === f.pinned)!;
    const context = { tabId: f.pinned, signature: editorSignature(tab) };
    f.editor.setContent(f.pinned, "db.orders.find({manual:true})");
    expect(
      await executeTool("propose_editor_edit", { content: "db.orders.find({n:1})" }, context),
    ).toContain("REVISION_CONFLICT");
    expect(f.editor.pendingEdits[f.pinned]).toBeUndefined();
    context.signature = editorSignature(tab);
    await executeTool("propose_editor_edit", { content: "db.orders.find({n:1})" }, context);
    expect(f.editor.pendingEdits[f.pinned]).toBeDefined();
    f.editor.setContent(f.pinned, "db.orders.find({manual:2})");
    expect(f.editor.pendingEdits[f.pinned]).toBeUndefined();
  });

  it("does not create a tab if stopped while refreshing connection status", async () => {
    const f = fixture();
    const connections = useConnectionStore();
    const refresh = deferred<void>();
    vi.spyOn(connections, "fetchConnections").mockReturnValue(refresh.promise);
    let cancelled = false;
    const operation = executeTool(
      "open_query_tab",
      { database: "shop" },
      { tabId: f.pinned, connectionId: "target", isCancelled: () => cancelled },
    );
    cancelled = true;
    refresh.resolve();
    expect(await operation).toContain("已停止");
    expect(f.editor.tabs).toHaveLength(2);
  });
});
