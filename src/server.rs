use crate::{
    anthropic::{MAX_ANTHROPIC_REQUEST_BYTES, json_error},
    logging::{Logger, REDACT_KEYS, create_logger},
    monitor::{EndpointKind, MonitorHandle},
    openai_compat::{
        MAX_OPENAI_REQUEST_BYTES, OpenAiError, OpenAiSurface,
        request::{extract_model, parse_request},
        stream::openai_response as render_openai_response,
    },
    project,
    provider::RequestContext,
    providers::codex::{
        chat_completions::{ChatCompletionsBackend, request::translate_request},
        images::{
            CodexImagesBackend, ImageOperation, ImageRequestError, MAX_EDIT_REQUEST_BYTES,
            MAX_GENERATION_REQUEST_BYTES, MultipartEditInput, UploadedImage, image_error_response,
            prepare_json_request, prepare_multipart_edit,
        },
        native::{
            CodexNativeBackend, NativeResponseOutcome, openai_error, validate_native_request_model,
        },
        transcription::{
            CodexTranscriptionBackend, MAX_TRANSCRIPTION_REQUEST_BYTES, TranscriptionRequestError,
            prepare_transcription, transcription_error_response,
        },
        translate::model_allowlist::latest_for_claude_family,
    },
    registry::{Registry, normalize_incoming_model},
    request_identity::{CLAUDE_AGENT_HEADER, CLAUDE_PARENT_AGENT_HEADER, ConversationIdentity},
    session,
    tiers::{self, TIERS},
    traffic::{TrafficCaptureOptions, create_traffic_capture},
};
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, FromRequest, Multipart, Query, State},
    http::{HeaderValue, Request, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use http_body_util::{BodyExt, StreamBody};
use serde_json::{Map, Value, json};
use std::fs::{self, File};
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tokio::net::TcpListener;
use uuid::Uuid;

const CLAUDE_AUTO_REVIEW_SYSTEM_PREFIX: &str =
    "You are a security monitor for autonomous AI coding agents.";

#[derive(Debug, Clone, PartialEq, Eq)]
struct AutoReviewRoute {
    requested_model: String,
    override_model: String,
}

fn is_claude_auto_review_request(body: &crate::anthropic::schema::MessagesRequest) -> bool {
    if body.stream {
        return false;
    }

    let has_tools = body
        .extra
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|tools| !tools.is_empty());
    if has_tools {
        return false;
    }

    body.extra
        .get("system")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks.iter().any(|block| {
                block
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.starts_with(CLAUDE_AUTO_REVIEW_SYSTEM_PREFIX))
            })
        })
}

fn apply_auto_review_model(
    body: &mut crate::anthropic::schema::MessagesRequest,
    count_tokens: bool,
    configured_model: Option<&str>,
    original_provider: &str,
) -> Option<AutoReviewRoute> {
    if count_tokens || !is_claude_auto_review_request(body) {
        return None;
    }

    // The default is the small fast model: the haiku family, which Codex
    // fills with its newest luna.
    let override_model = configured_model
        .filter(|model| !model.is_empty())
        .map(str::to_string)
        .or_else(|| {
            (original_provider == "codex")
                .then(|| latest_for_claude_family("haiku"))
                .flatten()
        })?;
    let route = AutoReviewRoute {
        requested_model: body.model.clone()?,
        override_model,
    };
    body.model = Some(route.override_model.clone());
    Some(route)
}

pub struct ServerConfig {
    pub bind_address: String,
    pub port: u16,
    pub monitor: Option<MonitorHandle>,
}

pub async fn serve(config: ServerConfig) -> anyhow::Result<()> {
    serve_inner(config, std::future::pending::<()>()).await
}

pub async fn serve_with_shutdown(
    config: ServerConfig,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    serve_inner(config, shutdown).await
}

async fn serve_inner(
    config: ServerConfig,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let listener = bind_proxy_listener(&config.bind_address, config.port).await?;
    serve_listener(listener, config.monitor, shutdown).await
}

pub async fn bind_proxy_listener(bind_address: &str, port: u16) -> anyhow::Result<TcpListener> {
    let ip = bind_address
        .parse::<std::net::IpAddr>()
        .map_err(|err| anyhow::anyhow!("invalid proxy bind address {bind_address:?}: {err}"))?;
    let addr = std::net::SocketAddr::new(ip, port);
    TcpListener::bind(addr)
        .await
        .map_err(|err| anyhow::anyhow!("failed to bind proxy listener on {addr}: {err}"))
}

pub async fn serve_listener(
    listener: TcpListener,
    monitor: Option<MonitorHandle>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let local_addr = listener.local_addr()?;
    let port = local_addr.port();
    create_logger("server").info(
        "server listening",
        Some(serde_json::Map::from_iter([
            ("port".to_string(), json!(port)),
            (
                "bindAddress".to_string(),
                json!(local_addr.ip().to_string()),
            ),
            (
                "logDir".to_string(),
                json!(
                    crate::paths::log_file()
                        .parent()
                        .map(|path| path.display().to_string())
                ),
            ),
        ])),
    );
    let registry = Arc::new(Registry::new());
    crate::rotation::spawn_window_pings(registry.clone());
    crate::models_map::spawn_list_upkeep(registry.clone());
    let app = app_with_monitor(registry, monitor);
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await?;
    Ok(())
}

pub fn app(registry: Arc<Registry>) -> Router {
    app_with_features(
        registry,
        None,
        AppFeatures {
            responses_api: crate::config::codex_responses_api(),
            images_api: crate::config::codex_images_api(),
            transcriptions_api: crate::config::codex_transcriptions_api(),
        },
    )
}

pub fn app_with_monitor(registry: Arc<Registry>, monitor: Option<MonitorHandle>) -> Router {
    app_with_features(
        registry,
        monitor,
        AppFeatures {
            responses_api: crate::config::codex_responses_api(),
            images_api: crate::config::codex_images_api(),
            transcriptions_api: crate::config::codex_transcriptions_api(),
        },
    )
}

#[derive(Debug, Clone, Copy, Default)]
pub struct AppFeatures {
    pub responses_api: bool,
    pub images_api: bool,
    pub transcriptions_api: bool,
}

pub fn app_with_options(
    registry: Arc<Registry>,
    monitor: Option<MonitorHandle>,
    responses_api: bool,
) -> Router {
    app_with_features(
        registry,
        monitor,
        AppFeatures {
            responses_api,
            images_api: false,
            transcriptions_api: false,
        },
    )
}

pub fn app_with_features(
    registry: Arc<Registry>,
    monitor: Option<MonitorHandle>,
    features: AppFeatures,
) -> Router {
    let opencode_usage = crate::providers::opencode::client::OpenCodeClient::with_key_source(
        crate::config::opencode_base_url(),
        crate::config::opencode_api_key,
    )
    .map(crate::providers::opencode::usage::OpenCodeUsageService::new)
    .map(Arc::new)
    .map_err(|error| error.to_string());
    let native_responses = features
        .responses_api
        .then(|| Arc::new(CodexNativeBackend::new()));
    let chat_completions = features
        .responses_api
        .then(|| Arc::new(ChatCompletionsBackend::new()));
    let images = if features.images_api {
        match CodexImagesBackend::new() {
            Ok(backend) => Some(Arc::new(backend)),
            Err(error) => {
                create_logger("server").warn(
                    "codex images backend disabled by invalid configuration",
                    Some(Map::from_iter([("error".to_string(), json!(error))])),
                );
                None
            }
        }
    } else {
        None
    };
    let transcriptions = features
        .transcriptions_api
        .then(|| Arc::new(CodexTranscriptionBackend::new()));
    let state = Arc::new(AppState {
        registry,
        monitor,
        opencode_usage,
        native_responses,
        chat_completions,
        images,
        transcriptions,
    });
    let router = Router::new()
        .route("/healthz", get(healthz))
        .route("/monitor", get(handler_monitor))
        .route("/.well-known/ccr/account", get(handler_opencode_account))
        .route("/v1/account/limits", get(handler_opencode_account))
        .route("/v1/messages", post(handler_messages))
        .route("/v1/messages/count_tokens", post(handler_count_tokens))
        .route("/v1/models", get(handler_models));
    let router = if features.responses_api {
        router
            .route("/v1/responses", post(handler_responses))
            .route("/v1/chat/completions", post(handler_chat_completions))
    } else {
        router
    };
    let router = if features.images_api {
        router
            .route("/v1/images/generations", post(handler_image_generation))
            .route(
                "/v1/images/edits",
                post(handler_image_edit).layer(DefaultBodyLimit::max(MAX_EDIT_REQUEST_BYTES)),
            )
    } else {
        router
    };
    let router = if features.transcriptions_api {
        router.route(
            "/v1/audio/transcriptions",
            post(handler_transcription)
                .layer(DefaultBodyLimit::max(MAX_TRANSCRIPTION_REQUEST_BYTES)),
        )
    } else {
        router
    };
    router.fallback(fallback_handler).with_state(state)
}

#[derive(Clone)]
struct AppState {
    registry: Arc<Registry>,
    monitor: Option<MonitorHandle>,
    opencode_usage: Result<Arc<crate::providers::opencode::usage::OpenCodeUsageService>, String>,
    native_responses: Option<Arc<CodexNativeBackend>>,
    chat_completions: Option<Arc<ChatCompletionsBackend>>,
    images: Option<Arc<CodexImagesBackend>>,
    transcriptions: Option<Arc<CodexTranscriptionBackend>>,
}

async fn handler_monitor(
    State(state): State<Arc<AppState>>,
    peer: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
) -> Response {
    let Some(axum::Extension(axum::extract::ConnectInfo(peer))) = peer else {
        return json_error(
            StatusCode::FORBIDDEN,
            "permission_error",
            "Monitor access requires a local connection",
        );
    };
    if !peer.ip().to_canonical().is_loopback() {
        return json_error(
            StatusCode::FORBIDDEN,
            "permission_error",
            "Monitor access requires a local connection",
        );
    }
    match &state.monitor {
        Some(monitor) => (
            [(http::header::CACHE_CONTROL, "no-store")],
            Json(crate::monitor::snapshot::MonitorResponse::from(
                monitor.snapshot(),
            )),
        )
            .into_response(),
        None => json_error(
            StatusCode::NOT_FOUND,
            "not_found_error",
            "Monitor collection is disabled",
        ),
    }
}

/// `version` lets `cc-proxy start`, `use` and `status` notice a proxy that is
/// older than the binary after an upgrade.
async fn healthz() -> Json<serde_json::Value> {
    Json(json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }))
}

async fn handler_opencode_account(State(state): State<Arc<AppState>>) -> Response {
    let service = match &state.opencode_usage {
        Ok(service) => service,
        Err(error) => {
            return account_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"error":{"type":"api_error", "message":error}}),
            );
        }
    };
    opencode_account_response(service).await
}

async fn opencode_account_response(
    service: &crate::providers::opencode::usage::OpenCodeUsageService,
) -> Response {
    match service.get().await {
        Ok(snapshot) => account_response(
            StatusCode::OK,
            crate::providers::opencode::usage::ccr_snapshot(&snapshot),
        ),
        Err(error) => account_error_response(error),
    }
}

fn account_error_response(error: crate::providers::opencode::client::OpenCodeError) -> Response {
    let mut response = account_response(
        error.status,
        json!({"error":{"type":"api_error", "message":error.message}}),
    );
    if let Some(retry_after) = error.retry_after
        && let Ok(value) = HeaderValue::from_str(&retry_after)
    {
        response
            .headers_mut()
            .insert(http::header::RETRY_AFTER, value);
    }
    response
}

fn account_response(status: StatusCode, body: Value) -> Response {
    let mut response = (status, Json(body)).into_response();
    response.headers_mut().insert(
        http::header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    response
}

#[derive(serde::Deserialize)]
struct ModelsQuery {
    limit: Option<usize>,
}

/// `claude-opus` and its siblings, each labelled with the model that answers
/// it. Empty while routing is off.
fn claude_model_entries(registry: &Registry, route: &crate::config::Route) -> Vec<Value> {
    let Some(target) = crate::route::active_target(route) else {
        return Vec::new();
    };
    TIERS
        .iter()
        .filter_map(|tier| {
            let id = format!("claude-{tier}");
            let label = tiers::model_label_for(registry, route, target, &id)?;
            Some(json!({
                "type": "model",
                "object": "model",
                "id": id,
                "display_name": label.label,
                "description": label.description,
            }))
        })
        .collect()
}

/// Anthropic-shaped model listing for gateway discovery. Current Claude Code
/// keeps IDs containing `claude` or `anthropic`; older versions required a
/// prefix. Our replacement `modelPicker` lists provider IDs explicitly, since
/// it hides discovery results. Raw IDs also serve other compatible clients.
async fn handler_models(
    State(state): State<Arc<AppState>>,
    Query(query): Query<ModelsQuery>,
) -> Json<serde_json::Value> {
    let mut data = claude_model_entries(&state.registry, &crate::config::route());
    data.extend(
        state
            .registry
            .all_supported_models()
            .into_iter()
            .map(|(model, provider)| {
                json!({
                    "type": "model",
                    "object": "model",
                    "id": model,
                    "display_name": format!("{model} ({provider})"),
                })
            }),
    );
    let has_more = query.limit.is_some_and(|limit| data.len() > limit);
    if let Some(limit) = query.limit {
        data.truncate(limit);
    }
    Json(json!({
        "object": "list",
        "data": data,
        "has_more": has_more,
        "first_id": data.first().and_then(|entry| entry.get("id")).cloned(),
        "last_id": data.last().and_then(|entry| entry.get("id")).cloned(),
    }))
}

/// A Claude name in an OpenAI-shaped body becomes the model chosen for it.
/// The body is rewritten to match, because providers read the model from it.
fn resolve_openai_model(
    registry: &Registry,
    body: &mut Value,
    normalized_model: &str,
) -> Result<String, OpenAiError> {
    let resolved = tiers::resolve(registry, &crate::config::route(), normalized_model)
        .map_err(|message| OpenAiError::invalid(message, Some("model")))?;
    if resolved != normalized_model {
        body["model"] = json!(&resolved);
    }
    Ok(resolved)
}

fn unknown_model_text(registry: &Registry, model: &str) -> String {
    format!(
        "Unknown model \"{model}\". {}",
        registry.unknown_model_message()
    )
}

fn unknown_model_error(registry: &Registry, model: &str) -> OpenAiError {
    OpenAiError::invalid(unknown_model_text(registry, model), Some("model"))
}

async fn handler_messages(State(state): State<Arc<AppState>>, req: Request<Body>) -> Response {
    dispatch_request(state, req, false).await
}

async fn handler_count_tokens(State(state): State<Arc<AppState>>, req: Request<Body>) -> Response {
    dispatch_request(state, req, true).await
}

async fn handler_transcription(State(state): State<Arc<AppState>>, req: Request<Body>) -> Response {
    let started_at = Instant::now();
    let log = create_logger("server");
    let req_id = Uuid::new_v4().to_string();
    let headers = req.headers().clone();
    log.info(
        "request",
        Some(Map::from_iter([
            ("reqId".to_string(), json!(&req_id)),
            ("method".to_string(), json!("POST")),
            ("path".to_string(), json!("/v1/audio/transcriptions")),
            ("query".to_string(), json!({})),
        ])),
    );
    let session_id = native_session_id(&headers);
    if let Some(monitor) = state.monitor.as_ref() {
        monitor.request_started(
            &req_id,
            session_id.clone(),
            None,
            EndpointKind::Transcriptions,
        );
        monitor.provider_selected(&req_id, "codex", "codex-transcribe", None);
    }
    let request_guard = RequestMonitorGuard::new(state.monitor.clone(), req_id.clone());
    if req.uri().query().is_some() {
        let response = transcription_error_response(TranscriptionRequestError::invalid(
            "Transcription endpoint does not accept query parameters",
            None,
        ));
        log_native_request_completed(
            &log,
            &req_id,
            "transcriptions",
            Some("codex-transcribe"),
            response.status(),
            started_at,
        );
        return monitor_response_body(response, request_guard);
    }
    let content_type = headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !content_type.starts_with("multipart/form-data") {
        let response = transcription_error_response(TranscriptionRequestError {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            message: "Transcription request must use multipart/form-data".to_string(),
            param: None,
            code: "unsupported_media_type",
        });
        log_native_request_completed(
            &log,
            &req_id,
            "transcriptions",
            Some("codex-transcribe"),
            response.status(),
            started_at,
        );
        return monitor_response_body(response, request_guard);
    }
    let mut multipart = match Multipart::from_request(req, &()).await {
        Ok(multipart) => multipart,
        Err(error) => {
            let status = axum::response::IntoResponse::into_response(error).status();
            let response = transcription_error_response(TranscriptionRequestError {
                status: if status == StatusCode::PAYLOAD_TOO_LARGE {
                    StatusCode::PAYLOAD_TOO_LARGE
                } else {
                    StatusCode::BAD_REQUEST
                },
                message: if status == StatusCode::PAYLOAD_TOO_LARGE {
                    "Transcription request exceeded the size limit".to_string()
                } else {
                    "Invalid multipart transcription request".to_string()
                },
                param: None,
                code: if status == StatusCode::PAYLOAD_TOO_LARGE {
                    "request_too_large"
                } else {
                    "invalid_multipart"
                },
            });
            log_native_request_completed(
                &log,
                &req_id,
                "transcriptions",
                Some("codex-transcribe"),
                response.status(),
                started_at,
            );
            return monitor_response_body(response, request_guard);
        }
    };
    let mut audio = None;
    let mut filename = None;
    let mut audio_content_type = None;
    let mut language = None;
    while let Some(field) = match multipart.next_field().await {
        Ok(field) => field,
        Err(_) => {
            let response = transcription_error_response(TranscriptionRequestError::invalid(
                "Invalid multipart transcription request",
                None,
            ));
            return monitor_response_body(response, request_guard);
        }
    } {
        let name = field.name().unwrap_or_default().to_string();
        match name.as_str() {
            "file" => {
                if audio.is_some() {
                    let response =
                        transcription_error_response(TranscriptionRequestError::invalid(
                            "Transcription request must contain one 'file' field",
                            Some("file"),
                        ));
                    return monitor_response_body(response, request_guard);
                }
                filename = field.file_name().map(str::to_string);
                audio_content_type = field.content_type().map(str::to_string);
                audio = match field.bytes().await {
                    Ok(bytes) => Some(bytes),
                    Err(_) => {
                        let response =
                            transcription_error_response(TranscriptionRequestError::invalid(
                                "Failed to read uploaded audio",
                                Some("file"),
                            ));
                        return monitor_response_body(response, request_guard);
                    }
                };
            }
            "language" => {
                language = match multipart_text(field, "language").await {
                    Ok(value) => Some(value),
                    Err(error) => {
                        return monitor_response_body(
                            transcription_error_response(TranscriptionRequestError {
                                status: error.status,
                                message: error.message,
                                param: error.param,
                                code: error.code.unwrap_or("invalid_multipart"),
                            }),
                            request_guard,
                        );
                    }
                };
            }
            "model" => {
                if multipart_text(field, "model").await.is_err() {
                    let response =
                        transcription_error_response(TranscriptionRequestError::invalid(
                            "Invalid multipart 'model' field",
                            Some("model"),
                        ));
                    return monitor_response_body(response, request_guard);
                }
            }
            _ => {
                let response = transcription_error_response(TranscriptionRequestError::invalid(
                    format!("Unsupported multipart field '{name}'"),
                    None,
                ));
                return monitor_response_body(response, request_guard);
            }
        }
    }
    let prepared = match prepare_transcription(audio, filename, audio_content_type, language) {
        Ok(prepared) => prepared,
        Err(error) => {
            let response = transcription_error_response(error);
            log_native_request_completed(
                &log,
                &req_id,
                "transcriptions",
                Some("codex-transcribe"),
                response.status(),
                started_at,
            );
            return monitor_response_body(response, request_guard);
        }
    };
    let context = RequestContext {
        account: None,
        req_id: req_id.clone(),
        session_id,
        session_seq: None,
        provider: "codex".to_string(),
        traffic: None,
        monitor: state.monitor.clone(),
    };
    crate::rotation::wait_while_paused(&req_id, state.monitor.as_ref()).await;
    let response = match state.transcriptions.as_ref() {
        Some(backend) => backend.handle(prepared, context).await,
        None => transcription_error_response(TranscriptionRequestError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "Codex transcription API is unavailable".to_string(),
            param: None,
            code: "transcriptions_api_unavailable",
        }),
    };
    log_native_request_completed(
        &log,
        &req_id,
        "transcriptions",
        Some("codex-transcribe"),
        response.status(),
        started_at,
    );
    monitor_response_body(response, request_guard)
}

async fn handler_image_generation(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
) -> Response {
    dispatch_image_request(state, req, ImageOperation::Generation).await
}

async fn handler_image_edit(State(state): State<Arc<AppState>>, req: Request<Body>) -> Response {
    dispatch_image_request(state, req, ImageOperation::Edit).await
}

async fn dispatch_image_request(
    state: Arc<AppState>,
    req: Request<Body>,
    operation: ImageOperation,
) -> Response {
    let started_at = Instant::now();
    let log = create_logger("server");
    let req_id = Uuid::new_v4().to_string();
    let uri = req.uri().clone();
    let headers = req.headers().clone();
    let path = uri.path().to_string();
    log.info(
        "request",
        Some(Map::from_iter([
            ("reqId".to_string(), json!(&req_id)),
            ("method".to_string(), json!("POST")),
            ("path".to_string(), json!(&path)),
            ("query".to_string(), json!(redacted_query(&uri))),
        ])),
    );
    let session_id = native_session_id(&headers);
    if let Some(monitor) = state.monitor.as_ref() {
        monitor.request_started(&req_id, session_id.clone(), None, EndpointKind::Images);
    }
    let request_guard = RequestMonitorGuard::new(state.monitor.clone(), req_id.clone());

    if uri.query().is_some() {
        let response = image_error_response(ImageRequestError {
            status: StatusCode::BAD_REQUEST,
            message: "Image endpoints do not accept query parameters".to_string(),
            param: None,
            code: Some("invalid_request"),
        });
        log_native_request_completed(
            &log,
            &req_id,
            operation.label(),
            None,
            response.status(),
            started_at,
        );
        return monitor_response_body(response, request_guard);
    }
    let content_type = headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let prepared = if content_type.starts_with("application/json") {
        let limit = match operation {
            ImageOperation::Generation => MAX_GENERATION_REQUEST_BYTES,
            ImageOperation::Edit => MAX_EDIT_REQUEST_BYTES,
        };
        let body = match axum::body::to_bytes(req.into_body(), limit).await {
            Ok(body) => body,
            Err(_) => {
                let response = image_error_response(ImageRequestError {
                    status: StatusCode::PAYLOAD_TOO_LARGE,
                    message: "Image request exceeded the size limit".to_string(),
                    param: None,
                    code: Some("request_too_large"),
                });
                log_native_request_completed(
                    &log,
                    &req_id,
                    operation.label(),
                    None,
                    response.status(),
                    started_at,
                );
                return monitor_response_body(response, request_guard);
            }
        };
        prepare_json_request(operation, &body)
    } else if operation == ImageOperation::Edit && content_type.starts_with("multipart/form-data") {
        let multipart = match Multipart::from_request(req, &()).await {
            Ok(multipart) => multipart,
            Err(_) => {
                let response = image_error_response(ImageRequestError {
                    status: StatusCode::BAD_REQUEST,
                    message: "Invalid multipart image edit request".to_string(),
                    param: None,
                    code: Some("invalid_multipart"),
                });
                log_native_request_completed(
                    &log,
                    &req_id,
                    operation.label(),
                    None,
                    response.status(),
                    started_at,
                );
                return monitor_response_body(response, request_guard);
            }
        };
        parse_multipart_image_edit(multipart).await
    } else {
        let response = image_error_response(ImageRequestError {
            status: StatusCode::UNSUPPORTED_MEDIA_TYPE,
            message: if operation == ImageOperation::Edit {
                "Image edit request must use application/json or multipart/form-data".to_string()
            } else {
                "Image generation request must use application/json".to_string()
            },
            param: None,
            code: Some("unsupported_media_type"),
        });
        log_native_request_completed(
            &log,
            &req_id,
            operation.label(),
            None,
            response.status(),
            started_at,
        );
        return monitor_response_body(response, request_guard);
    };
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            let response = image_error_response(error);
            log_native_request_completed(
                &log,
                &req_id,
                operation.label(),
                None,
                response.status(),
                started_at,
            );
            return monitor_response_body(response, request_guard);
        }
    };
    let model = prepared.model.clone();
    if let Some(monitor) = state.monitor.as_ref() {
        monitor.provider_selected(&req_id, "codex", &model, None);
    }
    let context = RequestContext {
        account: None,
        req_id: req_id.clone(),
        session_id,
        session_seq: None,
        provider: "codex".to_string(),
        traffic: None,
        monitor: state.monitor.clone(),
    };
    crate::rotation::wait_while_paused(&req_id, state.monitor.as_ref()).await;
    let response = match state.images.as_ref() {
        Some(backend) => backend.handle(operation, prepared, context).await,
        None => image_error_response(ImageRequestError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            message: "Codex Images API is unavailable".to_string(),
            param: None,
            code: Some("images_api_unavailable"),
        }),
    };
    log_native_request_completed(
        &log,
        &req_id,
        operation.label(),
        Some(&model),
        response.status(),
        started_at,
    );
    monitor_response_body(response, request_guard)
}

async fn parse_multipart_image_edit(
    mut multipart: Multipart,
) -> Result<crate::providers::codex::images::PreparedImageRequest, ImageRequestError> {
    let mut input = MultipartEditInput::default();
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|_| ImageRequestError {
            status: StatusCode::BAD_REQUEST,
            message: "Invalid multipart image edit request".to_string(),
            param: None,
            code: Some("invalid_multipart"),
        })?
    {
        let name = field.name().unwrap_or_default().to_string();
        match name.as_str() {
            "image" | "image[]" => {
                let bytes = field.bytes().await.map_err(|_| ImageRequestError {
                    status: StatusCode::BAD_REQUEST,
                    message: "Failed to read uploaded image".to_string(),
                    param: Some("image"),
                    code: Some("invalid_image"),
                })?;
                input.images.push(UploadedImage {
                    bytes, // EFFICIENCY: field.bytes() already returns owned Bytes, avoid to_vec() copy
                });
            }
            "prompt" => {
                input.prompt = Some(multipart_text(field, "prompt").await?);
            }
            "model" => {
                input.model = Some(multipart_text(field, "model").await?);
            }
            "background" => {
                input.background = Some(multipart_text(field, "background").await?);
            }
            "quality" => {
                input.quality = Some(multipart_text(field, "quality").await?);
            }
            "size" => {
                input.size = Some(multipart_text(field, "size").await?);
            }
            "n" => {
                let raw = multipart_text(field, "n").await?;
                input.n = Some(raw.parse::<u8>().map_err(|_| ImageRequestError {
                    status: StatusCode::BAD_REQUEST,
                    message: "'n' must be an integer between 1 and 10".to_string(),
                    param: Some("n"),
                    code: Some("invalid_request"),
                })?);
            }
            "mask" => {
                return Err(ImageRequestError {
                    status: StatusCode::BAD_REQUEST,
                    message: "Image masks are not supported by the Codex image backend".to_string(),
                    param: Some("mask"),
                    code: Some("unsupported_parameter"),
                });
            }
            _ => {
                return Err(ImageRequestError {
                    status: StatusCode::BAD_REQUEST,
                    message: format!("Unsupported multipart field '{name}'"),
                    param: None,
                    code: Some("unsupported_parameter"),
                });
            }
        }
    }
    prepare_multipart_edit(input)
}

async fn multipart_text(
    field: axum::extract::multipart::Field<'_>,
    param: &'static str,
) -> Result<String, ImageRequestError> {
    field.text().await.map_err(|_| ImageRequestError {
        status: StatusCode::BAD_REQUEST,
        message: format!("Invalid multipart '{param}' field"),
        param: Some(param),
        code: Some("invalid_multipart"),
    })
}

async fn handler_responses(State(state): State<Arc<AppState>>, req: Request<Body>) -> Response {
    let started_at = Instant::now();
    let log = create_logger("server");
    let req_id = Uuid::new_v4().to_string();
    let method = req.method().clone();
    let uri = req.uri().clone();
    let headers = req.headers().clone();
    let path = uri.path().to_string();
    let query = redacted_query(&uri);
    log.info(
        "request",
        Some(serde_json::Map::from_iter([
            ("reqId".to_string(), json!(&req_id)),
            ("method".to_string(), json!(method.as_str())),
            ("path".to_string(), json!(&path)),
            ("query".to_string(), json!(&query)),
        ])),
    );

    let session_id = native_session_id(&headers);
    if let Some(monitor) = state.monitor.as_ref() {
        monitor.request_started(&req_id, session_id.clone(), None, EndpointKind::Responses);
    }
    let request_guard = RequestMonitorGuard::new(state.monitor.clone(), req_id.clone());
    let body_bytes = match axum::body::to_bytes(req.into_body(), MAX_OPENAI_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            let response = openai_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_request_error",
                "Request body exceeded the size limit".to_string(),
                None,
                Some("request_too_large"),
            );
            log_native_request_completed(
                &log,
                &req_id,
                "responses",
                None,
                response.status(),
                started_at,
            );
            return monitor_response_body(response, request_guard);
        }
    };
    let mut body: Value = match parse_native_json_body(&body_bytes) {
        Ok(body) => body,
        Err(response) => {
            log_native_request_completed(
                &log,
                &req_id,
                "responses",
                None,
                response.status(),
                started_at,
            );
            return monitor_response_body(response, request_guard);
        }
    };
    let (requested_model, normalized_model) = match extract_model(&body) {
        Ok(model) => model,
        Err(error) => return monitor_response_body(error.response(), request_guard),
    };
    let normalized_model = match resolve_openai_model(&state.registry, &mut body, &normalized_model)
    {
        Ok(model) => model,
        Err(error) => return monitor_response_body(error.response(), request_guard),
    };
    let now = current_millis();
    let session_state = session::existing_session(session_id.as_deref(), now);
    let Some(provider) = state.registry.provider_for_model(&normalized_model) else {
        let response = unknown_model_error(&state.registry, &normalized_model).response();
        return monitor_response_body(response, request_guard);
    };
    let parsed = if provider.name() == "codex" {
        if let Err(response) = validate_native_request_model(&body) {
            return monitor_response_body(response, request_guard);
        }
        None
    } else {
        match parse_request(
            OpenAiSurface::Responses,
            body.clone(),
            provider.name(),
            session_id.as_deref(),
        ) {
            Ok(parsed) => Some(parsed),
            Err(error) => return monitor_response_body(error.response(), request_guard),
        }
    };
    if provider.name() != "codex"
        && let Some(session_id) = session_id.as_deref()
    {
        crate::providers::codex::clear_session_compaction(session_id);
    }
    let current =
        session::record_session_request(session_id.as_deref(), session_state.as_ref(), now);
    let effort = parsed
        .as_ref()
        .and_then(|parsed| {
            parsed
                .messages
                .extra
                .get("output_config")
                .and_then(|value| value.get("effort"))
                .and_then(Value::as_str)
        })
        .or_else(|| body.pointer("/reasoning/effort").and_then(Value::as_str))
        .map(str::to_string);
    if let Some(monitor) = state.monitor.as_ref() {
        if let Some(current) = current.as_ref() {
            monitor.session_sequence_resolved(&req_id, current.seq);
        }
        monitor.provider_selected(&req_id, provider.name(), &normalized_model, effort);
    }
    let traffic = create_traffic_capture(TrafficCaptureOptions {
        req_id: req_id.clone(),
        session_id: session_id.clone(),
        session_seq: current.as_ref().map(|session| session.seq),
        provider: Some(provider.name().to_string()),
        state_dir_override: None,
    })
    .map(Arc::new);
    if let Some(capture) = traffic.as_ref() {
        if let Some(monitor) = state.monitor.as_ref() {
            monitor.traffic_capture_path(&req_id, capture.root().to_path_buf());
        }
        capture.write_json(
            "000-metadata",
            &json!({
                "reqId": &req_id,
                "sessionId": &session_id,
                "sessionSeq": current.as_ref().map(|session| session.seq),
                "kind": "responses",
                "provider": provider.name(),
                "model": &normalized_model,
                "requestedModel": &requested_model,
                "method": method.as_str(),
                "path": &path,
                "query": &query,
                "headers": headers_to_record(&headers),
            }),
        );
        capture.write_json("010-openai-responses-request", &body);
        if let Some(parsed) = parsed.as_ref() {
            capture.write_json(
                "015-anthropic-request",
                &serde_json::to_value(&parsed.messages).unwrap_or_else(|_| json!({})),
            );
        }
    }
    let context = RequestContext {
        account: None,
        req_id: req_id.clone(),
        session_id,
        session_seq: current.map(|session| session.seq),
        provider: provider.name().to_string(),
        traffic: traffic.clone(),
        monitor: state.monitor.clone(),
    };
    crate::rotation::wait_while_paused(&req_id, state.monitor.as_ref()).await;
    let response = if let Some(parsed) = parsed {
        match provider
            .generate_anthropic_stream(parsed.messages, context)
            .await
        {
            Ok(generation) => {
                if let Some(capture) = traffic.as_ref() {
                    capture.write_json(
                        "016-model-resolution",
                        &json!({"requestedModel":requested_model,"resolvedModel":generation.resolved_model}),
                    );
                }
                match render_openai_response(
                    OpenAiSurface::Responses,
                    generation,
                    parsed.stream,
                    parsed.include_usage,
                    parsed.response_metadata,
                    traffic.clone(),
                )
                .await
                {
                    Ok(response) => response,
                    Err(error) => error.response(),
                }
            }
            Err(error) => OpenAiError::from(error).response(),
        }
    } else {
        match state.native_responses.as_ref() {
            Some(backend) => backend.handle(body, context).await,
            None => openai_error(
                StatusCode::NOT_FOUND,
                "not_found_error",
                "Native Responses API is disabled",
                None,
                None,
            ),
        }
    };
    log_routed_openai_request_completed(
        &log,
        &req_id,
        "responses",
        provider.name(),
        Some(&normalized_model),
        response.status(),
        started_at,
    );
    monitor_response_body(response, request_guard)
}

async fn handler_chat_completions(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
) -> Response {
    let started_at = Instant::now();
    let log = create_logger("server");
    let req_id = Uuid::new_v4().to_string();
    let method = req.method().clone();
    let uri = req.uri().clone();
    let headers = req.headers().clone();
    let path = uri.path().to_string();
    let query = redacted_query(&uri);
    log.info(
        "request",
        Some(serde_json::Map::from_iter([
            ("reqId".to_string(), json!(&req_id)),
            ("method".to_string(), json!(method.as_str())),
            ("path".to_string(), json!(&path)),
            ("query".to_string(), json!(&query)),
        ])),
    );

    let session_id = native_session_id(&headers);
    if let Some(monitor) = state.monitor.as_ref() {
        monitor.request_started(
            &req_id,
            session_id.clone(),
            None,
            EndpointKind::ChatCompletions,
        );
    }
    let request_guard = RequestMonitorGuard::new(state.monitor.clone(), req_id.clone());
    let body_bytes = match axum::body::to_bytes(req.into_body(), MAX_OPENAI_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            let response = openai_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "invalid_request_error",
                "Request body exceeded the size limit".to_string(),
                None,
                Some("request_too_large"),
            );
            log_native_request_completed(
                &log,
                &req_id,
                "chat_completions",
                None,
                response.status(),
                started_at,
            );
            return monitor_response_body(response, request_guard);
        }
    };
    let mut body = match parse_native_json_body(&body_bytes) {
        Ok(body) => body,
        Err(response) => {
            log_native_request_completed(
                &log,
                &req_id,
                "chat_completions",
                None,
                response.status(),
                started_at,
            );
            return monitor_response_body(response, request_guard);
        }
    };
    let (requested_model, normalized_model) = match extract_model(&body) {
        Ok(model) => model,
        Err(error) => return monitor_response_body(error.response(), request_guard),
    };
    let normalized_model = match resolve_openai_model(&state.registry, &mut body, &normalized_model)
    {
        Ok(model) => model,
        Err(error) => return monitor_response_body(error.response(), request_guard),
    };
    let now = current_millis();
    let session_state = session::existing_session(session_id.as_deref(), now);
    let Some(provider) = state.registry.provider_for_model(&normalized_model) else {
        let response = unknown_model_error(&state.registry, &normalized_model).response();
        return monitor_response_body(response, request_guard);
    };
    let (translated, parsed) = if provider.name() == "codex" {
        let translated = match translate_request(body.clone()) {
            Ok(translated) => translated,
            Err(error) => return monitor_response_body(error.response(), request_guard),
        };
        (Some(translated), None)
    } else {
        let parsed = match parse_request(
            OpenAiSurface::ChatCompletions,
            body.clone(),
            provider.name(),
            session_id.as_deref(),
        ) {
            Ok(parsed) => parsed,
            Err(error) => return monitor_response_body(error.response(), request_guard),
        };
        (None, Some(parsed))
    };
    if provider.name() != "codex"
        && let Some(session_id) = session_id.as_deref()
    {
        crate::providers::codex::clear_session_compaction(session_id);
    }
    let current =
        session::record_session_request(session_id.as_deref(), session_state.as_ref(), now);
    let effort = translated
        .as_ref()
        .and_then(|translated| translated.effort.clone())
        .or_else(|| {
            parsed.as_ref().and_then(|parsed| {
                parsed
                    .messages
                    .extra
                    .get("output_config")
                    .and_then(|value| value.get("effort"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
        });
    if let Some(monitor) = state.monitor.as_ref() {
        if let Some(current) = current.as_ref() {
            monitor.session_sequence_resolved(&req_id, current.seq);
        }
        monitor.provider_selected(&req_id, provider.name(), &normalized_model, effort.clone());
    }
    let traffic = create_traffic_capture(TrafficCaptureOptions {
        req_id: req_id.clone(),
        session_id: session_id.clone(),
        session_seq: current.as_ref().map(|session| session.seq),
        provider: Some(provider.name().to_string()),
        state_dir_override: None,
    })
    .map(Arc::new);
    if let Some(capture) = traffic.as_ref() {
        if let Some(monitor) = state.monitor.as_ref() {
            monitor.traffic_capture_path(&req_id, capture.root().to_path_buf());
        }
        capture.write_json(
            "000-metadata",
            &json!({
                "reqId": &req_id,
                "sessionId": &session_id,
                "sessionSeq": current.as_ref().map(|session| session.seq),
                "kind": "chat_completions",
                "provider": provider.name(),
                "model": &normalized_model,
                "requestedModel": &requested_model,
                "effort": &effort,
                "method": method.as_str(),
                "path": &path,
                "query": &query,
                "headers": headers_to_record(&headers),
            }),
        );
        capture.write_json("010-openai-chat-completions-request", &body);
        if let Some(translated) = translated.as_ref() {
            capture.write_json("020-upstream-request", &translated.upstream);
        }
        if let Some(parsed) = parsed.as_ref() {
            capture.write_json(
                "015-anthropic-request",
                &serde_json::to_value(&parsed.messages).unwrap_or_else(|_| json!({})),
            );
        }
    }
    let context = RequestContext {
        account: None,
        req_id: req_id.clone(),
        session_id,
        session_seq: current.map(|session| session.seq),
        provider: provider.name().to_string(),
        traffic: traffic.clone(),
        monitor: state.monitor.clone(),
    };
    crate::rotation::wait_while_paused(&req_id, state.monitor.as_ref()).await;
    let response = if let Some(translated) = translated {
        match state.chat_completions.as_ref() {
            Some(backend) => backend.handle(translated, context).await,
            None => openai_error(
                StatusCode::NOT_FOUND,
                "not_found_error",
                "Chat Completions API is disabled",
                None,
                None,
            ),
        }
    } else {
        let parsed = parsed.expect("non-Codex request was parsed");
        match provider
            .generate_anthropic_stream(parsed.messages, context)
            .await
        {
            Ok(generation) => {
                if let Some(capture) = traffic.as_ref() {
                    capture.write_json(
                        "016-model-resolution",
                        &json!({"requestedModel":requested_model,"resolvedModel":generation.resolved_model}),
                    );
                }
                match render_openai_response(
                    OpenAiSurface::ChatCompletions,
                    generation,
                    parsed.stream,
                    parsed.include_usage,
                    parsed.response_metadata,
                    traffic.clone(),
                )
                .await
                {
                    Ok(response) => response,
                    Err(error) => error.response(),
                }
            }
            Err(error) => OpenAiError::from(error).response(),
        }
    };
    log_routed_openai_request_completed(
        &log,
        &req_id,
        "chat_completions",
        provider.name(),
        Some(&normalized_model),
        response.status(),
        started_at,
    );
    monitor_response_body(response, request_guard)
}

fn native_session_id(headers: &http::HeaderMap) -> Option<String> {
    [
        "x-claude-code-session-id",
        "session_id",
        "x-client-request-id",
    ]
    .into_iter()
    .find_map(|name| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

#[allow(clippy::result_large_err)]
fn parse_native_json_body(body: &[u8]) -> Result<Value, Response> {
    if body.is_empty() {
        return Err(openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "Invalid JSON: empty body",
            None,
            Some("invalid_json"),
        ));
    }
    serde_json::from_slice(body).map_err(|error| {
        openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            format!("Invalid JSON: {error}"),
            None,
            Some("invalid_json"),
        )
    })
}

fn log_routed_openai_request_completed(
    log: &Logger,
    req_id: &str,
    endpoint: &str,
    provider: &str,
    model: Option<&str>,
    status: StatusCode,
    started_at: Instant,
) {
    log.info(
        "request_completed",
        Some(serde_json::Map::from_iter([
            ("reqId".to_string(), json!(req_id)),
            ("endpoint".to_string(), json!(endpoint)),
            ("provider".to_string(), json!(provider)),
            ("model".to_string(), json!(model)),
            ("countTokens".to_string(), json!(false)),
            ("status".to_string(), json!(status.as_u16())),
            ("ms".to_string(), json!(started_at.elapsed().as_millis())),
        ])),
    );
}

fn log_native_request_completed(
    log: &Logger,
    req_id: &str,
    endpoint: &str,
    model: Option<&str>,
    status: StatusCode,
    started_at: Instant,
) {
    log.info(
        "request_completed",
        Some(serde_json::Map::from_iter([
            ("reqId".to_string(), json!(req_id)),
            ("endpoint".to_string(), json!(endpoint)),
            ("provider".to_string(), json!("codex")),
            ("model".to_string(), json!(model)),
            ("countTokens".to_string(), json!(false)),
            ("status".to_string(), json!(status.as_u16())),
            ("ms".to_string(), json!(started_at.elapsed().as_millis())),
        ])),
    );
}

async fn dispatch_request(
    state: Arc<AppState>,
    req: Request<Body>,
    count_tokens: bool,
) -> Response {
    let started_at = Instant::now();
    let log = create_logger("server");
    let req_id = Uuid::new_v4().to_string();
    let method = req.method().clone();
    let uri = req.uri().clone();
    let headers = req.headers().clone();
    let conversation_identity = (!count_tokens)
        .then(|| ConversationIdentity::from_headers(&headers))
        .flatten();
    let path = uri.path().to_string();
    let query = redacted_query(&uri);
    let endpoint = if count_tokens {
        EndpointKind::CountTokens
    } else {
        EndpointKind::Messages
    };
    log.info(
        "request",
        Some(serde_json::Map::from_iter([
            ("reqId".to_string(), json!(&req_id)),
            ("method".to_string(), json!(method.as_str())),
            ("path".to_string(), json!(&path)),
            ("query".to_string(), json!(&query)),
        ])),
    );
    let session_id = req
        .headers()
        .get("x-claude-code-session-id")
        .and_then(|value| value.to_str().ok())
        .map(std::string::ToString::to_string);
    if let Some(monitor) = state.monitor.as_ref() {
        monitor.request_started(&req_id, session_id.clone(), None, endpoint);
    }
    let request_guard = RequestMonitorGuard::new(state.monitor.clone(), req_id.clone());
    let now = current_millis();
    let body_bytes = match axum::body::to_bytes(req.into_body(), MAX_ANTHROPIC_REQUEST_BYTES).await
    {
        Ok(bytes) => bytes,
        Err(_) => {
            let response = json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request_too_large",
                "Request body exceeded the size limit",
            );
            log_request_completed(
                &log,
                RequestLogContext {
                    req_id: &req_id,
                    provider: None,
                    model: None,
                    count_tokens,
                    status: response.status(),
                    started_at,
                },
            );
            let (response, details) = record_failed_response(
                &log,
                FailedResponseLogContext {
                    req_id: &req_id,
                    provider: None,
                    model: None,
                    count_tokens,
                    started_at,
                },
                response,
            )
            .await;
            monitor_failed(
                state.monitor.as_ref(),
                &req_id,
                Some(response.status()),
                details
                    .as_ref()
                    .map(|details| details.message.as_str())
                    .unwrap_or("Invalid JSON"),
            );
            return with_request_id(response, &req_id);
        }
    };

    let mut body = match parse_messages_body(&body_bytes) {
        Ok(body) => body,
        Err(response) => {
            let status = response.status();
            log_request_completed(
                &log,
                RequestLogContext {
                    req_id: &req_id,
                    provider: None,
                    model: None,
                    count_tokens,
                    status: response.status(),
                    started_at,
                },
            );
            let (response, details) = record_failed_response(
                &log,
                FailedResponseLogContext {
                    req_id: &req_id,
                    provider: None,
                    model: None,
                    count_tokens,
                    started_at,
                },
                *response,
            )
            .await;
            monitor_failed(
                state.monitor.as_ref(),
                &req_id,
                Some(status),
                details
                    .as_ref()
                    .map(|details| details.message.as_str())
                    .unwrap_or("Invalid JSON"),
            );
            return with_request_id(response, &req_id);
        }
    };
    body.anthropic_beta = headers
        .get("anthropic-beta")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);

    if let Some(project) = project::name_from_request(
        body.extra.get("system"),
        body.messages.iter().rev().map(|message| &message.content),
    ) && let Some(monitor) = state.monitor.as_ref()
    {
        monitor.project_resolved(&req_id, project);
    }

    let model = match body.model.as_deref() {
        Some(model) => model,
        None => {
            let response = json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                format!(
                    "Missing \"model\" in request body. {}",
                    state.registry.unknown_model_message()
                ),
            );
            log_request_completed(
                &log,
                RequestLogContext {
                    req_id: &req_id,
                    provider: None,
                    model: None,
                    count_tokens,
                    status: response.status(),
                    started_at,
                },
            );
            let (response, details) = record_failed_response(
                &log,
                FailedResponseLogContext {
                    req_id: &req_id,
                    provider: None,
                    model: None,
                    count_tokens,
                    started_at,
                },
                response,
            )
            .await;
            monitor_failed(
                state.monitor.as_ref(),
                &req_id,
                Some(response.status()),
                details
                    .as_ref()
                    .map(|details| details.message.as_str())
                    .unwrap_or("Missing model"),
            );
            return with_request_id(response, &req_id);
        }
    };

    let requested_model = model.to_string();
    let mut normalized_model = normalize_incoming_model(model);
    // A Claude name becomes the model chosen for it. When none is, the name
    // serves nowhere and `refusal` is what to tell the client.
    let mut refusal = None;
    match tiers::resolve(&state.registry, &crate::config::route(), &normalized_model) {
        Ok(resolved) => normalized_model = resolved,
        Err(message) => refusal = Some(message),
    }
    body.model = Some(normalized_model.clone());
    let session_state = session::existing_session(session_id.as_deref(), now);
    let original_provider = state.registry.provider_for_model(&normalized_model);
    let configured_auto_review_model = crate::config::auto_review_model();
    let auto_review_route = original_provider.as_ref().and_then(|provider| {
        apply_auto_review_model(
            &mut body,
            count_tokens,
            configured_auto_review_model.as_deref(),
            provider.name(),
        )
    });
    if auto_review_route.is_some() {
        normalized_model = normalize_incoming_model(body.model.as_deref().expect("override model"));
        body.model = Some(normalized_model.clone());
    }

    let provider = if auto_review_route.is_some() {
        state.registry.provider_for_model(&normalized_model)
    } else {
        original_provider
    };

    let provider = match provider {
        Some(provider) => provider,
        None => {
            log.warn(
                "unknown model",
                Some(serde_json::Map::from_iter([
                    ("reqId".to_string(), json!(&req_id)),
                    ("model".to_string(), json!(&normalized_model)),
                ])),
            );
            let message =
                refusal.unwrap_or_else(|| unknown_model_text(&state.registry, &normalized_model));
            let response = json_error(StatusCode::BAD_REQUEST, "invalid_request_error", message);
            log_request_completed(
                &log,
                RequestLogContext {
                    req_id: &req_id,
                    provider: None,
                    model: Some(&normalized_model),
                    count_tokens,
                    status: response.status(),
                    started_at,
                },
            );
            let (response, details) = record_failed_response(
                &log,
                FailedResponseLogContext {
                    req_id: &req_id,
                    provider: None,
                    model: Some(&normalized_model),
                    count_tokens,
                    started_at,
                },
                response,
            )
            .await;
            monitor_failed(
                state.monitor.as_ref(),
                &req_id,
                Some(response.status()),
                details
                    .as_ref()
                    .map(|details| details.message.as_str())
                    .unwrap_or("Unknown model"),
            );
            return with_request_id(response, &req_id);
        }
    };

    body.bypass_provider_model_override = auto_review_route.is_some() && provider.name() == "codex";

    // Label the client's exact spelling without changing its model profile.
    // Background checks must not replace the session's model label.
    let sync_labels =
        !count_tokens && !is_claude_auto_review_request(&body) && session_id.is_some();

    if let Some(route) = auto_review_route.as_ref() {
        log.info(
            "auto-review route selected",
            Some(Map::from_iter([
                ("reqId".to_string(), json!(&req_id)),
                ("requestedModel".to_string(), json!(&route.requested_model)),
                ("overrideModel".to_string(), json!(&route.override_model)),
                ("provider".to_string(), json!(provider.name())),
            ])),
        );
    }

    if !count_tokens
        && auto_review_route.is_none()
        && provider.name() != "codex"
        && let Some(session_id) = session_id.as_deref()
    {
        crate::providers::codex::clear_session_compaction(session_id);
    }

    let effort = crate::providers::translate_shared::read_effort(&body)
        .ok()
        .flatten()
        .map(str::to_string);
    let current =
        session::record_session_request(session_id.as_deref(), session_state.as_ref(), now);
    if let Some(monitor) = state.monitor.as_ref() {
        if let Some(current) = current.as_ref() {
            monitor.session_sequence_resolved(&req_id, current.seq);
        }
        monitor.provider_selected(&req_id, provider.name(), &normalized_model, effort);
    }

    let traffic = create_traffic_capture(TrafficCaptureOptions {
        req_id: req_id.clone(),
        session_id: session_id.clone(),
        session_seq: current.as_ref().map(|s| s.seq),
        provider: Some(provider.name().to_string()),
        state_dir_override: None,
    })
    .map(Arc::new);

    if let Some(capture) = traffic.as_ref() {
        if let Some(monitor) = state.monitor.as_ref() {
            monitor.traffic_capture_path(&req_id, capture.root().to_path_buf());
        }
        capture.write_json(
            "000-metadata",
            &json!({
                "reqId": &req_id,
                "sessionId": &session_id,
                "sessionSeq": current.as_ref().map(|s| s.seq),
                "kind": if count_tokens { "count_tokens" } else { "messages" },
                "provider": provider.name(),
                "model": &normalized_model,
                "method": method.as_str(),
                "path": &path,
                "query": &query,
                "headers": headers_to_record(&headers),
            }),
        );
        capture.write_json(
            "010-anthropic-request",
            &serde_json::to_value(&body).unwrap_or_else(|_| json!({})),
        );
    }

    let context = RequestContext {
        account: None,
        req_id: req_id.clone(),
        session_id,
        session_seq: current.map(|s| s.seq),
        provider: provider.name().to_string(),
        traffic,
        monitor: state.monitor.clone(),
    };

    let want_stream = !count_tokens && body.stream;
    let monitor_for_hold = state.monitor.clone();
    let registry_for_call = state.registry.clone();
    let provider_for_call = provider.clone();
    let requested_for_call = requested_model.clone();
    let req_id_for_call = req_id.clone();
    let has_auto_review = auto_review_route.is_some();
    let call = async move {
        if !count_tokens {
            crate::rotation::wait_while_paused(&req_id_for_call, monitor_for_hold.as_ref()).await;
        }
        if count_tokens {
            provider_for_call.handle_count_tokens(body, context).await
        } else if has_auto_review {
            crate::rotation::execute(provider_for_call.as_ref(), body, context, None).await
        } else {
            let route = crate::config::route();
            crate::rotation::execute_routed(
                &registry_for_call,
                &route,
                &requested_for_call,
                provider_for_call,
                body,
                context,
                conversation_identity,
            )
            .await
        }
    };
    let response = if want_stream {
        await_held_stream(call, state.monitor.as_ref(), &req_id).await
    } else {
        call.await
    };
    // A fallback provider may have answered, so name the one that did.
    let (served_provider, served_model) = response
        .extensions()
        .get::<crate::rotation::ServedBy>()
        .map(|by| (by.provider.clone(), by.model.clone()))
        .unwrap_or_else(|| (provider.name().to_string(), normalized_model.to_string()));
    if sync_labels
        && let Err(error) = crate::route::sync_model_labels_for(
            &state.registry,
            &crate::config::route(),
            &served_provider,
            Some(&requested_model),
        )
    {
        log.warn(
            "model_labels_sync_failed",
            Some(Map::from_iter([(
                "error".to_string(),
                json!(format!("{error:#}")),
            )])),
        );
    }
    log_request_completed(
        &log,
        RequestLogContext {
            req_id: &req_id,
            provider: Some(&served_provider),
            model: Some(&served_model),
            count_tokens,
            status: response.status(),
            started_at,
        },
    );
    let status = response.status();
    if status.is_success() {
        return monitor_response_body(response, request_guard);
    }

    let (response, details) = record_failed_response(
        &log,
        FailedResponseLogContext {
            req_id: &req_id,
            provider: Some(&served_provider),
            model: Some(&served_model),
            count_tokens,
            started_at,
        },
        response,
    )
    .await;
    if let Some(details) = details.as_ref() {
        monitor_failed(
            state.monitor.as_ref(),
            &req_id,
            Some(status),
            details.message.as_str(),
        );
    } else {
        monitor_failed(
            state.monitor.as_ref(),
            &req_id,
            Some(status),
            format!("HTTP {}", status.as_u16()),
        );
    }
    with_request_id(response, &req_id)
}

/// Header Claude Code reads to populate the `requestId` field it writes into
/// every transcript record.
const REQUEST_ID_HEADER: &str = "request-id";
/// How long a paused or reset-waiting stream can sit before cc-proxy opens the
/// SSE response and sends `: keep-alive` comments so the client's 120s socket
/// timer and 600s header timer never cut the wait short.
const HOLD_KEEPALIVE_THRESHOLD: std::time::Duration = std::time::Duration::from_secs(45);
const HOLD_KEEPALIVE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(15);

async fn await_held_stream(
    call: impl Future<Output = Response> + Send + 'static,
    monitor: Option<&MonitorHandle>,
    req_id: &str,
) -> Response {
    await_held_stream_with(
        call,
        monitor,
        req_id,
        HOLD_KEEPALIVE_THRESHOLD,
        HOLD_KEEPALIVE_INTERVAL,
    )
    .await
}

async fn await_held_stream_with(
    call: impl Future<Output = Response> + Send + 'static,
    monitor: Option<&MonitorHandle>,
    req_id: &str,
    threshold: std::time::Duration,
    interval: std::time::Duration,
) -> Response {
    let mut call = Box::pin(call);
    if let Ok(response) = tokio::time::timeout(threshold, &mut call).await {
        return response;
    }
    // A request can enter a hold after the threshold, such as after a failed
    // connection attempt. Don't commit SSE headers until the hold starts.
    let Some(monitor) = monitor else {
        return call.await;
    };
    let reconnect_grace = async {
        // Preserve real HTTP status and quota headers for short reconnects.
        // Two thresholds still leave room before the client's 120s socket timer.
        tokio::time::sleep(threshold).await;
        monitor.wait_until_held(req_id, true).await;
    };
    tokio::select! {
        biased;
        response = &mut call => return response,
        () = monitor.wait_until_held(req_id, false) => {},
        () = reconnect_grace => {},
    }
    let outcome = NativeResponseOutcome::default();
    let stream_outcome = outcome.clone();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(16);
    tokio::spawn(async move {
        if tx
            .send(bytes::Bytes::from_static(b": keep-alive\n\n"))
            .await
            .is_err()
        {
            return;
        }
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        let response = loop {
            tokio::select! {
                biased;
                _ = tx.closed() => return,
                response = &mut call => break response,
                _ = ticker.tick() => {
                    if tx
                        .send(bytes::Bytes::from_static(b": keep-alive\n\n"))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        };
        if response.status().is_success() {
            let mut body = response.into_body();
            loop {
                tokio::select! {
                    biased;
                    _ = tx.closed() => return,
                    frame = body.frame() => match frame {
                        Some(Ok(frame)) => {
                            if let Ok(data) = frame.into_data()
                                && tx.send(data).await.is_err()
                            {
                                return;
                            }
                        }
                        Some(Err(error)) => {
                            stream_outcome.fail(error.to_string());
                            return;
                        }
                        None => break,
                    },
                }
            }
        } else {
            let retry_in = response
                .headers()
                .get("anthropic-ratelimit-unified-reset")
                .and_then(|header| header.to_str().ok()?.parse::<u64>().ok())
                .and_then(|seconds| seconds.checked_mul(1000))
                .and_then(|until| until.checked_sub(crate::rotation::now_ms()));
            let Ok(bytes) = axum::body::to_bytes(response.into_body(), 64 * 1024).await else {
                stream_outcome.fail("Could not read the response after waiting".into());
                return;
            };
            let mut payload = serde_json::from_slice::<Value>(&bytes).unwrap_or_else(|_| {
                json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": String::from_utf8_lossy(&bytes).trim(),
                    }
                })
            });
            if let Some(ms) = retry_in
                && let Some(message) = payload.pointer_mut("/error/message")
                && let Some(text) = message.as_str()
            {
                let left = crate::ui::duration(std::time::Duration::from_millis(ms));
                *message = json!(format!("{text} Try again in {left}."));
            }
            stream_outcome.fail(
                payload
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Request failed while waiting")
                    .to_string(),
            );
            let event = format!("event: error\ndata: {payload}\n\n");
            let _ = tx.send(bytes::Bytes::from(event)).await;
        }
    });
    let stream = futures_util::stream::poll_fn(move |cx| {
        rx.poll_recv(cx)
            .map(|chunk| chunk.map(Ok::<_, std::convert::Infallible>))
    });
    (
        StatusCode::OK,
        axum::Extension(outcome),
        [
            (http::header::CONTENT_TYPE, "text/event-stream"),
            (http::header::CACHE_CONTROL, "no-cache"),
            (http::header::CONNECTION, "keep-alive"),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}

/// Publish the per-request id this proxy mints. Anthropic returns `request-id`,
/// and Claude Code records it as `requestId`; without it every downstream
/// consumer that de-duplicates transcript records by request id (its own
/// parser, usage dashboards) counts each request twice, because a transcript
/// legitimately repeats a record and the id is what resolves it.
///
/// An upstream-supplied id is preserved: relabelling a real provider id with a
/// local uuid would lose the more useful value.
fn stamp_request_id(headers: &mut http::HeaderMap, req_id: &str) {
    if !headers.contains_key(REQUEST_ID_HEADER)
        && let Ok(value) = http::HeaderValue::from_str(req_id)
    {
        headers.insert(REQUEST_ID_HEADER, value);
    }
}

fn with_request_id(mut response: Response, req_id: &str) -> Response {
    stamp_request_id(response.headers_mut(), req_id);
    response
}

fn monitor_response_body(response: Response, guard: RequestMonitorGuard) -> Response {
    let status = response.status();
    let outcome = response
        .extensions()
        .get::<NativeResponseOutcome>()
        .cloned();
    let (mut parts, body) = response.into_parts();
    // Stamped on the parts before the body is streamed, so a streaming SSE
    // response carries the header too.
    stamp_request_id(&mut parts.headers, &guard.req_id);
    let stream = futures_util::stream::unfold(
        (body, guard, outcome),
        move |(mut body, mut guard, outcome)| async move {
            match body.frame().await {
                Some(Ok(frame)) => Some((Ok(frame), (body, guard, outcome))),
                Some(Err(err)) => {
                    guard.failed(status, err.to_string());
                    Some((Err(err), (body, guard, outcome)))
                }
                None => {
                    if let Some(message) = outcome.as_ref().and_then(NativeResponseOutcome::failure)
                    {
                        guard.failed(status, message);
                    } else if status.is_success() {
                        guard.completed(status);
                    } else {
                        guard.failed(status, format!("HTTP {}", status.as_u16()));
                    }
                    None
                }
            }
        },
    );
    Response::from_parts(parts, Body::new(StreamBody::new(stream)))
}

struct RequestLogContext<'a> {
    req_id: &'a str,
    provider: Option<&'a str>,
    model: Option<&'a str>,
    count_tokens: bool,
    status: StatusCode,
    started_at: Instant,
}

fn log_request_completed(log: &Logger, ctx: RequestLogContext<'_>) {
    log.info(
        "request_completed",
        Some(serde_json::Map::from_iter([
            ("reqId".to_string(), json!(ctx.req_id)),
            ("provider".to_string(), json!(ctx.provider)),
            ("model".to_string(), json!(ctx.model)),
            ("countTokens".to_string(), json!(ctx.count_tokens)),
            ("status".to_string(), json!(ctx.status.as_u16())),
            (
                "ms".to_string(),
                json!(ctx.started_at.elapsed().as_millis()),
            ),
        ])),
    );
}

struct FailedResponseLogContext<'a> {
    req_id: &'a str,
    provider: Option<&'a str>,
    model: Option<&'a str>,
    count_tokens: bool,
    started_at: Instant,
}

struct FailedResponseDetails {
    message: String,
}

async fn record_failed_response(
    log: &Logger,
    ctx: FailedResponseLogContext<'_>,
    response: Response,
) -> (Response, Option<FailedResponseDetails>) {
    if response.status().is_success() {
        return (response, None);
    }

    let status = response.status();
    let (parts, body) = response.into_parts();
    let bytes = match body.collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(err) => {
            log.info(
                "request_failed",
                Some(serde_json::Map::from_iter([
                    ("reqId".to_string(), json!(ctx.req_id)),
                    ("provider".to_string(), json!(ctx.provider)),
                    ("model".to_string(), json!(ctx.model)),
                    ("countTokens".to_string(), json!(ctx.count_tokens)),
                    ("status".to_string(), json!(status.as_u16())),
                    (
                        "ms".to_string(),
                        json!(ctx.started_at.elapsed().as_millis()),
                    ),
                    ("bodyReadError".to_string(), json!(err.to_string())),
                ])),
            );
            return (Response::from_parts(parts, Body::empty()), None);
        }
    };

    let response_body = response_body_value(&bytes);
    let message = error_message_from_response(&response_body)
        .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
    let document = json!({
        "reqId": ctx.req_id,
        "provider": ctx.provider,
        "model": ctx.model,
        "countTokens": ctx.count_tokens,
        "status": status.as_u16(),
        "elapsedMs": ctx.started_at.elapsed().as_millis(),
        "message": message,
        "response": response_body,
    });
    let error_file = write_error_capture(ctx.req_id, &redact_error_value(document));

    let mut fields = serde_json::Map::from_iter([
        ("reqId".to_string(), json!(ctx.req_id)),
        ("provider".to_string(), json!(ctx.provider)),
        ("model".to_string(), json!(ctx.model)),
        ("countTokens".to_string(), json!(ctx.count_tokens)),
        ("status".to_string(), json!(status.as_u16())),
        (
            "ms".to_string(),
            json!(ctx.started_at.elapsed().as_millis()),
        ),
        ("message".to_string(), json!(message)),
    ]);
    if let Some(path) = error_file.as_ref() {
        fields.insert("errorFile".to_string(), json!(path.display().to_string()));
    }
    log.info("request_failed", Some(fields));

    (
        Response::from_parts(parts, Body::from(bytes)),
        Some(FailedResponseDetails { message }),
    )
}

fn response_body_value(bytes: &[u8]) -> Value {
    match serde_json::from_slice::<Value>(bytes) {
        Ok(value) => json!({ "json": value }),
        Err(_) => json!({ "text": String::from_utf8_lossy(bytes) }),
    }
}

fn error_message_from_response(response_body: &Value) -> Option<String> {
    response_body
        .get("json")
        .and_then(|body| body.get("error"))
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .or_else(|| {
            response_body
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
        })
        .map(std::string::ToString::to_string)
}

fn write_error_capture(req_id: &str, document: &Value) -> Option<PathBuf> {
    let dir = crate::paths::state_dir().join("errors");
    fs::create_dir_all(&dir).ok()?;
    set_mode(&dir, 0o700);
    let path = dir.join(format!(
        "{}-{}.json",
        current_millis(),
        sanitize_path_part(req_id)
    ));
    let mut file = File::create(&path).ok()?;
    set_mode(&path, 0o600);
    let payload = serde_json::to_vec_pretty(document).ok()?;
    file.write_all(&payload).ok()?;
    file.write_all(b"\n").ok()?;
    Some(path)
}

fn sanitize_path_part(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "unknown".to_string()
    } else {
        sanitized
    }
}

fn redact_error_value(value: Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.into_iter().map(redact_error_value).collect()),
        Value::Object(fields) => {
            let mut out = Map::new();
            for (key, value) in fields {
                if REDACT_KEYS.contains(&key.to_lowercase().as_str()) {
                    out.insert(key, redact_error_key(value));
                } else {
                    out.insert(key, redact_error_value(value));
                }
            }
            Value::Object(out)
        }
        value => value,
    }
}

fn redact_error_key(value: Value) -> Value {
    match value {
        Value::String(value) => Value::String(format!("[redacted len={}]", value.len())),
        _ => Value::String("[redacted]".to_string()),
    }
}

struct RequestMonitorGuard {
    monitor: Option<MonitorHandle>,
    req_id: String,
}

impl RequestMonitorGuard {
    fn new(monitor: Option<MonitorHandle>, req_id: String) -> Self {
        Self { monitor, req_id }
    }

    fn completed(&mut self, status: StatusCode) {
        if let Some(monitor) = self.monitor.take() {
            monitor.request_completed(&self.req_id, status.as_u16(), None, None);
        }
    }

    fn failed(&mut self, status: StatusCode, error: String) {
        if let Some(monitor) = self.monitor.take() {
            monitor.request_failed(&self.req_id, Some(status.as_u16()), error);
        }
    }
}

impl Drop for RequestMonitorGuard {
    fn drop(&mut self) {
        if let Some(monitor) = self.monitor.as_ref() {
            monitor.request_abandoned(&self.req_id, "Request future ended before completion");
        }
    }
}

fn monitor_failed(
    monitor: Option<&MonitorHandle>,
    req_id: &str,
    status: Option<StatusCode>,
    error: impl Into<String>,
) {
    if let Some(monitor) = monitor {
        monitor.request_failed(req_id, status.map(|status| status.as_u16()), error);
    }
}

fn headers_to_record(headers: &http::HeaderMap) -> Value {
    let mut out = Map::new();
    for (key, value) in headers {
        if let Ok(raw) = value.to_str() {
            let value = if matches!(
                key.as_str(),
                CLAUDE_AGENT_HEADER | CLAUDE_PARENT_AGENT_HEADER
            ) {
                format!("[redacted len={}]", raw.len())
            } else {
                raw.to_string()
            };
            out.insert(key.as_str().to_string(), Value::String(value));
        }
    }
    Value::Object(out)
}

fn redacted_query(uri: &http::Uri) -> Value {
    let mut out = Map::new();
    let Some(query) = uri.query() else {
        return Value::Object(out);
    };
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let key = key.into_owned();
        let lower = key.to_lowercase();
        let value = if REDACT_KEYS.contains(&lower.as_str()) {
            Value::String(format!("[redacted len={}]", value.len()))
        } else {
            Value::String(value.into_owned())
        };
        out.insert(key, value);
    }
    Value::Object(out)
}

fn parse_messages_body(
    body: &[u8],
) -> Result<crate::anthropic::schema::MessagesRequest, Box<Response>> {
    if body.is_empty() {
        return Err(Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "Invalid JSON: empty body",
        )));
    }

    let body: crate::anthropic::schema::MessagesRequest =
        serde_json::from_slice(body).map_err(|err| {
            Box::new(json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                format!("Invalid JSON: {err}"),
            ))
        })?;
    // Message Threads can omit history, system text and tools held by Anthropic.
    // Reject creates too: accepting one tells the client we store its thread.
    // This error code makes Claude Code resend the full request without thread.
    if body
        .extra
        .get("thread")
        .is_some_and(|thread| !thread.is_null())
    {
        return Err(Box::new((
            StatusCode::BAD_REQUEST,
            Json(json!({
                "type": "error",
                "error": {
                    "type": "invalid_request_error",
                    "message": "cc-proxy does not store Message Threads. Retry without thread and include the full conversation, system prompt and tools.",
                    "details": {"error_code": "thread_unsupported_request"}
                }
            })),
        ).into_response()));
    }
    Ok(body)
}

async fn fallback_handler(method: axum::http::Method, uri: axum::http::Uri) -> Response {
    json_error(
        StatusCode::NOT_FOUND,
        "not_found",
        format!("No route for {method} {}", uri.path()),
    )
}

fn current_millis() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn set_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::metadata(path) {
            let mut perm = meta.permissions();
            perm.set_mode(mode);
            let _ = fs::set_permissions(path, perm);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
}

#[cfg(test)]
mod opencode_account_tests {
    use axum::{Json, Router, response::IntoResponse, routing::get};
    use http_body_util::BodyExt;

    use super::opencode_account_response;
    use crate::providers::opencode::{client::OpenCodeClient, usage::OpenCodeUsageService};

    async fn service_for(app: Router) -> OpenCodeUsageService {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client =
            OpenCodeClient::new(format!("http://{address}"), Some("secret".into())).unwrap();
        OpenCodeUsageService::new(client)
    }

    #[tokio::test]
    async fn account_response_is_ccr_compatible_and_not_stored() {
        let app = Router::new().route(
            "/usage",
            get(|| async {
                Json(serde_json::json!({
                    "usage": {
                        "rolling": {"status":"ok", "percent":12.5, "resetsAt":"2026-09-10T12:00:00Z"},
                        "weekly": {"status":"ok", "percent":20},
                        "monthly": {"status":"ok", "percent":30}
                    }
                }))
            }),
        );
        let service = service_for(app).await;

        let response = opencode_account_response(&service).await;
        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(
            response.headers().get(http::header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["provider"], "OpenCode Go");
        assert_eq!(value["meters"].as_array().unwrap().len(), 3);
        assert_eq!(value["meters"][0]["kind"], "quota");
        assert_eq!(value["meters"][0]["used"], 12.5);
    }

    #[tokio::test]
    async fn account_response_preserves_rate_limit_retry_after() {
        let app = Router::new().route(
            "/usage",
            get(|| async {
                (
                    http::StatusCode::TOO_MANY_REQUESTS,
                    [(http::header::RETRY_AFTER, "23")],
                    Json(serde_json::json!({"error":{"message":"try later"}})),
                )
                    .into_response()
            }),
        );
        let service = service_for(app).await;

        let response = opencode_account_response(&service).await;
        assert_eq!(response.status(), http::StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response.headers().get(http::header::RETRY_AFTER).unwrap(),
            "23"
        );
        assert_eq!(
            response.headers().get(http::header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
    }

    #[tokio::test]
    async fn account_response_reports_missing_proxy_credential() {
        let client = OpenCodeClient::new("https://example.com/v1".into(), None).unwrap();
        let service = OpenCodeUsageService::new(client);

        let response = opencode_account_response(&service).await;
        assert_eq!(response.status(), http::StatusCode::UNAUTHORIZED);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            value["error"]["message"].as_str().unwrap(),
            "OpenCode Go has no API key. Run `cc-proxy auth login opencode` to add one."
        );
    }
}

#[cfg(test)]
mod request_id_header_tests {
    use super::{REQUEST_ID_HEADER, RequestMonitorGuard, monitor_response_body};
    use axum::body::Body;
    use axum::response::Response;
    use http::{HeaderValue, StatusCode};

    fn guard(req_id: &str) -> RequestMonitorGuard {
        RequestMonitorGuard::new(None, req_id.to_string())
    }

    // Claude Code populates its transcript `requestId` from this header.
    // Without it, consumers that de-duplicate transcript records by request id
    // count every request twice, because a transcript legitimately repeats a
    // record and the id is what resolves the repeat.
    #[test]
    fn stamps_the_request_id_on_a_response() {
        let response = Response::builder()
            .status(StatusCode::OK)
            .body(Body::from("{}"))
            .unwrap();
        let stamped = monitor_response_body(response, guard("req-abc-123"));
        assert_eq!(
            stamped.headers().get(REQUEST_ID_HEADER).unwrap(),
            "req-abc-123"
        );
    }

    // Streaming responses carry it too: the header is applied to the parts
    // before the body is streamed, which is why the body-level message id is
    // not a substitute for SSE.
    #[test]
    fn stamps_a_streaming_response_before_the_body() {
        let response = Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Body::from("event: message_start\n"))
            .unwrap();
        let stamped = monitor_response_body(response, guard("req-stream-1"));
        assert_eq!(
            stamped.headers().get(REQUEST_ID_HEADER).unwrap(),
            "req-stream-1"
        );
    }

    // An upstream that already supplied one owns it; overwriting would relabel
    // a real provider id with a local uuid.
    #[test]
    fn does_not_clobber_an_upstream_supplied_id() {
        let response = Response::builder()
            .status(StatusCode::OK)
            .header(
                REQUEST_ID_HEADER,
                HeaderValue::from_static("upstream-owned"),
            )
            .body(Body::from("{}"))
            .unwrap();
        let stamped = monitor_response_body(response, guard("local-uuid"));
        assert_eq!(
            stamped.headers().get(REQUEST_ID_HEADER).unwrap(),
            "upstream-owned"
        );
    }
}

#[cfg(test)]
mod auto_review_tests {
    use super::{
        apply_auto_review_model, headers_to_record, is_claude_auto_review_request,
        latest_for_claude_family,
    };
    use crate::anthropic::schema::MessagesRequest;
    use crate::request_identity::{CLAUDE_AGENT_HEADER, CLAUDE_PARENT_AGENT_HEADER};
    use http::{HeaderMap, HeaderValue};
    use serde_json::json;

    fn request(system: &str, stream: bool, tools: serde_json::Value) -> MessagesRequest {
        serde_json::from_value(json!({
            "model": "gpt-5.6-sol",
            "max_tokens": 2112,
            "stream": stream,
            "system": [{"type": "text", "text": system}],
            "messages": [{"role": "user", "content": "review this Bash command"}],
            "tools": tools
        }))
        .unwrap()
    }

    #[test]
    fn classifier_marker_must_start_a_system_block() {
        let marker = "You are a security monitor for autonomous AI coding agents.";
        let mut body = request("You are an interactive coding agent.", false, json!([]));
        body.messages[0].content = json!(marker);
        assert!(!is_claude_auto_review_request(&body));
        let quoted = request(&format!("Example: {marker}"), false, json!([]));
        assert!(!is_claude_auto_review_request(&quoted));
        assert!(apply_auto_review_model(&mut body, false, None, "codex").is_none());
        assert_eq!(body.model.as_deref(), Some("gpt-5.6-sol"));
    }

    #[test]
    fn client_json_cannot_set_the_auto_review_route_marker() {
        let body: MessagesRequest = serde_json::from_value(json!({
            "model":"gpt-6-sol",
            "messages":[{"role":"user","content":"hello"}],
            "bypass_provider_model_override":true,
            "anthropic_beta":"oauth-2025-04-20"
        }))
        .unwrap();
        assert!(!body.bypass_provider_model_override);
        assert!(body.anthropic_beta.is_none());
        assert!(!is_claude_auto_review_request(&body));
    }

    #[test]
    fn detects_claude_auto_review_classifier() {
        let body = request(
            "You are a security monitor for autonomous AI coding agents.\n\n## Context",
            false,
            json!([]),
        );
        assert!(is_claude_auto_review_request(&body));
    }

    #[test]
    fn ignores_normal_streaming_and_tool_using_requests() {
        assert!(!is_claude_auto_review_request(&request(
            "You are an interactive coding agent.",
            false,
            json!([]),
        )));
        assert!(!is_claude_auto_review_request(&request(
            "You are a security monitor for autonomous AI coding agents.",
            true,
            json!([]),
        )));
        assert!(!is_claude_auto_review_request(&request(
            "You are a security monitor for autonomous AI coding agents.",
            false,
            json!([{"name": "Bash"}]),
        )));
    }

    #[test]
    fn codex_classifier_defaults_to_luna() {
        let mut classifier = request(
            "You are a security monitor for autonomous AI coding agents.",
            false,
            json!([]),
        );
        let route = apply_auto_review_model(&mut classifier, false, None, "codex")
            .expect("classifier should be routed");
        let luna = latest_for_claude_family("haiku").expect("a luna model");
        assert!(luna.ends_with("-luna"), "{luna}");
        assert_eq!(route.requested_model, "gpt-5.6-sol");
        assert_eq!(route.override_model, luna);
        assert_eq!(classifier.model.as_deref(), Some(luna.as_str()));
    }

    #[test]
    fn non_codex_classifier_keeps_requested_model_without_override() {
        let mut classifier = request(
            "You are a security monitor for autonomous AI coding agents.",
            false,
            json!([]),
        );
        classifier.model = Some("kimi-for-coding".to_string());
        assert!(apply_auto_review_model(&mut classifier, false, None, "kimi").is_none());
        assert_eq!(classifier.model.as_deref(), Some("kimi-for-coding"));
    }

    #[test]
    fn configured_model_overrides_provider_default() {
        let mut classifier = request(
            "You are a security monitor for autonomous AI coding agents.",
            false,
            json!([]),
        );
        let route = apply_auto_review_model(&mut classifier, false, Some("grok-4.5"), "codex")
            .expect("configured classifier should be routed");
        assert_eq!(route.override_model, "grok-4.5");
        assert_eq!(classifier.model.as_deref(), Some("grok-4.5"));
    }

    #[test]
    fn traffic_headers_redact_agent_lineage_ids() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-claude-code-session-id",
            HeaderValue::from_static("session-visible"),
        );
        headers.insert(
            CLAUDE_AGENT_HEADER,
            HeaderValue::from_static("agent-secret"),
        );
        headers.insert(
            CLAUDE_PARENT_AGENT_HEADER,
            HeaderValue::from_static("parent-secret"),
        );

        let captured = headers_to_record(&headers);
        assert_eq!(
            captured["x-claude-code-session-id"],
            json!("session-visible")
        );
        assert_eq!(captured[CLAUDE_AGENT_HEADER], json!("[redacted len=12]"));
        assert_eq!(
            captured[CLAUDE_PARENT_AGENT_HEADER],
            json!("[redacted len=13]")
        );
        let serialized = captured.to_string();
        assert!(!serialized.contains("agent-secret"));
        assert!(!serialized.contains("parent-secret"));
    }

    #[test]
    fn count_tokens_keeps_requested_model() {
        let mut classifier = request(
            "You are a security monitor for autonomous AI coding agents.",
            false,
            json!([]),
        );
        assert!(
            apply_auto_review_model(&mut classifier, true, Some("grok-4.5"), "codex").is_none()
        );
        assert_eq!(classifier.model.as_deref(), Some("gpt-5.6-sol"));
    }

    #[tokio::test(start_paused = true)]
    async fn held_stream_preserves_quota_headers_after_a_short_reconnect() {
        use super::{
            EndpointKind, IntoResponse, MonitorHandle, StatusCode, await_held_stream_with,
        };
        use std::time::Duration;
        let monitor = MonitorHandle::default();
        monitor.request_started("quota", None, None, EndpointKind::Messages);
        let progress = monitor.clone();
        let response = await_held_stream_with(
            async move {
                tokio::time::sleep(Duration::from_secs(50)).await;
                progress.request_reconnecting("quota");
                tokio::time::sleep(Duration::from_secs(5)).await;
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("anthropic-ratelimit-unified-reset", "9999999999")],
                    "Limit reached",
                )
                    .into_response()
            },
            Some(&monitor),
            "quota",
            Duration::from_secs(45),
            Duration::from_secs(15),
        )
        .await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            response.headers()["anthropic-ratelimit-unified-reset"],
            "9999999999"
        );
    }

    #[tokio::test]
    async fn held_stream_emits_keep_alive_and_cancels_when_client_disconnects() {
        use super::{
            Arc, Body, EndpointKind, IntoResponse, MonitorHandle, Response, StatusCode,
            await_held_stream_with,
        };
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let monitor = MonitorHandle::default();
        monitor.request_started("req-hold-1", None, None, EndpointKind::Messages);
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let hold_monitor = monitor.clone();
        let response = await_held_stream_with(
            async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                hold_monitor.request_reconnecting("req-hold-1");
                let _ = release_rx.await;
                (
                    StatusCode::OK,
                    [(http::header::CONTENT_TYPE, "text/event-stream")],
                    "event: message_start\ndata: {}\n\n",
                )
                    .into_response()
            },
            Some(&monitor),
            "req-hold-1",
            Duration::from_millis(10),
            Duration::from_millis(10),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let _ = release_tx.send(());
        let body = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains(": keep-alive\n\n"), "{text}");
        assert!(text.contains("event: message_start"), "{text}");

        // Dropping the downstream stream while held cancels the pending upstream call.
        monitor.request_started("req-hold-cancel", None, None, EndpointKind::Messages);
        monitor.request_held("req-hold-cancel", None);
        let called_upstream = Arc::new(AtomicBool::new(false));
        let called_clone = called_upstream.clone();
        let (release_tx2, release_rx2) = tokio::sync::oneshot::channel::<()>();
        let response = await_held_stream_with(
            async move {
                let _ = release_rx2.await;
                called_clone.store(true, Ordering::SeqCst);
                Response::new(Body::from("never reached"))
            },
            Some(&monitor),
            "req-hold-cancel",
            Duration::from_millis(10),
            Duration::from_millis(10),
        )
        .await;
        drop(response);
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = release_tx2.send(());
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!called_upstream.load(Ordering::SeqCst));
    }
}
