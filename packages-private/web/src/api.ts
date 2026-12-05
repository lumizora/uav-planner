export interface Endpoint {
  lon: number
  lat: number
  ellipsoid_height?: number
}

export interface PlanRequest {
  start: Endpoint
  end: Endpoint
  clearance?: number
  cruise_ellipsoid_height?: number
  max_cruise_height?: number
  mode?: 'strict' | 'compatible'
}

export type Position = [lon: number, lat: number, ellipsoidHeight: number]
export interface Waypoint extends Endpoint {
  ellipsoid_height: number
}

export interface PlanResult {
  waypoints: Waypoint[]
}

export interface ApiResponse<T> {
  data: T
}

export interface PlanResponse extends ApiResponse<PlanResult> {
  meta: { planning_mode: 'strict' | 'compatible' }
}

export interface ProblemDetails {
  type: string
  title: string
  status: number
  detail: string
  code: string
}

export function sampleRequest(): PlanRequest {
  return {
    start: { lon: 118.25007835663733, lat: 35.17222870987046 },
    end: { lon: 118.25018814807284, lat: 35.17222757663472 },
    clearance: 1,
  }
}

export async function callApi(path: string, init?: RequestInit) {
  const start = performance.now()
  const response = await fetch(path, { ...init, cache: 'no-store' })
  const text = await response.text()
  let body: unknown = text
  try { body = JSON.parse(text) } catch { /* Preserve non-JSON errors for debugging. */ }
  return { ok: response.ok, status: response.status, elapsed: Math.round(performance.now() - start), requestId: response.headers.get('x-request-id'), location: response.headers.get('location'), body }
}

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function isPlanResult(value: unknown): value is PlanResult {
  return isObject(value) && Array.isArray(value.waypoints) && value.waypoints.length > 0 &&
    value.waypoints.every((point) => isObject(point) &&
      Number.isFinite(point.lon) && Number.isFinite(point.lat) && Number.isFinite(point.ellipsoid_height))
}

export function isPlanResponse(value: unknown): value is PlanResponse {
  return isObject(value) && isPlanResult(value.data) && isObject(value.meta) &&
    (value.meta.planning_mode === 'strict' || value.meta.planning_mode === 'compatible')
}

export function isApiError(value: unknown): value is ProblemDetails {
  return isObject(value) && typeof value.type === 'string' && typeof value.title === 'string' &&
    typeof value.status === 'number' && typeof value.code === 'string' && typeof value.detail === 'string'
}

export type Bounds = [west: number, south: number, east: number, north: number]
export type Footprint = [lon: number, lat: number][]
export interface CoverageLayer {
  extent: Bounds
  outlines: Footprint[]
  truncated: boolean
}
export interface Coverage {
  dem: CoverageLayer
  dsm: CoverageLayer
}


export function isCoverageResponse(value: unknown): value is ApiResponse<Coverage> {
  if (!isObject(value) || !isObject(value.data)) return false
  const { dem, dsm } = value.data
  return [dem, dsm].every((layer) =>
    isObject(layer) && Array.isArray(layer.extent) && layer.extent.length === 4 &&
    layer.extent.every(Number.isFinite) && Array.isArray(layer.outlines) &&
    typeof layer.truncated === 'boolean')
}
