<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from "vue";
import {
  NModal,
  NForm,
  NFormItem,
  NSwitch,
  NInputNumber,
  NSelect,
  NCheckbox,
  NButton,
  NInput,
  NTabs,
  NTabPane,
  NAlert,
  NTag,
  useMessage,
} from "naive-ui";
import { useConnectionStore } from "@/stores/connection";
import { getMcpStatus, saveMcpSettings, getMcpClientConfigs } from "@/api/mcp";
import type { McpSettings, McpStatus } from "@/types/mcp";

const props = defineProps<{ show: boolean }>();
const emit = defineEmits<{ "update:show": [value: boolean] }>();
const message = useMessage();
const connections = useConnectionStore();
const status = ref<McpStatus | null>(null);
const draft = ref<McpSettings>({
  enabled: false,
  port: 17835,
  allowedConnectionIds: [],
  editorEnabled: false,
});
const saving = ref(false);
const loading = ref(false);
const configs = ref<{ claude: string; codex: string } | null>(null);
const activeClient = ref("claude");
let timer: ReturnType<typeof setInterval> | null = null;
let generation = 0;
const connectionOptions = computed(() =>
  connections.connections.map((c) => ({
    label: `${c.name}${connections.isActive(c.id) ? " · 已连接" : " · 未连接"}`,
    value: c.id,
  })),
);

function copySettings(settings: McpSettings): McpSettings {
  return { ...settings, allowedConnectionIds: [...settings.allowedConnectionIds] };
}

async function refresh() {
  status.value = await getMcpStatus();
}

watch(
  () => props.show,
  async (show) => {
    const current = ++generation;
    if (timer) clearInterval(timer);
    timer = null;
    configs.value = null;
    if (!show) return;
    loading.value = true;
    try {
      const state = await getMcpStatus();
      if (current !== generation) return;
      status.value = state;
      draft.value = copySettings(state.settings);
      timer = setInterval(() => {
        if (!saving.value) refresh().catch(() => {});
      }, 3000);
    } catch (error) {
      message.error(String(error));
    } finally {
      if (current === generation) loading.value = false;
    }
  },
  { immediate: true },
);

async function save(rotateToken = false) {
  saving.value = true;
  configs.value = null;
  try {
    status.value = await saveMcpSettings(
      { ...draft.value, allowedConnectionIds: [...draft.value.allowedConnectionIds] },
      rotateToken,
    );
    draft.value = copySettings(status.value.settings);
    message.success(status.value.running ? "MCP 服务已启动" : "MCP 服务已停止");
  } catch (error) {
    message.error(String(error));
    await refresh();
    if (status.value) draft.value = copySettings(status.value.settings);
  } finally {
    saving.value = false;
  }
}

async function generateConfigs() {
  try {
    configs.value = await getMcpClientConfigs();
  } catch (error) {
    message.error(String(error));
  }
}

async function copyConfig(client: "claude" | "codex") {
  try {
    if (!configs.value) await generateConfigs();
    if (!configs.value) return;
    await navigator.clipboard.writeText(configs.value[client]);
    message.success("配置已复制");
  } catch (error) {
    message.error(`复制失败: ${String(error)}`);
  }
}

onBeforeUnmount(() => {
  generation++;
  if (timer) clearInterval(timer);
});
</script>

<template>
  <n-modal
    :show="show"
    @update:show="emit('update:show', $event)"
    preset="card"
    title="MCP · 外部 AI 接入"
    style="width: 760px; max-height: 85vh; overflow: auto"
    :bordered="false"
  >
    <div class="service-status">
      <n-tag :type="status?.running ? 'success' : 'default'">{{
        status?.running ? "运行中" : "已停止"
      }}</n-tag>
      <code v-if="status?.url">{{ status.url }}</code>
    </div>
    <n-alert v-if="status?.error" type="error" style="margin-bottom: 16px">{{
      status.error
    }}</n-alert>
    <n-form label-placement="left" label-width="120" :disabled="saving || loading">
      <n-form-item label="启用本地 MCP"><n-switch v-model:value="draft.enabled" /></n-form-item>
      <n-form-item label="本地端口"
        ><n-input-number
          v-model:value="draft.port"
          :min="1024"
          :max="65535"
          :precision="0"
          :show-button="false"
      /></n-form-item>
      <n-form-item label="共享连接">
        <n-select
          v-model:value="draft.allowedConnectionIds"
          multiple
          :options="connectionOptions"
          placeholder="选择允许外部 AI 访问的连接"
        />
      </n-form-item>
      <n-form-item label="编辑器协作">
        <n-checkbox v-model:checked="draft.editorEnabled"
          >共享所选连接的编辑器内容、选区和查询结果，允许新建查询与提议 Diff</n-checkbox
        >
      </n-form-item>
    </n-form>
    <p class="hint">
      数据库工具只读，复用 MongoPilot 中已经打开的连接和 SSH 隧道。查询默认返回 50 条，最多 200
      条；退出应用后 MCP 服务停止。
    </p>
    <div class="actions">
      <n-button :loading="saving" :disabled="loading" type="primary" @click="save()"
        >保存并{{ draft.enabled ? "启动" : "停止" }}</n-button
      >
      <n-button :disabled="saving || loading" @click="save(true)">重置访问令牌并保存</n-button>
      <n-button :disabled="!status?.running || saving" @click="generateConfigs"
        >生成接入配置</n-button
      >
    </div>
    <n-tabs v-if="configs" v-model:value="activeClient" type="line" style="margin-top: 16px">
      <n-tab-pane name="claude" tab="Claude Code">
        <p class="hint">
          保存到使用 Claude Code 的项目根目录 .mcp.json，重新连接 MCP。配置包含本机访问令牌。
        </p>
        <n-input
          :value="configs.claude"
          type="textarea"
          readonly
          :autosize="{ minRows: 7, maxRows: 14 }"
        />
        <n-button size="small" style="margin-top: 8px" @click="copyConfig('claude')"
          >复制 Claude 配置</n-button
        >
      </n-tab-pane>
      <n-tab-pane name="codex" tab="Codex">
        <p class="hint">合并到 ~/.codex/config.toml，重新连接 MCP。配置包含本机访问令牌。</p>
        <n-input
          :value="configs.codex"
          type="textarea"
          readonly
          :autosize="{ minRows: 6, maxRows: 12 }"
        />
        <n-button size="small" style="margin-top: 8px" @click="copyConfig('codex')"
          >复制 Codex 配置</n-button
        >
      </n-tab-pane>
    </n-tabs>
    <div v-if="status?.recentCalls.length" class="call-list">
      <strong>最近工具调用</strong>
      <div v-for="(call, index) in status.recentCalls.slice(0, 12)" :key="index" class="call-row">
        <span>{{ new Date(call.timestamp).toLocaleTimeString() }}</span>
        <code>{{ call.tool }}</code>
        <span>{{ call.executionTimeMs }} ms</span>
        <span :class="{ failed: call.errorCode }">{{ call.errorCode || "完成" }}</span>
      </div>
    </div>
  </n-modal>
</template>

<style scoped>
.service-status,
.actions {
  display: flex;
  align-items: center;
  gap: 10px;
  flex-wrap: wrap;
  margin-bottom: 16px;
}
.hint {
  color: #777;
  font-size: 12px;
  line-height: 1.7;
}
.call-list {
  margin-top: 20px;
  font-size: 12px;
}
.call-row {
  display: grid;
  grid-template-columns: 90px 1fr 80px 130px;
  gap: 8px;
  padding: 7px 0;
  border-bottom: 1px solid #eee;
}
.failed {
  color: #d03050;
}
</style>
