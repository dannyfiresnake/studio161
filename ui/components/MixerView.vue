<script setup>
import { computed, ref, watch } from 'vue'
import { config, view } from '../store.js'
import OutputHeader from './OutputHeader.vue'
import InputRow from './InputRow.vue'
import GroupHeader from './GroupHeader.vue'

// Rows (inputs, then fx) become blocks: a grouped row pulls its whole group
// in at the position of the group's first member; ungrouped rows stand alone.
// A row naming a group that doesn't exist is treated as ungrouped.
const blocks = computed(() => {
  const cfg = config.value
  const groupsById = Object.fromEntries((cfg.groups || []).map((g) => [g.id, g]))
  const rows = [
    ...cfg.inputs.map((e) => ({ entity: e, isInput: true, key: 'in-' + e.id })),
    ...cfg.fx.map((e) => ({ entity: e, isInput: false, key: 'fx-' + e.id })),
  ]
  const out = []
  const groupBlocks = {}
  for (const row of rows) {
    const g = groupsById[row.entity.group]
    if (!g) {
      out.push({ type: 'row', key: row.key, row })
    } else if (groupBlocks[g.id]) {
      groupBlocks[g.id].rows.push(row)
    } else {
      groupBlocks[g.id] = { type: 'group', key: 'group-' + g.id, group: g, rows: [row] }
      out.push(groupBlocks[g.id])
    }
  }
  return out
})

// Collapsed groups are a per-device view preference, not shared config.
function loadCollapsed() {
  try {
    return JSON.parse(localStorage.getItem('collapsedGroups') || '[]')
  } catch {
    return []
  }
}
const collapsed = ref(new Set(loadCollapsed()))
watch(
  collapsed,
  (v) => {
    try {
      localStorage.setItem('collapsedGroups', JSON.stringify([...v]))
    } catch {}
  },
  { deep: true }
)
function toggleGroup(id) {
  if (collapsed.value.has(id)) collapsed.value.delete(id)
  else collapsed.value.add(id)
}
</script>

<template>
  <div id="mixer">
    <!-- Header row: output controllers + FX labels -->
    <div class="header-row">
      <div class="header-left">
        <span id="gear-btn" title="Settings" @click="view = 'settings'">
          <svg viewBox="0 0 24 24">
            <path d="M9.75 2.26 A10.0 10.0 0 0 1 14.25 2.26 L14.70 5.65 A6.9 6.9 0 0 1 16.15 6.49 L19.31 5.18 A10.0 10.0 0 0 1 21.56 9.08 L18.85 11.16 A6.9 6.9 0 0 1 18.85 12.84 L21.56 14.92 A10.0 10.0 0 0 1 19.31 18.82 L16.15 17.51 A6.9 6.9 0 0 1 14.70 18.35 L14.25 21.74 A10.0 10.0 0 0 1 9.75 21.74 L9.30 18.35 A6.9 6.9 0 0 1 7.85 17.51 L4.69 18.82 A10.0 10.0 0 0 1 2.44 14.92 L5.15 12.84 A6.9 6.9 0 0 1 5.15 11.16 L2.44 9.08 A10.0 10.0 0 0 1 4.69 5.18 L7.85 6.49 A6.9 6.9 0 0 1 9.30 5.65 L9.75 2.26 Z" />
            <circle cx="12" cy="12" r="3.5" />
          </svg>
        </span>
      </div>
      <div class="header-outputs">
        <OutputHeader v-for="o in config.outputs" :key="o.id" :output="o" />
      </div>
      <div class="header-fx">
        <span v-for="f in config.fx" :key="f.id">FX {{ f.name }}</span>
      </div>
    </div>

    <!-- Input rows, then FX rows, with grouped rows gathered under their group -->
    <div id="input-rows">
      <template v-for="b in blocks" :key="b.key">
        <InputRow v-if="b.type === 'row'" :entity="b.row.entity" :is-input="b.row.isInput" />
        <div v-else class="row-group" :class="{ collapsed: collapsed.has(b.group.id) }">
          <GroupHeader
            :group="b.group"
            :rows="b.rows"
            :collapsed="collapsed.has(b.group.id)"
            @toggle="toggleGroup(b.group.id)"
          />
          <template v-if="!collapsed.has(b.group.id)">
            <InputRow v-for="r in b.rows" :key="r.key" :entity="r.entity" :is-input="r.isInput" />
          </template>
        </div>
      </template>
    </div>
  </div>
</template>
