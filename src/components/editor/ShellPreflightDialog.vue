<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { NModal, NCard, NAlert, NButton, NSpace, NTag } from "naive-ui";
import { analyzeShell, type ShellBoundary } from "@/utils/shell-preflight";
import { invoke } from "@/api/invoke";

export interface PreflightSnapshot {
  tabId: string;
  connectionId: string;
  connectionName: string;
  database: string;
  source: string;
  selection: boolean;
  readOnly: boolean;
}
interface ProbeResult {
  id: string;
  matched: number | null;
  atLeast: boolean;
  stages: string[];
  indexes: string[];
  notes: string[];
  checkedAt: number;
}
const props = defineProps<{ snapshot: PreflightSnapshot | null }>();
const emit = defineEmits<{ close: [] }>();
const report = computed(() =>
  analyzeShell(props.snapshot?.source ?? "", props.snapshot?.database ?? ""),
);
const results = ref<Record<string, ProbeResult>>({});
const checking = ref(false);
const error = ref("");
let generation = 0;
watch(
  () => props.snapshot,
  () => {
    generation++;
    results.value = {};
    error.value = "";
    checking.value = false;
  },
);
const candidates = computed(() =>
  report.value.operations.filter((op) => op.database && op.collection && op.filter),
);
async function probe() {
  if (!props.snapshot || checking.value) return;
  const token = generation;
  const snapshot = props.snapshot;
  checking.value = true;
  error.value = "";
  try {
    const values = await invoke<ProbeResult[]>("probe_shell_filters", {
      connectionId: snapshot.connectionId,
      probes: candidates.value
        .slice(0, 20)
        .map((op) => ({
          id: op.id,
          database: op.database,
          collection: op.collection,
          filter: op.filter,
        })),
    });
    if (token === generation) results.value = Object.fromEntries(values.map((v) => [v.id, v]));
  } catch (e) {
    if (token === generation) error.value = String(e);
  } finally {
    if (token === generation) checking.value = false;
  }
}
function boundary(op: ShellBoundary) {
  if (op.insertCount !== undefined)
    return `每次调用计划插入 ${op.insertCount} 条；可能因冲突或校验失败而少于此数。`;
  const result = results.value[op.id];
  if (op.filter) {
    if (result?.matched != null) {
      const current = `当前筛选匹配 ${result.atLeast ? "≥" : ""}${result.matched} 条`;
      if (!op.write) return `${current}；最终返回数量受游标及脚本处理影响。`;
      const max = op.single
        ? Math.min(1, result.matched)
        : result.atLeast
          ? "未知"
          : result.matched;
      return `${current}；以当前数据为基线，单次调用参考范围 0–${max} 条现有文档${op.upsert !== false ? "，还可能新增 1 条" : ""}。前序写入或并发变化后此范围可能失效。`;
    }
    return op.single
      ? "每次调用最多涉及 1 条现有文档；当前匹配数量尚未知。"
      : "每次调用可能涉及所有匹配文档；当前数量未知。";
  }
  return "无法以文档条数确定边界，请审阅操作参数和动态路径。";
}
</script>

<template>
  <n-modal
    :show="!!snapshot"
    @update:show="
      (show: boolean) => {
        if (!show) emit('close');
      }
    "
  >
    <n-card
      v-if="snapshot"
      title="执行前预估"
      style="width: 960px; max-width: 94vw"
      role="dialog"
      aria-modal="true"
      closable
      @close="emit('close')"
    >
      <div style="max-height: 75vh; overflow: auto">
        <n-alert type="info" style="margin-bottom: 12px"
          >分析的是打开窗口时的{{
            snapshot.selection ? "选区" : "完整脚本"
          }}快照。静态分析不运行脚本；可选检查仅执行有时限的只读计数和等价筛选计划。预估不授予写入权限。</n-alert
        >
        <p>
          {{ snapshot.connectionName }} · {{ snapshot.database || "未选数据库" }} ·
          {{ snapshot.readOnly ? "只读连接：写入将被拒绝" : "写入仍须逐次授权" }}
        </p>
        <p>
          识别到 {{ report.operations.length }} 处潜在调用，其中
          {{ report.operations.filter((o) => o.write).length }} 处可能写入。{{
            report.complete ? "已解析可见的调用结构。" : "存在未确定边界，请查看下方说明。"
          }}
        </p>
        <n-space style="margin-bottom: 12px">
          <n-button
            size="small"
            :loading="checking"
            :disabled="!candidates.length || !snapshot.connectionId"
            @click="probe"
            >只读检查匹配数量与计划</n-button
          >
          <span>最多 20 个条件，并发 4 个；每个计数限 1.5 秒，达到 10001 条显示下界。</span>
        </n-space>
        <n-alert v-if="error" type="error">{{ error }}</n-alert>
        <n-alert type="warning" style="margin-bottom: 12px"
          >当前匹配数不是实际修改数，也不是整个脚本的总影响数。写入后的数据、并发变化、循环次数、索引唯一性和校验规则均可能改变结果；耗时不作保证。</n-alert
        >
        <n-alert v-if="candidates.length > 20" type="warning"
          >超过 20 个条件，其余条数保持未知。</n-alert
        >
        <div
          v-for="warning in report.warnings"
          :key="warning"
          style="margin: 6px 0; color: #a15c00"
        >
          • {{ warning }}
        </div>
        <div
          v-for="op in report.operations"
          :key="op.id"
          style="border: 1px solid #ddd; padding: 12px; margin: 10px 0; border-radius: 4px"
        >
          <n-space align="center"
            ><n-tag :type="op.write ? 'warning' : 'info'" size="small">{{
              op.write ? "可能写入" : "读取"
            }}</n-tag
            ><strong
              >第 {{ op.line }} 行 · {{ op.database || "库未知" }}.{{
                op.collection || "库级/集合未知"
              }}
              · {{ op.method }}</strong
            ></n-space
          >
          <p v-if="op.conditional">位于循环、分支或函数内；是否调用及重复次数不能保证。</p>
          <p>{{ boundary(op) }}</p>
          <p v-if="op.destinations.length">输出目标：{{ op.destinations.join("、") }}</p>
          <p v-for="note in op.notes" :key="note">{{ note }}</p>
          <template v-if="results[op.id]">
            <p>
              等价筛选计划：{{ results[op.id].stages.join(" / ") || "未知" }} · 索引：{{
                results[op.id].indexes.join("、") || "未报告"
              }}
              · 检查时间：{{ new Date(results[op.id].checkedAt).toLocaleTimeString() }}
            </p>
            <n-alert v-if="results[op.id].stages.includes('COLLSCAN')" type="warning"
              >筛选计划包含集合扫描，可能读取大量文档。</n-alert
            >
            <p v-for="note in results[op.id].notes" :key="note">{{ note }}</p>
          </template>
          <pre
            style="
              white-space: pre-wrap;
              overflow-wrap: anywhere;
              max-height: 200px;
              overflow: auto;
            "
            >{{ op.source }}</pre
          >
        </div>
        <details>
          <summary>本次分析的脚本快照</summary>
          <pre style="white-space: pre-wrap; overflow-wrap: anywhere">{{ snapshot.source }}</pre>
        </details>
      </div>
      <template #footer><n-button @click="emit('close')">关闭预估</n-button></template>
    </n-card>
  </n-modal>
</template>
