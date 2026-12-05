use crate::{
    Issue, LonLat, Result,
    planner::{AirMission, Mission, plan_air},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Query, State, rejection::QueryRejection},
    http::{StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use gdal::spatial_ref::{AxisMappingStrategy, CoordTransform, SpatialRef};
use serde::{Deserialize, Serialize};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
use utoipa::{OpenApi, ToSchema};
use utoipa_swagger_ui::SwaggerUi;

mod jobs;

#[derive(Clone)]
struct AppState {
    settings: Settings,
    jobs: jobs::Jobs,
}

#[derive(Clone)]
pub struct Settings {
    pub dem: PathBuf,
    pub dsm: PathBuf,
    pub default_cruise: f64,
    pub max_cruise_height: f64,
    pub horizontal_margin: f64,
    pub search_padding: f64,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
/// 航线端点：经纬度必填，椭球高可选。
struct Endpoint {
    /// WGS 84 经度，单位为十进制度。
    #[schema(minimum = -180, maximum = 180)]
    lon: f64,
    /// WGS 84 纬度，单位为十进制度。
    #[schema(minimum = -90, maximum = 90)]
    lat: f64,
    /// WGS 84 椭球高，单位为米。省略时根据 DSM 和净空要求计算。
    #[serde(default, deserialize_with = "present_number")]
    #[schema(value_type = f64)]
    ellipsoid_height: Option<f64>,
}

fn present_number<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> std::result::Result<Option<f64>, D::Error> {
    f64::deserialize(input).map(Some)
}

impl Endpoint {
    fn coordinate(&self) -> LonLat {
        LonLat {
            lon_deg: self.lon,
            lat_deg: self.lat,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum PlanningMode {
    /// 要求整个走廊具备地图数据。
    #[default]
    Strict,
    /// 数据不足时，可跳过缺测像元对应的检查；不跳过已知障碍或限高。
    Compatible,
}

#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
/// 从空中接入点飞到目标点的规划请求。
struct PlanRequest {
    /// 参考起飞点的水平位置。可选填首航点椭球高，省略则采用巡航椭球高。
    start: Endpoint,
    /// 目标悬停点，可选填悬停椭球高。
    end: Endpoint,
    /// 相对 DSM 顶面的最小垂直净空，单位为米。默认 1 米，必须大于零。
    #[schema(default = 1, exclusive_minimum = 0)]
    #[serde(default = "default_clearance")]
    clearance: f64,
    /// 固定巡航的 WGS 84 椭球高，单位为米。省略时由服务选择；填写后不自动调整。
    #[serde(default, deserialize_with = "present_number")]
    #[schema(value_type = f64)]
    cruise_ellipsoid_height: Option<f64>,
    /// 全程最大离地真高，单位为米，默认 120 米。仍须遵守服务端更严格的限制。
    #[schema(default = 120, exclusive_minimum = 0)]
    #[serde(default = "default_ceiling")]
    max_cruise_height: f64,
    /// 默认 strict。compatible 只在数据不足时降级。
    #[serde(default)]
    mode: PlanningMode,
}

fn default_clearance() -> f64 {
    1.0
}
fn default_ceiling() -> f64 {
    120.0
}

#[derive(Clone, Serialize, ToSchema, PartialEq, Debug)]
struct Waypoint {
    /// WGS 84 经度，单位为十进制度。
    lon: f64,
    /// WGS 84 纬度，单位为十进制度。
    lat: f64,
    /// WGS 84 椭球高，单位为米。
    ellipsoid_height: f64,
}

#[derive(Clone, Serialize, ToSchema)]
struct PlanResult {
    /// 按执行顺序排列。首点为飞入目标，末点为悬停接管点。
    waypoints: Vec<Waypoint>,
    #[serde(skip)]
    #[schema(ignore)]
    compatible: bool,
}

#[derive(Clone, Serialize, ToSchema)]
struct PlanResponse {
    /// 规划结果。
    data: PlanResult,
    /// 本次规划的实际执行模式。
    meta: PlanMeta,
}

#[derive(Clone, Serialize, ToSchema)]
struct PlanMeta {
    /// 实际使用的模式；只有因地图缺测降级才为 compatible。
    planning_mode: PlanningMode,
}

#[derive(Serialize, ToSchema)]
struct CoverageResponse {
    /// DEM 和 DSM 的覆盖数据。
    data: crate::coverage::Coverage,
}

#[derive(Clone, Serialize, ToSchema)]
struct ProblemDetails {
    /// 错误类型的稳定 URI 标识。
    #[serde(rename = "type")]
    kind: String,
    /// 错误类型的简短描述。
    title: &'static str,
    /// 与 HTTP 响应一致的状态码。
    status: u16,
    /// 本次请求失败的原因。
    detail: &'static str,
    /// 稳定的业务错误码，客户端可据此处理。
    code: &'static str,
}

#[derive(Serialize, ToSchema)]
struct Health {
    /// 正常时返回 ok。
    status: &'static str,
}

#[derive(Serialize, ToSchema)]
struct ErrorDetail {
    /// 稳定的错误码，供客户端判断失败原因。
    code: &'static str,
    /// 简体中文错误说明，供用户阅读。
    message: &'static str,
}

#[derive(Serialize, ToSchema)]
struct ApiError {
    /// 请求编号，用于排查问题。
    request_id: String,
    /// 请求失败原因。
    error: ErrorDetail,
}

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

fn request_id() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    format!(
        "{}-{}",
        now.as_millis(),
        NEXT_REQUEST.fetch_add(1, Ordering::Relaxed)
    )
}

fn failure(
    request_id: String,
    status: StatusCode,
    code: &'static str,
    message: &'static str,
) -> Response {
    (
        status,
        Json(ApiError {
            request_id,
            error: ErrorDetail { code, message },
        }),
    )
        .into_response()
}

fn problem_body(status: StatusCode, code: &'static str, detail: &'static str) -> ProblemDetails {
    let title = match code {
        "INVALID_REQUEST" => "请求无效",
        "UNSUPPORTED_MEDIA_TYPE" => "不支持的媒体类型",
        "ENDPOINT_OUTSIDE_DEM" => "端点超出 DEM 覆盖",
        "ENDPOINT_DEM_NODATA" => "端点缺少 DEM 高程",
        "DATA_INSUFFICIENT" => "地图数据不足",
        "START_CLEARANCE_INSUFFICIENT" => "接入净空不足",
        "HOVER_CLEARANCE_INSUFFICIENT" => "悬停净空不足",
        "ALTITUDE_LIMIT_EXCEEDED" => "超过真高上限",
        "CRUISE_HEIGHT_CONFLICT" => "巡航高度冲突",
        "NO_ROUTE_WITHIN_WINDOW" => "未找到路线",
        "SEARCH_BUDGET_EXCEEDED" => "规划预算已耗尽",
        "MAP_UNAVAILABLE" => "地图不可用",
        "NOT_FOUND" => "接口不存在",
        "JOB_NOT_FOUND" => "任务不存在",
        "METHOD_NOT_ALLOWED" => "不支持的请求方法",
        _ => "服务内部错误",
    };
    ProblemDetails {
        kind: format!(
            "urn:uav-planner:problem:{}",
            code.to_ascii_lowercase().replace('_', "-")
        ),
        title,
        status: status.as_u16(),
        detail,
        code,
    }
}

fn problem(id: &str, status: StatusCode, code: &'static str, detail: &'static str) -> Response {
    let mut response = (
        status,
        [("x-request-id", id)],
        Json(problem_body(status, code, detail)),
    )
        .into_response();
    response.headers_mut().insert(
        CONTENT_TYPE,
        "application/problem+json"
            .parse()
            .expect("static media type"),
    );
    response
}

/// 检查服务是否存活。
#[utoipa::path(get, path="/healthz", tag="服务检查", responses((status=200, description="服务正常运行", body=Health)))]
async fn health() -> Json<Health> {
    Json(Health { status: "ok" })
}

/// 检查规划所需的地图和地面高程数据是否可用。
#[utoipa::path(get, path="/readyz", tag="服务检查", responses((status=200, description="规划数据已就绪", body=Health), (status=503, description="规划数据未就绪", body=ApiError)))]
async fn ready(
    State(AppState {
        settings: config, ..
    }): State<AppState>,
) -> Response {
    let ready = tokio::task::spawn_blocking(move || {
        crate::planner::web_data_ready(&config.dem, &config.dsm)
            .map_err(|_| "DEM 或 DSM 不可用，或高程基准不一致")
    })
    .await
    .unwrap_or(Err("规划数据检查失败"));
    match ready {
        Ok(()) => health().await.into_response(),
        Err(message) => failure(
            request_id(),
            StatusCode::SERVICE_UNAVAILABLE,
            "MAP_UNAVAILABLE",
            message,
        ),
    }
}

#[derive(Deserialize)]
struct CoverageQuery {
    bbox: Option<String>,
}

/// 查询 DEM 和 DSM 的瓦片覆盖，可用于地图选点。
///
/// 返回瓦片外轮廓而非逐像元有效区。缩小查询范围可避免达到单层轮廓上限。
#[utoipa::path(get, path="/v1/map/coverage",tag="地图覆盖",
  params(("bbox" = Option<String>, Query, description="可选视口：西,南,东,北，单位为十进制度")),
  responses((status=200,description="DEM 和 DSM 覆盖轮廓",body=CoverageResponse,headers(("X-Request-Id" = String, description="请求编号"))),
    (status=400,description="视口坐标无效",body=ProblemDetails, content_type="application/problem+json", headers(("X-Request-Id" = String, description="请求编号"))),
    (status=503,description="地图索引不可用",body=ProblemDetails, content_type="application/problem+json", headers(("X-Request-Id" = String, description="请求编号"))),
    (status=500,description="服务内部错误",body=ProblemDetails, content_type="application/problem+json", headers(("X-Request-Id" = String, description="请求编号")))))]
async fn coverage(
    State(AppState {
        settings: config, ..
    }): State<AppState>,
    query: std::result::Result<Query<CoverageQuery>, QueryRejection>,
) -> Response {
    let id = request_id();
    let bounds = query.ok().and_then(|Query(query)| {
        query
            .bbox
            .as_deref()
            .map(crate::coverage::parse_bounds)
            .transpose()
            .ok()
    });
    let Some(bounds) = bounds else {
        return problem(
            &id,
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "地图视口参数不合法",
        );
    };
    match tokio::task::spawn_blocking(move || {
        crate::coverage::load(&config.dem, &config.dsm, bounds).ok()
    })
    .await
    {
        Ok(Some(data)) => (
            [("x-request-id", id.as_str())],
            Json(CoverageResponse { data }),
        )
            .into_response(),
        Ok(None) => problem(
            &id,
            StatusCode::SERVICE_UNAVAILABLE,
            "MAP_UNAVAILABLE",
            "覆盖索引不可用",
        ),
        Err(_) => problem(
            &id,
            StatusCode::INTERNAL_SERVER_ERROR,
            "INTERNAL_ERROR",
            "覆盖查询任务未能完成",
        ),
    }
}

fn classify(error: &(dyn std::error::Error + 'static)) -> (StatusCode, &'static str, &'static str) {
    let err = error.downcast_ref::<Issue>().map(|issue| issue.code);
    let (code, message) = match err {
        Some("INVALID_REQUEST") => {
            return (
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "坐标或规划参数不合法",
            );
        }
        Some("ENDPOINT_OUTSIDE_DEM") => ("ENDPOINT_OUTSIDE_DEM", "至少一个端点超出 DEM 覆盖范围"),
        Some("ENDPOINT_DEM_NODATA") => ("ENDPOINT_DEM_NODATA", "至少一个端点没有有效的 DEM 高程"),
        Some("START_CLEARANCE_INSUFFICIENT") => {
            ("START_CLEARANCE_INSUFFICIENT", "接入点高度不满足净空要求")
        }
        Some("HOVER_CLEARANCE_INSUFFICIENT") => {
            ("HOVER_CLEARANCE_INSUFFICIENT", "悬停点高度不满足净空要求")
        }
        Some("DATA_INSUFFICIENT") => ("DATA_INSUFFICIENT", "数据不足，无法校验地图净空或离地真高"),
        Some("ALTITUDE_LIMIT_EXCEEDED") => ("ALTITUDE_LIMIT_EXCEEDED", "航线超过离地真高上限"),
        Some("CRUISE_HEIGHT_CONFLICT") => (
            "CRUISE_HEIGHT_CONFLICT",
            "指定巡航高度低于接入高度或悬停高度",
        ),
        Some("NO_ROUTE_WITHIN_WINDOW") => (
            "NO_ROUTE_WITHIN_WINDOW",
            "在已检查的高度和搜索窗口内未找到路线",
        ),
        Some("SEARCH_BUDGET_EXCEEDED") => ("SEARCH_BUDGET_EXCEEDED", "已达到本次规划的搜索预算"),
        Some("INTERNAL_ERROR") => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "航线复核发生内部错误",
            );
        }
        _ => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "MAP_UNAVAILABLE",
                "地图数据或规划配置不可用",
            );
        }
    };
    (StatusCode::UNPROCESSABLE_ENTITY, code, message)
}

fn validate_plan(input: &PlanRequest) -> Result<[LonLat; 2]> {
    let start = input.start.coordinate();
    let end = input.end.coordinate();
    if start.check().is_err()
        || end.check().is_err()
        || [input.clearance, input.max_cruise_height]
            .into_iter()
            .any(|x| !x.is_finite() || x <= 0.0)
    {
        return Err(Issue::new("INVALID_REQUEST", "坐标或规划参数不合法").into());
    }
    Ok([start, end])
}

fn execute(config: &Settings, input: PlanRequest, request_id: String) -> Result<PlanResult> {
    let [start, end] = validate_plan(&input)?;
    let run = |allow_unknown| {
        plan_air(
            &config.dem,
            &config.dsm,
            start,
            end,
            Mission {
                datum: "EPSG:4979".into(),
                altitude_m: config.default_cruise,
                clearance_m: input.clearance,
                horizontal_margin_m: config.horizontal_margin,
                search_padding_m: config.search_padding,
                exclusion_rectangles: vec![],
            },
            AirMission {
                endpoint_heights: [input.start.ellipsoid_height, input.end.ellipsoid_height],
                requested_cruise: input.cruise_ellipsoid_height,
                max_agl: input.max_cruise_height.min(config.max_cruise_height),
                allow_unknown,
            },
        )
    };
    let (route, compatible) = match run(false) {
        Err(error)
            if input.mode == PlanningMode::Compatible
                && error
                    .downcast_ref::<Issue>()
                    .is_some_and(|issue| issue.code == "DATA_INSUFFICIENT") =>
        {
            (run(true)?, true)
        }
        strict => (strict?, false),
    };
    let [start_height, end_height] = route
        .endpoint_heights
        .ok_or(Issue::new("INTERNAL_ERROR", "Missing checked heights"))?;
    let altitude = route.altitude_m;
    let mut utm = SpatialRef::from_epsg(32650)?;
    let mut wgs = SpatialRef::from_epsg(4326)?;
    utm.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
    wgs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
    let (mut x, mut y): (Vec<_>, Vec<_>) =
        route.waypoints_utm.into_iter().map(|[x, y]| (x, y)).unzip();
    CoordTransform::new(&utm, &wgs)?.transform_coords(&mut x, &mut y, &mut [])?;
    let mut points: Vec<_> = x
        .into_iter()
        .zip(y)
        .map(|(lon, lat)| [lon, lat, altitude])
        .collect();
    points[0] = [start.lon_deg, start.lat_deg, altitude];
    let last = points.len() - 1;
    points[last] = [end.lon_deg, end.lat_deg, altitude];
    if input.start.ellipsoid_height.is_some() && start_height != altitude {
        points.insert(0, [start.lon_deg, start.lat_deg, start_height]);
    }
    if end_height != altitude {
        points.push([end.lon_deg, end.lat_deg, end_height]);
    }
    points.dedup();
    eprintln!(
        "request_id={request_id} cruise_height={altitude} cruise_minimum_clearance={} waypoints={}",
        route.minimum_map_clearance_m,
        points.len()
    );
    Ok(PlanResult {
        compatible,
        waypoints: points
            .into_iter()
            .map(|[lon, lat, ellipsoid_height]| Waypoint {
                lon,
                lat,
                ellipsoid_height,
            })
            .collect(),
    })
}

#[derive(OpenApi)]
#[openapi(
    info(
        title = "无人机航线规划 API",
        description = "提供离线航线规划、地图净空校验和服务状态查询。"
    ),
    paths(health, ready, jobs::submit, jobs::status, jobs::events, coverage)
)]
struct Docs;

fn router(config: Settings) -> Router {
    Router::new()
        .route("/healthz", get(health))
        .route("/readyz", get(ready))
        .nest(
            "/v1",
            Router::new()
                .route("/map/coverage", get(coverage))
                .route("/routes/plan", post(jobs::submit))
                .route("/routes/jobs/{id}", get(jobs::status))
                .route("/routes/jobs/{id}/events", get(jobs::events))
                .method_not_allowed_fallback(|| async {
                    problem(
                        &request_id(),
                        StatusCode::METHOD_NOT_ALLOWED,
                        "METHOD_NOT_ALLOWED",
                        "请检查接口支持的 HTTP 方法",
                    )
                })
                .fallback(|| async {
                    problem(
                        &request_id(),
                        StatusCode::NOT_FOUND,
                        "NOT_FOUND",
                        "请求的 API 路径不存在",
                    )
                }),
        )
        .with_state(AppState {
            settings: config,
            jobs: jobs::Jobs::default(),
        })
        .merge(SwaggerUi::new("/docs").url("/docs/spec", Docs::openapi()))
        .layer(DefaultBodyLimit::disable())
}

pub fn serve(bind: SocketAddr, config: Settings) -> Result<()> {
    if !config.default_cruise.is_finite()
        || !config.max_cruise_height.is_finite()
        || config.max_cruise_height <= 0.0
        || [config.horizontal_margin, config.search_padding]
            .iter()
            .any(|v| !v.is_finite() || *v < 0.0)
    {
        return Err("Invalid planning configuration".into());
    }
    crate::planner::web_data_ready(&config.dem, &config.dsm)?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let listener = tokio::net::TcpListener::bind(bind).await?;
            eprintln!(
                "Listening on http://{} (Swagger: /docs)",
                listener.local_addr()?
            );
            axum::serve(listener, router(config)).await?;
            Ok(())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const INPUT: &str = r#"{
      "start":{"lon":118.25007835663733,"lat":35.17222870987046},
      "end":{"lon":118.25018814807284,"lat":35.17222757663472,"ellipsoid_height":90}
    }"#;

    fn test_settings(dir: &std::path::Path) -> Settings {
        let dem = dir.join("dem.tif");
        let dsm = dir.join("dsm.tif");
        crate::test_raster(&dem, 4326, [117.0, 1.0, 0.0, 37.0, 0.0, -1.0], (3, 3), 48.0);
        let mut wgs = SpatialRef::from_epsg(4326).unwrap();
        wgs.set_axis_mapping_strategy(AxisMappingStrategy::TraditionalGisOrder);
        let utm = SpatialRef::from_epsg(32650).unwrap();
        let [mut x, mut y] = [[118.25013], [35.17223]];
        CoordTransform::new(&wgs, &utm)
            .unwrap()
            .transform_coords(&mut x, &mut y, &mut [])
            .unwrap();
        crate::test_raster(
            &dsm,
            32650,
            [x[0] - 48.0, 0.5, 0.0, y[0] + 24.0, 0.0, -0.5],
            (192, 144),
            50.0,
        );
        Settings {
            dem,
            dsm,
            default_cruise: 100.0,
            max_cruise_height: 120.0,
            horizontal_margin: 1.0,
            search_padding: 30.0,
        }
    }

    #[test]
    fn mission_validates_phases_and_limits() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_settings(dir.path());
        let plan = |config: &Settings, input| execute(config, input, "test".into());
        let code = |result: Result<PlanResult>| {
            let e = result.err().expect("planning expected to fail");
            classify(e.as_ref()).1
        };
        let request = || serde_json::from_str::<PlanRequest>(INPUT).unwrap();
        assert_eq!(request().clearance, 1.0);
        assert_eq!(request().max_cruise_height, 120.0);
        let mut outside = request();
        outside.end.lon = 120.0;
        outside.mode = PlanningMode::Compatible;
        assert_eq!(code(plan(&config, outside)), "ENDPOINT_OUTSIDE_DEM");

        let mut fixed = request();
        fixed.cruise_ellipsoid_height = Some(100.0);
        let response = plan(&config, fixed).unwrap();
        assert_eq!(response.waypoints.len(), 3);
        assert_eq!(response.waypoints[0].ellipsoid_height, 100.0);
        assert_eq!(response.waypoints[2].ellipsoid_height, 90.0);
        assert_eq!(response.waypoints[1].lon, response.waypoints[2].lon);
        assert_eq!(response.waypoints[1].lat, response.waypoints[2].lat);
        assert_ne!(response.waypoints[1], response.waypoints[2]);

        let mut departure = request();
        departure.cruise_ellipsoid_height = Some(100.0);
        departure.start.ellipsoid_height = Some(85.0);
        let departure = plan(&config, departure).unwrap();
        assert_eq!(departure.waypoints[0].ellipsoid_height, 85.0);
        assert_eq!(departure.waypoints[1].ellipsoid_height, 100.0);
        assert_eq!(departure.waypoints[0].lon, departure.waypoints[1].lon);
        assert_eq!(departure.waypoints[0].lat, departure.waypoints[1].lat);

        let direct = plan(&config, request()).unwrap();
        assert_eq!(direct.waypoints.len(), 2);
        assert!(direct.waypoints.iter().all(|p| p.ellipsoid_height == 90.0));
        let mut capped = request();
        capped.max_cruise_height = 1.0;
        assert_eq!(code(plan(&config, capped)), "ALTITUDE_LIMIT_EXCEEDED");
        let mut low = request();
        low.end.ellipsoid_height = Some(0.0);
        assert_eq!(code(plan(&config, low)), "HOVER_CLEARANCE_INSUFFICIENT");
        let mut near_edge = request();
        near_edge.end.lat = 35.1725;
        near_edge.end.ellipsoid_height = None;
        near_edge.cruise_ellipsoid_height = Some(100.0);
        assert_eq!(code(plan(&config, near_edge)), "DATA_INSUFFICIENT");
        let mut near_edge = request();
        near_edge.end.lat = 35.1725;
        near_edge.end.ellipsoid_height = None;
        near_edge.cruise_ellipsoid_height = Some(100.0);
        near_edge.mode = PlanningMode::Compatible;
        assert!(plan(&config, near_edge).unwrap().compatible);
        let mut conflict = request();
        conflict.cruise_ellipsoid_height = Some(80.0);
        assert_eq!(code(plan(&config, conflict)), "CRUISE_HEIGHT_CONFLICT");
    }

    #[tokio::test]
    async fn job_preflight_and_terminal_events_can_be_replayed() {
        use axum::{body::to_bytes, extract::Path, http::header};
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let state = AppState {
            settings: test_settings(dir.path()),
            jobs: jobs::Jobs::default(),
        };
        let mut outside = serde_json::from_str::<PlanRequest>(INPUT).unwrap();
        outside.end.lon = 120.0;
        let rejected = jobs::submit(State(state.clone()), Ok(Json(outside))).await;
        assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!rejected.headers().contains_key(header::LOCATION));

        for (height, event_name, status) in [
            (100.0, "event: completed", "completed"),
            (250.0, "event: failed", "failed"),
        ] {
            let mut input = serde_json::from_str::<PlanRequest>(INPUT).unwrap();
            input.cruise_ellipsoid_height = Some(height);
            let response = jobs::submit(State(state.clone()), Ok(Json(input))).await;
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let id = response.headers()[header::LOCATION]
                .to_str()
                .unwrap()
                .strip_prefix("/v1/routes/jobs/")
                .unwrap()
                .to_owned();
            let read_event = || async {
                let stream = jobs::events(State(state.clone()), Path(id.clone())).await;
                assert_eq!(stream.headers()[header::CONTENT_TYPE], "text/event-stream");
                tokio::time::timeout(Duration::from_secs(5), to_bytes(stream.into_body(), 16384))
                    .await
                    .unwrap()
                    .unwrap()
            };
            let first = read_event().await;
            assert!(std::str::from_utf8(&first).unwrap().contains(event_name));
            assert_eq!(read_event().await, first);
            let status_response = jobs::status(State(state.clone()), Path(id)).await;
            let body = to_bytes(status_response.into_body(), 16384).await.unwrap();
            let snapshot: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(snapshot["data"]["status"], status);
            if status == "failed" {
                assert_eq!(snapshot["data"]["error"]["code"], "ALTITUDE_LIMIT_EXCEEDED");
            }
        }
    }

    #[test]
    fn generated_docs_match_height_options() {
        let mut example: serde_json::Value = serde_json::from_str(INPUT).unwrap();
        example["start"]["ellipsoid_height"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<PlanRequest>(example).is_err());
        let doc = serde_json::to_value(Docs::openapi()).unwrap();
        let response = &doc["paths"]["/v1/routes/plan"]["post"]["responses"];
        assert!(response["422"]["content"]["application/problem+json"].is_object());
        assert!(response["202"]["headers"]["Location"].is_object());
        assert!(doc["paths"]["/v1/routes/jobs/{id}/events"]["get"]["responses"]["200"]["content"]["text/event-stream"].is_object());
        let plan = &doc["components"]["schemas"]["PlanResponse"];
        assert_eq!(plan["required"], serde_json::json!(["data", "meta"]));
        let req = &doc["components"]["schemas"]["PlanRequest"];
        assert_eq!(req["required"], serde_json::json!(["start", "end"]));
        assert_eq!(req["properties"]["clearance"]["default"], 1);
        assert_eq!(req["properties"]["max_cruise_height"]["default"], 120);
    }
}
