// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! JSON API for the Migration Dashboard (`/api/migration/*`).
//!
//! The endpoints intentionally return the same bare-JSON convention as the rest
//! of the dashboard. Errors use the standard dashboard shape
//! `{"error":{"code":"...","message":"..."}}` without requiring new translated
//! message ids.

use std::sync::Arc;

use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::json;

use super::manager;
use super::settings::FilterOverrides;
use crate::webserver::state::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/dashboard", get(dashboard))
        .route("/token/{mint}", get(token_detail))
        .route("/filters", post(update_filters))
        .route(
            "/token/{mint}/override",
            post(set_token_override).delete(clear_token_override),
        )
}

fn error_response(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "error": { "code": code, "message": message.into() } })),
    )
        .into_response()
}

async fn dashboard() -> Response {
    let dashboard = manager::manager().dashboard().await;
    Json(dashboard).into_response()
}

async fn token_detail(Path(mint): Path<String>) -> Response {
    match manager::manager().token_detail(&mint) {
        Some(detail) => Json(detail).into_response(),
        None => error_response(
            StatusCode::NOT_FOUND,
            "TOKEN_NOT_FOUND",
            "Dieser Token wird derzeit vom Migrations-Screener nicht verfolgt.",
        ),
    }
}

async fn update_filters(Json(patch): Json<FilterOverrides>) -> Response {
    if patch.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "EMPTY_PATCH",
            "Es wurde kein Filter-Schwellenwert angegeben.",
        );
    }
    match manager::manager().update_thresholds(patch) {
        Ok(()) => Json(json!({
            "status": "ok",
            "thresholds": manager::manager().thresholds(),
        }))
        .into_response(),
        Err(message) => error_response(StatusCode::BAD_REQUEST, "INVALID_FILTER", message),
    }
}

async fn set_token_override(
    Path(mint): Path<String>,
    Json(patch): Json<FilterOverrides>,
) -> Response {
    if patch.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "EMPTY_PATCH",
            "Es wurde kein Filter-Schwellenwert angegeben.",
        );
    }
    match manager::manager().set_override(&mint, patch) {
        Ok(()) => token_detail(Path(mint)).await,
        Err(message) => error_response(StatusCode::BAD_REQUEST, "OVERRIDE_FAILED", message),
    }
}

async fn clear_token_override(Path(mint): Path<String>) -> Response {
    match manager::manager().clear_override(&mint) {
        Ok(()) => token_detail(Path(mint)).await,
        Err(message) => error_response(StatusCode::BAD_REQUEST, "OVERRIDE_FAILED", message),
    }
}
