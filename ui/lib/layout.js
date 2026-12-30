// Screen-size driven layout state for the mixer.
import { computed, ref, watch } from 'vue'
import { config } from '../store.js'

const width = ref(window.innerWidth)
const height = ref(window.innerHeight)
window.addEventListener('resize', () => {
  width.value = window.innerWidth
  height.value = window.innerHeight
})

// Compact: the full layout (200px labels + 200px FX + gaps and padding = 472px)
// would leave each output column under 44px, so only one of the two zones
// (speakers / FX) is open at a time and the other shrinks to a status strip.
export const compact = computed(() => {
  const n = config.value?.outputs.length || 1
  return (width.value - 472 - 5 * (n - 1)) / n < 44
})

// Dense: everything fits across, but the screen is short (phone in landscape).
export const dense = computed(() => !compact.value && height.value < 500)

export const iconFactor = computed(() => (compact.value ? 0.6 : dense.value ? 0.7 : 1))

// Which zone is open when compact. A per-device view preference.
let saved = null
try {
  saved = localStorage.getItem('openZone')
} catch {}
export const openZone = ref(saved === 'fx' ? 'fx' : 'speakers')
watch(openZone, (v) => {
  try {
    localStorage.setItem('openZone', v)
  } catch {}
})

export const speakersOpen = computed(() => !compact.value || openZone.value === 'speakers')
export const fxOpen = computed(() => !compact.value || openZone.value === 'fx')
