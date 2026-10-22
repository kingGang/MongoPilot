<script setup lang="ts">
import { ref, computed, nextTick, watch, onMounted } from "vue";
import {
  NInput,
  NButton,
  NIcon,
  NSpin,
  NDrawer,
  NDrawerContent,
  NEmpty,
  NModal,
  NCard,
  useDialog,
} from "naive-ui";
import {
  Send as SendIcon,
  Settings as SettingsIcon,
  Trash as ClearIcon,
  Stop as StopIcon,
  AddOutline as NewChatIcon,
  TimeOutline as HistoryIcon,
  BugOutline as DebugIcon,
} from "@vicons/ionicons5";
import { useAiStore } from "@/stores/ai";
import { useConnectionStore } from "@/stores/connection";
import type { AgentToolCall } from "@/types/ai";
import AiSettings from "./AiSettings.vue";

const aiStore = useAiStore();
const connStore = useConnectionStore();
const dlg = useDialog();
const inputText = ref("");
const showSettings = ref(false);
const showHistory = ref(false);
const scrollRef = ref<HTMLDivElement>();

onMounted(async () => {
  await aiStore.loadSettings();
  await aiStore.loadConversationList();
  // 主动把当前活跃连接的规范拉进来 —— 让"已加载"提示条一进面板就是准的,
  // 而不是等到用户第一次发消息 runAgent 触发才加载.
  await aiStore.loadGlobalRules();
  for (const c of connStore.connections) {
    if (connStore.isActive(c.id)) await aiStore.loadConnRules(c.id);
  }
});

// 当用户随后再连上新服务器时, 也把它的规范拉进来
watch(
  () => [...connStore.activeIds],
  async (ids) => {
    for (const id of ids) await aiStore.loadConnRules(id);
  },
);

const effectiveRules = computed(() => aiStore.effectiveRulesSummary);

// 上次请求快照 —— 用来看规范/facts 实际有没有塞进 system prompt
const showLastRequest = ref(false);
const lastReq = computed(() => aiStore.lastAgentRequest);

const conversationList = computed(() => aiStore.conversations);

function newChat() {
  aiStore.createConversation();
  showHistory.value = false;
}

async function pickConversation(id: string) {
  await aiStore.selectConversation(id);
  showHistory.value = false;
  await nextTick();
  scrollToBottom();
}

function confirmDelete(id: string, title: string, e: MouseEvent) {
  e.stopPropagation();
  dlg.warning({
    title: "删除会话",
    content: `确认删除会话 "${title}"? 消息会一并从本地库里清掉。`,
    positiveText: "删除",
    negativeText: "取消",
    onPositiveClick: () => aiStore.deleteConversation(id),
  });
}

/** 时间戳 -> 相对时间 (刚刚 / X 分钟前 / X 小时前 / X 天前 / 日期) */
function relTime(ts: number): string {
  const diff = Date.now() - ts;
  if (diff < 60_000) return "刚刚";
  if (diff < 3_600_000) return `${Math.floor(diff / 60_000)} 分钟前`;
  if (diff < 86_400_000) return `${Math.floor(diff / 3_600_000)} 小时前`;
  if (diff < 7 * 86_400_000) return `${Math.floor(diff / 86_400_000)} 天前`;
  return new Date(ts).toLocaleDateString();
}

const messages = computed(() => aiStore.activeConversation?.messages ?? []);

// 消息增长时滚到底
watch(
  () => [messages.value.length, aiStore.streamingText],
  async () => {
    await nextTick();
    scrollToBottom();
  },
);

const TOOL_LABELS: Record<string, string> = {
  ask_user: "向你提问",
  list_connections: "列出连接",
  open_connection: "打开连接",
  list_databases: "列出数据库",
  list_collections: "列出集合",
  get_schema: "分析集合结构",
  describe_collection: "读取集合结构和规则",
  find_documents: "查询文档",
  aggregate: "执行只读聚合",
  explain: "分析查询计划",
  get_editor_content: "读取编辑器",
  get_editor_selection: "读取选中代码",
  propose_editor_edit: "提议修改编辑器",
  list_query_tabs: "列出查询标签页",
  open_query_tab: "打开新查询标签页",
  switch_query_tab: "切换查询标签页",
  set_active_context: "设置连接/库/集合",
  write_query: "写入查询到编辑器",
  list_scripts: "扫描脚本库",
  get_script: "读取脚本",
  remember_fact: "记住事实",
  forget_fact: "忘掉事实",
  propose_rule: "提议保存规范",
};
function toolLabel(name: string): string {
  return TOOL_LABELS[name] || name;
}
/** 毫秒 → 友好显示: >=1s 用 X.Xs, 否则 Xms */
function fmtDuration(ms?: number): string {
  if (ms === undefined) return "";
  return ms >= 1000 ? `${(ms / 1000).toFixed(1)}s` : `${ms}ms`;
}
function toolSummary(tc: AgentToolCall): string {
  const i = tc.input;
  if (["describe_collection", "find_documents", "aggregate", "explain"].includes(tc.name))
    return [i.database, i.collection].filter(Boolean).join(".");
  if (tc.name === "write_query") return String(i.query ?? "");
  if (tc.name === "propose_editor_edit") return String(i.explanation ?? "提议新内容");
  if (tc.name === "get_schema") return String(i.collection ?? "(当前集合)");
  if (tc.name === "open_connection" || tc.name === "list_databases") {
    return String(i.connection ?? "");
  }
  if (tc.name === "list_collections" || tc.name === "set_active_context") {
    return [i.connection, i.database, i.collection].filter(Boolean).join(" / ");
  }
  if (tc.name === "open_query_tab") {
    return [i.database, i.collection].filter(Boolean).join(" / ") || "新标签页";
  }
  if (tc.name === "switch_query_tab") return String(i.tabId ?? "");
  if (tc.name === "get_script") return String(i.ref ?? "");
  if (tc.name === "ask_user") return String(i.question ?? "");
  if (tc.name === "remember_fact" || tc.name === "forget_fact") {
    return `[${String(i.scope ?? "")}] ${String(i.key ?? "")}`;
  }
  if (tc.name === "propose_rule") {
    const scope = String(i.scope ?? "connection");
    const content = String(i.content ?? "");
    return `[${scope}] ${content.slice(0, 60)}${content.length > 60 ? "..." : ""}`;
  }
  return "";
}

/** 用户点了 ask_user 的某个选项 */
function pickOption(option: string) {
  aiStore.answerQuestion(option);
}

// ---- propose_rule 弹卡状态 ----
const ruleDraftContent = ref("");
const ruleDraftScope = ref<"global" | "connection">("connection");
// pending 变化时把 AI 建议同步到 draft
watch(
  () => aiStore.pendingRuleProposal,
  (p) => {
    if (p) {
      ruleDraftContent.value = p.content;
      ruleDraftScope.value = p.connId ? p.scope : "global";
    } else {
      ruleDraftContent.value = "";
    }
  },
  { immediate: true },
);
function acceptRule() {
  const p = aiStore.pendingRuleProposal;
  if (!p) return;
  const finalScope = ruleDraftScope.value === "global" ? "global" : `conn:${p.connId}`;
  aiStore.acceptRuleProposal(finalScope, ruleDraftContent.value);
}
function declineRule() {
  aiStore.declineRuleProposal();
}

async function send() {
  const text = inputText.value.trim();
  if (!text) return;
  // 有挂起的提问 → 这次输入当作对该问题的自定义回答, 不是新一轮对话
  if (aiStore.pendingQuestion) {
    inputText.value = "";
    aiStore.answerQuestion(text);
    return;
  }
  if (aiStore.loading) return;
  inputText.value = "";
  try {
    await aiStore.runAgent(text);
  } catch {
    // 错误已由 store 追加到消息里
  }
  await nextTick();
  scrollToBottom();
}

function scrollToBottom() {
  if (scrollRef.value) scrollRef.value.scrollTop = scrollRef.value.scrollHeight;
}

function handleKeydown(e: KeyboardEvent) {
  if (e.key === "Enter" && !e.shiftKey) {
    e.preventDefault();
    send();
  }
}

function clearChat() {
  aiStore.clearConversation();
}
const phaseLabel = computed(() => {
  if (aiStore.cancelling) return "正在停止请求与工具…";
  const labels: Record<string, string> = {
    context: "加载目标上下文",
    model: "模型正在生成",
    tool: "执行工具",
    waiting_user: "等待你的回答",
  };
  return labels[aiStore.agentPhase] || aiStore.agentPhase;
});
</script>

<template>
  <div class="ai-chat-panel">
    <div class="chat-header">
      <div class="chat-header-row">
        <span class="chat-title">AI 助手</span>
        <div class="chat-header-actions">
          <n-button
            size="tiny"
            quaternary
            title="新会话"
            :disabled="aiStore.loading"
            @click="newChat"
          >
            <template #icon
              ><n-icon :size="14"><NewChatIcon /></n-icon
            ></template>
          </n-button>
          <n-button
            size="tiny"
            quaternary
            title="历史会话"
            :disabled="aiStore.loading"
            @click="showHistory = true"
          >
            <template #icon
              ><n-icon :size="14"><HistoryIcon /></n-icon
            ></template>
          </n-button>
          <n-button size="tiny" quaternary title="清空当前会话" @click="clearChat">
            <template #icon
              ><n-icon :size="14"><ClearIcon /></n-icon
            ></template>
          </n-button>
          <n-button
            size="tiny"
            quaternary
            title="查看上次请求 (调试)"
            :disabled="!lastReq"
            @click="showLastRequest = true"
          >
            <template #icon
              ><n-icon :size="14"><DebugIcon /></n-icon
            ></template>
          </n-button>
          <n-button size="tiny" quaternary title="设置" @click="showSettings = true">
            <template #icon
              ><n-icon :size="14"><SettingsIcon /></n-icon
            ></template>
          </n-button>
        </div>
      </div>
      <div
        v-if="
          aiStore.activeConversation || effectiveRules.rules.length || effectiveRules.factCount > 0
        "
        class="chat-header-sub"
      >
        <span
          v-if="aiStore.activeConversation"
          class="chat-subtitle"
          :title="aiStore.activeConversation.title"
        >
          · {{ aiStore.activeConversation.title }}
        </span>
        <span
          v-if="effectiveRules.rules.length || effectiveRules.factCount > 0"
          class="rules-badge"
          :title="`每轮对话都会带上: ${effectiveRules.rules.map((r) => `规范[${r}]`).join(', ')}${effectiveRules.factCount ? (effectiveRules.rules.length ? ' · ' : '') + effectiveRules.factCount + ' 条 fact' : ''}`"
        >
          📎 {{ effectiveRules.rules.length ? "规范·" + effectiveRules.rules.join("/") : ""
          }}{{ effectiveRules.rules.length && effectiveRules.factCount ? " · " : ""
          }}{{ effectiveRules.factCount ? effectiveRules.factCount + " facts" : "" }}
        </span>
      </div>
    </div>

    <!-- 历史会话抽屉 -->
    <n-drawer v-model:show="showHistory" :width="320" placement="right">
      <n-drawer-content title="历史会话" closable>
        <div v-if="conversationList.length === 0" class="history-empty">
          <n-empty description="还没有历史会话" />
        </div>
        <div v-else class="history-list">
          <div
            v-for="c in conversationList"
            :key="c.id"
            class="history-item"
            :class="{ active: c.id === aiStore.activeConversationId }"
            :title="c.title"
            @click="pickConversation(c.id)"
          >
            <div class="history-title">{{ c.title }}</div>
            <div class="history-meta">
              <span>{{ relTime(c.updatedAt) }}</span>
              <n-button
                size="tiny"
                quaternary
                type="error"
                title="删除会话"
                @click="confirmDelete(c.id, c.title, $event)"
              >
                <template #icon
                  ><n-icon :size="12"><ClearIcon /></n-icon
                ></template>
              </n-button>
            </div>
          </div>
        </div>
      </n-drawer-content>
    </n-drawer>

    <div v-if="!aiStore.isConfigured && aiStore.settingsLoaded" class="chat-unconfigured">
      <p>请先配置 AI API Key</p>
      <n-button size="small" type="primary" @click="showSettings = true">打开设置</n-button>
    </div>

    <div ref="scrollRef" class="chat-messages">
      <div v-if="aiStore.loading" class="agent-progress" role="status">
        第 {{ aiStore.agentStep }} / 16 步 · {{ phaseLabel }}
        <span v-if="aiStore.activeTool"> · {{ toolLabel(aiStore.activeTool) }}</span>
      </div>
      <div v-if="aiStore.contextSummary" class="agent-context">
        任务目标：{{ aiStore.contextSummary.target.database || "未选库" }}.{{
          aiStore.contextSummary.target.collection || "未选集合"
        }}
        · {{ aiStore.contextSummary.schemaLoaded ? "已加载采样结构" : "结构未加载" }}
        <span :title="aiStore.contextSummary.taskSummary">
          · 上下文估算 {{ aiStore.contextSummary.estimatedInputTokens }}/{{ aiStore.contextSummary.inputBudget }}
          <template v-if="aiStore.contextSummary.omittedBatches"> · 已摘要 {{ aiStore.contextSummary.omittedBatches }} 组历史</template>
          <template v-if="aiStore.contextSummary.isolatedMessages"> · 已隔离 {{ aiStore.contextSummary.isolatedMessages }} 条其他目标或旧记录</template>
        </span>
      </div>
      <div v-if="messages.length === 0" class="chat-empty">
        我能读/改编辑器、执行查询、分析集合结构。<br />
        试试: "帮我写一个查询 users 集合里最近注册的 10 个用户"
      </div>

      <template v-for="(msg, i) in messages" :key="i">
        <!-- 用户消息 -->
        <div v-if="msg.role === 'user'" class="message user">
          <div class="bubble user-bubble">{{ msg.content }}</div>
        </div>

        <!-- 助手消息: 文本 + 工具调用 -->
        <div v-else-if="msg.role === 'assistant'" class="message assistant">
          <div v-if="msg.content" class="bubble assistant-bubble">{{ msg.content }}</div>
          <div v-if="msg.toolCalls && msg.toolCalls.length" class="tool-calls">
            <details v-for="tc in msg.toolCalls" :key="tc.id" class="tool-chip">
              <summary>
                <span class="tool-name">🔧 {{ toolLabel(tc.name) }}</span>
                <span v-if="toolSummary(tc)" class="tool-summary">{{ toolSummary(tc) }}</span>
              </summary>
              <pre>{{ JSON.stringify(tc.input, null, 2) }}</pre>
            </details>
          </div>
          <div v-if="msg.durationMs !== undefined" class="step-time">
            ⏱ 模型耗时 {{ fmtDuration(msg.durationMs) }}
          </div>
        </div>

        <!-- 工具结果 (可折叠) -->
        <details
          v-else-if="msg.role === 'tool'"
          class="message tool-result"
          :class="{ failed: msg.isError }"
        >
          <summary>
            {{ msg.isError ? "✕ 工具失败" : "✓ 工具完成"
            }}{{ msg.toolName ? " · " + toolLabel(msg.toolName) : "" }}
            <span v-if="msg.durationMs !== undefined" class="step-time-inline">
              · {{ fmtDuration(msg.durationMs) }}
            </span>
          </summary>
          <pre>{{ msg.content }}</pre>
        </details>
      </template>
      <div v-if="aiStore.loading && aiStore.streamingText" class="message assistant">
        <div class="bubble assistant-bubble">{{ aiStore.streamingText }}</div>
      </div>

      <!-- ask_user: agent 反问, 等用户选择 -->
      <div v-if="aiStore.pendingQuestion" class="ask-card">
        <div class="ask-question">{{ aiStore.pendingQuestion.question }}</div>
        <div class="ask-options">
          <button
            v-for="(opt, oi) in aiStore.pendingQuestion.options"
            :key="oi"
            class="ask-option"
            @click="pickOption(opt)"
          >
            {{ opt }}
          </button>
        </div>
        <div class="ask-hint">选一个，或在下方直接输入你的答案</div>
      </div>

      <!-- propose_rule: AI 提议保存一条规范, 等用户确认 -->
      <div v-if="aiStore.pendingRuleProposal" class="rule-card">
        <div class="rule-title">📌 AI 提议保存规范</div>
        <div v-if="aiStore.pendingRuleProposal.reason" class="rule-reason">
          {{ aiStore.pendingRuleProposal.reason }}
        </div>
        <div class="rule-scope-row">
          <label class="rule-scope-label">保存到:</label>
          <label class="rule-radio">
            <input
              v-model="ruleDraftScope"
              type="radio"
              value="connection"
              :disabled="!aiStore.pendingRuleProposal.connId"
            />
            当前连接 ({{ aiStore.pendingRuleProposal.connName || "无" }})
          </label>
          <label class="rule-radio">
            <input v-model="ruleDraftScope" type="radio" value="global" />
            全局
          </label>
        </div>
        <n-input
          v-model:value="ruleDraftContent"
          type="textarea"
          :rows="6"
          placeholder="规则内容, 可编辑"
          style="font-size: 12px"
        />
        <div class="rule-actions">
          <n-button size="small" @click="declineRule">忽略</n-button>
          <n-button size="small" type="primary" @click="acceptRule">保存并生效</n-button>
        </div>
        <div class="rule-hint">保存后会立即拼进下一轮 system prompt, 无需重启。</div>
      </div>

      <div
        v-if="aiStore.loading && !aiStore.pendingQuestion && !aiStore.streamingText"
        class="message assistant"
      >
        <n-spin size="small" />
      </div>
    </div>
    <div v-if="aiStore.usage.inputTokens || aiStore.usage.outputTokens" class="agent-context">
      本次输入 {{ aiStore.usage.inputTokens }} · 输出 {{ aiStore.usage.outputTokens }} tokens
    </div>

    <div class="chat-input">
      <n-input
        v-model:value="inputText"
        type="textarea"
        :rows="2"
        :placeholder="
          aiStore.pendingQuestion
            ? '选上面的选项，或在这里输入你的答案...'
            : '让 AI 帮你写查询、改脚本、查数据...'
        "
        :disabled="aiStore.loading && !aiStore.pendingQuestion"
        @keydown="handleKeydown"
      />
      <n-button
        v-if="aiStore.loading"
        type="error"
        title="停止 AI"
        @click="aiStore.stopAgent()"
        :disabled="aiStore.cancelling"
      >
        <template #icon
          ><n-icon><StopIcon /></n-icon
        ></template>
        {{ aiStore.cancelling ? "停止中" : "停止" }}
      </n-button>
      <n-button
        v-if="!aiStore.loading || aiStore.pendingQuestion"
        type="primary"
        :disabled="!inputText.trim()"
        @click="send"
      >
        <template #icon
          ><n-icon><SendIcon /></n-icon
        ></template>
      </n-button>
    </div>

    <AiSettings v-model:show="showSettings" />

    <!-- 上次请求快照 (调试用) -->
    <n-modal v-model:show="showLastRequest">
      <n-card
        style="width: 720px; max-height: 80vh; overflow: auto"
        title="上次发给 AI 的请求"
        closable
        @close="showLastRequest = false"
      >
        <div v-if="!lastReq" style="color: #999">还没发过请求</div>
        <div v-else>
          <div style="color: #666; font-size: 12px; margin-bottom: 12px">
            时间: {{ new Date(lastReq.ts).toLocaleString() }} · system blocks:
            {{ lastReq.systemMsgs.length }} · history: {{ lastReq.convMsgs.length }}
          </div>
          <div style="margin-bottom: 12px">
            <div style="font-weight: 600; margin-bottom: 4px">
              System Prompt 分层 (发给 AI 的原样):
            </div>
            <div
              v-for="(m, i) in lastReq.systemMsgs"
              :key="i"
              style="margin-bottom: 8px; border: 1px solid #eee; border-radius: 6px; padding: 8px"
            >
              <div style="font-size: 12px; color: #888; margin-bottom: 4px">
                #{{ i }} · {{ m.cacheable ? "cached" : "uncached" }} ·
                {{ (m.content || "").length }} 字符
              </div>
              <pre
                style="
                  white-space: pre-wrap;
                  word-break: break-word;
                  font-size: 12px;
                  margin: 0;
                  max-height: 240px;
                  overflow: auto;
                "
                >{{ m.content }}</pre
              >
            </div>
          </div>
          <details>
            <summary style="cursor: pointer; color: #666">
              对话历史 ({{ lastReq.convMsgs.length }} 条)
            </summary>
            <pre
              style="
                white-space: pre-wrap;
                word-break: break-word;
                font-size: 11px;
                max-height: 300px;
                overflow: auto;
                background: #fafafa;
                padding: 8px;
              "
              >{{ JSON.stringify(lastReq.convMsgs, null, 2) }}</pre
            >
          </details>
        </div>
      </n-card>
    </n-modal>
  </div>
</template>

<style scoped>
.ai-chat-panel {
  height: 100%;
  display: flex;
  flex-direction: column;
}
.chat-header {
  padding: 6px 10px;
  border-bottom: 1px solid var(--n-border-color);
  display: flex;
  flex-direction: column;
  gap: 4px;
}
.chat-header-row {
  display: flex;
  justify-content: space-between;
  align-items: center;
}
.chat-header-sub {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
  overflow: hidden;
}
.chat-header-actions {
  display: flex;
  gap: 2px;
  align-items: center;
  flex-shrink: 0;
}
.rules-badge {
  font-size: 11px;
  color: #2b6cb0;
  background: #edf5fb;
  border: 1px solid #cfe3fb;
  padding: 2px 6px;
  border-radius: 10px;
  max-width: 200px;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  cursor: default;
  flex-shrink: 0;
}
.chat-title {
  font-weight: 600;
  font-size: 14px;
}
.chat-unconfigured {
  padding: 24px;
  text-align: center;
  color: #999;
}
.chat-messages {
  flex: 1;
  overflow-y: auto;
  padding: 12px;
}
.chat-empty {
  color: #bbb;
  text-align: center;
  padding: 24px;
  font-size: 13px;
  line-height: 1.7;
}
.message {
  margin-bottom: 12px;
}
.bubble {
  padding: 8px 12px;
  max-width: 90%;
  font-size: 13px;
}
.message.user {
  display: flex;
}
.user-bubble {
  background: #e3f2fd;
  color: #1a1a1a;
  border-radius: 12px 12px 4px 12px;
  margin-left: auto;
  white-space: pre-wrap;
}
.assistant-bubble {
  background: #f5f5f5;
  color: #1a1a1a;
  border-radius: 12px 12px 12px 4px;
  white-space: pre-wrap;
}
/* 工具调用 chip */
.tool-calls {
  display: flex;
  flex-direction: column;
  gap: 4px;
  margin-top: 6px;
}
.tool-chip {
  display: flex;
  flex-direction: column;
  gap: 2px;
  background: #f0f7ff;
  border: 1px solid #cfe3fb;
  border-radius: 6px;
  padding: 5px 8px;
  font-size: 12px;
}
.tool-name {
  color: #2b6cb0;
  font-weight: 500;
}
.step-time {
  margin-top: 4px;
  font-size: 11px;
  color: #aaa;
}
.step-time-inline {
  font-size: 11px;
  color: #bbb;
}
.tool-summary {
  color: #666;
  font-family: "Fira Code", monospace;
  font-size: 11px;
  word-break: break-all;
  white-space: pre-wrap;
}
/* ask_user 提问卡片 */
.ask-card {
  background: #fff7ed;
  border: 1px solid #fed7aa;
  border-radius: 8px;
  padding: 10px 12px;
  margin-bottom: 12px;
}
.ask-question {
  font-size: 13px;
  font-weight: 500;
  color: #9a3412;
  margin-bottom: 8px;
  white-space: pre-wrap;
}
.ask-options {
  display: flex;
  flex-direction: column;
  gap: 6px;
}
.ask-option {
  text-align: left;
  font: inherit;
  font-size: 13px;
  padding: 7px 10px;
  border: 1px solid #fdba74;
  border-radius: 6px;
  background: #fff;
  color: #1a1a1a;
  cursor: pointer;
  transition:
    background 0.15s,
    border-color 0.15s;
}
.ask-option:hover {
  background: #fff7ed;
  border-color: #f97316;
}
.ask-hint {
  margin-top: 8px;
  font-size: 11px;
  color: #c2680f;
}
/* propose_rule 提议卡片 */
.rule-card {
  background: #f0f9ff;
  border: 1px solid #7dd3fc;
  border-radius: 8px;
  padding: 10px 12px;
  margin-bottom: 12px;
  display: flex;
  flex-direction: column;
  gap: 8px;
}
.rule-title {
  font-size: 13px;
  font-weight: 600;
  color: #0369a1;
}
.rule-reason {
  font-size: 12px;
  color: #475569;
  line-height: 1.5;
}
.rule-scope-row {
  display: flex;
  align-items: center;
  gap: 12px;
  flex-wrap: wrap;
  font-size: 12px;
  color: #334155;
}
.rule-scope-label {
  font-weight: 500;
}
.rule-radio {
  display: flex;
  align-items: center;
  gap: 4px;
  cursor: pointer;
}
.rule-radio input {
  cursor: pointer;
}
.rule-radio input:disabled + span,
.rule-radio input:disabled {
  cursor: not-allowed;
  opacity: 0.5;
}
.rule-actions {
  display: flex;
  justify-content: flex-end;
  gap: 6px;
}
.rule-hint {
  font-size: 11px;
  color: #64748b;
}
/* 工具结果折叠块 */
.tool-result {
  background: #fafafa;
  border: 1px solid #eee;
  border-radius: 6px;
  padding: 4px 8px;
  font-size: 12px;
}
.tool-result summary {
  cursor: pointer;
  color: #888;
  user-select: none;
}
.tool-result.failed {
  border-color: #f4b4b4;
  background: #fff6f6;
}
.tool-result.failed summary {
  color: #b42318;
}
.agent-progress {
  padding: 8px 12px;
  font-size: 12px;
  color: #2563eb;
  background: #eff6ff;
}
.agent-context {
  padding: 5px 12px;
  font-size: 11px;
  color: #64748b;
  overflow-wrap: anywhere;
}
.tool-result pre {
  margin: 6px 0 2px;
  white-space: pre-wrap;
  word-break: break-all;
  font-size: 11px;
  color: #555;
  max-height: 200px;
  overflow: auto;
}
.chat-input {
  padding: 8px 12px;
  border-top: 1px solid var(--n-border-color);
  display: flex;
  gap: 8px;
  align-items: flex-end;
}
.chat-subtitle {
  color: #999;
  font-size: 12px;
  flex: 1;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.history-empty {
  padding: 40px 0;
}
.history-list {
  display: flex;
  flex-direction: column;
  gap: 4px;
}
.history-item {
  padding: 8px 10px;
  border-radius: 6px;
  cursor: pointer;
  transition: background 0.15s;
}
.history-item:hover {
  background: #f5f5f5;
}
.history-item.active {
  background: #e3f2fd;
  border-left: 3px solid #3875d7;
  padding-left: 7px;
}
.history-title {
  font-size: 13px;
  color: #333;
  font-weight: 500;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  margin-bottom: 4px;
}
.history-meta {
  display: flex;
  align-items: center;
  justify-content: space-between;
  font-size: 11px;
  color: #999;
}
</style>
