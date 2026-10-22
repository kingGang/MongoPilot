import { defineStore, acceptHMRUpdate } from "pinia";
import { ref, computed } from "vue";
import type { AiSettings, AgentMessage, StoredFact } from "@/types/ai";
import * as aiApi from "@/api/ai";
import { createAgentSession } from "@/ai/agent-session";
import { useEditorStore } from "@/stores/editor";
import { useConnectionStore } from "@/stores/connection";

export interface AiConversation {
  id: string;
  title: string;
  messages: AgentMessage[];
  /** 关联的连接/数据库/集合上下文 */
  connectionId?: string;
  database?: string;
  collection?: string;
  createdAt: number;
  updatedAt: number;
  /** 已从 DB 加载过消息 (延迟加载, 打开时才拉) */
  messagesHydrated?: boolean;
  /** 下一条消息该占的 position (追加时用) */
  nextPosition: number;
  /** 后端已经存在这条会话记录 —— 避免每条消息前都 upsert */
  persistedMeta?: boolean;
}

export const useAiStore = defineStore("ai", () => {
  // ---- Settings ----
  const settings = ref<AiSettings | null>(null);
  const settingsLoaded = ref(false);

  async function loadSettings() {
    if (settingsLoaded.value) return;
    settings.value = await aiApi.getAiSettings();
    settingsLoaded.value = true;
  }

  async function updateSettings(s: AiSettings) {
    await aiApi.saveAiSettings(s);
    settings.value = s;
  }

  const isConfigured = computed(
    () =>
      !!settings.value?.model && (settings.value.provider === "custom" || !!settings.value.apiKey),
  );

  // ---- Rules (用户规范) ----
  // 全局规范 + 每个连接单独一份, 拼进 system prompt 让 AI 遵守用户偏好, 免得每次都重新说.
  const globalRules = ref<string>("");
  const connRulesCache = ref<Record<string, string>>({});
  /** 全局 rules 已加载过 —— 避免重复请求 */
  const globalRulesLoaded = ref(false);
  /** 已加载过的连接级 rules 的 connId 集合 */
  const connRulesLoaded = ref<Set<string>>(new Set());

  /** 拉 global rules; force=true 时忽略"已加载"缓存, 强制重新问 DB.
   *  规则数据量小 (一段文本), 从 DB 读几 ms —— 每次 runAgent / 打开 AiSettings 都刷一遍最保险,
   *  避免"cache 里是空 但 DB 有内容"或反过来的 stale 状态. */
  async function loadGlobalRules(force = false) {
    if (!force && globalRulesLoaded.value) return;
    try {
      globalRules.value = await aiApi.getAiRules("global");
    } catch {
      /* 数据库暂不可用 -> 静默 */
    }
    globalRulesLoaded.value = true;
  }

  async function saveGlobalRules(content: string) {
    await aiApi.saveAiRules("global", content);
    globalRules.value = content;
    globalRulesLoaded.value = true;
  }

  async function loadConnRules(connId: string, force = false) {
    if (!connId) return;
    if (!force && connRulesLoaded.value.has(connId)) return;
    try {
      connRulesCache.value = {
        ...connRulesCache.value,
        [connId]: await aiApi.getAiRules(`conn:${connId}`),
      };
    } catch {
      /* ignore */
    }
    const next = new Set(connRulesLoaded.value);
    next.add(connId);
    connRulesLoaded.value = next;
  }

  async function saveConnRules(connId: string, content: string) {
    if (!connId) return;
    await aiApi.saveAiRules(`conn:${connId}`, content);
    connRulesCache.value = { ...connRulesCache.value, [connId]: content };
    const next = new Set(connRulesLoaded.value);
    next.add(connId);
    connRulesLoaded.value = next;
  }

  /** 会话头部展示用: 描述当前 agent 会拉哪些规范/事实进 system prompt.
   *  跟 runAgent 用的判定完全一致 —— 用户看到的和 AI 实际收到的严格对齐. */
  const effectiveRulesSummary = computed(() => {
    if (agentSession.loading.value && agentSession.contextSummary.value) {
      const context = agentSession.contextSummary.value;
      return {
        rules: [
          context.rules.global ? "全局" : "",
          context.rules.connection ? "任务连接" : "",
        ].filter(Boolean),
        factCount: context.factCount,
      };
    }
    const connStoreInst = useConnectionStore();
    const activeConns = connStoreInst.connections.filter(
      (c) => c.id === useEditorStore().activeTab?.connectionId,
    );
    const items: string[] = [];
    if (globalRules.value.trim()) items.push("全局");
    for (const c of activeConns) {
      if ((connRulesCache.value[c.id] || "").trim()) items.push(c.name);
    }
    // facts: 当前作用域可见的
    let factCount = 0;
    for (const s of currentFactScopes()) factCount += (factsCache.value[s] || []).length;
    return { rules: items, factCount };
  });

  // ---- Conversations (持久化到 SQLite: ai_conversations + ai_messages) ----
  const conversations = ref<AiConversation[]>([]);
  const activeConversationId = ref<string | null>(null);
  const conversationsListLoaded = ref(false);

  const activeConversation = computed(
    () => conversations.value.find((c) => c.id === activeConversationId.value) ?? null,
  );

  /** 从 DB 拉最近 200 条会话的元信息 (不含消息, 打开某条时才 hydrate 消息) */
  async function loadConversationList() {
    if (conversationsListLoaded.value) return;
    try {
      const rows = await aiApi.listAiConversations();
      conversations.value = rows.map((r) => ({
        id: r.id,
        title: r.title,
        messages: [],
        connectionId: r.connectionId,
        database: r.database,
        collection: r.collection,
        createdAt: r.createdAt,
        updatedAt: r.updatedAt,
        messagesHydrated: false,
        nextPosition: 0,
        persistedMeta: true,
      }));
    } catch {
      /* DB 未就绪 -> 静默, 用户还是能开新对话 */
    }
    conversationsListLoaded.value = true;
  }

  /** 打开某条历史会话 —— 首次会从 DB 拉消息, 再次打开走内存. */
  async function selectConversation(id: string) {
    if (loading.value) return;
    const conv = conversations.value.find((c) => c.id === id);
    if (!conv) return;
    activeConversationId.value = id;
    if (!conv.messagesHydrated) {
      try {
        const rows = await aiApi.getAiMessages(id);
        const msgs: AgentMessage[] = [];
        let maxPos = -1;
        for (const r of rows) {
          try {
            msgs.push(JSON.parse(r.payload) as AgentMessage);
          } catch {
            /* 损坏的行跳过 */
          }
          if (r.position > maxPos) maxPos = r.position;
        }
        conv.messages = msgs;
        conv.nextPosition = maxPos + 1;
        conv.messagesHydrated = true;
      } catch {
        conv.messagesHydrated = true;
      }
    }
  }

  /** 只往内存加一条空会话, 不落库. 用户发第一条消息后由 Rust 运行器持久化。 */
  function createConversation(
    connectionId?: string,
    database?: string,
    collection?: string,
  ): string {
    const id = crypto.randomUUID();
    const now = Date.now();
    const title = collection ? `${database}.${collection}` : database || "新对话";
    conversations.value.unshift({
      id,
      title,
      messages: [],
      connectionId,
      database,
      collection,
      createdAt: now,
      updatedAt: now,
      messagesHydrated: true, // 新建的会话就是空, 不需要 hydrate
      nextPosition: 0,
      persistedMeta: false,
    });
    activeConversationId.value = id;
    return id;
  }

  /** 确保有活跃会话，如果没有则创建 */
  function ensureConversation(
    connectionId?: string,
    database?: string,
    collection?: string,
  ): AiConversation {
    let conv = conversations.value.find(
      (c) =>
        c.connectionId === connectionId && c.database === database && c.collection === collection,
    );
    if (!conv) {
      const id = createConversation(connectionId, database, collection);
      conv = conversations.value.find((c) => c.id === id)!;
    }
    activeConversationId.value = conv.id;
    return conv;
  }

  /** 返回当前活跃会话, 没有就新建一个空会话. */
  function ensureActiveConversation(): AiConversation {
    const existing = conversations.value.find((c) => c.id === activeConversationId.value);
    if (existing) return existing;
    const id = createConversation();
    return conversations.value.find((c) => c.id === id)!;
  }

  async function clearConversation(id?: string) {
    if (
      loading.value &&
      agentSession.runningConversationId.value === (id ?? activeConversationId.value)
    )
      await stopAgent();
    if (pendingQuestion.value) answerQuestion("(用户清空了对话, 取消本次询问)");
    if (pendingRuleProposal.value) declineRuleProposal();
    const convId = id ?? activeConversationId.value;
    if (!convId) return;
    const conv = conversations.value.find((c) => c.id === convId);
    if (!conv) return;
    conv.messages = [];
    conv.nextPosition = 0;
    if (conv.persistedMeta) {
      try {
        await aiApi.clearAiConversation(convId);
      } catch {
        /* ignore */
      }
    }
  }

  async function deleteConversation(id: string) {
    if (loading.value && agentSession.runningConversationId.value === id) await stopAgent();
    const idx = conversations.value.findIndex((c) => c.id === id);
    if (idx === -1) return;
    const conv = conversations.value[idx];
    conversations.value.splice(idx, 1);
    if (activeConversationId.value === id) {
      activeConversationId.value = conversations.value[0]?.id ?? null;
    }
    if (conv.persistedMeta) {
      try {
        await aiApi.deleteAiConversation(id);
      } catch {
        /* ignore */
      }
    }
  }

  /** 手动改会话标题 */
  async function renameConversation(id: string, title: string) {
    const conv = conversations.value.find((c) => c.id === id);
    if (!conv) return;
    conv.title = title;
    if (conv.persistedMeta) {
      try {
        await aiApi.updateAiConversationTitle(id, title);
      } catch {
        /* ignore */
      }
    }
  }

  // ---- Facts (remember_fact 工具后端) ----
  // 内存缓存: scope -> facts. 每次 runAgent 前按当前上下文的 scopes 拉一次.
  const factsCache = ref<Record<string, StoredFact[]>>({});

  /** 当前上下文该看到的 fact scopes: 全局 + 连接 + 库 + 集合 (由粗到细) */
  function currentFactScopes(): string[] {
    const editorStore = useEditorStore();
    const tab = editorStore.activeTab;
    const scopes: string[] = ["global"];
    if (tab?.connectionId) {
      scopes.push(`conn:${tab.connectionId}`);
      if (tab.database) {
        scopes.push(`conn:${tab.connectionId}:db:${tab.database}`);
        if (tab.collection) {
          scopes.push(`conn:${tab.connectionId}:db:${tab.database}:coll:${tab.collection}`);
        }
      }
    }
    return scopes;
  }

  async function refreshFacts(scopes: string[]): Promise<StoredFact[]> {
    if (scopes.length === 0) return [];
    try {
      const rows = await aiApi.listAiFacts(scopes);
      // 更新缓存 (按 scope 分组)
      const grouped: Record<string, StoredFact[]> = {};
      for (const r of rows) {
        if (!grouped[r.scope]) grouped[r.scope] = [];
        grouped[r.scope].push(r);
      }
      factsCache.value = { ...factsCache.value, ...grouped };
      // 空 scope 也清一下 (删除后)
      for (const s of scopes) if (!grouped[s]) factsCache.value[s] = [];
      return rows;
    } catch {
      return [];
    }
  }

  async function rememberFact(scope: string, key: string, value: string) {
    await aiApi.rememberAiFact({ scope, key, value });
    await refreshFacts([scope]);
  }

  async function forgetFact(scope: string, key: string) {
    await aiApi.forgetAiFact(scope, key);
    await refreshFacts([scope]);
  }

  // ---- 向用户提问 (ask_user 工具) ----
  /** agent 正在等用户回答的问题; null 表示没有挂起的问题 */
  const pendingQuestion = ref<{ question: string; options: string[] } | null>(null);
  let questionResolver: ((answer: string) => void) | null = null;

  /** agent 调 ask_user 时调用: 展示问题, 返回 promise, 用户选择/输入后 resolve */
  function askUser(question: string, options: string[]): Promise<string> {
    if (questionResolver) questionResolver("(被新的提问取代)");
    pendingQuestion.value = { question, options };
    return new Promise<string>((resolve) => {
      questionResolver = resolve;
    });
  }

  /** 用户点了选项 / 输入了自定义答案 → 把 agent 循环从等待中唤醒 */
  function answerQuestion(answer: string) {
    if (!questionResolver) return;
    const resolve = questionResolver;
    questionResolver = null;
    pendingQuestion.value = null;
    resolve(answer);
  }

  // ---- 规则提议 (propose_rule 工具) ----
  /** agent 提议的一条待用户确认的规范 */
  const pendingRuleProposal = ref<{
    scope: "global" | "connection";
    content: string;
    reason: string;
    /** 当前活跃连接的名字, 弹窗里展示"保存到 [XX]" 用 */
    connName: string;
    /** 当前活跃连接 id, 保存时用 (为空则只能存 global) */
    connId: string;
  } | null>(null);
  let ruleResolver: ((decision: { saved: boolean; savedTo?: string }) => void) | null = null;

  /** agent 调 propose_rule 时调用: 展示提议, 返回 promise, 用户确认/拒绝后 resolve */
  function proposeRule(input: {
    scope: "global" | "connection";
    content: string;
    reason: string;
    connectionId?: string;
  }): Promise<{ saved: boolean; savedTo?: string }> {
    if (ruleResolver) ruleResolver({ saved: false });
    const connStoreInst = useConnectionStore();
    const editorStore = useEditorStore();
    const currentConnId = input.connectionId ?? editorStore.activeTab?.connectionId ?? "";
    const currentConnName =
      connStoreInst.connections.find((c) => c.id === currentConnId)?.name || "";
    pendingRuleProposal.value = {
      scope: input.scope,
      content: input.content,
      reason: input.reason,
      connName: currentConnName,
      connId: currentConnId,
    };
    return new Promise((resolve) => {
      ruleResolver = resolve;
    });
  }

  /** 用户在弹窗里点了保存 —— finalScope: "global" | "conn:<id>"; finalContent 允许编辑 */
  async function acceptRuleProposal(finalScope: string, finalContent: string) {
    if (!ruleResolver) return;
    const resolve = ruleResolver;
    const proposal = pendingRuleProposal.value;
    if (finalScope !== "global" && finalScope !== `conn:${proposal?.connId}`) return;
    const text = finalContent.trim();
    if (!text) {
      // 空内容视为取消
      declineRuleProposal();
      return;
    }
    let savedTo = "";
    try {
      if (finalScope === "global") {
        const existing = (await aiApi.getAiRules("global")).trim();
        if (ruleResolver !== resolve) return;
        const merged = existing ? `${existing}\n${text}` : text;
        await saveGlobalRules(merged);
        savedTo = "global";
      } else if (finalScope.startsWith("conn:")) {
        const cid = finalScope.slice(5);
        const existing = (await aiApi.getAiRules(`conn:${cid}`)).trim();
        if (ruleResolver !== resolve) return;
        const merged = existing ? `${existing}\n${text}` : text;
        await saveConnRules(cid, merged);
        const cname = useConnectionStore().connections.find((c) => c.id === cid)?.name || cid;
        savedTo = `conn:${cname}`;
      } else {
        declineRuleProposal();
        return;
      }
    } catch {
      if (ruleResolver === resolve) declineRuleProposal();
      return;
    }
    if (ruleResolver === resolve) {
      ruleResolver = null;
      pendingRuleProposal.value = null;
    }
    resolve({ saved: true, savedTo });
  }

  /** 用户在弹窗里点了取消 */
  function declineRuleProposal() {
    if (!ruleResolver) return;
    const resolve = ruleResolver;
    ruleResolver = null;
    pendingRuleProposal.value = null;
    resolve({ saved: false });
  }

  const agentSession = createAgentSession({
    conversation: ensureActiveConversation,
    askUser,
    answerQuestion,
    rememberFact,
    forgetFact,
    proposeRule,
    declineRuleProposal,
  });
  const { loading, stopAgent } = agentSession;

  return {
    // settings
    settings,
    settingsLoaded,
    isConfigured,
    loadSettings,
    updateSettings,
    // rules
    globalRules,
    connRulesCache,
    loadGlobalRules,
    saveGlobalRules,
    loadConnRules,
    saveConnRules,
    effectiveRulesSummary,
    // conversations
    conversations,
    activeConversationId,
    activeConversation,
    conversationsListLoaded,
    loadConversationList,
    selectConversation,
    createConversation,
    ensureConversation,
    ensureActiveConversation,
    clearConversation,
    deleteConversation,
    renameConversation,
    // facts
    factsCache,
    currentFactScopes,
    refreshFacts,
    rememberFact,
    forgetFact,
    // agent
    ...agentSession,
    // ask_user
    pendingQuestion,
    answerQuestion,
    // propose_rule
    pendingRuleProposal,
    acceptRuleProposal,
    declineRuleProposal,
  };
});

// Vite HMR: 让 ai store (及它依赖的 ai/tools.ts) 改动能干净热替换,
// 不再出现"代码改了但应用还跑旧逻辑"。
if (import.meta.hot) {
  import.meta.hot.accept(acceptHMRUpdate(useAiStore, import.meta.hot));
}
