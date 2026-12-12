use crate::auth::AdminUser;
use crate::db::request::{
    get_metrics_summary, get_model_metrics, get_timeseries_metrics, get_user_metrics,
};
use axum::extract::Query;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Deserialize)]
pub struct TimeseriesQuery {
    pub interval_secs: Option<i64>,
    pub points: Option<usize>,
}

pub fn metrics_routes() -> Router {
    Router::new()
        .route("/summary", get(summary_metrics))
        .route("/models", get(models_metrics))
        .route("/users", get(users_metrics))
        .route("/timeseries", get(timeseries_metrics))
}

async fn summary_metrics(
    _admin: AdminUser,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let summary = get_metrics_summary().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Failed to fetch metrics summary: {e}") })),
        )
    })?;

    Ok(Json(json!(summary)))
}

async fn models_metrics(
    _admin: AdminUser,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let models = get_model_metrics().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Failed to fetch model metrics: {e}") })),
        )
    })?;

    Ok(Json(json!({ "model_metrics": models })))
}

async fn users_metrics(
    _admin: AdminUser,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let users = get_user_metrics(None).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Failed to fetch user metrics: {e}") })),
        )
    })?;

    Ok(Json(json!({ "user_metrics": users })))
}

async fn timeseries_metrics(
    _admin: AdminUser,
    Query(query): Query<TimeseriesQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let interval = query.interval_secs.unwrap_or(300); // 5 mins default
    let points = query.points.unwrap_or(288); // 24 hours of 5-min buckets

    let data = get_timeseries_metrics(interval, points)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": format!("Failed to fetch timeseries metrics: {e}") })),
            )
        })?;

    Ok(Json(json!({ "timeseries": data })))
}

use axum::extract::ConnectInfo;
use axum::http::HeaderMap;
use std::fmt::Write;
use std::net::SocketAddr;

fn constant_time_eq(a: &str, b: &str) -> bool {
    let a_bytes = a.as_bytes();
    let b_bytes = b.as_bytes();
    if a_bytes.len() != b_bytes.len() {
        return false;
    }
    let mut res = 0u8;
    for (x, y) in a_bytes.iter().zip(b_bytes.iter()) {
        res |= x ^ y;
    }
    res == 0
}

fn is_loopback(addr: &SocketAddr) -> bool {
    let ip = addr.ip();
    ip.is_loopback() || ip.to_canonical().is_loopback()
}

fn get_configured_metrics_token() -> Option<String> {
    const ENV_VARS: &[&str] = &[
        "METRICS_TOKEN",
        "PROMETHEUS_TOKEN",
        "METRICS_BEARER_TOKEN",
        "METRICS_AUTH_TOKEN",
        "PROMETHEUS_BEARER_TOKEN",
        "PROMETHEUS_AUTH_TOKEN",
    ];

    for &var in ENV_VARS {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }

    crate::config::CONFIG.metrics_token.clone()
}

fn is_authorized(
    connect_info: Option<&ConnectInfo<SocketAddr>>,
    headers: &HeaderMap,
) -> bool {
    // 1. Direct connection from loopback address (127.0.0.1, ::1, etc.)
    if let Some(ci) = connect_info {
        if is_loopback(ci) {
            return true;
        }
    }

    // 2. Bearer token or header configured via environment
    let Some(expected_token) = get_configured_metrics_token() else {
        return false;
    };

    // Check Authorization header (Bearer <token> or <token>)
    if let Some(auth_val) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
    {
        let token = auth_val
            .strip_prefix("Bearer ")
            .or_else(|| auth_val.strip_prefix("bearer "))
            .unwrap_or(auth_val)
            .trim();
        if constant_time_eq(token, &expected_token) {
            return true;
        }
    }

    // Check X-Metrics-Token header
    if let Some(token_val) = headers.get("x-metrics-token").and_then(|h| h.to_str().ok()) {
        if constant_time_eq(token_val.trim(), &expected_token) {
            return true;
        }
    }

    // Check X-Prometheus-Token header
    if let Some(token_val) = headers.get("x-prometheus-token").and_then(|h| h.to_str().ok()) {
        if constant_time_eq(token_val.trim(), &expected_token) {
            return true;
        }
    }

    // Check custom header if configured in METRICS_HEADER or METRICS_AUTH_HEADER
    for var in &["METRICS_HEADER", "METRICS_AUTH_HEADER"] {
        if let Ok(custom_header_name) = std::env::var(var) {
            let custom_header_name = custom_header_name.trim();
            if !custom_header_name.is_empty() {
                if let Some(token_val) = headers.get(custom_header_name).and_then(|h| h.to_str().ok()) {
                    let token = token_val
                        .strip_prefix("Bearer ")
                        .or_else(|| token_val.strip_prefix("bearer "))
                        .unwrap_or(token_val)
                        .trim();
                    if constant_time_eq(token, &expected_token) {
                        return true;
                    }
                }
            }
        }
    }

    false
}

pub async fn prometheus_metrics(
    connect_info: axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    if !is_authorized(Some(&connect_info), &headers) {
        return (StatusCode::FORBIDDEN, "Access forbidden").into_response();
    }

    let Ok(summary) = get_metrics_summary().await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Error computing metrics").into_response();
    };

    let model_metrics = get_model_metrics().await.unwrap_or_default();

    let mut output = String::new();
    output.push_str("# HELP dynamicrouter_requests_total Total number of requests processed\n");
    output.push_str("# TYPE dynamicrouter_requests_total counter\n");
    let _ = writeln!(output, "dynamicrouter_requests_total {}\n", summary.total_requests);

    output.push_str("# HELP dynamicrouter_active_requests Number of currently pending requests\n");
    output.push_str("# TYPE dynamicrouter_active_requests gauge\n");
    let _ = writeln!(output, "dynamicrouter_active_requests {}\n", summary.pending_requests);

    output.push_str("# HELP dynamicrouter_instances_active Number of active model instances\n");
    output.push_str("# TYPE dynamicrouter_instances_active gauge\n");
    let _ = writeln!(output, "dynamicrouter_instances_active {}\n", summary.active_instances);

    if let Some(avg) = summary.avg_duration_secs {
        output.push_str("# HELP dynamicrouter_request_duration_avg_seconds Average duration of completed requests\n");
        output.push_str("# TYPE dynamicrouter_request_duration_avg_seconds gauge\n");
        let _ = writeln!(output, "dynamicrouter_request_duration_avg_seconds {avg:.4}\n");
    }

    if let Some(p50) = summary.p50_duration_secs {
        output.push_str("# HELP dynamicrouter_request_duration_p50_seconds Median duration of completed requests\n");
        output.push_str("# TYPE dynamicrouter_request_duration_p50_seconds gauge\n");
        let _ = writeln!(output, "dynamicrouter_request_duration_p50_seconds {p50:.4}\n");
    }

    if let Some(p99) = summary.p99_duration_secs {
        output.push_str("# HELP dynamicrouter_request_duration_p99_seconds 99th percentile duration of completed requests\n");
        output.push_str("# TYPE dynamicrouter_request_duration_p99_seconds gauge\n");
        let _ = writeln!(output, "dynamicrouter_request_duration_p99_seconds {p99:.4}\n");
    }

    output.push_str("# HELP dynamicrouter_model_requests_total Number of requests per model\n");
    output.push_str("# TYPE dynamicrouter_model_requests_total counter\n");
    for mm in &model_metrics {
        let _ = writeln!(
            output,
            "dynamicrouter_model_requests_total{{model=\"{}\"}} {}",
            mm.model, mm.total_requests
        );
    }
    output.push('\n');

    output.push_str("# HELP dynamicrouter_model_instances Number of active instances per model\n");
    output.push_str("# TYPE dynamicrouter_model_instances gauge\n");
    for mm in &model_metrics {
        let _ = writeln!(
            output,
            "dynamicrouter_model_instances{{model=\"{}\"}} {}",
            mm.model, mm.active_instances
        );
    }
    output.push('\n');

    (
        [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
        output,
    )
        .into_response()
}
