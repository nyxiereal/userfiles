mod sockets;
mod store;

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::Result;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Query, State, rejection::BytesRejection},
    http::{Method, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use socketioxide::SocketIo;
use store::{Store, infer_type, normalize_type};
use tokio::sync::{Semaphore, watch};
use tower_http::{
    cors::{Any, CorsLayer},
    timeout::TimeoutLayer,
};

#[derive(Clone)]
struct AppState {
    store: Arc<Store>,
    jobs: Arc<Semaphore>,
    shutdown: watch::Sender<bool>,
}

impl AppState {
    async fn database<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Store) -> Result<T> + Send + 'static,
    ) -> Result<T, ApiError> {
        let permit = self
            .jobs
            .clone()
            .acquire_owned()
            .await
            .map_err(anyhow::Error::from)?;
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            operation(&store)
        })
        .await
        .map_err(anyhow::Error::from)?
        .map_err(ApiError::from)
    }
}

struct ApiError(anyhow::Error);

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        Self(error)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        tracing::error!(error = ?self.0, "database operation failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "database error"})),
        )
            .into_response()
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuestionRequest {
    #[serde(default)]
    question_id: String,
    #[serde(default)]
    question_type: Option<String>,
    #[serde(default)]
    correct_answers: Value,
    #[serde(default)]
    answer_type: Option<String>,
}

async fn lookup(
    State(state): State<AppState>,
    Query(request): Query<QuestionRequest>,
) -> Result<Response, ApiError> {
    question(state, request, false).await
}

async fn submit(
    State(state): State<AppState>,
    request: Result<Bytes, BytesRejection>,
) -> Result<Response, ApiError> {
    let body = match request {
        Ok(body) => body,
        Err(error) => return Ok(error.into_response()),
    };
    match serde_json::from_slice(&body) {
        Ok(request) => question(state, request, true).await,
        Err(_) => Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid JSON"})),
        )
            .into_response()),
    }
}

async fn question(
    state: AppState,
    request: QuestionRequest,
    allow_answer: bool,
) -> Result<Response, ApiError> {
    if request.question_id.is_empty() {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Missing questionId"})),
        )
            .into_response());
    }
    if request.question_id.len() > 1024 {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "questionId is too long"})),
        )
            .into_response());
    }
    if allow_answer && !request.correct_answers.is_null() {
        let answer_type = normalize_type(request.answer_type.as_deref().unwrap_or_default());
        let question_type = normalize_type(request.question_type.as_deref().unwrap_or_default());
        let question_type = if !answer_type.is_empty() {
            answer_type
        } else if !question_type.is_empty() {
            question_type
        } else {
            infer_type(&request.correct_answers).to_owned()
        };
        let saved = state
            .database(move |db| {
                db.save_answer(
                    &request.question_id,
                    &question_type,
                    request.correct_answers,
                )
            })
            .await?;
        return Ok(if saved {
            Json(json!({"success": true})).into_response()
        } else {
            (
                StatusCode::FORBIDDEN,
                Json(json!({"error": "Answer already exists for this question"})),
            )
                .into_response()
        });
    }
    let response = state
        .database(move |db| {
            db.lookup(
                &request.question_id,
                request.question_type.as_deref().unwrap_or_default(),
            )
        })
        .await?;
    Ok(Json(response).into_response())
}

async fn health(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    state.database(|db| db.stats()).await?;
    Ok(Json(json!({"status": "ok"})))
}

async fn stats(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(state.database(|db| db.stats()).await?))
}

#[derive(Default, Deserialize)]
struct Page {
    limit: Option<usize>,
    #[serde(default)]
    offset: usize,
}

async fn questions(
    State(state): State<AppState>,
    Query(page): Query<Page>,
) -> Result<Response, ApiError> {
    state
        .database(move |db| {
            Ok(
                Json(db.questions(page.offset, page.limit.map(|limit| limit.min(1000)))?)
                    .into_response(),
            )
        })
        .await
}

async fn cleanup(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(state.database(|db| db.cleanup()).await?))
}

async fn shutdown(State(state): State<AppState>) -> Json<Value> {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let _ = state.shutdown.send(true);
    });
    Json(json!({"message": "Server shutting down..."}))
}

async fn shutdown_signal(mut shutdown: watch::Receiver<bool>, io: SocketIo) {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("register SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = terminate.recv() => {},
        _ = shutdown.changed() => {},
    }
    tracing::info!("shutting down");
    io.close().await;
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "uets_server=info".into()),
        )
        .init();
    let data_dir = PathBuf::from(std::env::var_os("DATA_DIR").unwrap_or_else(|| "./data".into()));
    let store = Arc::new(Store::open(&data_dir)?);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let state = AppState {
        store,
        jobs: Arc::new(Semaphore::new(64)),
        shutdown: shutdown_tx,
    };
    let (layer, io) = SocketIo::builder()
        .req_path("/api/socket.io")
        .max_payload(64 * 1024)
        .max_buffer_size(512)
        .build_layer();
    sockets::register(&io);
    let app = Router::new()
        .route(
            "/",
            get(async || Html(include_str!("../templates/viewer.html"))),
        )
        .route("/api/question", get(lookup).post(submit))
        .route("/api/answer", get(lookup).post(submit))
        .route("/health", get(health))
        .route("/int/stats", get(stats))
        .route("/int/questions", get(questions))
        .route("/int/cleanup", post(cleanup))
        .route("/int/shutdown", post(shutdown))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(30),
        ))
        .layer(layer)
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
                .allow_headers(tower_http::cors::AllowHeaders::mirror_request()),
        )
        .with_state(state);
    let port = std::env::var("PORT").unwrap_or_else(|_| "5000".into());
    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}")).await?;
    tracing::info!(%port, "listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(shutdown_rx, io))
        .await?;
    Ok(())
}
