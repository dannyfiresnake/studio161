<script setup>
import { computed } from 'vue'
import { state } from '../store.js'

// Read-only stand-in for an OutBox/FxBox while its zone is collapsed: a dot
// in the row's color when the send is on, above the same level meter the open
// controls use. Nothing lit at 0 dB; below it red grows from the top, above it
// green grows from the bottom, in 0.5 dB steps up to 10 dB either way.
const props = defineProps({
  color: String,
  src: Object,
  output: Object, // set for speaker sends, whose mute dims the bar
})

const enabled = computed(() => (state[props.src.wing_prop_send] || 0) !== 0)
const muted = computed(() => !!props.output && (state[props.output.wing_prop_mute] || 0) !== 0)
const hasLevel = computed(() => props.src.wing_prop_level != null) // fx returns have none
const meter = computed(() => {
  if (!enabled.value || !hasLevel.value) return null
  const db = state[props.src.wing_prop_level] ?? 0
  return { dir: db < 0 ? 'cut' : '', height: Math.min(20, Math.ceil(Math.abs(db) * 2)) * 5 + '%' }
})
</script>

<template>
  <div class="send-status" :class="{ muted }">
    <div class="send-status-bar">
      <div class="ss-on" :style="enabled ? { background: color } : null"></div>
      <div v-if="hasLevel" class="ss-meter" :class="meter?.dir">
        <div v-if="meter" :style="{ height: meter.height }"></div>
      </div>
    </div>
  </div>
</template>
