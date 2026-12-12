use crate::auth::AdminUser;
use crate::db::openai_api::{
    OpenAiApiRecord, OpenAiApiResponse, create_openai_api, delete_openai_api, get_all_openai_apis,
    get_openai_api, secret_serde,
};
use axum::extract::Path;
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use secrecy::ExposeSecret;
use serde_json::json;

pub fn openai_apis_routes() -> Router {
    Router::new()
        .route("/", get(list_openai_apis).post(create_new_api))
        .route("/{id}", get(get_single_api).put(update_api).delete(remove_api))
}

async fn list_openai_apis(
    _admin: AdminUser,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let apis = get_all_openai_apis().await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Failed to fetch OpenAI APIs: {e}") })),
        )
    })?;

    let responses: Vec<OpenAiApiResponse> = apis.into_iter().map(OpenAiApiResponse::from).collect();
    Ok(Json(json!({ "openai_apis": responses })))
}

async fn get_single_api(
    _admin: AdminUser,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let api = get_openai_api(&id).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Failed to fetch OpenAI API: {e}") })),
        )
    })?;

    if let Some(a) = api {
        Ok(Json(json!(OpenAiApiResponse::from(a))))
    } else {
        Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("OpenAI API '{id}' not found") })),
        ))
    }
}

async fn create_new_api(
    _admin: AdminUser,
    Json(payload): Json<OpenAiApiRecord>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let token = match &payload.token {
        Some(t) => {
            let s = t.expose_secret();
            if s == secret_serde::REDACTED_TOKEN || s.is_empty() {
                None
            } else {
                Some(s.as_str())
            }
        }
        None => None,
    };

    create_openai_api(
        &payload.id,
        payload.url.as_str(),
        token,
        payload.prefix.as_deref(),
        payload.models.as_ref(),
        payload.timeout,
        payload.headers.as_ref(),
    )
    .await
    .map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("Failed to create OpenAI API: {e}") })),
        )
    })?;

    let mut resp = json!({
        "status": "created",
        "id": payload.id,
    });

    if let Some((suggested, reason)) = OpenAiApiRecord::suggest_corrected_url(payload.url.as_str()) {
        resp["warning"] = json!(format!("Did you mean '{suggested}'? {reason}"));
    }

    Ok((StatusCode::CREATED, Json(resp)))
}

async fn update_api(
    _admin: AdminUser,
    Path(id): Path<String>,
    Json(payload): Json<OpenAiApiRecord>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let existing = get_openai_api(&id).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Failed to fetch existing OpenAI API: {e}") })),
        )
    })?;

    let effective_token = match &payload.token {
        Some(t) => {
            let s = t.expose_secret();
            if s == secret_serde::REDACTED_TOKEN {
                // Placeholder preserved, keep existing token
                existing
                    .as_ref()
                    .and_then(|e| e.token.as_ref().map(|et| et.expose_secret().clone()))
            } else if s.is_empty() {
                // Explicitly emptied token
                None
            } else {
                Some(s.clone())
            }
        }
        None => {
            // Token omitted or null: preserve existing token if any
            existing
                .as_ref()
                .and_then(|e| e.token.as_ref().map(|et| et.expose_secret().clone()))
        }
    };

    create_openai_api(
        &id,
        payload.url.as_str(),
        effective_token.as_deref(),
        payload.prefix.as_deref(),
        payload.models.as_ref(),
        payload.timeout,
        payload.headers.as_ref(),
    )
    .await
    .map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": format!("Failed to update OpenAI API: {e}") })),
        )
    })?;

    let mut resp = json!({
        "status": "updated",
        "id": id,
    });

    if let Some((suggested, reason)) = OpenAiApiRecord::suggest_corrected_url(payload.url.as_str()) {
        resp["warning"] = json!(format!("Did you mean '{suggested}'? {reason}"));
    }

    Ok(Json(resp))
}

async fn remove_api(
    _admin: AdminUser,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let deleted = delete_openai_api(&id).await.map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Failed to delete OpenAI API: {e}") })),
        )
    })?;

    if deleted {
        Ok(Json(json!({ "status": "deleted", "id": id })))
    } else {
        Err((
            StatusCode::NOT_FOUND,
            Json(json!({ "error": format!("OpenAI API '{id}' not found") })),
        ))
    }
}
