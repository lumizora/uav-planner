use super::{
    AppState, PlanMeta, PlanRequest, PlanResponse, PlanningMode, ProblemDetails, classify, execute,
    problem, problem_body, request_id, validate_plan,
};
use crate::Catalog;
use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::{StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures_util::stream;
use serde::Serialize;
use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::watch;
use utoipa::ToSchema;

const RETENTION: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, Default)]
pub(super) struct Jobs(Arc<Mutex<HashMap<String, watch::Receiver<Progress>>>>);

#[derive(Clone)]
enum Progress {
    Running,
    Finished(Arc<Outcome>, Instant),
}

impl Progress {
    fn retained(&self) -> bool {
        match self {
            Self::Running => true,
            Self::Finished(_, finished) => finished.elapsed() < RETENTION,
        }
    }
}

enum Outcome {
    Completed(PlanResponse),
    Failed(ProblemDetails),
}

impl Jobs {
    fn start(&self, id: String) -> watch::Sender<Progress> {
        let (sender, receiver) = watch::channel(Progress::Running);
        let mut jobs = self.0.lock().expect("job registry lock");
        jobs.retain(|_, state| state.borrow().retained());
        jobs.insert(id, receiver);
        sender
    }

    fn get(&self, id: &str) -> Option<watch::Receiver<Progress>> {
        let mut jobs = self.0.lock().expect("job registry lock");
        let receiver = jobs.get(id)?;
        if receiver.borrow().retained() {
            Some(receiver.clone())
        } else {
            jobs.remove(id);
            None
        }
    }
}

#[derive(Serialize, ToSchema)]
struct JobResponse {
    /// 规划任务。
    data: JobSnapshot,
}

#[derive(Serialize, ToSchema)]
struct JobSnapshot {
    /// 规划任务编号。
    id: String,
    #[serde(flatten)]
    progress: JobStatus,
}

#[derive(Serialize, ToSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
enum JobStatus {
    /// 任务已接收，正在等待执行或计算。
    Running,
    /// 任务完成，结果包含航点和实际校验模式。
    Completed { result: PlanResponse },
    /// 任务失败，错误包含业务错误码及对应的状态码。
    Failed { error: ProblemDetails },
}

fn snapshot(id: String, value: &Progress) -> JobResponse {
    let progress = match value {
        Progress::Running => JobStatus::Running,
        Progress::Finished(outcome, _) => match outcome.as_ref() {
            Outcome::Completed(result) => JobStatus::Completed {
                result: result.clone(),
            },
            Outcome::Failed(error) => JobStatus::Failed {
                error: error.clone(),
            },
        },
    };
    JobResponse {
        data: JobSnapshot { id, progress },
    }
}

fn missing(request: &str) -> Response {
    problem(
        request,
        StatusCode::NOT_FOUND,
        "JOB_NOT_FOUND",
        "规划任务不存在或已过期",
    )
}

fn internal_error() -> ProblemDetails {
    problem_body(
        StatusCode::INTERNAL_SERVER_ERROR,
        "INTERNAL_ERROR",
        "规划任务未能完成",
    )
}

/// 创建航线规划任务。
///
/// 参数或两个 DEM 端点的校验失败时立即返回问题详情。任务受理后通过任务查询接口或事件流获取结果。
#[utoipa::path(post, path="/v1/routes/plan", tag="航线规划", request_body=PlanRequest, responses(
    (status=202, description="规划任务已受理", body=JobResponse, headers(("Location" = String, description="任务查询地址，在其后追加 /events 订阅结果"), ("X-Request-Id" = String, description="请求编号"))),
    (status=400, description="请求参数不合法", body=ProblemDetails, content_type="application/problem+json"),
    (status=415, description="请求必须使用 JSON", body=ProblemDetails, content_type="application/problem+json"),
    (status=422, description="至少一个端点超出 DEM 或缺少高程", body=ProblemDetails, content_type="application/problem+json"),
    (status=503, description="地图不可用", body=ProblemDetails, content_type="application/problem+json"),
    (status=500, description="服务内部错误", body=ProblemDetails, content_type="application/problem+json")
))]
pub(super) async fn submit(
    State(state): State<AppState>,
    input: std::result::Result<Json<PlanRequest>, JsonRejection>,
) -> Response {
    let id = request_id();
    let Json(input) = match input {
        Ok(input) => input,
        Err(JsonRejection::MissingJsonContentType(_)) => {
            return problem(
                &id,
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "UNSUPPORTED_MEDIA_TYPE",
                "请求的 Content-Type 必须是 application/json",
            );
        }
        Err(_) => {
            return problem(
                &id,
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "JSON 格式或字段值不合法",
            );
        }
    };
    let [start, end] = match validate_plan(&input) {
        Ok(points) => points,
        Err(error) => {
            let (status, code, message) = classify(error.as_ref());
            return problem(&id, status, code, message);
        }
    };
    let dem = state.settings.dem.clone();
    match tokio::task::spawn_blocking(move || {
        Catalog::open(&dem)
            .and_then(|catalog| catalog.endpoints(start, end))
            .map_err(|error| classify(error.as_ref()))
    })
    .await
    {
        Ok(Ok(_)) => (),
        Ok(Err((status, code, detail))) => return problem(&id, status, code, detail),
        Err(_) => {
            let error = internal_error();
            return problem(
                &id,
                StatusCode::INTERNAL_SERVER_ERROR,
                error.code,
                error.detail,
            );
        }
    }

    let location = format!("/v1/routes/jobs/{id}");
    let publisher = state.jobs.start(id.clone());
    let job_id = id.clone();
    tokio::spawn(async move {
        let started = Instant::now();
        let worker_id = job_id.clone();
        let outcome = match tokio::task::spawn_blocking(move || {
            execute(&state.settings, input, worker_id).map_err(|error| {
                let (status, code, detail) = classify(error.as_ref());
                problem_body(status, code, detail)
            })
        })
        .await
        {
            Ok(Ok(data)) => {
                let planning_mode = if data.compatible {
                    PlanningMode::Compatible
                } else {
                    PlanningMode::Strict
                };
                Outcome::Completed(PlanResponse {
                    data,
                    meta: PlanMeta { planning_mode },
                })
            }
            Ok(Err(error)) => Outcome::Failed(error),
            Err(_) => Outcome::Failed(internal_error()),
        };
        match &outcome {
            Outcome::Completed(_) => eprintln!(
                "job_id={job_id} status=completed elapsed_ms={}",
                started.elapsed().as_millis()
            ),
            Outcome::Failed(error) => eprintln!(
                "job_id={job_id} status=failed code={} elapsed_ms={}",
                error.code,
                started.elapsed().as_millis()
            ),
        }
        publisher.send_replace(Progress::Finished(Arc::new(outcome), Instant::now()));
    });
    (
        StatusCode::ACCEPTED,
        [
            (header::LOCATION.as_str(), location.as_str()),
            ("x-request-id", id.as_str()),
            ("cache-control", "no-store"),
        ],
        Json(snapshot(id.clone(), &Progress::Running)),
    )
        .into_response()
}

/// 查询规划任务。
///
/// 任务失败时，查询仍返回 200，业务错误位于 data.error。
#[utoipa::path(get, path="/v1/routes/jobs/{id}", tag="航线规划",
    params(("id" = String, Path, description="规划任务编号")),
    responses((status=200, description="任务状态和已完成的结果", body=JobResponse),
              (status=404, description="任务不存在或已过期", body=ProblemDetails, content_type="application/problem+json"))
)]
pub(super) async fn status(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let request = request_id();
    let Some(job) = state.jobs.get(&id) else {
        return missing(&request);
    };
    let body = snapshot(id, &job.borrow());
    (
        [
            ("x-request-id", request.as_str()),
            ("cache-control", "no-store"),
        ],
        Json(body),
    )
        .into_response()
}

/// 订阅规划结果事件流。
///
/// 完成时推送 completed 事件，数据为规划结果 JSON。失败时推送 failed 事件，数据为问题详情 JSON。终态推送后关闭流，重连可获得同一个结果。
#[utoipa::path(get, path="/v1/routes/jobs/{id}/events", tag="航线规划",
    params(("id" = String, Path, description="规划任务编号")),
    responses((status=200, description="服务端事件流，事件名为 completed 或 failed", body=String, content_type="text/event-stream"),
              (status=404, description="任务不存在或已过期", body=ProblemDetails, content_type="application/problem+json"))
)]
pub(super) async fn events(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let request = request_id();
    let Some(mut job) = state.jobs.get(&id) else {
        return missing(&request);
    };
    let events = stream::once(async move {
        let event = match job
            .wait_for(|state| matches!(state, Progress::Finished(..)))
            .await
        {
            Ok(value) => match &*value {
                Progress::Finished(outcome, _) => match outcome.as_ref() {
                    Outcome::Completed(result) => {
                        Event::default().event("completed").json_data(result)
                    }
                    Outcome::Failed(error) => Event::default().event("failed").json_data(error),
                },
                Progress::Running => unreachable!("wait_for requires a terminal state"),
            },
            Err(_) => Event::default().event("failed").json_data(internal_error()),
        };
        Ok::<_, Infallible>(event.expect("planning results serialize to JSON"))
    });
    (
        [
            ("x-request-id", request.as_str()),
            ("x-accel-buffering", "no"),
        ],
        Sse::new(events).keep_alive(KeepAlive::default()),
    )
        .into_response()
}
