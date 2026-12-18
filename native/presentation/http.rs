//! Local HTTP transport, browser policy, and protocol adapters.
mod files;
mod openai;
use crate::{
    application::{
        contracts::Part,
        failure::{Failure, Outcome},
        files::{
            FileListQuery, MAX_IMAGE_REQUEST_BYTES, body_too_large, file_key_required, file_uuid,
        },
        inference::{self, InferenceBackend, InferenceService, exposed},
    },
    domain::{Connection, Network, State},
};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::State as ExtractState,
    extract::{DefaultBodyLimit, Query, Request},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{io::Read, sync::Arc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
const MAX_ZSTD_BODY: usize = 128 * 1024 * 1024;

pub fn router<B: InferenceBackend>(backend: B, shutdown: CancellationToken) -> Router {
    Router::new()
        .fallback(dispatch::<B>)
        .layer(DefaultBodyLimit::disable())
        .with_state(Arc::new(Api(InferenceService::new(backend, shutdown))))
}
struct Api<B>(InferenceService<B>);
async fn dispatch<B: InferenceBackend>(
    ExtractState(api): ExtractState<Arc<Api<B>>>,
    request: Request,
) -> Response {
    let protocol = api.request(request).await;
    let (mut response, origin, id) = match protocol {
        Ok(result) => result,
        Err((failure, origin, id)) => (failure_response(failure), origin, id),
    };
    response_headers(response.headers_mut(), origin);
    if let Some(id) = id {
        response.headers_mut().insert(
            "x-request-id",
            HeaderValue::from_str(&id.to_string()).expect("UUID is a valid header"),
        );
    }
    response
}
fn response_headers(headers: &mut HeaderMap, origin: Option<HeaderValue>) {
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if let Some(origin) = origin {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("x-request-id"),
        );
    }
}
fn request_origin(headers: &HeaderMap, network: &Network) -> Outcome<Option<HeaderValue>> {
    let bridge = network.container_bridge_address().ok().flatten();
    let allowed = [
        Some(network.loopback_authority()),
        Some(format!("localhost:{}", network.port)),
        bridge.map(|address| address.to_string()),
        bridge.map(|address| format!("host.docker.internal:{}", address.port())),
    ];
    if headers.get(header::HOST).is_some_and(|host| {
        !allowed
            .iter()
            .flatten()
            .any(|value| host.as_bytes() == value.as_bytes())
    }) {
        return Err(Failure::new(
            403,
            "HOST_REJECTED",
            "Use the configured local Router endpoint.",
        ));
    }
    let origin = headers.get(header::ORIGIN);
    if origin.is_some_and(|origin| {
        !network
            .browser_origins
            .iter()
            .any(|allowed| origin.as_bytes() == allowed.as_bytes())
    }) {
        return Err(Failure::new(
            403,
            "BROWSER_ORIGIN_REJECTED",
            "Approve this website origin in Provider Router API access settings.",
        ));
    }
    Ok(origin.cloned())
}

/// Let approved browsers receive a temporary failure even when the worker is restarting.
pub(crate) fn browser_fallback(
    response: Response,
    method: &Method,
    headers: &HeaderMap,
    network: &Network,
) -> Response {
    let (mut response, origin) = match request_origin(headers, network) {
        Ok(origin) if *method == Method::OPTIONS => {
            (preflight(headers).unwrap_or_else(failure_response), origin)
        }
        Ok(origin) => (response, origin),
        Err(failure) => (failure_response(failure), None),
    };
    response_headers(response.headers_mut(), origin);
    response
}

type ProtocolResult = Result<
    (Response, Option<HeaderValue>, Option<Uuid>),
    (Failure, Option<HeaderValue>, Option<Uuid>),
>;
impl<B: InferenceBackend> Api<B> {
    async fn request(&self, request: Request) -> ProtocolResult {
        let state = self.0.snapshot().map_err(|error| (error, None, None))?;
        let origin = request_origin(request.headers(), &state.network)
            .map_err(|error| (error, None, None))?;
        let mut id = None;
        match self.handle(request, &state, &mut id).await {
            Ok(response) => Ok((response, origin, id)),
            Err(failure) => Err((failure, origin, id)),
        }
    }
    async fn handle(
        &self,
        request: Request,
        state: &State,
        request_id: &mut Option<Uuid>,
    ) -> Outcome<Response> {
        let path = request.uri().path();
        let headers = request.headers();
        let health = || {
            json!({"name":"provider-router","protocol_version":1,"instance_id":state.instance_id,
            "version":env!("CARGO_PKG_VERSION"),"authentication_required":state.network.require_api_key})
        };
        if request.method() == Method::OPTIONS {
            return preflight(headers);
        }
        if request.method() == Method::GET && path == "/health" {
            return Ok(Json(health()).into_response());
        }
        let token = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        let principal = inference::authenticate(state, token)?;
        if request.method() == Method::POST && path == "/v1/files" {
            if principal.file_owner().is_none() {
                return Err(file_key_required());
            }
            let upload = files::upload(request).await?;
            return Ok(Json(self.0.upload_file(principal, upload).await?).into_response());
        }
        if request.method() == Method::DELETE
            && let Some(file_id) = path.strip_prefix("/v1/files/")
        {
            self.0.delete_file(principal, file_uuid(file_id)?).await?;
            return Ok(Json(json!({"id":file_id,"object":"file","deleted":true})).into_response());
        }
        if request.method() == Method::GET {
            if path == "/v1/files" {
                let query = Query::<FileListQuery>::try_from_uri(request.uri())
                    .map_err(|_| Failure::invalid())?
                    .0;
                return Ok(Json(self.0.list_files(principal, query).await?).into_response());
            }
            if let Some(file_path) = path.strip_prefix("/v1/files/") {
                if let Some(id) = file_path.strip_suffix("/content") {
                    let bytes = self.0.file_content(principal, file_uuid(id)?).await?;
                    return Ok(
                        ([(header::CONTENT_TYPE, "application/octet-stream")], bytes)
                            .into_response(),
                    );
                }
                return Ok(Json(
                    self.0
                        .retrieve_file(principal, file_uuid(file_path)?)
                        .await?,
                )
                .into_response());
            }
            return match path {
                "/v1/connectivity" => {
                    let mut info = health();
                    let resolved = self.0.exposed_connections(state, true).await;
                    let connections = resolved.len();
                    let models: usize = resolved
                        .iter()
                        .map(|connection| connection.models.len())
                        .sum();
                    info["ready"] = json!(models > 0);
                    info["file_references"] = json!(self.0.can_reference_files(principal));
                    info["signed_file_uploads"] = json!(false);
                    info["compaction"] = json!(true);
                    info["prompt_cache_breakpoints"] = json!(true);
                    info["providers"] = json!(connections);
                    info["models"] = json!(models);
                    Ok(Json(info).into_response())
                }
                "/v1/models" => {
                    let resolved = self.0.exposed_connections(state, true).await;
                    Ok(Json(models(&resolved)).into_response())
                }
                "/v1/providers" => {
                    let resolved = self.0.exposed_connections(state, true).await;
                    let providers: Vec<_> = resolved
                        .iter()
                        .map(|connection| {
                            json!({
                                "id": connection.id,
                                "name": connection.name,
                                "provider": connection.method.provider(),
                                "method": connection.method,
                                "expose_all_models": connection.expose_all_models,
                                "models": connection.models
                            })
                        })
                        .collect();
                    Ok(Json(json!({"protocol_version":1,"providers":providers})).into_response())
                }
                _ => Err(Failure::not_found()),
            };
        }
        if request.method() != Method::POST {
            return Err(Failure::not_found());
        }
        if let Some(id) = path
            .strip_prefix("/v1/inference/")
            .and_then(|value| value.strip_suffix("/cancel"))
        {
            let id = Uuid::parse_str(id).map_err(|_| Failure::request_not_found())?;
            self.0.cancel(id, principal)?;
            return Ok(Json(json!({"cancelled":true})).into_response());
        }
        let surface = match path {
            "/v1/chat/completions" | "/v1/attachment-checks" => Some(openai::Surface::Chat),
            "/v1/responses" => Some(openai::Surface::Responses),
            "/v1/inference" => None,
            _ => return Err(Failure::not_found()),
        };
        let check_attachments = path == "/v1/attachment-checks";
        let pdf_only = path == "/v1/chat/completions";
        let correlation = headers
            .get("x-request-id")
            .and_then(|header| header.to_str().ok())
            .and_then(|header| Uuid::parse_str(header).ok())
            .filter(|id| id.get_version_num() == 7);
        if !headers
            .get(header::CONTENT_TYPE)
            .and_then(|header| header.to_str().ok())
            .is_some_and(|mime| {
                mime.split(';')
                    .next()
                    .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
            })
        {
            return Err(Failure::new(
                415,
                "CONTENT_TYPE_REQUIRED",
                "Use application/json for inference requests.",
            ));
        }
        let (value, body_len) = inference_body(request, surface).await?;
        let (inference, openai) = match surface {
            Some(surface) => {
                let id = correlation.unwrap_or_else(Uuid::now_v7);
                let has_dynamic = exposed(state).any(|connection| connection.expose_all_models);
                let connections = self.0.exposed_connections(state, false).await;
                let openai = if has_dynamic {
                    match openai::decode(surface, value.clone(), &connections, id) {
                        Err(error) if error.code == "MODEL_UNAVAILABLE" => {
                            let refreshed = self.0.exposed_connections(state, true).await;
                            openai::decode(surface, value, &refreshed, id)?
                        }
                        result => result?,
                    }
                } else {
                    openai::decode(surface, value, &connections, id)?
                };
                (openai.request.clone(), Some(openai))
            }
            None => (
                serde_json::from_value(value).map_err(|_| Failure::invalid())?,
                None,
            ),
        };
        if surface.is_some() && !check_attachments {
            let image_count = inference
                .messages
                .iter()
                .flat_map(|message| message.content.parts())
                .filter(|part| matches!(part, Part::ImageUrl { .. } | Part::StoredImage { .. }))
                .count();
            if image_count > 1500 {
                return Err(Failure::bad(
                    "too_many_images",
                    "Send at most 1,500 image inputs.",
                ));
            }
            if image_count > 0 && body_len > MAX_IMAGE_REQUEST_BYTES {
                return Err(body_too_large());
            }
        }
        *request_id = Some(inference.request_id);
        let image_budget = MAX_IMAGE_REQUEST_BYTES.saturating_sub(body_len);
        let completion = self
            .0
            .infer(
                state,
                principal,
                inference,
                check_attachments,
                pdf_only,
                image_budget,
            )
            .await?;
        Ok(match openai {
            Some(openai) => openai::response(&openai, &completion),
            None => Json(completion).into_response(),
        })
    }
}
fn models(connections: &[Connection]) -> Value {
    let rows: Vec<_> = connections.iter().flat_map(|connection| connection.models.iter().map(|model| {
        let provider = connection.method.provider();
        json!({"id":format!("{}/{}", connection.id, model.id),"object":"model","created":0,
            "owned_by":if provider == "codex" {"openai"} else {provider},
            "provider_router":{"connection_id":connection.id,"connection_name":connection.name,"provider":provider,
                "model":model.id,"method":connection.method,"name":model.name,"reasoning_efforts":model.reasoning_efforts,
                "default_reasoning_effort":model.default_reasoning_effort,"context_window":model.context_window,
                "tools":model.tools,"structured_output":model.structured_output,
                "input_modalities":model.input_modalities}})
    })).collect();
    json!({"object":"list","data":rows})
}
fn preflight(headers: &HeaderMap) -> Outcome<Response> {
    let method = headers
        .get(header::ACCESS_CONTROL_REQUEST_METHOD)
        .and_then(|value| value.to_str().ok());
    let request_headers = headers
        .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
        .map(|value| value.to_str().unwrap_or("invalid"));
    if !headers.contains_key(header::ORIGIN)
        || !matches!(method, Some("GET" | "POST" | "DELETE"))
        || request_headers.is_some_and(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|header| !header.is_empty())
                .any(|name| {
                    !["authorization", "content-type", "x-request-id"]
                        .iter()
                        .any(|allowed| name.eq_ignore_ascii_case(allowed))
                })
        })
    {
        return Err(Failure::new(
            403,
            "CORS_PREFLIGHT_REJECTED",
            "This browser request method or header is not supported.",
        ));
    }
    Ok((
        StatusCode::NO_CONTENT,
        [
            (header::ACCESS_CONTROL_ALLOW_METHODS, "GET, POST, DELETE"),
            (
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                "Authorization, Content-Type, X-Request-ID",
            ),
        ],
    )
        .into_response())
}
async fn inference_body(
    request: Request,
    surface: Option<openai::Surface>,
) -> Outcome<(Value, usize)> {
    let compressed = match request.headers().get(header::CONTENT_ENCODING) {
        None => false,
        Some(encoding) if encoding.as_bytes().eq_ignore_ascii_case(b"identity") => false,
        Some(encoding)
            if matches!(surface, Some(openai::Surface::Responses))
                && encoding.as_bytes().eq_ignore_ascii_case(b"zstd") =>
        {
            true
        }
        _ => {
            return Err(Failure::bad(
                "invalid_value",
                "Unsupported request content encoding.",
            ));
        }
    };
    let limit = if compressed {
        MAX_ZSTD_BODY
    } else {
        usize::MAX
    };
    let bytes = to_bytes(request.into_body(), limit)
        .await
        .map_err(|error| {
            use std::error::Error;
            if error
                .source()
                .is_some_and(|source| source.is::<http_body_util::LengthLimitError>())
            {
                body_too_large()
            } else {
                Failure::bad("INVALID_JSON", "The request body could not be read.")
            }
        })?;
    let parsed = |data: &[u8]| -> Outcome<(Value, usize)> {
        let value = serde_json::from_slice(data).map_err(|_| {
            Failure::bad("INVALID_JSON", "The request body must contain valid JSON.")
        })?;
        Ok((value, data.len()))
    };
    if !compressed {
        return parsed(&bytes);
    }
    tokio::task::spawn_blocking(move || {
        let max_decoded = bytes.len().saturating_mul(100).min(MAX_ZSTD_BODY);
        let invalid_zstd = |_| Failure::bad("invalid_value", "The zstd request body is invalid.");
        let mut decoded = Vec::new();
        zstd::stream::read::Decoder::new(bytes.as_ref())
            .map_err(invalid_zstd)?
            .take(max_decoded as u64 + 1)
            .read_to_end(&mut decoded)
            .map_err(invalid_zstd)?;
        if decoded.len() > max_decoded {
            return Err(body_too_large());
        }
        parsed(&decoded)
    })
    .await
    .map_err(|_| Failure::settings())?
}

fn failure_response(failure: Failure) -> Response {
    let status = StatusCode::from_u16(failure.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let kind = match failure.status {
        401 => "authentication_error",
        429 => "rate_limit_error",
        500.. => "api_error",
        _ => "invalid_request_error",
    };
    (
            status,
            Json(
                json!({"error":{"code":failure.code,"message":failure.message,"type":kind,"param":null}}),
            ),
        )
            .into_response()
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::contracts::{Completion, Message, Request as Inference},
        domain::{Connection, Method as ProviderMethod, Model},
    };
    use axum::body::Body;
    use futures_util::poll;
    use std::{num::NonZeroU16, pin::pin, sync::Mutex, time::Duration};
    use tokio::sync::{Notify, mpsc, oneshot};
    struct PendingBackend {
        state: State,
        started: Arc<Notify>,
    }
    impl InferenceBackend for PendingBackend {
        fn settings(&self) -> anyhow::Result<State> {
            Ok(self.state.clone())
        }
        async fn prepare_documents(
            &self,
            messages: Vec<Message>,
            _: &Model,
            _: Option<Uuid>,
            _: bool,
            _: usize,
        ) -> Outcome<Vec<Message>> {
            Ok(messages)
        }
        async fn complete(&self, _: &Connection, _: &Inference) -> Outcome<Completion> {
            self.started.notify_one();
            std::future::pending().await
        }
    }
    struct WireBackend(State);

    impl InferenceBackend for WireBackend {
        fn settings(&self) -> anyhow::Result<State> {
            Ok(self.0.clone())
        }
        async fn prepare_documents(
            &self,
            messages: Vec<Message>,
            _: &Model,
            _: Option<Uuid>,
            _: bool,
            _: usize,
        ) -> Outcome<Vec<Message>> {
            Ok(messages)
        }
        async fn complete(&self, _: &Connection, request: &Inference) -> Outcome<Completion> {
            Ok(Completion {
                request_id: request.request_id,
                output: crate::application::contracts::OutputChoice {
                    content: r#"{"answer":42}"#.into(),
                    ..crate::application::contracts::OutputChoice::default()
                },
                additional_choices: vec![],
                usage: Some(crate::application::contracts::Usage {
                    input_tokens: 2,
                    output_tokens: 1,
                    cached_input_tokens: None,
                    cache_write_tokens: None,
                    duration_ms: None,
                }),
                provider: "codex".into(),
                method: crate::domain::Method::Codex,
                model: request.model.clone(),
                reasoning_effort: request.reasoning_effort.clone(),
                continuation: None,
            })
        }
    }

    struct DocumentBackend {
        settings: Arc<Mutex<State>>,
        started: mpsc::UnboundedSender<oneshot::Sender<()>>,
    }
    impl InferenceBackend for DocumentBackend {
        fn settings(&self) -> anyhow::Result<State> {
            Ok(self.settings.lock().unwrap().clone())
        }
        async fn prepare_documents(
            &self,
            messages: Vec<Message>,
            _: &Model,
            _: Option<Uuid>,
            _: bool,
            _: usize,
        ) -> Outcome<Vec<Message>> {
            let (release, finished) = oneshot::channel();
            self.started.send(release).unwrap();
            finished.await.unwrap();
            Ok(messages)
        }
        async fn complete(&self, _: &Connection, _: &Inference) -> Outcome<Completion> {
            panic!("attachment checks do not call the provider")
        }
    }

    #[tokio::test(start_paused = true)]
    async fn document_requests_run_in_parallel_by_default_and_queue_when_configured()
    -> anyhow::Result<()> {
        let mut connection = Connection::new(ProviderMethod::Codex);
        connection.exposed = true;
        connection.models.push(Model {
            id: "test-model".into(),
            name: "Test model".into(),
            reasoning_efforts: vec![],
            default_reasoning_effort: None,
            context_window: 128_000,
            tools: false,
            structured_output: false,
            input_modalities: vec!["text".into()],
        });
        let settings = Arc::new(Mutex::new(State {
            connections: vec![connection],
            ..State::default()
        }));
        let (started, mut starts) = mpsc::unbounded_channel();
        let api = Arc::new(Api(InferenceService::new(
            DocumentBackend {
                settings: settings.clone(),
                started,
            },
            CancellationToken::new(),
        )));
        let check = |id: Uuid| {
            let request = axum::http::Request::post("/v1/attachment-checks")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-request-id", id.to_string())
                .body(Body::from(
                    json!({"model":"test-model","messages":[{"role":"user","content":[{
                        "type":"file","file":{"filename":"test.txt","file_data":"data:text/plain;base64,SGVsbG8="}
                    }]}]}).to_string(),
                ))
                .unwrap();
            dispatch(ExtractState(api.clone()), request)
        };
        let mut parallel = pin!(futures_util::future::join_all(
            (0..3).map(|_| check(Uuid::now_v7()))
        ));
        assert!(poll!(parallel.as_mut()).is_pending());
        for _ in 0..3 {
            starts.try_recv()?.send(()).unwrap();
        }
        for response in parallel.await {
            assert_eq!(response.status(), StatusCode::OK);
        }

        settings.lock().unwrap().network.document_extraction_limit = NonZeroU16::new(1);
        let queued_id = Uuid::now_v7();
        let mut first = pin!(check(Uuid::now_v7()));
        let mut next = pin!(check(Uuid::now_v7()));
        let mut cancelled = pin!(check(queued_id));
        let mut last = pin!(check(Uuid::now_v7()));
        assert!(poll!(first.as_mut()).is_pending());
        let release_first = starts.try_recv()?;
        assert!(poll!(next.as_mut()).is_pending());
        assert!(poll!(cancelled.as_mut()).is_pending());
        assert!(poll!(last.as_mut()).is_pending());
        assert!(matches!(
            starts.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        let cancel = axum::http::Request::post(format!("/v1/inference/{queued_id}/cancel"))
            .body(Body::empty())?;
        assert_eq!(
            dispatch(ExtractState(api.clone()), cancel).await.status(),
            StatusCode::OK
        );
        assert_eq!(cancelled.await.status().as_u16(), 499);
        release_first.send(()).unwrap();
        assert_eq!(first.await.status(), StatusCode::OK);
        assert!(poll!(last.as_mut()).is_pending());
        assert!(matches!(
            starts.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(poll!(next.as_mut()).is_pending());
        let release_next = starts.try_recv()?;
        assert!(poll!(last.as_mut()).is_pending());
        assert!(matches!(
            starts.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        settings.lock().unwrap().network.document_extraction_limit = None;
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(poll!(last.as_mut()).is_pending());
        starts.try_recv()?.send(()).unwrap();
        assert_eq!(last.await.status(), StatusCode::OK);
        release_next.send(()).unwrap();
        assert_eq!(next.await.status(), StatusCode::OK);
        Ok(())
    }

    #[tokio::test]
    async fn public_request_decoders_share_wire_parity_fixtures() -> anyhow::Result<()> {
        let mut connection = Connection::new(ProviderMethod::Codex);
        connection.exposed = true;
        connection.models.push(Model {
            id: "test-model".into(),
            name: "Test model".into(),
            reasoning_efforts: vec!["low".into()],
            default_reasoning_effort: Some("low".into()),
            context_window: 32_000,
            tools: true,
            structured_output: true,
            input_modalities: vec!["text".into()],
        });
        let id = connection.id;
        let api = Arc::new(Api(InferenceService::new(
            WireBackend(State {
                connections: vec![connection],
                ..State::default()
            }),
            CancellationToken::new(),
        )));
        let fixtures: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/router-wire-parity.json"))?;
        for fixture in fixtures["requests"].as_array().unwrap() {
            let surface = fixture["surface"].as_str().unwrap();
            let source = fixture["source"]
                .as_str()
                .unwrap()
                .replace("$REQUEST_ID", &Uuid::now_v7().to_string())
                .replace("$CONNECTION_ID", &id.to_string())
                .replace("$SIMPLE_CONNECTION_ID", &id.simple().to_string());
            let bytes = match source.split_once("$INVALID_UTF8") {
                Some((before, after)) => [before.as_bytes(), &[0xff], after.as_bytes()].concat(),
                None => source.into_bytes(),
            };
            let request = axum::http::Request::post(format!("/v1/{surface}"))
                .header(
                    header::CONTENT_TYPE,
                    fixture["contentType"]
                        .as_str()
                        .unwrap_or("application/json"),
                )
                .body(Body::from(bytes))?;
            let response = dispatch(ExtractState(api.clone()), request).await;
            let successful = response.status().is_success();
            let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
            assert_eq!(
                body["error"]["code"], fixture["code"],
                "{surface}: {}",
                fixture["label"]
            );
            assert_eq!(
                successful,
                fixture["code"].is_null(),
                "{surface}: {}",
                fixture["label"]
            );
            if fixture["tools"].is_array() {
                assert_eq!(body["tools"], fixture["tools"], "{}", fixture["label"]);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn public_endpoints_enforce_the_configured_reasoning_efforts() -> anyhow::Result<()> {
        let mut connection = Connection::new(ProviderMethod::Codex);
        connection.exposed = true;
        connection.models.push(Model {
            id: "test-model".into(),
            name: "Test model".into(),
            reasoning_efforts: vec!["low".into()],
            default_reasoning_effort: Some("low".into()),
            context_window: 32_000,
            tools: false,
            structured_output: false,
            input_modalities: vec!["text".into()],
        });
        let api = Arc::new(Api(InferenceService::new(
            WireBackend(State {
                connections: vec![connection],
                ..State::default()
            }),
            CancellationToken::new(),
        )));
        for (path, mut payload, effort_key) in [
            (
                "/v1/chat/completions",
                json!({"model":"test-model","messages":[{"role":"user","content":"Hello"}]}),
                "reasoning_effort",
            ),
            (
                "/v1/responses",
                json!({"model":"test-model","input":"Hello"}),
                "reasoning",
            ),
        ] {
            let request = |payload: &Value| {
                axum::http::Request::post(path)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
            };
            let default = dispatch(ExtractState(api.clone()), request(&payload)?).await;
            assert_eq!(default.status(), StatusCode::OK);
            let body: Value = serde_json::from_slice(&to_bytes(default.into_body(), 4096).await?)?;
            assert_eq!(body["provider_router"]["reasoning_effort"], "low");

            payload[effort_key] = if effort_key == "reasoning" {
                json!({"effort":"high"})
            } else {
                json!("high")
            };
            let invalid = dispatch(ExtractState(api.clone()), request(&payload)?).await;
            assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
            let body: Value = serde_json::from_slice(&to_bytes(invalid.into_body(), 4096).await?)?;
            assert_eq!(body["error"]["code"], "EFFORT_UNSUPPORTED");
        }
        Ok(())
    }

    #[tokio::test]
    async fn responses_accepts_zstd_and_rejects_invalid_frames_and_excess_expansion()
    -> anyhow::Result<()> {
        let json = br#"{"model":"test-model","input":"test"}"#;
        let request = |bytes| {
            axum::http::Request::post("/v1/responses")
                .header(header::CONTENT_ENCODING, "zstd")
                .body(Body::from(bytes))
        };
        let packed = zstd::encode_all(json.as_slice(), 1)?;
        let (unpacked, size) = inference_body(request(packed)?, Some(openai::Surface::Responses))
            .await
            .unwrap();
        assert_eq!(unpacked["input"], "test");
        assert_eq!(size, json.len());

        let invalid = inference_body(
            request(b"not zstd".to_vec())?,
            Some(openai::Surface::Responses),
        )
        .await
        .unwrap_err();
        assert_eq!(invalid.status, 400);

        let packed = zstd::encode_all(vec![b' '; 30_000].as_slice(), 1)?;
        let oversized = inference_body(request(packed)?, Some(openai::Surface::Responses))
            .await
            .unwrap_err();
        assert_eq!(oversized.status, 413);
        Ok(())
    }

    #[tokio::test]
    async fn browser_file_uploads_are_owned_and_deletable() -> anyhow::Result<()> {
        use crate::infrastructure::{inference::LocalInference, profile::Profile};

        let temp = tempfile::tempdir()?;
        let profile = Profile::open(Some(temp.path().join("profile")))?;
        let (owner, owner_key) = profile.create_client("File owner")?;
        let (_, foreign_key) = profile.create_client("Other client")?;
        profile.update(|state| {
            state.network.browser_origins = vec!["https://client.example".into()];
            Ok(())
        })?;
        let shutdown = CancellationToken::new();
        let api = Arc::new(Api(InferenceService::new(
            LocalInference::new(profile.clone(), shutdown.clone()),
            shutdown.clone(),
        )));
        let upload = |key: &str| {
            axum::http::Request::post("/v1/files")
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .header(header::ORIGIN, "https://client.example")
                .header(header::CONTENT_TYPE, "multipart/form-data; boundary=boundary")
                .body(Body::from(concat!(
                    "--boundary\r\ncontent-disposition: form-data; name=\"purpose\"\r\n\r\nuser_data\r\n",
                    "--boundary\r\ncontent-disposition: form-data; name=\"file\"; filename=\"note.txt\"\r\n",
                    "content-type: application/octet-stream\r\n\r\nHello\r\n--boundary--\r\n"
                )))
        };
        let anonymous = dispatch(ExtractState(api.clone()), upload("local")?).await;
        assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
        let response = dispatch(ExtractState(api.clone()), upload(&owner_key)?).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://client.example"
        );
        let body: Value = serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(body["object"], "file");
        assert_eq!(body["filename"], "note.txt");
        assert_eq!(body["purpose"], "user_data");
        assert_eq!(body["bytes"], 5);
        assert!(body["expires_at"].is_null());
        let id = body["id"].as_str().unwrap();
        let get = |path: &str, key: &str| {
            axum::http::Request::get(path)
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .body(Body::empty())
        };
        let list = dispatch(
            ExtractState(api.clone()),
            get("/v1/files?purpose=user_data&limit=1", &owner_key)?,
        )
        .await;
        let listed: Value = serde_json::from_slice(&to_bytes(list.into_body(), 4096).await?)?;
        assert_eq!(
            listed,
            json!({"object":"list","data":[body],"first_id":id,"last_id":id,"has_more":false})
        );
        let next = dispatch(
            ExtractState(api.clone()),
            get(&format!("/v1/files?after={id}"), &owner_key)?,
        )
        .await;
        let next: Value = serde_json::from_slice(&to_bytes(next.into_body(), 4096).await?)?;
        assert_eq!(next["data"], json!([]));
        let metadata = dispatch(
            ExtractState(api.clone()),
            get(&format!("/v1/files/{id}"), &owner_key)?,
        )
        .await;
        assert_eq!(metadata.status(), StatusCode::OK);
        let content_path = format!("/v1/files/{id}/content");
        let content = dispatch(ExtractState(api.clone()), get(&content_path, &owner_key)?).await;
        assert_eq!(content.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(content.into_body(), 4096).await?.as_ref(),
            b"Hello"
        );
        let foreign_content =
            dispatch(ExtractState(api.clone()), get(&content_path, &foreign_key)?).await;
        assert_eq!(foreign_content.status(), StatusCode::NOT_FOUND);
        let preflight = axum::http::Request::builder()
            .method(Method::OPTIONS)
            .uri(format!("/v1/files/{id}"))
            .header(header::ORIGIN, "https://client.example")
            .header(header::ACCESS_CONTROL_REQUEST_METHOD, "DELETE")
            .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
            .body(Body::empty())?;
        let approved = dispatch(ExtractState(api.clone()), preflight).await;
        assert_eq!(approved.status(), StatusCode::NO_CONTENT);
        assert!(
            approved.headers()[header::ACCESS_CONTROL_ALLOW_METHODS]
                .to_str()?
                .contains("DELETE")
        );
        let delete = |key: &str| {
            axum::http::Request::delete(format!("/v1/files/{id}"))
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .header(header::ORIGIN, "https://client.example")
                .body(Body::empty())
        };
        let foreign = dispatch(ExtractState(api.clone()), delete(&foreign_key)?).await;
        assert_eq!(foreign.status(), StatusCode::NOT_FOUND);
        let deleted = dispatch(ExtractState(api.clone()), delete(&owner_key)?).await;
        assert_eq!(deleted.status(), StatusCode::OK);
        let receipt: Value = serde_json::from_slice(&to_bytes(deleted.into_body(), 4096).await?)?;
        assert_eq!(receipt, json!({"id":id,"object":"file","deleted":true}));
        assert_eq!(
            dispatch(ExtractState(api.clone()), delete(&owner_key)?)
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        for key in [&owner_key, &foreign_key] {
            let response = dispatch(ExtractState(api.clone()), upload(key)?).await;
            assert_eq!(response.status(), StatusCode::OK);
        }
        let storage = profile.dir.join("files");
        assert_eq!(std::fs::read_dir(&storage)?.count(), 2);
        profile.revoke_client(owner)?;
        assert_eq!(std::fs::read_dir(&storage)?.count(), 1);
        let revoked = dispatch(ExtractState(api.clone()), get("/v1/files", &owner_key)?).await;
        assert_eq!(revoked.status(), StatusCode::UNAUTHORIZED);
        let retained = dispatch(ExtractState(api), get("/v1/files", &foreign_key)?).await;
        assert_eq!(retained.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&to_bytes(retained.into_body(), 4096).await?)?;
        assert_eq!(body["data"].as_array().unwrap().len(), 1);
        shutdown.cancel();
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn client_cancellation_releases_the_request_and_blocks_replay() -> anyhow::Result<()> {
        let mut connection = Connection::new(ProviderMethod::Codex);
        connection.exposed = true;
        connection.models.push(Model {
            id: "test-model".into(),
            name: "Test model".into(),
            reasoning_efforts: vec![],
            default_reasoning_effort: None,
            context_window: 128_000,
            tools: false,
            structured_output: false,
            input_modalities: vec!["text".into()],
        });
        let started = Arc::new(Notify::new());
        let backend = PendingBackend {
            state: State {
                connections: vec![connection],
                ..State::default()
            },
            started: started.clone(),
        };
        let api = Arc::new(Api(InferenceService::new(
            backend,
            CancellationToken::new(),
        )));
        let infer = |id: Uuid| {
            axum::http::Request::post("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json")
                .header("x-request-id", id.to_string())
                .body(Body::from(
                    json!({"model":"test-model","messages":[{"role":"user","content":"Hello"}]})
                        .to_string(),
                ))
        };
        let id = Uuid::now_v7();
        let cancel =
            axum::http::Request::post(format!("/v1/inference/{id}/cancel")).body(Body::empty())?;
        let (cancelled, accepted) =
            tokio::join!(dispatch(ExtractState(api.clone()), infer(id)?), async {
                tokio::time::timeout(Duration::from_secs(1), async {
                    started.notified().await;
                    dispatch(ExtractState(api.clone()), cancel).await
                })
                .await
            });
        assert_eq!(accepted?.status(), StatusCode::OK);
        let replay = dispatch(ExtractState(api.clone()), infer(id)?).await;
        assert_eq!(replay.status(), StatusCode::CONFLICT);
        assert_eq!(cancelled.status(), 499);
        let body: Value = serde_json::from_slice(&to_bytes(cancelled.into_body(), 4096).await?)?;
        assert_eq!(body["error"]["code"], "CANCELLED");
        Ok(())
    }

    struct DynamicCatalogBackend {
        state: Arc<Mutex<State>>,
        catalog: Arc<Mutex<anyhow::Result<Vec<Model>>>>,
        fetches: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl InferenceBackend for DynamicCatalogBackend {
        fn settings(&self) -> anyhow::Result<State> {
            Ok(self.state.lock().unwrap().clone())
        }
        async fn prepare_documents(
            &self,
            messages: Vec<Message>,
            _: &Model,
            _: Option<Uuid>,
            _: bool,
            _: usize,
        ) -> Outcome<Vec<Message>> {
            Ok(messages)
        }
        async fn catalog(&self, _: &Connection) -> anyhow::Result<Vec<Model>> {
            self.fetches
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match &*self.catalog.lock().unwrap() {
                Ok(models) => Ok(models.clone()),
                Err(error) => Err(anyhow::anyhow!("{error}")),
            }
        }
        async fn complete(
            &self,
            connection: &Connection,
            request: &Inference,
        ) -> Outcome<Completion> {
            Ok(Completion {
                request_id: request.request_id,
                output: crate::application::contracts::OutputChoice {
                    content: "ok".into(),
                    ..crate::application::contracts::OutputChoice::default()
                },
                additional_choices: vec![],
                usage: Some(crate::application::contracts::Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    cached_input_tokens: None,
                    cache_write_tokens: None,
                    duration_ms: None,
                }),
                provider: connection.method.provider().into(),
                method: connection.method,
                model: request.model.clone(),
                reasoning_effort: request.reasoning_effort.clone(),
                continuation: None,
            })
        }
    }

    #[tokio::test]
    async fn expose_all_models_fetches_live_catalog_falls_back_on_error_and_infers_new_models()
    -> anyhow::Result<()> {
        let model = |id: &str, efforts: &[&str], default: Option<&str>| Model {
            id: id.into(),
            name: id.into(),
            reasoning_efforts: efforts.iter().map(|s| (*s).to_owned()).collect(),
            default_reasoning_effort: default.map(str::to_owned),
            context_window: 128_000,
            tools: true,
            structured_output: true,
            input_modalities: vec!["text".into()],
        };
        let mut connection = Connection::new(ProviderMethod::Codex);
        connection.exposed = true;
        connection.expose_all_models = true;
        connection
            .models
            .push(model("manual-only", &["low"], Some("low")));
        let conn_id = connection.id;
        let state = Arc::new(Mutex::new(State {
            connections: vec![connection],
            ..State::default()
        }));
        let catalog = Arc::new(Mutex::new(Err(anyhow::anyhow!("upstream offline"))));
        let fetches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let api = Arc::new(Api(InferenceService::new(
            DynamicCatalogBackend {
                state: state.clone(),
                catalog: catalog.clone(),
                fetches: fetches.clone(),
            },
            CancellationToken::new(),
        )));

        let get_json = |path: &str| {
            let api = api.clone();
            let path = path.to_owned();
            async move {
                let response = dispatch(
                    ExtractState(api),
                    axum::http::Request::get(&path).body(Body::empty()).unwrap(),
                )
                .await;
                assert_eq!(response.status(), StatusCode::OK);
                serde_json::from_slice::<Value>(
                    &to_bytes(response.into_body(), 16384).await.unwrap(),
                )
                .unwrap()
            }
        };

        // Cold failure returns 0 models instead of failing the request.
        let cold = get_json("/v1/models").await;
        assert_eq!(cold["data"].as_array().unwrap().len(), 0);
        assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Live catalog returns non-hidden models and includes expose_all_models on /v1/providers.
        *catalog.lock().unwrap() = Ok(vec![
            model("gpt-live-1", &["low", "high"], Some("high")),
            model("gpt-reserve", &["low"], Some("low")),
        ]);
        let listed = get_json("/v1/models").await;
        assert_eq!(listed["data"].as_array().unwrap().len(), 1);
        assert_eq!(listed["data"][0]["id"], format!("{conn_id}/gpt-live-1"));
        assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 2);

        let providers = get_json("/v1/providers").await;
        assert_eq!(providers["providers"][0]["expose_all_models"], true);
        assert_eq!(
            providers["providers"][0]["models"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 3);

        // Subsequent failure falls back to the last-known cached catalog.
        *catalog.lock().unwrap() = Err(anyhow::anyhow!("transient outage"));
        let stale = get_json("/v1/models").await;
        assert_eq!(stale["data"].as_array().unwrap().len(), 1);
        assert_eq!(stale["data"][0]["id"], format!("{conn_id}/gpt-live-1"));

        // Newly dropped model is picked up on inference cache miss and uses catalog default effort.
        *catalog.lock().unwrap() = Ok(vec![
            model("gpt-live-1", &["low", "high"], Some("high")),
            model("gpt-brand-new", &["low", "medium", "high"], Some("medium")),
        ]);
        let infer_req = axum::http::Request::post("/v1/chat/completions")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "model": "gpt-brand-new",
                    "messages": [{"role": "user", "content": "Hello"}]
                })
                .to_string(),
            ))?;
        let infer_res = dispatch(ExtractState(api.clone()), infer_req).await;
        assert_eq!(infer_res.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&to_bytes(infer_res.into_body(), 4096).await?)?;
        assert_eq!(body["provider_router"]["model"], "gpt-brand-new");
        assert_eq!(body["provider_router"]["reasoning_effort"], "medium");

        // Disabling expose_all_models restores the preserved manual selection.
        state.lock().unwrap().connections[0].expose_all_models = false;
        let restored = get_json("/v1/models").await;
        assert_eq!(restored["data"].as_array().unwrap().len(), 1);
        assert_eq!(restored["data"][0]["id"], format!("{conn_id}/manual-only"));
        let restored_providers = get_json("/v1/providers").await;
        assert_eq!(
            restored_providers["providers"][0]["expose_all_models"],
            false
        );
        Ok(())
    }
}
