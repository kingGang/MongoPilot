<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { NModal, NCard, NAlert, useMessage } from "naive-ui";
import ConnectionForm from "./ConnectionForm.vue";
import { useConnectionStore } from "@/stores/connection";
import type { ConnectionConfig, ServerInfo } from "@/types/connection";

const props = defineProps<{
  show: boolean;
  config: ConnectionConfig;
}>();

const emit = defineEmits<{
  "update:show": [value: boolean];
}>();

const store = useConnectionStore();
const message = useMessage();

const isEditing = computed(() =>
  store.connections.some((c) => c.id === props.config.id),
);

const testing = ref(false);
const saving = ref(false);
let testToken = 0;

const statusAlert = ref<{
  type: "error" | "success";
  title: string;
  message: string;
} | null>(null);

watch(
  () => props.show,
  () => {
    statusAlert.value = null;
    testToken++;
    testing.value = false;
  },
);

async function handleSave(config: ConnectionConfig) {
  if (saving.value) return;
  statusAlert.value = null;
  saving.value = true;
  try {
    await store.save(config);
    message.success("连接已保存");
    emit("update:show", false);
  } catch (e) {
    const detail = String(e);
    statusAlert.value = { type: "error", title: "保存失败", message: detail };
    message.error(`保存失败：${detail}`, { duration: 8000, closable: true });
  } finally {
    saving.value = false;
  }
}

async function handleTest(config: ConnectionConfig) {
  if (testing.value || saving.value) return;
  statusAlert.value = null;
  const token = ++testToken;
  testing.value = true;
  try {
    const info: ServerInfo = await store.testConn(config);
    if (token !== testToken || !props.show) return;
    const detail = `MongoDB ${info.version} (${info.topology})${
      info.replicaSet ? ` — ${info.replicaSet}` : ""
    }`;
    statusAlert.value = { type: "success", title: "连接成功", message: detail };
    message.success(`连接成功！${detail}`);
  } catch (e) {
    if (token !== testToken || !props.show) return;
    const detail = String(e);
    statusAlert.value = { type: "error", title: "连接测试失败", message: detail };
  } finally {
    if (token === testToken) testing.value = false;
  }
}
</script>

<template>
  <n-modal :show="props.show" @update:show="emit('update:show', $event)">
    <n-card
      style="width: 640px"
      :title="isEditing ? '编辑连接' : '新建连接'"
      :bordered="false"
      closable
      @close="emit('update:show', false)"
    >
      <n-alert
        v-if="statusAlert"
        :type="statusAlert.type"
        :title="statusAlert.title"
        closable
        style="margin-bottom: 12px"
        @close="statusAlert = null"
      >
        <div class="dialog-alert-body">{{ statusAlert.message }}</div>
      </n-alert>
      <ConnectionForm
        :key="config.id"
        :config="config"
        :testing="testing"
        :saving="saving"
        @save="handleSave"
        @test="handleTest"
        @cancel="emit('update:show', false)"
      />
    </n-card>
  </n-modal>
</template>

<style scoped>
.dialog-alert-body {
  white-space: pre-wrap;
  word-break: break-word;
  user-select: text;
}
</style>
