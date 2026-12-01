<script setup lang="ts">
import { computed, ref } from "vue";
import { NButton, NDropdown, NEmpty, NIcon, useMessage } from "naive-ui";
import {
  CopyOutline as CopyIcon,
  TrashOutline as ClearIcon,
  CloseOutline as CloseIcon,
} from "@vicons/ionicons5";
import type { ConsoleEntry } from "@/types/database";

const props = defineProps<{
  entries: ConsoleEntry[];
  activeEntryId: string | null;
}>();

const emit = defineEmits<{
  select: [entryId: string];
  clear: [];
  close: [];
}>();

const message = useMessage();
const bodyRef = ref<HTMLElement | null>(null);
const singlePreRef = ref<HTMLElement | null>(null);
const allRef = ref<HTMLElement | null>(null);

const isAllMode = computed(
  () => props.entries.length > 1 && props.activeEntryId === "all",
);

const reversedEntries = computed(() => [...props.entries].reverse());

const currentEntry = computed<ConsoleEntry | null>(() => {
  if (props.entries.length === 0) return null;
  if (props.activeEntryId && props.activeEntryId !== "all") {
    const found = props.entries.find((e) => e.id === props.activeEntryId);
    if (found) return found;
  }
  return props.entries[props.entries.length - 1];
});

function formatEntryText(entry: ConsoleEntry): string {
  return entry.lines.join("\n");
}

function getCurrentCopyText(): string {
  if (isAllMode.value) {
    return props.entries
      .map((e) => `// #${e.runNumber} (${e.timestamp})\n${e.lines.join("\n")}`)
      .join("\n\n");
  }
  return currentEntry.value ? formatEntryText(currentEntry.value) : "";
}

async function copyText(text: string) {
  if (!text) return;
  try {
    await navigator.clipboard.writeText(text);
    message.success("已复制到剪贴板");
  } catch {
    // 兜底：部分 WebView 环境下 clipboard API 受限时用隐藏 textarea 复制
    try {
      const ta = document.createElement("textarea");
      ta.value = text;
      ta.style.position = "fixed";
      ta.style.left = "-9999px";
      document.body.appendChild(ta);
      ta.select();
      const ok = document.execCommand("copy");
      document.body.removeChild(ta);
      if (ok) {
        message.success("已复制到剪贴板");
        return;
      }
    } catch {
      /* ignore */
    }
    message.error("复制失败");
  }
}

function selectAllOutput() {
  const target = isAllMode.value ? allRef.value : singlePreRef.value;
  if (!target) return;
  const sel = window.getSelection();
  if (!sel) return;
  const range = document.createRange();
  range.selectNodeContents(target);
  sel.removeAllRanges();
  sel.addRange(range);
}

function getSelectedTextWithinBody(): string {
  const sel = window.getSelection();
  if (!sel || sel.rangeCount === 0) return "";
  const text = sel.toString();
  if (!text) return "";
  const anchor = sel.anchorNode;
  if (anchor && bodyRef.value && !bodyRef.value.contains(anchor)) return "";
  return text;
}

function onBodyMouseDown() {
  bodyRef.value?.focus({ preventScroll: true });
}

function onKeyDown(e: KeyboardEvent) {
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "a" && !e.shiftKey && !e.altKey) {
    if (props.entries.length === 0) return;
    e.preventDefault();
    e.stopPropagation();
    selectAllOutput();
    return;
  }
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "c" && !e.shiftKey && !e.altKey) {
    const selected = getSelectedTextWithinBody();
    if (!selected) return;
    e.preventDefault();
    e.stopPropagation();
    void copyText(selected);
  }
}

// ---- 右键菜单 ----
const ctxShow = ref(false);
const ctxX = ref(0);
const ctxY = ref(0);
const ctxSelectedText = ref("");

const ctxOptions = computed(() => [
  { label: "复制选中", key: "copySelection", disabled: !ctxSelectedText.value },
  { label: "复制当前输出", key: "copyAll", disabled: props.entries.length === 0 },
  { label: "全选 (Ctrl+A)", key: "selectAll", disabled: props.entries.length === 0 },
  { type: "divider" as const, key: "d1" },
  { label: "清空 Console", key: "clear", disabled: props.entries.length === 0 },
]);

function onContextMenu(e: MouseEvent) {
  e.preventDefault();
  ctxSelectedText.value = getSelectedTextWithinBody();
  ctxX.value = e.clientX;
  ctxY.value = e.clientY;
  ctxShow.value = true;
}

function onCtxSelect(key: string) {
  ctxShow.value = false;
  switch (key) {
    case "copySelection":
      void copyText(ctxSelectedText.value);
      break;
    case "copyAll":
      void copyText(getCurrentCopyText());
      break;
    case "selectAll":
      bodyRef.value?.focus({ preventScroll: true });
      selectAllOutput();
      break;
    case "clear":
      emit("clear");
      break;
  }
}
</script>

<template>
  <div class="console-panel">
    <div class="console-toolbar">
      <div class="console-runs">
        <span class="console-label">输出记录</span>
        <button
          v-for="entry in reversedEntries"
          :key="entry.id"
          type="button"
          class="run-pill"
          :class="{ active: !isAllMode && currentEntry?.id === entry.id }"
          :title="`第 ${entry.runNumber} 次运行 (${entry.timestamp})，共 ${entry.lines.length} 行`"
          @click="emit('select', entry.id)"
        >
          #{{ entry.runNumber }} · {{ entry.timestamp }}
        </button>
        <button
          v-if="entries.length > 1"
          type="button"
          class="run-pill"
          :class="{ active: isAllMode }"
          @click="emit('select', 'all')"
        >
          全部 ({{ entries.length }})
        </button>
      </div>

      <div class="console-actions">
        <n-button
          size="tiny"
          quaternary
          class="toolbar-action-btn"
          :disabled="entries.length === 0"
          title="复制当前输出"
          @click="copyText(getCurrentCopyText())"
        >
          <template #icon><n-icon :component="CopyIcon" /></template>
          复制
        </n-button>
        <n-button
          size="tiny"
          quaternary
          class="toolbar-action-btn"
          :disabled="entries.length === 0"
          title="清空 Console 输出"
          @click="emit('clear')"
        >
          <template #icon><n-icon :component="ClearIcon" /></template>
          清空
        </n-button>
        <n-button
          size="tiny"
          quaternary
          class="toolbar-action-btn"
          title="关闭 Console 视图"
          @click="emit('close')"
        >
          <template #icon><n-icon :component="CloseIcon" /></template>
        </n-button>
      </div>
    </div>

    <div
      ref="bodyRef"
      class="console-body"
      tabindex="0"
      @mousedown="onBodyMouseDown"
      @keydown="onKeyDown"
      @contextmenu="onContextMenu"
    >
      <div v-if="entries.length === 0" class="console-empty">
        <n-empty description="暂无 print() 输出" />
      </div>

      <div v-else-if="isAllMode" ref="allRef" class="console-all">
        <div v-for="entry in entries" :key="entry.id" class="console-entry-block">
          <div class="console-entry-header">
            <span>#{{ entry.runNumber }} · {{ entry.timestamp }}</span>
            <button
              type="button"
              class="entry-copy-btn"
              @click.stop="copyText(formatEntryText(entry))"
            >
              复制
            </button>
          </div>
          <pre class="console-output">{{ formatEntryText(entry) }}</pre>
        </div>
      </div>

      <pre v-else-if="currentEntry" ref="singlePreRef" class="console-output">{{ formatEntryText(currentEntry) }}</pre>
    </div>

    <n-dropdown
      trigger="manual"
      placement="bottom-start"
      :show="ctxShow"
      :options="ctxOptions"
      :x="ctxX"
      :y="ctxY"
      @select="onCtxSelect"
      @clickoutside="ctxShow = false"
    />
  </div>
</template>

<style scoped>
.console-panel {
  flex: 1 1 auto;
  min-height: 0;
  height: 100%;
  display: flex;
  flex-direction: column;
  background: #1e1e1e;
  overflow: hidden;
}

.console-toolbar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 8px;
  padding: 4px 10px;
  background: #252526;
  border-bottom: 1px solid #333;
  flex-shrink: 0;
}

.console-runs {
  display: flex;
  align-items: center;
  gap: 6px;
  min-width: 0;
  overflow-x: auto;
}

.console-runs::-webkit-scrollbar {
  height: 4px;
}

.console-runs::-webkit-scrollbar-thumb {
  background: #444;
}

.console-label {
  font-size: 11px;
  color: #8c8c8c;
  flex-shrink: 0;
  user-select: none;
}

.run-pill {
  border: 1px solid #3c3c3c;
  background: #2d2d2d;
  color: #cccccc;
  border-radius: 3px;
  padding: 2px 8px;
  font-size: 11px;
  line-height: 18px;
  cursor: pointer;
  white-space: nowrap;
  flex-shrink: 0;
}

.run-pill:hover {
  background: #383838;
  color: #ffffff;
}

.run-pill.active {
  background: #0e639c;
  border-color: #1177bb;
  color: #ffffff;
}

.console-actions {
  display: flex;
  align-items: center;
  gap: 2px;
  flex-shrink: 0;
}

.toolbar-action-btn {
  color: #cccccc;
}

.toolbar-action-btn:hover:not(:disabled) {
  color: #ffffff;
}

.console-body {
  flex: 1;
  min-height: 0;
  overflow: auto;
  outline: none;
  user-select: text;
  -webkit-user-select: text;
  cursor: text;
}

.console-empty {
  height: 100%;
  display: flex;
  align-items: center;
  justify-content: center;
}

.console-output {
  margin: 0;
  padding: 10px 14px;
  font-family: "Fira Code", "Consolas", monospace;
  font-size: 12px;
  line-height: 1.6;
  color: #d4d4d4;
  white-space: pre-wrap;
  word-break: break-word;
  user-select: text;
  -webkit-user-select: text;
}

.console-all {
  display: flex;
  flex-direction: column;
}

.console-entry-block + .console-entry-block {
  border-top: 1px solid #303030;
}

.console-entry-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 4px 14px;
  background: #252526;
  color: #9cdcfe;
  font-size: 11px;
  user-select: none;
}

.entry-copy-btn {
  border: 1px solid #3c3c3c;
  background: transparent;
  color: #cccccc;
  border-radius: 3px;
  padding: 1px 8px;
  font-size: 11px;
  cursor: pointer;
}

.entry-copy-btn:hover {
  background: #383838;
  color: #ffffff;
}
</style>
