<script setup lang="ts">
import { onMounted, onBeforeUnmount, ref, watch } from 'vue'
import {
  ArcType, Cartesian2, Cartesian3, Cartographic, CesiumTerrainProvider, Color, CustomDataSource, EllipsoidTerrainProvider,
  GridImageryProvider, HeightReference, HorizontalOrigin, IonResource, PolygonHierarchy, Rectangle,
  LabelStyle, Math as CesiumMath, ScreenSpaceEventHandler, ScreenSpaceEventType, Viewer,
} from 'cesium'
import 'cesium/Build/Cesium/Widgets/widgets.css'
import { callApi, isCoverageResponse, type Coverage, type Endpoint, type PlanResult, type Position } from './api'

const props = defineProps<{
  start: Endpoint | null
  end: Endpoint | null
  route: PlanResult | null
  picking: 'start' | 'end' | null
}>()

const emit = defineEmits<{ picked: [point: Endpoint] }>()
const map = ref<HTMLDivElement>()
const error = ref('')
let viewer: Viewer | undefined
let handler: ScreenSpaceEventHandler | undefined
const colors = { departure: Color.DEEPSKYBLUE, transit: Color.GOLD, hover: Color.LAWNGREEN }

const coverage = ref<Coverage | null>(null)
const coverageStatus = ref('正在读取瓦片覆盖…')
const showDem = ref(true)
const showDsm = ref(true)
const outlines = {
  dem: new CustomDataSource('DEM 覆盖'),
  dsm: new CustomDataSource('DSM 覆盖'),
}
let coverageRequest: AbortController | undefined
const token = ref('')
const showTerrain = ref(false)
const terrainBusy = ref(false)
const terrainEnabled = ref(false)
const terrainStatus = ref('')
let removeTerrainListener: (() => void) | undefined

async function loadOutlines(initial = false) {
  if (!viewer) return
  const view = viewer.camera.computeViewRectangle()
  const bounds = !initial && view && view.west < view.east && view.width < Math.PI
    ? [view.west, view.south, view.east, view.north].map(CesiumMath.toDegrees).map((v) => v.toFixed(7))
    : null
  coverageRequest?.abort()
  const request = new AbortController()
  coverageRequest = request
  try {
    const path = bounds ? `/v1/map/coverage?bbox=${bounds.join(',')}` : '/v1/map/coverage'
    const result = await callApi(path, { signal: request.signal })
    if (request.signal.aborted || !viewer) return
    if (!result.ok || !isCoverageResponse(result.body)) throw new Error(`HTTP ${result.status}`)
    const { data } = result.body
    for (const name of ['dem','dsm'] as const) {
      const source = outlines[name]
      const color = name === 'dem' ? Color.AQUA : Color.MEDIUMPURPLE
      source.entities.removeAll()
      for (const ring of data[name].outlines) {
        const positions = ring.map(([lon,lat]) => Cartesian3.fromDegrees(lon,lat))
        source.entities.add({
          polygon: { hierarchy: new PolygonHierarchy(positions.slice(0,-1)), material: color.withAlpha(name === 'dem' ? 0.11 : 0.32), heightReference: HeightReference.CLAMP_TO_GROUND },
          polyline: { positions, width: name === 'dem' ? 2 : 3, material: color, clampToGround: true },
          name: source.name,
        })
      }
    }
    coverage.value = data
    coverageStatus.value = `当前范围：DEM ${data.dem.outlines.length} 块 · DSM ${data.dsm.outlines.length} 块`
    if (data.dem.truncated || data.dsm.truncated) coverageStatus.value += ' · 放大查看更多'
    if (initial) locateCoverage('dsm')
    viewer.scene.requestRender()
  } catch {
    if (!request.signal.aborted) coverageStatus.value = '覆盖轮廓加载失败，请检查地图索引和 API。'
  }
}

function locateCoverage(layer: 'dem' | 'dsm') {
  const extent = coverage.value?.[layer].extent
  if (extent) viewer?.camera.flyTo({ destination: Rectangle.fromDegrees(...extent) })
}

async function loadTerrain() {
  const target = viewer
  if (!target || terrainBusy.value) return
  if (!token.value.trim()) {
    terrainStatus.value = '请输入可访问 Cesium World Terrain 的 ion 访问令牌。'
    return
  }
  terrainBusy.value = true
  terrainStatus.value = '正在加载 Cesium World Terrain…'
  try {
    const resource = await IonResource.fromAssetId(1, { accessToken: token.value.trim() })
    const provider = await CesiumTerrainProvider.fromUrl(resource, { requestVertexNormals: true })
    if (target.isDestroyed()) return
    removeTerrainListener?.()
    removeTerrainListener = provider.errorEvent.addEventListener(() => {
      terrainStatus.value = '部分地形瓦片加载失败，请检查网络或令牌权限。'
    })
    target.terrainProvider = provider
    target.scene.requestRender()
    terrainEnabled.value = true
    terrainStatus.value = 'Cesium World Terrain 已开启，仅作背景。'
  } catch {
    terrainStatus.value = '地形加载失败，请检查 ion 令牌、资产权限和网络。'
  } finally { terrainBusy.value = false }
}

function disableTerrain() {
  if (!viewer || terrainBusy.value) return
  removeTerrainListener?.()
  removeTerrainListener = undefined
  viewer.terrainProvider = new EllipsoidTerrainProvider()
  viewer.scene.requestRender()
  terrainEnabled.value = false
  terrainStatus.value = '已切换回椭球背景。'
}

function toCartesian(point: Position) {
  return Cartesian3.fromDegrees(...point)
}

function marker(target: Viewer, name: string, position: Position, color: Color, onSurface: boolean) {
  const heightReference = onSurface ? HeightReference.CLAMP_TO_TERRAIN : HeightReference.NONE
  target.entities.add({
    name,
    position: toCartesian(position),
    point: {
      pixelSize: 10, color, outlineColor: Color.BLACK, outlineWidth: 2,
      heightReference, disableDepthTestDistance: onSurface ? 1500 : 0,
    },
    label: {
      text: name, font: '14px sans-serif', fillColor: Color.WHITE, outlineColor: Color.BLACK,
      style: LabelStyle.FILL_AND_OUTLINE, outlineWidth: 3,
      horizontalOrigin: HorizontalOrigin.LEFT, pixelOffset: new Cartesian2(9, onSurface ? 10 : -10),
      heightReference, disableDepthTestDistance: onSurface ? 1500 : 0,
    },
  })
}

function groundMarker(target: Viewer, name: string, point: Endpoint, color: Color) {
  // The form height describes airborne flight, not the location of the ground pin.
  marker(target, name, [point.lon, point.lat, 0], color, true)
}

function placeMarkers() {
  const target = viewer
  if (!target) return
  target.entities.removeAll()
  if (props.start) groundMarker(target, '地面起点', props.start, colors.departure)
  if (props.end) groundMarker(target, '地面终点', props.end, colors.hover)
  if (props.route) {
    const positions = props.route.waypoints.map(({ lon, lat, ellipsoid_height }): Position => [lon, lat, ellipsoid_height])
    if (positions.length > 1) {
      target.entities.add({
        name: '规划航线',
        polyline: { positions: positions.map(toCartesian), width: 4, material: colors.transit, arcType: ArcType.NONE },
      })
      marker(target, '首航点', positions[0], colors.departure, false)
    }
    marker(target, '悬停接管点', positions[positions.length - 1], colors.hover, false)
    void target.zoomTo(target.entities)
  }
}

function locate() {
  if (!viewer) return
  if (props.route) {
    void viewer.zoomTo(viewer.entities)
    return
  }
  const point = props.start ?? props.end
  viewer.camera.flyTo({ destination: Cartesian3.fromDegrees(point?.lon ?? 118.25013, point?.lat ?? 35.17223, 700) })
}

onMounted(() => {
  if (!map.value) return
  try {
    viewer = new Viewer(map.value, {
      baseLayer: false, baseLayerPicker: false, animation: false, timeline: false, geocoder: false,
      sceneModePicker: false, navigationHelpButton: false, selectionIndicator: false, infoBox: false,
      requestRenderMode: true,
    })
    viewer.scene.globe.depthTestAgainstTerrain = true
    viewer.imageryLayers.addImageryProvider(new GridImageryProvider({}))
    void viewer.dataSources.add(outlines.dem)
    void viewer.dataSources.add(outlines.dsm)
    viewer.camera.moveEnd.addEventListener(() => { if (coverage.value) void loadOutlines() })
    void loadOutlines(true)
    viewer.camera.setView({ destination: Cartesian3.fromDegrees(118.25013, 35.17223, 700) })
    handler = new ScreenSpaceEventHandler(viewer.scene.canvas)
    handler.setInputAction(({ position }: { position: Cartesian2 }) => {
      if (!viewer || !props.picking) return
      const ray = viewer.camera.getPickRay(position)
      const hit = ray && viewer.scene.globe.pick(ray, viewer.scene)
      if (!hit) return
      const point = Cartographic.fromCartesian(hit)
      emit('picked', { lon: CesiumMath.toDegrees(point.longitude), lat: CesiumMath.toDegrees(point.latitude) })
    }, ScreenSpaceEventType.LEFT_CLICK)
    placeMarkers()
  } catch (cause) {
    error.value = '无法初始化 Cesium 三维视图，请检查浏览器的 WebGL 支持。接口仍可正常调试。'
    console.error(cause)
  }
})

watch(() => [props.start, props.end, props.route], placeMarkers)
watch([showDem,showDsm], ([dem,dsm]) => {
  outlines.dem.show = dem
  outlines.dsm.show = dsm
  viewer?.scene.requestRender()
})
onBeforeUnmount(() => {
  coverageRequest?.abort()
  removeTerrainListener?.()
  handler?.destroy()
  viewer?.destroy()
})
</script>

<template>
  <section class="map-panel" aria-label="Cesium 航线视图">
    <div ref="map" class="cesium-map"></div>
    <div class="map-toolbar">
      <button type="button" @click="locate">定位任务</button>
      <button type="button" :disabled="!coverage" @click="locateCoverage('dsm')">定位 DSM</button>
      <button type="button" :disabled="!coverage" @click="locateCoverage('dem')">查看 DEM</button>
      <button type="button" :aria-expanded="showTerrain" @click="showTerrain = !showTerrain">
        <span aria-hidden="true">⛰ </span>ion 地形
      </button>
      <span v-if="picking" class="pick-hint">点击地图选取{{ picking === 'start' ? '起点' : '终点' }}经纬度</span>
    </div>
    <div v-if="showTerrain" class="terrain-panel">
      <label for="ion-token">Cesium ion 访问令牌</label>
      <input id="ion-token" v-model="token" type="password" autocomplete="off" spellcheck="false" placeholder="仅本页使用，不保存">
      <div class="picker-row">
        <button type="button" :disabled="terrainBusy" @click="loadTerrain">{{ terrainBusy ? '加载中…' : '加载地形' }}</button>
        <button v-if="terrainEnabled" type="button" :disabled="terrainBusy" @click="disableTerrain">关闭地形</button>
      </div>
      <p v-if="terrainStatus" class="hint" role="status">{{ terrainStatus }}</p>
    </div>
    <p v-if="error" class="map-error" role="alert">{{ error }}</p>
    <div class="map-legend">
      <label class="leg-dem"><input v-model="showDem" type="checkbox"> DEM 覆盖</label>
      <label class="leg-dsm"><input v-model="showDsm" type="checkbox"> DSM 覆盖</label>
      <span class="leg-departure">首航点</span>
      <span class="leg-transit">规划航线</span>
      <span class="leg-hover">悬停 / 接管</span>
      <small>{{ coverageStatus }}<br>轮廓内可能有缺测像元 · 地面选点贴地，空中航点用椭球高</small>
    </div>
  </section>
</template>
