<script setup lang="ts">
import { computed, defineAsyncComponent, onBeforeUnmount, onMounted, reactive, ref, shallowRef } from 'vue'
import { callApi, isApiError, isPlanResponse, sampleRequest, type Endpoint, type PlanRequest, type PlanResult } from './api'

const CesiumMap = defineAsyncComponent(() => import('./CesiumMap.vue'))
type Input = number | ''
type DraftEndpoint = { lon: Input; lat: Input; ellipsoid_height: Input }
const pointNames = { start: '起点', end: '终点' } as const
const pointKeys = ['start', 'end'] as const

function initialForm() {
  const sample = sampleRequest()
  return {
    start: { ...sample.start, ellipsoid_height: '' as Input },
    end: { ...sample.end, ellipsoid_height: '' as Input },
    mode: 'strict' as NonNullable<PlanRequest['mode']>,
    clearance: '' as Input, cruise_ellipsoid_height: '' as Input, max_cruise_height: '' as Input,
  }
}
const form = reactive(initialForm())
const route = shallowRef<PlanResult | null>(null)
const picking = ref<'start' | 'end' | null>(null)
const busy = ref(false)
const http = ref('')
const elapsed = ref<number | null>(null)
const message = ref('')
const requestId = ref('')
const failure = ref(false)
const compatibilityUsed = ref(false)
const mapStatus = ref('正在检查地图')
const ready = ref(false)
async function checkReadiness() {
  mapStatus.value = '正在检查地图'
  try {
    const check = await callApi('/readyz')
    ready.value = check.ok
    mapStatus.value = check.ok ? '地图就绪' : `规划数据未就绪 · HTTP ${check.status}`
  } catch {
    ready.value = false
    mapStatus.value = '无法连接 API'
  }
}

function endpoint(point: DraftEndpoint): Endpoint | null {
  if (point.lon === '' || point.lat === '' || !Number.isFinite(point.lon) || !Number.isFinite(point.lat) ||
      Math.abs(point.lon) > 180 || Math.abs(point.lat) > 90) return null
  return { lon: point.lon, lat: point.lat, ellipsoid_height: point.ellipsoid_height === '' ? undefined : point.ellipsoid_height }
}
const start = computed(() => endpoint(form.start))
const end = computed(() => endpoint(form.end))

const taskKey = 'uav-planner-active-job'
let events: EventSource | undefined

function saveTask(path: string) {
  try {
    sessionStorage.setItem(taskKey, JSON.stringify({
      path, requestId: requestId.value, form,
    }))
  } catch { /* Results are still delivered when browser storage is unavailable. */ }
}

function taskPath(value: unknown): value is string {
  return typeof value === 'string' && /^\/v1\/routes\/jobs\/[a-zA-Z0-9-]+$/.test(value)
}

function finishTask(body: unknown, started: number | null) {
  events?.close()
  events = undefined
  elapsed.value = started === null ? null : Date.now() - started
  busy.value = false
  if (isPlanResponse(body)) {
    route.value = body.data
    compatibilityUsed.value = body.meta.planning_mode === 'compatible'
    message.value = compatibilityUsed.value ? '兼容路线：缺测区域的净空或真高未校验。' : '通过离线地图校验'
  } else {
    failure.value = true
    message.value = isApiError(body) ? `${body.code} · ${body.detail}` : '未收到可绘制的规划结果。'
  }
}

function followTask(path: string, started: number | null) {
  events?.close()
  const source = new EventSource(`${path}/events`)
  events = source
  busy.value = true
  message.value = '任务已受理，正在规划…'
  const receive = (event: MessageEvent<string>) => {
    if (events !== source) return
    http.value = 'SSE'
    let data: unknown
    try { data = JSON.parse(event.data) } catch { /* Handle malformed terminal data. */ }
    finishTask(data, started)
  }
  source.addEventListener('completed', receive)
  source.addEventListener('failed', receive)
  source.onopen = () => {
    if (events === source) message.value = '任务正在规划…'
  }
  source.onerror = async () => {
    if (events !== source) return
    if (source.readyState !== EventSource.CLOSED) {
      message.value = '连接中断，正在重新订阅规划结果…'
      return
    }
    try {
      // EventSource does not expose HTTP errors. Query the resource once to recover a retained result.
      const result = await callApi(path)
      if (events !== source) return
      if (!result.ok) {
        http.value = `HTTP ${result.status}`
        finishTask(result.body, started)
        return
      }
      const response = result.body as { data?: { status?: string; result?: unknown; error?: unknown } }
      const job = response?.data
      if (job?.status === 'completed' || job?.status === 'failed') {
        http.value = `HTTP ${result.status}`
        finishTask(job.result ?? job.error, started)
        return
      }
    } catch { /* A failed transport is reported below. */ }
    if (events === source) {
      finishTask(undefined, started)
      message.value = '无法连接规划结果事件流。刷新页面可重新订阅该任务。'
    }
  }
}

function clearResult() {
  try { sessionStorage.removeItem(taskKey) } catch { /* Storage is optional. */ }
  route.value = null
  http.value = message.value = requestId.value = ''
  elapsed.value = null
  failure.value = false
  compatibilityUsed.value = false
}

function setInput(point: Endpoint) {
  if (!picking.value || busy.value) return
  form[picking.value].lon = Number(point.lon.toFixed(8))
  form[picking.value].lat = Number(point.lat.toFixed(8))
  picking.value = null
  clearResult()
}

function reset() {
  Object.assign(form, initialForm())
  picking.value = null
  clearResult()
}

async function submit() {
  if (busy.value) return
  clearResult()
  picking.value = null
  if (!start.value || !end.value) {
    failure.value = true
    message.value = '请填写合法的起终点经纬度，或在地图上选点。'
    return
  }
  const request: PlanRequest = { start: start.value, end: end.value, mode: form.mode }
  for (const key of ['clearance', 'cruise_ellipsoid_height', 'max_cruise_height'] as const) {
    const value = form[key]
    if (value === '') continue
    if (!Number.isFinite(value) || (key !== 'cruise_ellipsoid_height' && value <= 0)) {
      failure.value = true
      message.value = '净空和最大巡航真高必须大于零，高度必须是有效数字。'
      return
    }
    request[key] = value
  }
  busy.value = true
  const started = Date.now()
  message.value = '正在提交规划任务…'
  try {
    const result = await callApi('/v1/routes/plan', {
      method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(request),
    })
    http.value = `HTTP ${result.status}`
    requestId.value = result.requestId ?? ''
    if (result.status === 202 && taskPath(result.location)) {
      saveTask(result.location)
      followTask(result.location, started)
    } else {
      finishTask(result.body, started)
    }
  } catch {
    failure.value = true
    busy.value = false
    message.value = '无法连接规划接口，请检查 Rust 服务。'
  }
}

onMounted(() => {
  void checkReadiness()
  try {
    const saved = JSON.parse(sessionStorage.getItem(taskKey) ?? 'null')
    if (!saved || !taskPath(saved.path)) return
    Object.assign(form, saved.form)
    requestId.value = saved.requestId ?? ''
    http.value = 'HTTP 202'
    followTask(saved.path, null)
  } catch { /* Ignore unavailable or invalid saved state. */ }
})
onBeforeUnmount(() => {
  events?.close()
  events = undefined
})

</script>

<template>
  <main class="workspace">
    <aside class="console">
      <header>
        <p class="eyebrow">UAV PLANNER / 调试台</p>
        <h1>无人机航线调试</h1>
        <p class="hint"><code>POST /v1/routes/plan</code> · <a href="/docs/">Swagger 文档</a></p>
      </header>
      <div class="ready-row">
        <span role="status" :class="['pill', ready ? 'ok' : 'warn']">{{ mapStatus }}</span>
        <button type="button" @click="checkReadiness">重新检查</button>
      </div>
      <form class="section" @submit.prevent="submit" @input="clearResult">
        <div class="section-head">
          <h2>规划参数</h2>
          <button type="button" :disabled="busy" @click="reset">恢复预置参数</button>
        </div>
        <fieldset v-for="key in pointKeys" :key="key" :disabled="busy">
          <legend>{{ pointNames[key] }}</legend>
          <button class="map-pick" type="button" :aria-pressed="picking === key" @click="picking = picking === key ? null : key">地图选{{ pointNames[key] }}</button>
          <div class="field-grid">
            <label>经度
              <input v-model.number="form[key].lon" type="number" step="any" min="-180" max="180" required>
            </label>
            <label>纬度
              <input v-model.number="form[key].lat" type="number" step="any" min="-90" max="90" required>
            </label>
            <label class="wide">{{ key === 'start' ? '首航点椭球高' : '悬停椭球高' }}（米，可选）
              <input v-model.number="form[key].ellipsoid_height" type="number" step="any"  :placeholder="key === 'start' ? '留空采用巡航高度' : '留空自动确定'">
            </label>
          </div>
        </fieldset>
        <fieldset :disabled="busy">
          <legend>规划约束</legend>
          <label class="mode-select">规划模式
            <select v-model="form.mode">
              <option value="strict">严格模式</option>
              <option value="compatible">兼容模式</option>
            </select>
          </label>
          <p v-if="form.mode === 'compatible'" class="warning-text">缺测时允许返回未完成地图校验的路线。</p>

          <div class="field-grid">
            <label>最小净空（米）
              <input v-model.number="form.clearance" type="number" step="any" placeholder="默认 1">
            </label>
            <label>最大巡航真高（米）
              <input v-model.number="form.max_cruise_height" type="number" step="any" placeholder="默认 120">
            </label>
            <label class="wide">巡航椭球高（米，可选）
              <input v-model.number="form.cruise_ellipsoid_height" type="number" step="any" placeholder="留空自动选择">
            </label>
          </div>
        </fieldset>
        <button class="primary" type="submit" :disabled="busy">{{ busy ? '正在规划…' : '发送规划请求' }}</button>
      </form>
      <section class="section">
        <h2>规划结果</h2>
        <div v-if="http" class="result-line" role="status">
          <strong>{{ http }}</strong><span v-if="elapsed !== null">{{ elapsed }} ms</span>
        </div>
        <p :class="failure || compatibilityUsed ? 'warning-text' : ''" role="status">{{ message || '尚未规划' }}</p>
        <p v-if="requestId" class="hint">请求编号：{{ requestId }}</p>
        <dl v-if="route" class="stats">
          <div><dt>航点数量</dt><dd>{{ route.waypoints.length }}</dd></div>
          <div><dt>首航点椭球高</dt><dd>{{ route.waypoints[0].ellipsoid_height.toFixed(2) }} m</dd></div>
          <div><dt>接管点椭球高</dt><dd>{{ route.waypoints[route.waypoints.length - 1].ellipsoid_height.toFixed(2) }} m</dd></div>
        </dl>
      </section>
    </aside>
    <Suspense>
      <CesiumMap :start="start" :end="end" :route="route" :picking="picking" @picked="setInput" />
      <template #fallback><p class="map-loading">正在加载 Cesium…</p></template>
    </Suspense>
  </main>
</template>
