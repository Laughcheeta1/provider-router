//! Direct provider adapters. Application tools are exchanged as data.
mod codex_auth;
mod discovery;
use crate::{
    application::{
        contracts::{
            Completion as InferenceCompletion, Continuation, FinishReason, Invocation,
            OutputChoice, Request, ToolCall, Usage,
        },
        management::{self, SettingsRepository},
    },
    domain::{Connection, Method, Model, hidden_codex_model},
};
use anyhow::{Result, bail, ensure};
pub use discovery::discover;
use reqwest::{Client, RequestBuilder, Response};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fmt,
    time::{Duration, Instant},
};
const OPENROUTER_URL: &str = "https://openrouter.ai/api/v1";
const CODEX_URL: &str = "https://chatgpt.com/backend-api/codex";
const MAX_PROVIDER_BYTES: usize = 16 * 1024 * 1024;
#[derive(Debug)]
pub struct ProviderError {
    pub status: u16,
    pub code: &'static str,
    pub message: &'static str,
}
impl fmt::Display for ProviderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}
impl std::error::Error for ProviderError {}
fn failure(status: u16, code: &'static str, message: &'static str) -> anyhow::Error {
    ProviderError {
        status,
        code,
        message,
    }
    .into()
}
fn invalid_response() -> anyhow::Error {
    failure(
        502,
        "PROVIDER_RESPONSE_INVALID",
        "The provider returned an invalid response.",
    )
}
pub async fn models(
    client: &Client,
    connection: &Connection,
    key: Option<&str>,
) -> Result<Vec<Model>> {
    match connection.method {
        Method::Codex => {
            let version = discovery::codex_client_version(connection).await;
            let response = codex_request(
                client,
                connection,
                &format!("/models?client_version={version}"),
                None,
                None,
            )
            .await?;
            let catalog: CodexCatalog = bounded_json(response).await?;
            Ok(catalog.models.into_iter().filter_map(codex_model).collect())
        }
        Method::Openrouter => {
            let response = send(
                client
                    .get(format!("{OPENROUTER_URL}/models"))
                    .bearer_auth(openrouter_key(key)?),
            )
            .await?;
            let catalog: OpenRouterCatalog = bounded_json(response).await?;
            Ok(catalog
                .data
                .into_iter()
                .filter_map(openrouter_model)
                .collect())
        }
    }
}
pub async fn infer(
    client: &Client,
    connection: &Connection,
    key: Option<&str>,
    request: &Request,
) -> Result<InferenceCompletion> {
    let serialized = serde_json::to_value(request)?;
    let (mut completion, model_duration) = match connection.method {
        Method::Openrouter => {
            let key = openrouter_key(key)?;
            let payload = openrouter_payload(&serialized)?;
            let started = Instant::now();
            let response = send(
                client
                    .post(format!("{OPENROUTER_URL}/chat/completions"))
                    .bearer_auth(key)
                    .header("X-OpenRouter-Metadata", "enabled")
                    .json(&payload),
            )
            .await?;
            let completion: Value = response.json().await.map_err(|_| invalid_response())?;
            let model_duration = started.elapsed();
            if let Some(error) = openrouter_body_error(&completion) {
                bail!(upstream_body_failure(error));
            }
            let completion: OpenRouterCompletion =
                serde_json::from_value(completion).map_err(|_| invalid_response())?;
            let mut output = openrouter_output(&completion)?;
            if let Some(state) = &mut output.state {
                let upstream = match payload["provider"]["only"][0].as_str() {
                    Some(tag) => Some(tag.to_owned()),
                    None => match (completion.model.as_deref(), completion.selected_provider()) {
                        (Some(model), Some(provider)) => {
                            openrouter_endpoint_tag(client, key, model, provider).await
                        }
                        _ => None,
                    },
                };
                if let Some(tag) = upstream {
                    state["upstream"] = json!(tag);
                } else {
                    output.state = None;
                }
            }
            (output, model_duration)
        }
        Method::Codex => {
            let payload = codex_payload(&serialized)?;
            let started = Instant::now();
            let response = codex_request(
                client,
                connection,
                "/responses",
                Some(&payload),
                serialized["session_id"].as_str(),
            )
            .await?;
            let completed = completed_response(response).await?;
            let model_duration = started.elapsed();
            (
                codex_output(completed, request.compaction == Some(true))?,
                model_duration,
            )
        }
    };
    let continuation = completion
        .state
        .map(|state| {
            serde_json::from_value(state)
                .map(|state| Continuation {
                    connection_id: connection.id,
                    model: request.model.clone(),
                    state,
                })
                .map_err(|_| invalid_response())
        })
        .transpose()?;
    if let Some(usage) = &mut completion.usage {
        usage.duration_ms = Some(model_duration.as_secs_f64() * 1000.0);
    }
    Ok(InferenceCompletion {
        request_id: request.request_id,
        output: completion.output,
        additional_choices: completion.additional_choices,
        usage: completion.usage,
        provider: connection.method.provider().into(),
        method: connection.method,
        model: request.model.clone(),
        reasoning_effort: request.reasoning_effort.clone(),
        continuation,
    })
}
fn openrouter_key(key: Option<&str>) -> Result<&str> {
    key.filter(|key| !key.is_empty()).ok_or_else(|| {
        failure(
            401,
            "OPENROUTER_KEY_REQUIRED",
            "Add an OpenRouter key to this connection in Provider Router.",
        )
    })
}
fn openrouter_payload(request: &Value) -> Result<Value> {
    let mut messages = Vec::new();
    let mut route: Option<(String, String)> = None;
    for message in request["messages"].as_array().into_iter().flatten() {
        let mut message = message.clone();
        if let Some(continuation) = message
            .as_object_mut()
            .and_then(|value| value.remove("continuation"))
        {
            let state = &continuation["state"];
            ensure!(state["format"] == "openrouter_chat", invalid_continuation());
            let upstream = state["upstream"]
                .as_str()
                .filter(|value| !value.is_empty())
                .ok_or_else(invalid_continuation)?;
            let resolved_model = state["resolved_model"]
                .as_str()
                .filter(|value| !value.is_empty())
                .ok_or_else(invalid_continuation)?;
            ensure!(route.as_ref().is_none_or(|(provider, model)| provider == upstream && model == resolved_model), invalid_continuation());
            route = Some((upstream.to_owned(), resolved_model.to_owned()));
            let native = &state["message"];
            let raw_calls = native["tool_calls"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let calls = message["tool_calls"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            ensure!(
                native["role"] == "assistant"
                    && text_content(&native["content"]) == text_content(&message["content"])
                    && raw_calls.len() == calls.len()
                    && raw_calls.iter().zip(calls).all(|(raw, call)| same_call(
                        call,
                        &raw["id"],
                        &raw["function"]["name"],
                        &raw["function"]["arguments"],
                    )),
                invalid_continuation()
            );
            message = native.clone();
            if let Some(fields) = message.as_object_mut() {
                fields.remove(super::inference::CONTINUATION_SIGNATURE);
            }
        }
        messages.push(message);
    }
    if let Some(instructions) = request["provider_options"].get("instructions") {
        messages.insert(0, json!({"role":"system","content":instructions}));
    }
    let mut payload = json!({
        "model": request["model"],
        "messages": messages,
        "stream": false,
        "provider": {"require_parameters": true},
    });
    if let Some((upstream, model)) = route {
        payload["model"] = json!(model);
        payload["provider"]["only"] = json!([upstream]);
        payload["provider"]["allow_fallbacks"] = json!(false);
    }
    if let Some(id) = request.get("session_id") {
        payload["session_id"] = id.clone();
    }
    let model_name = payload["model"]
        .as_str()
        .unwrap_or_default()
        .trim_start_matches('~');
    let claude = model_name.starts_with("anthropic/");
    let openai_breakpoints = model_name
        .strip_prefix("openai/gpt-")
        .and_then(|version| version.split('-').next())
        .and_then(|version| {
            let mut parts = version.split('.');
            let major = parts.next()?.parse::<u32>().ok()?;
            let minor = parts
                .next()
                .map(str::parse::<u32>)
                .transpose()
                .ok()?
                .unwrap_or(0);
            Some((major, minor) >= (5, 6))
        })
        .unwrap_or(false);
    let tools = request["tools"]
        .as_array()
        .filter(|tools| !tools.is_empty());
    let automatic_cache = request["session_id"].is_string() || tools.is_some();
    if claude && automatic_cache {
        payload["cache_control"] = json!({"type": "ephemeral"});
    }
    if openai_breakpoints {
        let mode = if automatic_cache {
            "implicit"
        } else {
            "explicit"
        };
        payload["prompt_cache_options"] = json!({"mode": mode});
    }
    let mut remaining_breakpoints = 3; // The application leaves one slot available for automatic caching.
    for message in payload["messages"].as_array_mut().into_iter().flatten() {
        let eligible_role = matches!(
            message["role"].as_str(),
            Some("system" | "developer" | "user")
        );
        for part in message
            .get_mut("content")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            let Some(block) = part.as_object_mut() else {
                continue;
            };
            if block.remove("prompt_cache_boundary") == Some(Value::Bool(true))
                && (claude || openai_breakpoints)
                && eligible_role
                && remaining_breakpoints > 0
                && block
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.is_empty())
            {
                if claude {
                    block.insert("cache_control".into(), json!({"type": "ephemeral"}));
                } else {
                    block.insert(
                        "prompt_cache_breakpoint".into(),
                        json!({"mode": "explicit"}),
                    );
                }
                remaining_breakpoints -= 1;
            }
        }
    }
    if tools.is_some() {
        payload["tools"] = request["tools"].clone();
    }
    if let Some(effort) = request.get("reasoning_effort") {
        payload["reasoning"] = json!({"effort": effort});
    }
    for key in ["response_format", "tool_choice", "parallel_tool_calls"] {
        if let Some(value) = request.get(key) {
            payload[key] = value.clone();
        }
    }
    if let Some(options) = request["provider_options"].as_object() {
        for (name, value) in options {
            let key = match name.as_str() {
                "max_output_tokens" => "max_completion_tokens",
                "reasoning_options" | "instructions" => continue,
                name => name,
            };
            payload[key] = value.clone();
        }
    }
    Ok(payload)
}
fn invalid_continuation() -> anyhow::Error {
    failure(
        400,
        "INVALID_HISTORY",
        "The assistant continuation is incompatible with this request.",
    )
}
struct Completion {
    output: OutputChoice,
    additional_choices: Vec<OutputChoice>,
    usage: Option<Usage>,
    state: Option<Value>,
}
#[derive(Deserialize)]
struct OpenRouterCompletion {
    choices: Vec<OpenRouterChoice>,
    usage: Option<OpenRouterUsage>,
    provider: Option<String>,
    model: Option<String>,
    openrouter_metadata: Option<Value>,
}
impl OpenRouterCompletion {
    fn selected_provider(&self) -> Option<&str> {
        self.provider.as_deref().or_else(|| {
            self.openrouter_metadata.as_ref()?["endpoints"]["available"]
                .as_array()?
                .iter()
                .find(|endpoint| endpoint["selected"] == true)?["provider"]
                .as_str()
        })
    }
}
async fn openrouter_endpoint_tag(
    client: &Client,
    key: &str,
    model: &str,
    provider: &str,
) -> Option<String> {
    // Completion metadata names the provider. The routing allowlist needs its endpoint tag.
    let (author, name) = model.split_once('/')?;
    let mut url = reqwest::Url::parse(OPENROUTER_URL).ok()?;
    url.path_segments_mut()
        .ok()?
        .extend(["models", author, name, "endpoints"]);
    let response = send(
        client
            .get(url)
            .bearer_auth(key)
            .timeout(Duration::from_secs(3)),
    )
    .await
    .ok()?;
    let catalog: Value = bounded_json(response).await.ok()?;
    endpoint_tag(&catalog, provider).map(str::to_owned)
}
fn endpoint_tag<'a>(catalog: &'a Value, provider: &str) -> Option<&'a str> {
    let mut tags = catalog["data"]["endpoints"]
        .as_array()?
        .iter()
        .filter(|entry| entry["provider_name"] == provider || entry["tag"] == provider)
        .filter_map(|entry| entry["tag"].as_str());
    let tag = tags.next()?;
    tags.all(|other| other == tag).then_some(tag)
}
#[derive(Deserialize)]
struct OpenRouterChoice {
    finish_reason: Option<String>,
    message: OpenRouterMessage,
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    logprobs: Option<Value>,
}
#[derive(Deserialize)]
struct OpenRouterMessage {
    content: Option<String>,
    tool_calls: Option<Vec<Value>>,
    reasoning: Option<Value>,
    reasoning_details: Option<Value>,
}
#[derive(Deserialize)]
struct OpenRouterUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    prompt_tokens_details: Option<Value>,
}
fn openrouter_output(response: &OpenRouterCompletion) -> Result<Completion> {
    let choice = response.choices.first().ok_or_else(invalid_response)?;
    let mut indices = std::collections::HashSet::new();
    let mut choices = response
        .choices
        .iter()
        .enumerate()
        .map(|(position, choice)| {
            let index = choice.index.unwrap_or(position);
            ensure!(
                index < response.choices.len() && indices.insert(index),
                invalid_response()
            );
            let finish_reason = match choice.finish_reason.as_deref() {
                Some("stop") => FinishReason::Stop,
                Some("tool_calls") => FinishReason::ToolCalls,
                Some("length") => FinishReason::Length,
                _ => bail!(incomplete()),
            };
            let tool_calls = choice
                .message
                .tool_calls
                .iter()
                .flatten()
                .map(ToolCall::deserialize)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| {
                    failure(
                        502,
                        "INVALID_COMPLETION",
                        "The provider returned an invalid inference response.",
                    )
                })?;
            Ok(OutputChoice {
                content: choice.message.content.clone().unwrap_or_default(),
                tool_calls,
                index,
                finish_reason: Some(finish_reason),
                logprobs: choice.logprobs.clone(),
            })
        });
    let output = choices.next().ok_or_else(invalid_response)??;
    let additional_choices = choices.collect::<Result<Vec<_>>>()?;
    let mut native = json!({"role": "assistant", "content": choice.message.content});
    if let Some(calls) = &choice.message.tool_calls {
        native["tool_calls"] = json!(calls);
    }
    if let Some(value) = &choice.message.reasoning_details {
        native["reasoning_details"] = value.clone();
    } else if let Some(value) = &choice.message.reasoning {
        native["reasoning"] = value.clone();
    }
    let state = response.model.as_ref().filter(|_| {
        output.finish_reason() != FinishReason::Length
            && (!native["reasoning_details"].is_null() || !native["reasoning"].is_null())
    }).map(|model| json!({"format": "openrouter_chat", "message": native, "resolved_model": model}));
    let usage = response.usage.as_ref().map(|usage| {
        let details = usage.prompt_tokens_details.as_ref();
        Usage {
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
            cached_input_tokens: details.and_then(|details| details["cached_tokens"].as_u64()),
            cache_write_tokens: details.and_then(|details| details["cache_write_tokens"].as_u64()),
            duration_ms: None,
        }
    });
    ensure!(
        usage.is_some()
            || std::iter::once(&output)
                .chain(&additional_choices)
                .all(|choice| choice.finish_reason() == FinishReason::Length),
        invalid_response()
    );
    Ok(Completion {
        output,
        additional_choices,
        state,
        usage,
    })
}
fn codex_content(parts: &[Value], text_kind: &str) -> Vec<Value> {
    parts
        .iter()
        .map(|part| match part["type"].as_str() {
            Some("image_url") => {
                let mut image = json!({
                    "type": "input_image", "image_url": part["image_url"]["url"]
                });
                if let Some(detail) = part["image_url"].get("detail") {
                    image["detail"] = detail.clone();
                }
                image
            }
            Some("input_audio") => part.clone(),
            _ => json!({"type": text_kind, "text": part["text"]}),
        })
        .collect()
}
// Codex rejects explicit breakpoints. Scope the routing hint to marked opening
// instructions, leaving the session header and all conversation items independent.
fn codex_cache_key(request: &Value) -> Option<Value> {
    let mut digest = Sha256::new();
    for field in ["connection_id", "model", "tools", "response_format"] {
        digest.update(request[field].to_string());
    }
    let mut key = None;
    for message in request["messages"].as_array()? {
        if !matches!(
            message["role"].as_str(),
            Some("system" | "developer" | "user")
        ) {
            break;
        }
        digest.update(message["role"].to_string());
        let Some(parts) = message["content"].as_array() else {
            if message["role"] == "user" {
                break;
            }
            digest.update(message["content"].to_string());
            continue;
        };
        for part in parts {
            if part["type"] != "text" {
                return key;
            }
            digest.update(part["text"].to_string());
            if part["prompt_cache_boundary"] == true {
                key = Some(json!(format!("{:x}", digest.clone().finalize())));
            }
        }
        if message["role"] == "user" {
            break;
        }
    }
    key
}

fn codex_payload(request: &Value) -> Result<Value> {
    let mut input = Vec::new();
    for message in request["messages"].as_array().into_iter().flatten() {
        let role = message["role"].as_str().unwrap_or_default();
        if let Some(continuation) = message.get("continuation") {
            let state = &continuation["state"];
            ensure!(state["format"] == "codex_responses", invalid_continuation());
            let items = state["items"].as_array().ok_or_else(invalid_continuation)?;
            let mut calls = message["tool_calls"].as_array().into_iter().flatten();
            for item in items {
                match item["type"].as_str() {
                    Some("compaction")
                        if items.len() == 1
                            && text_content(&message["content"]).is_empty()
                            && crate::application::contracts::is_compaction_item(item) => {}
                    Some("reasoning") if item["encrypted_content"].as_str().is_some() => {}
                    Some("reasoning") => continue,
                    Some("message") if item["role"] == "assistant" => {}
                    Some("function_call")
                        if calls.next().is_some_and(|call| {
                            same_call(call, &item["call_id"], &item["name"], &item["arguments"])
                        }) => {}
                    _ => bail!(invalid_continuation()),
                }
                input.push(item.clone());
            }
            ensure!(calls.next().is_none(), invalid_continuation());
            continue;
        }
        if role == "tool" {
            let call_id = message["tool_call_id"].as_str().ok_or_else(|| {
                failure(
                    400,
                    "INVALID_HISTORY",
                    "Tool results must identify their tool call.",
                )
            })?;
            input.push(json!({
                "type": "function_call_output", "call_id": call_id,
                "output": message["content"].as_array().map_or_else(
                    || message["content"].clone(),
                    |parts| json!(codex_content(parts, "input_text"))
                ),
            }));
            continue;
        }
        let kind = if role == "assistant" {
            "output_text"
        } else {
            "input_text"
        };
        let content = if let Some(parts) = message["content"].as_array() {
            codex_content(parts, kind)
        } else {
            let text = text_content(&message["content"]);
            if text.is_empty() {
                vec![]
            } else {
                vec![json!({"type": kind, "text": text})]
            }
        };
        if !content.is_empty() {
            let role = if role == "system" { "developer" } else { role };
            input.push(json!({"role": role, "content": content}));
        }
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            input.push(json!({
                "type": "function_call", "call_id": call["id"],
                "name": call["function"]["name"], "arguments": call["function"]["arguments"],
            }));
        }
    }
    let compact = request["compaction"] == true;
    if compact {
        input.push(json!({"type": "compaction_trigger"}));
    }
    let tools: Vec<Value> = request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|tool| {
            let mut function = tool["function"].clone();
            function["type"] = json!("function");
            function
        })
        .collect();
    let mut payload = json!({
        "model": request["model"], "instructions": "", "input": input,
        "store": false, "stream": true, "tools": tools,
        "include": ["reasoning.encrypted_content"],
    });
    if let Some(key) = codex_cache_key(request).or_else(|| request.get("session_id").cloned()) {
        payload["prompt_cache_key"] = key;
    }
    if let Some(effort) = request.get("reasoning_effort") {
        payload["reasoning"] = json!({"effort": effort, "summary": "auto"});
    }
    if !compact && let Some(choice) = request.get("tool_choice") {
        payload["tool_choice"] = match choice["type"].as_str() {
            Some("function") => json!({"type": "function", "name": choice["function"]["name"]}),
            Some("allowed_tools") => json!({
                "type": "allowed_tools",
                "mode": choice["allowed_tools"]["mode"],
                "tools": choice["allowed_tools"]["tools"].as_array().into_iter().flatten().map(|tool| {
                    if tool["type"] == "function" && tool.get("function").is_some() {
                        json!({"type":"function", "name":tool["function"]["name"]})
                    } else {
                        tool.clone()
                    }
                }).collect::<Vec<_>>(),
            }),
            _ => choice.clone(),
        };
    }
    if let Some(parallel) = request.get("parallel_tool_calls") {
        payload["parallel_tool_calls"] = parallel.clone();
    }
    if !compact && let Some(format) = request.get("response_format") {
        let format = if let Some(schema) = format["json_schema"].as_object() {
            let mut schema = schema.clone();
            schema.insert("type".into(), json!("json_schema"));
            Value::Object(schema)
        } else {
            format.clone()
        };
        payload["text"] = json!({"format": format});
    }
    if let Some(options) = request["provider_options"].as_object() {
        for (name, value) in options {
            match name.as_str() {
                "max_tokens" | "max_completion_tokens" => {
                    if !options.contains_key("max_completion_tokens")
                        || name == "max_completion_tokens"
                    {
                        payload["max_output_tokens"] = value.clone();
                    }
                }
                "verbosity" => payload["text"]["verbosity"] = value.clone(),
                "reasoning_options" => {
                    for (key, value) in value.as_object().into_iter().flatten() {
                        payload["reasoning"][key] = value.clone();
                    }
                }
                "include" if value.is_array() => {
                    let mut include = value.clone();
                    if let Some(items) = include.as_array_mut()
                        && !items
                            .iter()
                            .any(|item| item == "reasoning.encrypted_content")
                    {
                        items.push(json!("reasoning.encrypted_content"));
                    }
                    payload["include"] = include;
                }
                name => payload[name] = value.clone(),
            }
        }
    }
    Ok(payload)
}
fn same_call(call: &Value, id: &Value, name: &Value, arguments: &Value) -> bool {
    let decode = |value: &Value| {
        value
            .as_str()
            .and_then(|args| serde_json::from_str::<Value>(args).ok())
    };
    call["id"] == *id
        && call["function"]["name"] == *name
        && decode(arguments).is_some_and(|raw| decode(&call["function"]["arguments"]) == Some(raw))
}
fn text_content(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}
async fn codex_request(
    client: &Client,
    connection: &Connection,
    route: &str,
    payload: Option<&Value>,
    session_id: Option<&str>,
) -> Result<Response> {
    let home = codex_auth::CredentialHome::for_connection(connection).await?;
    let mut rejected = None;
    for retry in [false, true] {
        let credentials = home.authorize(client, rejected.as_deref()).await?;
        let url = format!("{CODEX_URL}{route}");
        let request = match payload {
            Some(body) => client.post(&url).json(body),
            None => client.get(&url),
        };
        let mut request = request
            .bearer_auth(&credentials.access_token)
            .header("Accept", "text/event-stream")
            .header("OpenAI-Beta", "responses=experimental")
            .header("originator", "provider_router")
            .header(
                "User-Agent",
                concat!("provider-router/", env!("CARGO_PKG_VERSION")),
            );
        if let Some(account) = credentials.account_id {
            request = request.header("ChatGPT-Account-ID", account);
        }
        // Codex subscription cache affinity uses the Responses session header.
        if let Some(session_id) = session_id {
            request = request.header("session-id", session_id);
        }
        let response = request.send().await.map_err(|_| unavailable())?;
        if response.status().as_u16() == 401 && !retry {
            rejected = Some(credentials.access_token);
            continue;
        }
        return check_status(response).await;
    }
    unreachable!("the final Codex attempt returns a response or error")
}
async fn send(request: RequestBuilder) -> Result<Response> {
    check_status(request.send().await.map_err(|_| unavailable())?).await
}
async fn check_status(response: Response) -> Result<Response> {
    let status = response.status().as_u16();
    if (200..=299).contains(&status) {
        return Ok(response);
    }
    if status == 400
        && let Ok(body) = bounded_json::<Value>(response).await
        && let Some(error) = context_error(&body["error"])
    {
        return Err(error);
    }
    Err(status_failure(status))
}
/// OpenRouter reports failures after its headers inside an HTTP 200 body, possibly without completion fields.
fn openrouter_body_error(completion: &Value) -> Option<&Value> {
    if !completion["error"].is_null() {
        return Some(&completion["error"]);
    }
    completion["choices"]
        .as_array()?
        .iter()
        .map(|choice| &choice["error"])
        .find(|error| !error.is_null())
}
/// An in-body provider error carries the HTTP status the provider would have returned.
fn upstream_body_failure(error: &Value) -> anyhow::Error {
    if let Some(error) = context_error(error) {
        return error;
    }
    match error["code"]
        .as_u64()
        .and_then(|code| u16::try_from(code).ok())
    {
        Some(status @ 400..=599) => status_failure(status),
        _ => incomplete(),
    }
}
fn status_failure(status: u16) -> anyhow::Error {
    match status {
        400 | 413 | 422 => failure(
            400,
            "PROVIDER_REQUEST_REJECTED",
            "The provider rejected the request as invalid.",
        ),
        429 => failure(
            429,
            "PROVIDER_RATE_LIMIT",
            "The provider is currently rate limited.",
        ),
        401 => failure(
            502,
            "PROVIDER_AUTH_REQUIRED",
            "The provider rejected the credential. Check the connection in Provider Router.",
        ),
        _ => unavailable(),
    }
}
fn unavailable() -> anyhow::Error {
    failure(
        502,
        "PROVIDER_UNAVAILABLE",
        "The provider request failed. Check the connection in Provider Router.",
    )
}
async fn bounded_json<T: serde::de::DeserializeOwned>(mut response: Response) -> Result<T> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
        ensure!(
            bytes.len() + chunk.len() <= MAX_PROVIDER_BYTES,
            output_limit()
        );
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid_response())
}
fn output_limit() -> anyhow::Error {
    failure(
        502,
        "PROVIDER_OUTPUT_LIMIT",
        "The provider response exceeded the supported size.",
    )
}
/// Streamed upstream failures keep the meaning of the equivalent HTTP status.
fn context_error(error: &Value) -> Option<anyhow::Error> {
    (error["code"].as_str() == Some("context_length_exceeded")).then(|| {
        failure(
            400,
            "context_length_exceeded",
            "The input exceeds the model's context window.",
        )
    })
}

fn stream_failure(error: &Value) -> anyhow::Error {
    if let Some(error) = context_error(error) {
        return error;
    }
    match error["code"].as_str() {
        Some("server_error") => unavailable(),
        Some("rate_limit_exceeded") => failure(
            429,
            "PROVIDER_RATE_LIMIT",
            "The provider is currently rate limited.",
        ),
        _ => incomplete(),
    }
}
fn incomplete() -> anyhow::Error {
    failure(
        502,
        "INCOMPLETE_COMPLETION",
        "The provider did not finish the response.",
    )
}
async fn completed_response(mut response: Response) -> Result<Value> {
    let mut decoder = CodexSse::default();
    while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
        if let Some(completion) = decoder.feed(&chunk)? {
            return Ok(completion);
        }
    }
    bail!(incomplete())
}
/// Framing stays byte-oriented until all lines of the SSE event have arrived.
#[derive(Default)]
struct CodexSse {
    line: Vec<u8>,
    data: Vec<u8>,
    completed_items: BTreeMap<u64, Value>,
}
impl CodexSse {
    fn feed(&mut self, chunk: &[u8]) -> Result<Option<Value>> {
        for line in chunk.split_inclusive(|byte| *byte == b'\n') {
            self.line.extend_from_slice(line);
            if !line.ends_with(b"\n") {
                continue;
            }
            let line = self.line.strip_suffix(b"\n").unwrap_or_default();
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() {
                if !self.data.is_empty() && self.data != b"[DONE]" {
                    let event: Value =
                        serde_json::from_slice(&self.data).map_err(|_| invalid_response())?;
                    match event["type"].as_str() {
                        Some(kind @ ("response.completed" | "response.incomplete"))
                            if event["response"].is_object() =>
                        {
                            let mut response = event["response"].clone();
                            if kind == "response.incomplete" && response["status"] != "incomplete" {
                                bail!(incomplete());
                            }
                            let terminal =
                                response["output"].as_array().map_or(&[][..], Vec::as_slice);
                            if let Some(items) = self.reconcile_output(terminal) {
                                response["output"] = Value::Array(items);
                            }
                            return Ok(Some(response));
                        }
                        Some("response.output_item.done") if event["item"].is_object() => {
                            let index = event["output_index"]
                                .as_u64()
                                .unwrap_or(self.completed_items.len() as u64);
                            self.completed_items.insert(index, event["item"].clone());
                        }
                        Some("response.failed") => {
                            bail!(stream_failure(&event["response"]["error"]))
                        }
                        Some("error") => bail!(stream_failure(&event)),
                        Some("response.incomplete") => bail!(incomplete()),
                        _ => {}
                    }
                }
                self.data.clear();
            } else if let Some(data) = line.strip_prefix(b"data:") {
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                self.data
                    .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
            }
            self.line.clear();
        }
        Ok(None)
    }

    /// Use streamed reasoning to enrich a consistent terminal decision.
    fn reconcile_output(&self, terminal: &[Value]) -> Option<Vec<Value>> {
        if self.completed_items.is_empty()
            || !self
                .completed_items
                .keys()
                .copied()
                .eq(0..self.completed_items.len() as u64)
        {
            return None;
        }

        let mut streamed = self.completed_items.values();
        if terminal.is_empty() {
            return Some(streamed.cloned().collect());
        }

        let mut output = Vec::new();
        for item in terminal {
            let matching = loop {
                let candidate = streamed.next()?;
                if candidate == item
                    || (candidate["type"] == item["type"]
                        && item["id"].as_str().is_some_and(|id| candidate["id"] == id))
                {
                    break candidate;
                }
                if candidate["type"] == "reasoning" {
                    output.push(candidate.clone());
                }
            };
            let mut merged = matching.as_object()?.clone();
            merged.extend(item.as_object()?.clone());
            output.push(Value::Object(merged));
        }
        output.extend(streamed.filter(|item| item["type"] == "reasoning").cloned());
        Some(output)
    }
}
fn invalid_compaction() -> anyhow::Error {
    failure(
        502,
        "INVALID_COMPACTION",
        "The subscription did not return a valid compaction checkpoint.",
    )
}
fn codex_output(response: Value, compact: bool) -> Result<Completion> {
    let truncated = response["status"] == "incomplete"
        && response["incomplete_details"]["reason"] == "max_output_tokens";
    ensure!(
        response["status"] == "completed" || (truncated && !compact),
        incomplete()
    );
    let mut calls = Vec::new();
    let mut content = String::new();
    let mut checkpoint = None;
    for item in response["output"].as_array().ok_or_else(invalid_response)? {
        match item["type"].as_str() {
            Some("compaction") if compact => {
                ensure!(
                    checkpoint.is_none() && crate::application::contracts::is_compaction_item(item),
                    invalid_compaction()
                );
                checkpoint = Some(item);
            }
            Some("function_call") if compact => bail!(invalid_compaction()),
            Some("function_call") => {
                let id = item["call_id"].as_str().ok_or_else(invalid_response)?;
                let name = item["name"].as_str().ok_or_else(invalid_response)?;
                let arguments = item["arguments"].as_str().ok_or_else(invalid_response)?;
                calls.push(ToolCall::Function {
                    id: id.into(),
                    function: Invocation {
                        name: name.into(),
                        arguments: arguments.into(),
                    },
                });
            }
            Some("message") => {
                for part in item["content"].as_array().ok_or_else(invalid_response)? {
                    match part["type"].as_str() {
                        Some("output_text") => {
                            let text = part["text"].as_str().ok_or_else(invalid_response)?;
                            if !compact {
                                content.push_str(text);
                            }
                        }
                        Some("refusal") => bail!(failure(
                            422,
                            "PROVIDER_REFUSAL",
                            "The provider declined this request."
                        )),
                        _ => {}
                    }
                }
            }
            Some("reasoning") => {}
            _ => bail!(failure(
                502,
                "UNSUPPORTED_PROVIDER_OUTPUT",
                "The subscription returned an unsupported output item."
            )),
        }
    }
    let state = if truncated {
        None
    } else {
        let items = if compact {
            json!([checkpoint.ok_or_else(invalid_compaction)?])
        } else {
            response["output"].clone()
        };
        Some(json!({"format": "codex_responses", "items": items}))
    };
    let usage = &response["usage"];
    let usage = if truncated && usage.is_null() {
        None
    } else {
        Some(Usage {
            input_tokens: usage["input_tokens"]
                .as_u64()
                .ok_or_else(invalid_response)?,
            output_tokens: usage["output_tokens"]
                .as_u64()
                .ok_or_else(invalid_response)?,
            cached_input_tokens: usage["input_tokens_details"]["cached_tokens"].as_u64(),
            cache_write_tokens: usage["input_tokens_details"]["cache_write_tokens"].as_u64(),
            duration_ms: None,
        })
    };
    Ok(Completion {
        output: OutputChoice {
            content,
            tool_calls: calls,
            finish_reason: truncated.then_some(FinishReason::Length),
            ..OutputChoice::default()
        },
        additional_choices: vec![],
        usage,
        state,
    })
}
#[derive(Deserialize)]
struct CodexCatalog {
    models: Vec<CodexModel>,
}
#[derive(Deserialize)]
struct CodexModel {
    slug: String,
    display_name: Option<String>,
    context_window: Option<u64>,
    // Keep the upstream positional catalog slot without using it as a limit.
    #[serde(rename = "max_output_tokens")]
    _unused_catalog_field: Option<serde::de::IgnoredAny>,
    default_reasoning_level: Option<String>,
    #[serde(default)]
    supported_reasoning_levels: Vec<Value>,
    #[serde(default)]
    input_modalities: Vec<String>,
}
fn codex_model(entry: CodexModel) -> Option<Model> {
    let context = entry.context_window.filter(|maximum| *maximum > 0)?;
    if entry.slug.is_empty() || hidden_codex_model(&entry.slug) {
        return None;
    }
    let efforts: Vec<String> = entry
        .supported_reasoning_levels
        .iter()
        .filter_map(|value| {
            value
                .as_str()
                .or_else(|| value["effort"].as_str())
                .map(str::to_owned)
        })
        .collect();
    Some(Model {
        name: entry.display_name.unwrap_or_else(|| entry.slug.clone()),
        id: entry.slug,
        default_reasoning_effort: entry
            .default_reasoning_level
            .filter(|effort| efforts.contains(effort)),
        reasoning_efforts: efforts,
        context_window: context,
        tools: true,
        structured_output: true,
        input_modalities: modalities(&entry.input_modalities),
    })
}
#[derive(Deserialize)]
struct OpenRouterCatalog {
    data: Vec<OpenRouterModel>,
}
#[derive(Deserialize)]
struct OpenRouterModel {
    id: String,
    name: String,
    context_length: Option<u64>,
    #[serde(rename = "top_provider")]
    _unused_provider_metadata: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    supported_parameters: Vec<String>,
    architecture: Option<OpenRouterArchitecture>,
    reasoning: Option<Map<String, Value>>,
}
#[derive(Default, Deserialize)]
struct OpenRouterArchitecture {
    #[serde(default)]
    input_modalities: Vec<String>,
}
fn openrouter_model(entry: OpenRouterModel) -> Option<Model> {
    let context = entry.context_length.filter(|value| *value > 0)?;
    let reasoning = entry.reasoning.unwrap_or_default();
    let mut efforts: Vec<String> = match reasoning.get("supported_efforts") {
        Some(Value::Null) => ["max", "xhigh", "high", "medium", "low", "minimal", "none"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        Some(Value::Array(efforts)) => efforts
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => vec![],
    };
    if reasoning.get("mandatory") == Some(&Value::Bool(true)) {
        efforts.retain(|effort| effort != "none");
    }
    Some(Model {
        id: entry.id,
        name: entry.name,
        default_reasoning_effort: reasoning
            .get("default_effort")
            .and_then(Value::as_str)
            .filter(|effort| efforts.iter().any(|allowed| allowed == *effort))
            .map(str::to_owned),
        reasoning_efforts: efforts,
        context_window: context,
        tools: entry
            .supported_parameters
            .iter()
            .any(|value| value == "tools"),
        structured_output: entry
            .supported_parameters
            .iter()
            .any(|value| value == "structured_outputs"),
        input_modalities: modalities(&entry.architecture.unwrap_or_default().input_modalities),
    })
}
fn modalities(input: &[String]) -> Vec<String> {
    let mut output = vec!["text".into()];
    if input.iter().any(|value| value == "image") {
        output.push("image".into());
    }
    output
}
pub struct Catalog(reqwest::Client);
impl Catalog {
    pub fn new() -> Result<Self> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self(client))
    }
    pub async fn models(
        &self,
        store: &impl SettingsRepository,
        connection: &Connection,
    ) -> Result<Vec<Model>> {
        management::catalog(store, connection, async |connection, key| {
            models(&self.0, connection, key).await
        })
        .await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn wire_parity_fixtures() -> Value {
        serde_json::from_str(include_str!("../../tests/fixtures/router-wire-parity.json")).unwrap()
    }

    #[test]
    fn provider_catalogs_share_wire_parity_fixtures() {
        for fixture in wire_parity_fixtures()["catalogs"].as_array().unwrap() {
            let source = fixture["source"].as_str().unwrap();
            let result: serde_json::Result<Vec<Model>> = match fixture["provider"].as_str().unwrap()
            {
                "codex" => serde_json::from_str::<CodexCatalog>(source)
                    .map(|catalog| catalog.models.into_iter().filter_map(codex_model).collect()),
                "openrouter" => serde_json::from_str::<OpenRouterCatalog>(source).map(|catalog| {
                    catalog
                        .data
                        .into_iter()
                        .filter_map(openrouter_model)
                        .collect()
                }),
                _ => unreachable!(),
            };
            let label = &fixture["label"];
            let expected = &fixture["models"];
            assert_eq!(result.is_ok(), expected.is_array(), "{label}: {result:?}");
            if let Ok(models) = result {
                let expected = expected.as_array().unwrap();
                assert_eq!(models.len(), expected.len(), "{label}");
                for (model, fields) in models.into_iter().zip(expected) {
                    let model = serde_json::to_value(model).unwrap();
                    assert!(model.get("max_output_tokens").is_none(), "{label}");
                    for (key, expected) in fields.as_object().unwrap() {
                        if key == "context_window"
                            && let Some(raw) = expected.as_str()
                        {
                            assert_eq!(model[key].to_string(), raw, "{label}: {key}");
                        } else {
                            assert_eq!(&model[key], expected, "{label}: {key}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn provider_completions_share_wire_parity_fixtures() {
        for fixture in wire_parity_fixtures()["providerCompletions"]
            .as_array()
            .unwrap()
        {
            let source = fixture["source"].as_str().unwrap();
            let result = (|| match fixture["provider"].as_str().unwrap() {
                "codex" => {
                    let data = format!("data: {source}\n\n");
                    codex_output(
                        CodexSse::default()
                            .feed(data.as_bytes())?
                            .ok_or_else(incomplete)?,
                        false,
                    )
                }
                "openrouter" => {
                    let value: Value =
                        serde_json::from_str(source).map_err(|_| invalid_response())?;
                    if let Some(error) = openrouter_body_error(&value) {
                        return Err(upstream_body_failure(error));
                    }
                    let decoded = serde_json::from_value(value).map_err(|_| invalid_response())?;
                    openrouter_output(&decoded)
                }
                _ => unreachable!(),
            })();
            let label = &fixture["label"];
            match result {
                Ok(output) => {
                    assert!(fixture["code"].is_null(), "{label}");
                    assert_eq!(output.output.content, fixture["content"], "{label}");
                }
                Err(error) => {
                    let code = error.downcast_ref::<ProviderError>().unwrap().code;
                    assert_eq!(code, fixture["code"], "{label}: {error}");
                }
            }
        }
    }

    #[test]
    fn codex_catalog_skips_internal_models() {
        let catalog: CodexCatalog = serde_json::from_value(json!({"models": [
            {"slug": "gpt-6-sol", "display_name": "GPT-6-Sol", "context_window": 272000},
            {"slug": "codex-auto-review", "display_name": "Codex Auto Review", "context_window": 272000},
            {"slug": "gpt-reserve", "display_name": "GPT-Reserve", "context_window": 32000}
        ]}))
        .unwrap();
        let ids: Vec<String> = catalog
            .models
            .into_iter()
            .filter_map(codex_model)
            .map(|model| model.id)
            .collect();
        assert_eq!(ids, ["gpt-6-sol"]);
    }
    #[test]
    fn codex_stream_preserves_split_unicode_and_rejects_incomplete_completion() {
        let event = "event: response.completed\r\ndata: {\"type\":\"response.completed\",\r\ndata: \"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"valid 🌿\"}]}],\"usage\":{\"input_tokens\":2,\"output_tokens\":3}}}\r\n\r\n";
        let mut decoder = CodexSse::default();
        let output = event
            .as_bytes()
            .chunks(3)
            .find_map(|chunk| decoder.feed(chunk).unwrap())
            .expect("complete stream");
        let completion = codex_output(output, false).unwrap();
        assert_eq!(completion.output.content, "valid 🌿");
        assert_eq!(completion.usage.unwrap().output_tokens, 3);
        assert!(
            CodexSse::default()
                .feed(b"data: {\"type\":\"response.incomplete\"}\n\n")
                .is_err()
        );
    }
    #[test]
    fn codex_token_limit_preserves_partial_text_and_unreported_usage() {
        let event = json!({"type":"response.incomplete","response": {
            "status":"incomplete",
            "incomplete_details":{"reason":"max_output_tokens"},
            "output":[{"type":"message", "status":"incomplete", "content":[{"type":"output_text","text":"Partial"}]}],
            "usage":null
        }});
        let response = CodexSse::default()
            .feed(format!("data: {event}\n\n").as_bytes())
            .unwrap()
            .unwrap();
        let completion = codex_output(response, false).unwrap();
        assert_eq!(completion.output.content, "Partial");
        assert!(completion.output.finish_reason() == FinishReason::Length);
        assert!(completion.usage.is_none());
        assert!(completion.state.is_none());
    }
    #[test]
    fn codex_stream_retains_reasoning_in_completed_output_item_events() {
        let reasoning = json!({"type":"reasoning","id":"rs_test","encrypted_content":"opaque"});
        let terminal_reasoning = json!({"type":"reasoning","id":"rs_test","summary":[]});
        let call = json!({"type":"function_call","id":"fc_test","call_id":"call_test","name":"lookup","arguments":"{}"});
        let events = [
            json!({"type":"response.output_item.done", "item":reasoning}),
            json!({"type":"response.output_item.done", "item":call}),
            json!({"type":"response.completed", "response":{"status":"completed", "output":[terminal_reasoning,call]}}),
        ];
        let mut decoder = CodexSse::default();
        let outcome = events
            .iter()
            .find_map(|event| {
                decoder
                    .feed(format!("data: {event}\n\n").as_bytes())
                    .unwrap()
            })
            .unwrap();
        assert_eq!(outcome["output"][0]["encrypted_content"], "opaque");
        assert_eq!(outcome["output"][0]["summary"], json!([]));
        assert_eq!(outcome["output"][1], call);
    }
    #[test]
    fn codex_stream_keeps_terminal_output_and_omits_interim_calls() {
        let interim = json!({
            "type":"function_call", "id":"fc_interim", "call_id":"call_interim",
            "name":"lookup", "arguments":"{}",
        });
        let terminal = json!({
            "type":"message", "id":"msg_final", "role":"assistant",
            "content":[{"type":"output_text","text":"Final answer."}],
        });
        for has_final_event in [false, true] {
            let mut events =
                vec![json!({"type":"response.output_item.done", "output_index":0, "item":interim})];
            if has_final_event {
                events.push(
                    json!({"type":"response.output_item.done", "output_index":1, "item":terminal}),
                );
            }
            events.push(json!({"type":"response.completed", "response":{
                "status":"completed", "output":[terminal], "usage":{"input_tokens":3,"output_tokens":2},
            }}));
            let mut decoder = CodexSse::default();
            let response = events
                .iter()
                .find_map(|event| {
                    decoder
                        .feed(format!("data: {event}\n\n").as_bytes())
                        .unwrap()
                })
                .unwrap();
            let completion = codex_output(response, false).unwrap();
            assert_eq!(completion.output.content, "Final answer.");
            assert!(completion.output.tool_calls.is_empty());
        }
    }
    #[test]
    fn openrouter_body_errors_keep_upstream_status_meaning() {
        let cases = [
            (
                json!({"code": 502, "message": "Provider disconnected"}),
                502,
                "PROVIDER_UNAVAILABLE",
            ),
            (
                json!({"code": 402, "message": "Insufficient credits"}),
                502,
                "PROVIDER_UNAVAILABLE",
            ),
            (
                json!({"code": 429, "message": "Rate limited"}),
                429,
                "PROVIDER_RATE_LIMIT",
            ),
            (
                json!({"code": 400, "message": "Bad request"}),
                400,
                "PROVIDER_REQUEST_REJECTED",
            ),
            (json!({"message": "Unknown"}), 502, "INCOMPLETE_COMPLETION"),
        ];
        for (error, status, code) in cases {
            let top_level = upstream_body_failure(&error)
                .downcast::<ProviderError>()
                .unwrap();
            assert_eq!((top_level.status, top_level.code), (status, code));
            // OpenRouter's documented mid-generation failure has partial output and no usage.
            let choice = json!({
                "choices": [{"finish_reason": "error", "message": {"content": "partial"}, "error": error}],
            });
            let in_choice = upstream_body_failure(openrouter_body_error(&choice).unwrap())
                .downcast::<ProviderError>()
                .unwrap();
            assert_eq!((in_choice.status, in_choice.code), (status, code));
        }
        let completion = json!({
            "error": null,
            "choices": [{"finish_reason": "stop", "message": {"content": "done"}, "error": null}],
        });
        assert!(openrouter_body_error(&completion).is_none());
    }
    #[test]
    fn codex_stream_failures_keep_upstream_availability_meaning() {
        let cases: [(&[u8], u16, &str); 5] = [
            (b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"server_error\"}}}\n\n", 502, "PROVIDER_UNAVAILABLE"),
            (b"data: {\"type\":\"error\",\"code\":\"server_error\"}\n\n", 502, "PROVIDER_UNAVAILABLE"),
            (b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"rate_limit_exceeded\"}}}\n\n", 429, "PROVIDER_RATE_LIMIT"),
            (b"data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"invalid_prompt\"}}}\n\n", 502, "INCOMPLETE_COMPLETION"),
            (b"data: {\"type\":\"response.incomplete\"}\n\n", 502, "INCOMPLETE_COMPLETION"),
        ];
        for (event, status, code) in cases {
            let error = CodexSse::default()
                .feed(event)
                .unwrap_err()
                .downcast::<ProviderError>()
                .unwrap();
            assert_eq!((error.status, error.code), (status, code));
        }
    }
    #[test]
    fn codex_affinity_tracks_marked_prefix_across_sessions_and_tool_rounds() {
        let mut request = json!({"model":"test","session_id":"first","messages":[
            {"role":"system","content":[{"type":"text","text":"stable","prompt_cache_boundary":true},
                                       {"type":"text","text":"changing"}]},
            {"role":"user","content":"document"}
        ]});
        let key = |r: &Value| codex_payload(r).unwrap()["prompt_cache_key"].clone();
        let original = key(&request);
        assert_eq!(original.as_str().unwrap().len(), 64);
        request["session_id"] = json!("second");
        request["messages"][0]["content"][1]["text"] = json!("new");
        request["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"tool","tool_call_id":"id","content":"result"}));
        assert_eq!(key(&request), original);
        let mut other = request.clone();
        other["tools"] = json!([{"function":{"name":"another_tool"}}]);
        assert_ne!(key(&other), original);
        request["messages"][0]["content"][0]["text"] = json!("different");
        assert_ne!(key(&request), original);
        request["messages"][0]["content"][0]["prompt_cache_boundary"] = json!(false);
        assert_eq!(key(&request), "second");
        request.as_object_mut().unwrap().remove("session_id");
        assert!(key(&request).is_null());
    }

    #[test]
    fn codex_payload_carries_images_tool_calls_and_structured_response() {
        let request = json!({
            "model": "codex-test",
            "messages": [
                {"role":"system","content":[{"type":"text","text":"instructions","prompt_cache_boundary":true}]},
                {"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AA=="}}]},
                {"role":"assistant","content":null,"tool_calls":[{"id":"call_test","type":"function","function":{"name":"lookup","arguments":"{}"}}]},
                {"role":"tool","tool_call_id":"call_test","content":"result"},
            ],
            "response_format": {"type":"json_schema","json_schema":{"name":"result","schema":{"type":"object"}}},
        });
        let payload = codex_payload(&request).unwrap();
        assert_eq!(payload["input"][0]["role"], "developer");
        assert_eq!(
            payload["input"][0]["content"],
            json!([{"type":"input_text","text":"instructions"}])
        );
        assert!(payload.get("prompt_cache_options").is_none());
        assert_eq!(
            payload["input"][1]["content"][0]["image_url"],
            "data:image/png;base64,AA=="
        );
        assert_eq!(payload["input"][2]["name"], "lookup");
        assert_eq!(payload["input"][3]["output"], "result");
        assert_eq!(payload["text"]["format"]["name"], "result");
        assert!(payload.get("max_output_tokens").is_none());
        assert_eq!(payload["store"], false);
    }
    #[test]
    fn openrouter_marks_the_three_stable_claude_prefixes_and_keeps_automatic_caching() {
        let mut request = json!({
            "model":"anthropic/claude-sonnet-5",
            "session_id":"019a1111-1111-7111-8111-111111111111",
            "messages":[
                {"role":"system","content":[
                    {"type":"text","text":"Instructions","prompt_cache_boundary":true},
                    {"type":"text","text":"Skills","prompt_cache_boundary":true}
                ]},
                {"role":"user","content":[{"type":"text","text":"Opening","prompt_cache_boundary":true}]},
                {"role":"user","content":[{"type":"text","text":"Question","prompt_cache_boundary":true}]}
            ]
        });
        let ephemeral = json!({"type":"ephemeral"});
        let claude = openrouter_payload(&request).unwrap();
        assert_eq!(claude["cache_control"], ephemeral);
        assert_eq!(
            claude["messages"][0]["content"][0]["cache_control"],
            ephemeral
        );
        assert_eq!(
            claude["messages"][0]["content"][1]["cache_control"],
            ephemeral
        );
        assert_eq!(
            claude["messages"][1]["content"][0]["cache_control"],
            ephemeral
        );
        assert_eq!(
            claude["messages"][2]["content"][0],
            json!({"type":"text","text":"Question"})
        );
        assert!(!claude.to_string().contains("prompt_cache_boundary"));

        request.as_object_mut().unwrap().remove("session_id");
        let single_call = openrouter_payload(&request).unwrap();
        assert!(single_call.get("cache_control").is_none());
        assert_eq!(
            single_call["messages"][1]["content"][0]["cache_control"],
            ephemeral
        );

        request["model"] = json!("openai/gpt-6-sol");
        let openai = openrouter_payload(&request).unwrap();
        assert_eq!(openai["prompt_cache_options"], json!({"mode":"explicit"}));
        assert_eq!(
            openai["messages"][1]["content"][0]["prompt_cache_breakpoint"],
            json!({"mode":"explicit"})
        );
        assert!(
            openai["messages"][2]["content"][0]
                .get("prompt_cache_breakpoint")
                .is_none()
        );

        request["tools"] = json!([{"type":"function","function":{"name":"lookup"}}]);
        let with_tools = openrouter_payload(&request).unwrap();
        assert_eq!(
            with_tools["prompt_cache_options"],
            json!({"mode":"implicit"})
        );

        request["model"] = json!("google/gemini-3.1-pro-preview");
        let gemini = openrouter_payload(&request).unwrap().to_string();
        assert!(!gemini.contains("cache_control"));
        assert!(!gemini.contains("prompt_cache_options"));
        assert!(!gemini.contains("prompt_cache_boundary"));
    }
    #[test]
    fn codex_compacts_explicitly_and_reuses_the_opaque_result() {
        let request = json!({
            "model": "gpt-6-luna",
            "messages": [{"role": "user", "content": "Summarize this history."}],
            "tool_choice": "required",
            "compaction": true
        });
        let payload = codex_payload(&request).unwrap();
        assert_eq!(
            payload["input"].as_array().unwrap().last().unwrap(),
            &json!({"type": "compaction_trigger"})
        );
        assert!(payload.get("tool_choice").is_none());

        let item =
            json!({"id": "cmp_test", "type": "compaction", "encrypted_content": "test-data"});
        let response = json!({
            "status": "completed",
            "output": [item],
            "usage": {"input_tokens": 5, "output_tokens": 1}
        });
        let result = codex_output(response.clone(), true).unwrap();
        assert!(result.output.content.is_empty());
        assert!(result.output.tool_calls.is_empty());
        let mut continuation = request;
        continuation["compaction"] = json!(false);
        continuation["messages"] = json!([
            {"role": "assistant", "content": "", "continuation": {"state": result.state}},
            {"role": "user", "content": "Continue this work."}
        ]);
        let continued = codex_payload(&continuation).unwrap();
        assert_eq!(continued["input"][0], item);
        assert_eq!(continued["input"].as_array().unwrap().len(), 2);
        assert!(codex_output(response, false).is_err());
        assert!(
            codex_output(
                json!({"status": "completed", "output": [], "usage": {"input_tokens": 5, "output_tokens": 0}}),
                true
            ).is_err()
        );
    }

    #[test]
    fn codex_replays_the_original_ordered_output_before_tool_results() {
        let reasoning =
            json!({"type":"reasoning", "id":"rs_test", "encrypted_content":"opaque", "summary":[]});
        let call = json!({"type":"function_call", "id":"fc_test", "call_id":"call_test", "name":"lookup", "arguments":"{ }"});
        let completion = codex_output(json!({
            "status":"completed", "output":[reasoning, call],
            "usage":{"input_tokens":1200,"output_tokens":20,"input_tokens_details":{"cached_tokens":1024}},
        }), false).unwrap();
        let payload = codex_payload(&json!({"model":"test", "messages":[
            {"role":"user","content":"Find the value"},
            {"role":"assistant","content":"","tool_calls":[{"type":"function","id":"call_test",
                "function":{"name":"lookup","arguments":"{}"}}],"continuation":{"state":completion.state}},
            {"role":"tool","tool_call_id":"call_test","content":"value"},
        ]})).unwrap();
        assert_eq!(payload["input"][1], reasoning);
        assert_eq!(payload["input"][2], call);
        assert_eq!(payload["input"][3]["call_id"], "call_test");
        assert_eq!(payload["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(completion.usage.unwrap().cached_input_tokens, Some(1024));
    }
    #[test]
    fn openrouter_preserves_tools_reasoning_and_usage() {
        let tool =
            json!({"type":"function","function":{"name":"lookup","parameters":{"type":"object"}}});
        let request = json!({
            "model":"test/model",
            "messages":[{"role":"user","content":"Find the entry."}],
            "tools":[tool],
            "tool_choice":"required",
            "reasoning_effort":"low",
        });
        let payload = openrouter_payload(&request).unwrap();
        assert_eq!(payload["tools"][0], tool);
        assert_eq!(payload["tool_choice"], "required");
        assert_eq!(payload["reasoning"]["effort"], "low");
        assert!(payload.get("max_tokens").is_none());
        let tool_call = json!({"type":"function","id":"call_test","function":{"name":"lookup","arguments":"{}"}});
        let reasoning = json!([{"type":"reasoning.encrypted", "id":"rs_test", "data":"opaque"}]);
        let completion = json!({
            "model":"test/resolved",
            "openrouter_metadata":{"endpoints":{"available":[{"selected":true,"provider":"OpenAI"}]}},
            "choices":[{"finish_reason":"tool_calls","message":{"content":null,"tool_calls":[tool_call],"reasoning_details":reasoning}}],
            "usage":{"prompt_tokens":14,"completion_tokens":3,"prompt_tokens_details":{"cached_tokens":7,"cache_write_tokens":4}},
        });
        let upstream: OpenRouterCompletion = serde_json::from_value(completion).unwrap();
        let endpoints = json!({"data":{"endpoints":[{"provider_name":"OpenAI","tag":"openai"}]}});
        let tag = endpoint_tag(&endpoints, upstream.selected_provider().unwrap()).unwrap();
        let mut accepted = openrouter_output(&upstream).unwrap();
        let state = accepted.state.as_mut().unwrap();
        state["upstream"] = json!(tag);
        state["message"][super::super::inference::CONTINUATION_SIGNATURE] = json!("test signature");
        assert_eq!(json!(accepted.output.tool_calls), json!([tool_call]));
        let usage = accepted.usage.unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (14, 3));
        assert_eq!(
            (usage.cached_input_tokens, usage.cache_write_tokens),
            (Some(7), Some(4))
        );
        let continuation = openrouter_payload(&json!({"model":"test/model", "session_id":"test-session", "messages":[
            {"role":"assistant","content":"","tool_calls":[tool_call],"continuation":{"state":accepted.state}},
            {"role":"tool","tool_call_id":"call_test","content":"result"},
        ]})).unwrap();
        assert_eq!(continuation["messages"][0]["reasoning_details"], reasoning);
        assert!(
            continuation["messages"][0]
                .get(super::super::inference::CONTINUATION_SIGNATURE)
                .is_none()
        );
        assert_eq!(continuation["provider"]["only"], json!(["openai"]));
        assert_eq!(continuation["model"], "test/resolved");
        assert_eq!(continuation["session_id"], "test-session");
    }
    #[test]
    fn openrouter_keeps_secondary_choices_and_partial_answers() {
        let logprobs =
            json!({"content":[{"token":"Partial","logprob":-0.1,"bytes":null,"top_logprobs":[]}]});
        let upstream = serde_json::from_value(json!({
            "choices":[
                {"index":0,"finish_reason":"stop","message":{"content":"First"}},
                {"index":1,"finish_reason":"length","message":{"content":"Partial"},"logprobs":logprobs}
            ],
            "usage":{"prompt_tokens":2,"completion_tokens":4},
        })).unwrap();
        let completion = openrouter_output(&upstream).unwrap();
        assert_eq!(completion.output.content, "First");
        let [partial] = completion.additional_choices.as_slice() else {
            panic!("missing choice")
        };
        assert_eq!((partial.index, partial.content.as_str()), (1, "Partial"));
        assert!(partial.finish_reason() == FinishReason::Length);
        assert_eq!(partial.logprobs.as_ref(), Some(&logprobs));

        let upstream = serde_json::from_value(json!({
            "choices":[{"finish_reason":"length","message":{"content":"Partial"}}], "usage":null,
        }))
        .unwrap();
        let completion = openrouter_output(&upstream).unwrap();
        assert_eq!(completion.output.content, "Partial");
        assert!(completion.usage.is_none());
    }
    #[test]
    fn openrouter_tool_calls_reject_unknown_fields_at_the_completion_boundary() {
        let fixtures: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/router-wire-parity.json"))
                .unwrap();
        let upstream: OpenRouterCompletion = serde_json::from_value(json!({
            "choices": [{"finish_reason": "tool_calls", "message": {"tool_calls": [fixtures["openRouterToolCall"]]}}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 2}
        }))
        .unwrap();
        let error = openrouter_output(&upstream).err().unwrap();
        assert_eq!(
            error.downcast_ref::<ProviderError>().unwrap().code,
            "INVALID_COMPLETION"
        );
    }
    #[tokio::test]
    async fn upstream_statuses_distinguish_request_rejections_from_provider_failures() {
        let cases = [
            (400, 400, "PROVIDER_REQUEST_REJECTED"),
            (413, 400, "PROVIDER_REQUEST_REJECTED"),
            (422, 400, "PROVIDER_REQUEST_REJECTED"),
            (401, 502, "PROVIDER_AUTH_REQUIRED"),
            (403, 502, "PROVIDER_UNAVAILABLE"),
            (404, 502, "PROVIDER_UNAVAILABLE"),
            (429, 429, "PROVIDER_RATE_LIMIT"),
            (500, 502, "PROVIDER_UNAVAILABLE"),
            (503, 502, "PROVIDER_UNAVAILABLE"),
        ];
        for (upstream, status, code) in cases {
            let response = axum::http::Response::builder()
                .status(upstream)
                .body("upstream-private-detail")
                .unwrap();
            let error = check_status(response.into())
                .await
                .unwrap_err()
                .downcast::<ProviderError>()
                .unwrap();
            assert_eq!(
                (error.status, error.code),
                (status, code),
                "HTTP {upstream}"
            );
            if status == 400 {
                assert_eq!(
                    error.message,
                    "The provider rejected the request as invalid."
                );
            }
        }
    }
    #[tokio::test]
    async fn context_overflow_retains_the_provider_error_code() {
        let body = json!({"error":{"code":"context_length_exceeded", "message":"private provider detail"}});
        let response = axum::http::Response::builder()
            .status(400)
            .body(body.to_string())
            .unwrap();
        let errors = [
            check_status(response.into()).await.unwrap_err(),
            upstream_body_failure(&body["error"]),
            stream_failure(&body["error"]),
        ];
        for error in errors {
            let error = error.downcast::<ProviderError>().unwrap();
            assert_eq!((error.status, error.code), (400, "context_length_exceeded"));
        }
    }

    #[tokio::test]
    async fn upstream_transport_failure_remains_unavailable() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let disconnect = tokio::spawn(async move { drop(listener.accept().await.unwrap()) });
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let error = send(client.post(format!("http://{address}")))
            .await
            .unwrap_err()
            .downcast::<ProviderError>()
            .unwrap();
        assert_eq!((error.status, error.code), (502, "PROVIDER_UNAVAILABLE"));
        disconnect.await.unwrap();
    }
}
