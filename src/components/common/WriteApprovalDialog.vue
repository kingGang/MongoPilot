<script setup lang="ts">
import { computed, onMounted, onBeforeUnmount } from "vue";
import { NModal, NCard, NAlert, NButton, NSpace } from "naive-ui";
import { writeApprovals } from "@/utils/write-approval";
const current = computed(() => writeApprovals.pending.value[0]);
const details = computed(() => {
  const value = current.value?.arguments.details;
  if (
    value &&
    typeof value === "object" &&
    "statement" in value &&
    typeof value.statement === "string"
  ) {
    const { statement, ...metadata } = value;
    return (
      statement + (Object.keys(metadata).length ? "\n\n" + JSON.stringify(metadata, null, 2) : "")
    );
  }
  return JSON.stringify(value, null, 2);
});
function decide(approved: boolean) {
  if (current.value) writeApprovals.settle(current.value.requestId, approved);
}
let timer: ReturnType<typeof setInterval>;
onMounted(() => {
  timer = setInterval(writeApprovals.expire, 500);
});
onBeforeUnmount(() => {
  clearInterval(timer);
  writeApprovals.denyAll();
});
</script>

<template>
  <n-modal :show="!!current" :mask-closable="false" :close-on-esc="false">
    <n-card
      v-if="current"
      title="审阅数据库写操作"
      style="width: 780px; max-width: 92vw"
      role="dialog"
      aria-modal="true"
    >
      <n-alert type="warning" style="margin-bottom: 12px"
        >请检查目标和完整操作明细。继续后还需在系统原生窗口授权本次写入；拒绝或超时均不执行。</n-alert
      >
      <p>连接：{{ current.arguments.connectionName }}（{{ current.arguments.connectionId }}）</p>
      <p>数据库：{{ current.arguments.database }} · 操作：{{ current.arguments.operation }}</p>
      <pre
        style="
          max-height: 50vh;
          overflow: auto;
          white-space: pre-wrap;
          overflow-wrap: anywhere;
          user-select: text;
        "
        >{{ details }}</pre
      >
      <template #footer>
        <n-space justify="end">
          <n-button autofocus @click="decide(false)">拒绝</n-button>
          <n-button type="warning" @click="decide(true)">继续授权</n-button>
        </n-space>
      </template>
    </n-card>
  </n-modal>
</template>
