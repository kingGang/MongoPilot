import { ref } from "vue";
import { useEditorStore } from "@/stores/editor";
import { useConnectionStore } from "@/stores/connection";
import * as api from "@/api/ai";
import { AGENT_UI_TOOLS, executeTool, editorSignature, type ToolUiContext } from "./tools";
import type { AiConversation } from "@/stores/ai";
import type { AgentContext, AgentEvent, AgentMessage, TokenUsage } from "@/types/ai";

interface Interactions {
  conversation(): AiConversation;
  askUser(question: string, options: string[]): Promise<string>;
  answerQuestion(answer: string): void;
  rememberFact(scope: string, key: string, value: string): Promise<void>;
  forgetFact(scope: string, key: string): Promise<void>;
  proposeRule(input: {
    scope: "global" | "connection";
    content: string;
    reason: string;
    connectionId?: string;
  }): Promise<{ saved: boolean; savedTo?: string }>;
  declineRuleProposal(): void;
}

export function createAgentSession(interactions: Interactions) {
  const editor = useEditorStore();
  const connections = useConnectionStore();
  const loading = ref(false);
  const cancelling = ref(false);
  const streamingText = ref("");
  const agentPhase = ref("idle");
  const agentStep = ref(0);
  const activeTool = ref<string | null>(null);
  const runningConversationId = ref<string | null>(null);
  const usage = ref<TokenUsage>({ inputTokens: 0, outputTokens: 0 });
  const contextSummary = ref<Extract<AgentEvent, { type: "context" }>["summary"] | null>(null);
  const lastAgentRequest = ref<{
    ts: number;
    systemMsgs: AgentMessage[];
    convMsgs: AgentMessage[];
    omittedBatches?: number;
  } | null>(null);
  let runId: string | null = null;
  let activePromise: Promise<unknown> | null = null;
  const signatures = new Map<string, string>();

  function snapshot(tabId: string | null, fallback?: AgentContext): AgentContext {
    const tab = editor.tabs.find((t) => t.id === tabId);
    if (!tab)
      return fallback
        ? { ...fallback, tabId: null, editorContent: "", selection: "" }
        : { tabId: null, editorContent: "", selection: "" };
    const recent = [...tab.resultTabs]
      .reverse()
      .find((r) => r.error && !r.aborted && r.createdAt > Date.now() - 300000);
    return {
      tabId: tab.id,
      connectionId: tab.connectionId || null,
      database: tab.database || null,
      collection: tab.collection || null,
      editorContent: tab.content.slice(0, 24000),
      selection: editor.getSelection(tab.id).slice(0, 8000),
      recentError: recent
        ? `${recent.queryText.slice(0, 1000)}\n${recent.error?.slice(0, 1000)}`
        : null,
    };
  }

  async function uiTool(event: Extract<AgentEvent, { type: "ui_tool_request" }>) {
    if (event.runId !== runId || cancelling.value) return;
    const call = event.call;
    const context: ToolUiContext = {
      ...event.context,
      tabId: event.context.tabId ?? null,
      isCancelled: () => cancelling.value || event.runId !== runId,
      signature: event.context.tabId ? signatures.get(event.context.tabId) : undefined,
    };
    let content = "";
    let isError = false;
    try {
      if (call.name === "ask_user") {
        content = await interactions.askUser(
          String(call.input.question ?? ""),
          Array.isArray(call.input.options) ? call.input.options.map(String) : [],
        );
      } else if (call.name === "propose_rule") {
        const decision = await interactions.proposeRule({
          scope: call.input.scope === "global" ? "global" : "connection",
          content: String(call.input.content ?? ""),
          reason: String(call.input.reason ?? ""),
          connectionId: event.context.connectionId ?? "",
        });
        content = decision.saved
          ? `用户已接受并保存到 ${decision.savedTo}`
          : "用户跳过了规则提议，请继续任务，不要重复提议。";
      } else if (call.name === "remember_fact" || call.name === "forget_fact") {
        const scope = String(call.input.scope ?? "");
        const key = String(call.input.key ?? "").trim();
        if (!key) throw new Error("事实 key 不能为空");
        if (call.name === "remember_fact") {
          const value = String(call.input.value ?? "").trim();
          if (!value) throw new Error("事实 value 不能为空");
          await interactions.rememberFact(scope, key, value);
        } else await interactions.forgetFact(scope, key);
        content = "已更新目标作用域的事实。";
      } else {
        content = await executeTool(call.name, call.input, context);
        isError = /^(失败|.*失败:|未知工具)/.test(content);
      }
    } catch (error) {
      content = String(error);
      isError = true;
    }
    const refreshContext = [
      "get_editor_content",
      "get_editor_selection",
      "propose_editor_edit",
      "open_query_tab",
      "switch_query_tab",
      "set_active_context",
      "write_query",
    ].includes(call.name);
    const updated = !isError && refreshContext ? snapshot(context.tabId, event.context) : null;
    if (updated?.tabId) {
      const tab = editor.tabs.find((t) => t.id === updated.tabId);
      if (tab) signatures.set(tab.id, editorSignature(tab));
    }
    if (event.runId !== runId || cancelling.value) return;
    await api
      .replyAiTool({
        runId: event.runId,
        callId: call.id,
        content: content.slice(0, 24000),
        isError,
        context: updated,
      })
      .catch(() => {});
  }

  function onEvent(event: AgentEvent, conversation: AiConversation) {
    if (event.runId !== runId) return;
    switch (event.type) {
      case "state":
        agentPhase.value = event.phase;
        agentStep.value = event.step;
        activeTool.value = event.tool;
        break;
      case "text_delta":
        streamingText.value += event.text;
        break;
      case "message":
        if (event.position >= conversation.nextPosition) {
          conversation.messages.push(event.message);
          conversation.nextPosition = event.position + 1;
        }
        conversation.persistedMeta = true;
        conversation.messagesHydrated = true;
        conversation.updatedAt = Date.now();
        if (event.message.role === "assistant") streamingText.value = "";
        break;
      case "ui_tool_request":
        void uiTool(event);
        break;
      case "context":
        contextSummary.value = event.summary;
        break;
      case "request":
        lastAgentRequest.value = {
          ts: Date.now(),
          systemMsgs: event.systemMsgs,
          convMsgs: event.convMsgs,
          omittedBatches: event.omittedBatches,
        };
        break;
      case "usage":
        usage.value = event.usage;
        break;
      case "connections_changed":
        void connections.fetchConnections();
        break;
      case "complete":
        agentPhase.value = event.status;
        break;
    }
  }

  async function runAgent(text: string) {
    if (loading.value || !text.trim()) return;
    loading.value = true;
    cancelling.value = false;
    streamingText.value = "";
    agentPhase.value = "context";
    agentStep.value = 0;
    activeTool.value = null;
    usage.value = { inputTokens: 0, outputTokens: 0 };
    contextSummary.value = null;
    signatures.clear();
    const conversation = interactions.conversation();
    const target = snapshot(editor.activeTabId);
    if (target.tabId) {
      const tab = editor.tabs.find((t) => t.id === target.tabId)!;
      signatures.set(tab.id, editorSignature(tab));
    }
    const id = crypto.randomUUID();
    runId = id;
    runningConversationId.value = conversation.id;
    let settleRun!: () => void;
    activePromise = new Promise<void>((resolve) => {
      settleRun = resolve;
    });
    try {
      if (!conversation.messagesHydrated) {
        const rows = await api.getAiMessages(conversation.id);
        conversation.messages = rows.flatMap((row) => {
          try {
            return [JSON.parse(row.payload) as AgentMessage];
          } catch {
            return [];
          }
        });
        conversation.nextPosition = Math.max(-1, ...rows.map((r) => r.position)) + 1;
        conversation.messagesHydrated = true;
      }
      if (cancelling.value) {
        agentPhase.value = "stopped";
        return;
      }
      if (!conversation.messages.some((m) => m.role === "user"))
        conversation.title = text.slice(0, 20) + (text.length > 20 ? "…" : "");
      await api.runAiAgent(
        {
          runId: id,
          conversationId: conversation.id,
          title: conversation.title,
          text,
          context: target,
          uiTools: AGENT_UI_TOOLS,
        },
        (event) => onEvent(event, conversation),
      );
    } catch (error) {
      conversation.messages.push({
        role: "assistant",
        content: `任务失败：${String(error)}`,
        isError: true,
      });
      agentPhase.value = "error";
    } finally {
      interactions.answerQuestion("(任务已结束)");
      interactions.declineRuleProposal();
      loading.value = false;
      cancelling.value = false;
      streamingText.value = "";
      activeTool.value = null;
      runId = null;
      activePromise = null;
      runningConversationId.value = null;
      settleRun();
    }
  }

  async function stopAgent() {
    if (!loading.value || !runId) return;
    cancelling.value = true;
    await api.cancelAiAgent(runId).catch(() => {});
    interactions.answerQuestion("(用户停止了任务)");
    interactions.declineRuleProposal();
    await activePromise?.catch(() => {});
  }
  return {
    loading,
    cancelling,
    streamingText,
    agentPhase,
    agentStep,
    activeTool,
    runningConversationId,
    usage,
    contextSummary,
    lastAgentRequest,
    runAgent,
    stopAgent,
  };
}
