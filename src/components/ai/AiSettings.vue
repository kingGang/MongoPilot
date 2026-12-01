<script setup lang="ts">
import { computed, onMounted, ref, watch } from "vue";
import {
  NModal,
  NCard,
  NForm,
  NFormItem,
  NInput,
  NSelect,
  NAutoComplete,
  NInputNumber,
  NButton,
  NSpace,
  NTabs,
  NTabPane,
  NAlert,
  useMessage,
} from "naive-ui";
import { useAiStore } from "@/stores/ai";
import { useConnectionStore } from "@/stores/connection";
import { useEditorStore } from "@/stores/editor";
import * as aiApi from "@/api/ai";
import type { CapabilityReport, AiSettings } from "@/types/ai";

const props = defineProps<{ show: boolean }>();
const emit = defineEmits<{ "update:show": [value: boolean] }>();

const message = useMessage();
const aiStore = useAiStore();
const connStore = useConnectionStore();
const editorStore = useEditorStore();
const settings = ref<AiSettings>({
  provider: "claude",
  apiKey: "",
  model: "",
  protocol: "anthropic",
  maxOutputTokens: 4096,
  requestTimeoutSecs: 90,
  contextWindowTokens: 65536,
  baseUrl: undefined,
  temperature: undefined,
});

const providerOptions = [
  { label: "Claude (Anthropic)", value: "claude" },
  { label: "OpenAI", value: "openai" },
  { label: "自定义接口 / 本地模型", value: "custom" },
];

const modelOptions = ref<{ label: string; value: string }[]>([]);
const loadingModels = ref(false);
const testing = ref(false);
const capability = ref<CapabilityReport | null>(null);
const protocolOptions = [
  { label: "Anthropic Messages", value: "anthropic" },
  { label: "OpenAI Responses", value: "responses" },
  { label: "OpenAI Chat Completions 兼容", value: "chat_completions" },
];
function handleProviderChange(provider: AiSettings["provider"]) {
  settings.value.protocol =
    provider === "claude" ? "anthropic" : provider === "openai" ? "responses" : "chat_completions";
  settings.value.model = "";
  settings.value.baseUrl = undefined;
  modelOptions.value = [];
  capability.value = null;
}
async function fetchModels() {
  loadingModels.value = true;
  try {
    const models = await aiApi.listAiModels({ ...settings.value });
    modelOptions.value = models.map((m) => ({
      label: m.name === m.id ? m.id : `${m.name} (${m.id})`,
      value: m.id,
    }));
    message.success(`已加载 ${models.length} 个模型，也可手动填写 ID`);
  } catch (error) {
    message.warning(String(error));
  } finally {
    loadingModels.value = false;
  }
}
async function testConnection() {
  testing.value = true;
  capability.value = null;
  try {
    capability.value = await aiApi.testAiSettings({ ...settings.value });
  } catch (error) {
    message.error(String(error));
  } finally {
    testing.value = false;
  }
}
watch(
  () => JSON.stringify(settings.value),
  () => {
    capability.value = null;
  },
);

// ---- AI Rules 编辑状态 ----
const activeSection = ref<"connection" | "rules">("connection");
const rulesTab = ref<"global" | "conn">("global");
const globalRulesDraft = ref("");
const connRulesDraft = ref("");
const savingRules = ref(false);

/** 当前 tab 绑定的连接 (用于连接级 rules) */
const currentConnId = computed(() => editorStore.activeTab?.connectionId || "");
const currentConnName = computed(() => {
  const id = currentConnId.value;
  if (!id) return "";
  return connStore.connections.find((c) => c.id === id)?.name || id;
});

// 打开设置 —— **强制**从 DB 拉最新 rules, 不看内存 cache. 避免"cache 里空但 DB 有"
// 导致 draft 被误显示为空, 用户以为规范丢了再点保存就把 DB 真的写空.
onMounted(async () => {
  await aiStore.loadSettings();
  if (aiStore.settings) Object.assign(settings.value, aiStore.settings);
  settings.value.protocol ||=
    settings.value.provider === "claude"
      ? "anthropic"
      : settings.value.provider === "openai"
        ? "responses"
        : "chat_completions";
  await aiStore.loadGlobalRules(true);
  globalRulesDraft.value = aiStore.globalRules;
  if (currentConnId.value) {
    await aiStore.loadConnRules(currentConnId.value, true);
    connRulesDraft.value = aiStore.connRulesCache[currentConnId.value] || "";
  }
});

// 弹窗每次打开都重刷一次 draft (强制从 DB 拉), 避免上次没保存的修改污染 / 多实例不同步
watch(
  () => props.show,
  async (v) => {
    if (!v) return;
    await aiStore.loadSettings();
    if (aiStore.settings) Object.assign(settings.value, aiStore.settings);
    settings.value.protocol ||=
      settings.value.provider === "claude"
        ? "anthropic"
        : settings.value.provider === "openai"
          ? "responses"
          : "chat_completions";
    await aiStore.loadGlobalRules(true);
    globalRulesDraft.value = aiStore.globalRules;
    if (currentConnId.value) {
      await aiStore.loadConnRules(currentConnId.value, true);
      connRulesDraft.value = aiStore.connRulesCache[currentConnId.value] || "";
    } else {
      connRulesDraft.value = "";
    }
  },
);

async function handleSave() {
  if (settings.value.provider !== "custom" && !settings.value.apiKey) {
    message.warning("请输入 API Key");
    return;
  }
  if (settings.value.provider === "custom" && !settings.value.baseUrl?.trim()) {
    message.warning("自定义提供商需要填写 Base URL");
    return;
  }
  if (!settings.value.model.trim()) {
    message.warning("请填写模型 ID");
    return;
  }
  try {
    await aiStore.updateSettings({ ...settings.value });
    message.success("AI 设置已保存");
    emit("update:show", false);
  } catch (e) {
    message.error(`保存失败: ${e}`);
  }
}

async function handleSaveRules() {
  savingRules.value = true;
  try {
    if (rulesTab.value === "global") {
      await aiStore.saveGlobalRules(globalRulesDraft.value);
    } else {
      if (!currentConnId.value) {
        message.warning("当前没有绑定连接, 无法保存连接级规范");
        return;
      }
      await aiStore.saveConnRules(currentConnId.value, connRulesDraft.value);
    }
    message.success("规范已保存, 下一轮对话生效");
  } catch (e) {
    message.error(`保存失败: ${e}`);
  } finally {
    savingRules.value = false;
  }
}

const globalRulesPlaceholder = [
  "用来告诉 AI 你的偏好和规范, 每轮对话都会自动带上。例如:",
  "",
  "- 字段命名一律 lowerCamelCase",
  "- 日期字段用 ISODate() 生成, 不要用 new Date()",
  "- 生成 find 查询默认加 .sort({_id: -1}).limit(50)",
  "- 用户 (users) 集合里 phone 字段是加密的, 查询用 hashed 字段",
].join("\n");

const connRulesPlaceholder = [
  "只作用于当前连接的规范, 例如:",
  "",
  "- 这是生产环境, 任何写操作都必须 ask_user 确认",
  "- 库 app_server 里 _id 是 String 类型, 不要用 ObjectId 包裹",
].join("\n");
</script>

<template>
  <n-modal :show="props.show" @update:show="emit('update:show', $event)">
    <n-card
      style="width: 640px"
      title="AI 设置"
      role="dialog"
      aria-modal="true"
      aria-label="AI 设置"
      closable
      @close="emit('update:show', false)"
    >
      <n-tabs v-model:value="activeSection" type="line" animated>
        <n-tab-pane name="connection" tab="模型 / API">
          <n-form label-placement="left" label-width="100" style="margin-top: 8px">
            <n-form-item label="提供商">
              <n-select
                v-model:value="settings.provider"
                :options="providerOptions"
                @update:value="handleProviderChange"
              />
            </n-form-item>
            <n-form-item label="API Key">
              <n-input
                v-model:value="settings.apiKey"
                type="password"
                show-password-on="click"
                placeholder="sk-..."
              />
            </n-form-item>
            <n-form-item label="协议">
              <n-select v-model:value="settings.protocol" :options="protocolOptions" />
            </n-form-item>
            <n-form-item label="Base URL">
              <n-input
                v-model:value="settings.baseUrl"
                :placeholder="
                  settings.provider === 'claude'
                    ? '默认 https://api.anthropic.com/v1'
                    : '默认 https://api.openai.com/v1'
                "
              />
            </n-form-item>
            <n-form-item label="模型 ID">
              <n-auto-complete
                v-model:value="settings.model"
                :options="modelOptions"
                placeholder="从服务加载模型，或手动填写模型 ID"
                style="flex: 1"
              />
              <n-button style="margin-left: 8px" :loading="loadingModels" @click="fetchModels"
                >加载模型</n-button
              >
            </n-form-item>
            <n-form-item label="输出上限">
              <n-input-number
                v-model:value="settings.maxOutputTokens"
                :min="128"
                :max="32768"
                :precision="0"
              />
            </n-form-item>
            <n-form-item label="上下文窗口">
              <n-input-number v-model:value="settings.contextWindowTokens" :min="8192" :max="2000000" :precision="0" />
            </n-form-item>
            <div style="font-size: 12px; color: #777; margin-bottom: 12px">
              按模型实际容量填写。系统预留输出和安全余量，并保守估算输入用量；切换连接、库或集合时隔离历史。
            </div>
            <n-form-item label="超时（秒）">
              <n-input-number
                v-model:value="settings.requestTimeoutSecs"
                :min="10"
                :max="300"
                :precision="0"
              />
            </n-form-item>
            <n-form-item label="Temperature">
              <n-input-number
                v-model:value="settings.temperature"
                :min="0"
                :max="2"
                :step="0.1"
                placeholder="使用模型默认值"
                style="width: 180px"
              />
            </n-form-item>
          </n-form>
          <n-space align="center" style="margin-bottom: 12px">
            <n-button :loading="testing" @click="testConnection">测试连接与工具能力</n-button>
            <span style="font-size: 12px; color: #777">发送一条简短测试请求，不访问数据库。</span>
          </n-space>
          <n-alert v-if="capability" :type="capability.toolCalling ? 'success' : 'warning'">{{
            capability.message
          }}</n-alert>
        </n-tab-pane>

        <n-tab-pane name="rules" tab="规范 (Rules)">
          <n-alert type="info" :show-icon="false" style="margin: 4px 0 12px">
            这段文本会拼进每轮 AI 对话的 system prompt。写你的偏好、命名约定、集合特殊字段等 —— AI
            每次任务都会遵守, 免得每次都重新说一遍。
            <br />
            <span style="color: #666; font-size: 12px">
              连接级规范:
              <strong>只加载当前任务目标连接的规范</strong> (任务开始后不跟随界面焦点变化)。
            </span>
          </n-alert>
          <n-tabs v-model:value="rulesTab" type="segment" style="margin-bottom: 10px">
            <n-tab-pane name="global" tab="全局" />
            <n-tab-pane
              name="conn"
              :tab="currentConnName ? `当前连接 (${currentConnName})` : '当前连接 (未绑定)'"
              :disabled="!currentConnId"
            />
          </n-tabs>
          <n-input
            v-if="rulesTab === 'global'"
            v-model:value="globalRulesDraft"
            type="textarea"
            :rows="12"
            :placeholder="globalRulesPlaceholder"
          />
          <n-input
            v-else
            v-model:value="connRulesDraft"
            type="textarea"
            :rows="12"
            :placeholder="connRulesPlaceholder"
          />
          <n-space justify="end" style="margin-top: 12px">
            <n-button :loading="savingRules" type="primary" @click="handleSaveRules">
              保存规范
            </n-button>
          </n-space>
        </n-tab-pane>
      </n-tabs>

      <template #footer>
        <n-space justify="end">
          <n-button @click="emit('update:show', false)">关闭</n-button>
          <n-button v-if="activeSection === 'connection'" type="primary" @click="handleSave">
            保存模型设置
          </n-button>
        </n-space>
      </template>
    </n-card>
  </n-modal>
</template>
