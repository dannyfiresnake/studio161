<script setup>
import { computed } from 'vue'
import { config, state, getSource, getOutFxSource } from '../store.js'

const props = defineProps({
  group: Object, // { id, name }
  rows: Array, // [{ entity, isInput }]
  collapsed: Boolean,
})
defineEmits(['toggle'])

// While collapsed, each output column shows a swatch per row that is sending
// to it, so routing stays visible without expanding the group.
const activeByOutput = computed(() => {
  const out = {}
  for (const o of config.value.outputs) {
    out[o.id] = props.rows
      .filter(({ entity, isInput }) => {
        const src = isInput ? getSource(entity.id, o.id) : getOutFxSource(entity.id, o.id)
        return src && (state[src.wing_prop_send] || 0) !== 0
      })
      .map(({ entity }) => entity)
  }
  return out
})
</script>

<template>
  <div class="group-header" :class="{ collapsed }" @click="$emit('toggle')">
    <div class="group-label">
      <svg class="group-chevron" viewBox="0 0 24 24"><polyline points="8 5 16 12 8 19" /></svg>
      <span class="group-name">{{ group.name || group.id }}</span>
      <span class="group-count">{{ rows.length }}</span>
    </div>
    <div class="group-outputs">
      <div v-for="o in config.outputs" :key="o.id" class="group-out">
        <template v-if="collapsed">
          <span
            v-for="e in activeByOutput[o.id]"
            :key="e.id"
            class="group-swatch"
            :style="{ background: e.color }"
            :title="e.name"
          ></span>
        </template>
      </div>
    </div>
    <div class="group-fx-spacer"></div>
  </div>
</template>
