//! Translate the supported OpenAI request shapes and produce standard SDK envelopes.

use crate::application::contracts::{
    Attachment, Completion, Content, Continuation, ContinuationState, FinishReason, Format,
    Function, Image, Invocation, Message, Part, PdfDetail, Request, Role, Schema, Tool, ToolCall,
    is_compaction_item,
};
use crate::application::failure::{Failure, Outcome};
use crate::domain::Connection;
use axum::{
    Json,
    http::header,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

#[derive(Clone, Copy)]
pub(super) enum Surface {
    Chat,
    Responses,
}

pub(super) struct OpenAi {
    pub request: Request,
    pub model: String,
    stream: bool,
    usage: bool,
    surface: Surface,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Chat {
    model: String,
    messages: Vec<Message>,
    #[serde(default)]
    tools: Vec<Tool>,
    response_format: Option<Format>,
    reasoning_effort: Option<String>,
    #[serde(default)]
    stream: bool,
    stream_options: Option<StreamOptions>,
    tool_choice: Option<Value>,
    parallel_tool_calls: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StreamOptions {
    #[serde(default)]
    include_usage: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Responses {
    model: String,
    input: Option<Input>,
    instructions: Option<String>,
    #[serde(default)]
    tools: Vec<FlatTool>,
    text: Option<Text>,
    reasoning: Option<Reasoning>,
    #[serde(default)]
    stream: bool,
    store: Option<bool>,
    tool_choice: Option<Value>,
    parallel_tool_calls: Option<bool>,
    provider_router_messages: Option<Vec<Message>>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum FlatTool {
    Function(Function),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    format: Option<FlatFormat>,
    verbosity: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum FlatFormat {
    Text,
    JsonObject,
    JsonSchema(Schema),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reasoning {
    effort: Option<String>,
    summary: Option<String>,
    generate_summary: Option<String>,
    context: Option<String>,
    mode: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Input {
    Text(String),
    History(Vec<InputItem>),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum InputItem {
    Function(HistoryCall),
    Output(HistoryOutput),
    Message(HistoryMessage),
    Native(Value),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum HistoryCall {
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
        #[serde(rename = "id")]
        _id: Option<String>,
        #[serde(rename = "status")]
        _status: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum HistoryOutput {
    FunctionCallOutput {
        call_id: String,
        output: HistoryContent,
        #[serde(rename = "id")]
        _id: Option<String>,
        #[serde(rename = "status")]
        _status: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryMessage {
    role: Role,
    #[serde(rename = "type")]
    kind: Option<String>,
    content: HistoryContent,
    #[serde(rename = "id")]
    _id: Option<String>,
    #[serde(rename = "status")]
    _status: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum HistoryContent {
    Text(String),
    Parts(Vec<HistoryPart>),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HistoryPart {
    InputText {
        text: String,
        prompt_cache_breakpoint: Option<Map<String, Value>>,
    },
    OutputText {
        text: String,
    },
    InputFile {
        prompt_cache_breakpoint: Option<Map<String, Value>>,
        filename: Option<String>,
        file_data: Option<String>,
        file_id: Option<String>,
        // Reject URL sources while accepting unrelated extension metadata.
        #[serde(default, rename = "file_url")]
        _file_url: (),
        detail: Option<PdfDetail>,
    },
    InputImage {
        prompt_cache_breakpoint: Option<Map<String, Value>>,
        image_url: Option<String>,
        file_id: Option<String>,
        detail: Option<String>,
    },
}

impl HistoryPart {
    fn into_part(self) -> Outcome<Part> {
        // Responses parts accept extension metadata while document sources are exclusive.
        match self {
            Self::InputText {
                text,
                prompt_cache_breakpoint,
            } => Ok(Part::Text {
                text,
                prompt_cache_breakpoint,
            }),
            Self::OutputText { text } => Ok(Part::Text {
                text,
                prompt_cache_breakpoint: None,
            }),
            Self::InputImage {
                image_url: Some(url),
                file_id: None,
                detail,
                prompt_cache_breakpoint,
            } => Ok(Part::ImageUrl {
                prompt_cache_breakpoint,
                image_url: Image { url, detail },
            }),
            Self::InputImage {
                file_id: Some(file_id),
                image_url: None,
                detail,
                prompt_cache_breakpoint,
            } => Ok(Part::StoredImage {
                file_id,
                detail,
                prompt_cache_breakpoint,
            }),
            Self::InputImage { .. } => Err(Failure::invalid()),
            Self::InputFile {
                filename: Some(filename),
                file_data: Some(file_data),
                file_id: None,
                detail,
                prompt_cache_breakpoint,
                ..
            } => Ok(Part::File {
                prompt_cache_breakpoint,
                file: Attachment::Inline {
                    filename,
                    file_data,
                    detail,
                },
            }),
            Self::InputFile {
                filename: None,
                file_data: None,
                file_id: Some(file_id),
                detail,
                prompt_cache_breakpoint,
                ..
            } => Ok(Part::File {
                prompt_cache_breakpoint,
                file: Attachment::Reference { file_id, detail },
            }),
            Self::InputFile { .. } => Err(Failure::invalid()),
        }
    }
}

/// OpenAI prompt-cache controls, lifted out of the provider options so providers translate them explicitly.
struct PromptCache {
    key: Option<String>,
    options: Option<Map<String, Value>>,
    retention: Option<String>,
}

impl PromptCache {
    fn take(fields: &mut Map<String, Value>) -> Outcome<Self> {
        let mut take = |name: &str| fields.remove(name).filter(|value| !value.is_null());
        let (key, options, retention) = (
            take("prompt_cache_key"),
            take("prompt_cache_options"),
            take("prompt_cache_retention"),
        );
        let text = |value: Option<Value>| match value {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text)),
            Some(_) => Err(Failure::invalid()),
        };
        Ok(Self {
            key: text(key)?,
            options: match options {
                None => None,
                Some(Value::Object(options)) => Some(options),
                Some(_) => return Err(Failure::invalid()),
            },
            retention: text(retention)?,
        })
    }
}

pub(super) fn decode(
    surface: Surface,
    mut value: Value,
    connections: &[Connection],
    request_id: Uuid,
) -> Outcome<OpenAi> {
    let mut provider_options = Map::new();
    let fields = value.as_object_mut().ok_or_else(Failure::invalid)?;
    let cache = PromptCache::take(fields)?;
    let supported: &[&str] = match surface {
        Surface::Chat => &[
            "max_tokens",
            "max_completion_tokens",
            "n",
            "temperature",
            "top_p",
            "stop",
            "frequency_penalty",
            "presence_penalty",
            "logit_bias",
            "logprobs",
            "top_logprobs",
            "seed",
            "prediction",
            "verbosity",
            "metadata",
            "user",
            "safety_identifier",
            "service_tier",
            "moderation",
            "audio",
            "modalities",
            "web_search_options",
            "functions",
            "function_call",
        ],
        Surface::Responses => &[
            "max_output_tokens",
            "max_tool_calls",
            "temperature",
            "top_p",
            "top_logprobs",
            "truncation",
            "include",
            "metadata",
            "user",
            "safety_identifier",
            "service_tier",
            "moderation",
            "access_programs",
            "image",
            "stream_options",
        ],
    };
    for &key in supported {
        if let Some(option) = fields.remove(key) {
            provider_options.insert(key.to_owned(), option);
        }
    }
    match surface {
        Surface::Chat => {
            if provider_options.get("n").is_some_and(|count| {
                !count.is_null()
                    && !count
                        .as_u64()
                        .is_some_and(|count| (1..=128).contains(&count))
            }) {
                return Err(Failure::invalid());
            }
            let input: Chat = serde_json::from_value(value).map_err(|_| Failure::invalid())?;
            let (connection_id, model) = select(&input.model, connections)?;
            let tools = input.tools;
            Ok(OpenAi {
                model: format!("{connection_id}/{model}"),
                request: Request {
                    request_id,
                    connection_id,
                    model,
                    messages: input.messages,
                    tools,
                    reasoning_effort: input.reasoning_effort,
                    response_format: input.response_format,
                    tool_choice: input.tool_choice,
                    parallel_tool_calls: input.parallel_tool_calls,
                    prompt_cache_key: cache.key,
                    prompt_cache_options: cache.options,
                    prompt_cache_retention: cache.retention,
                    compaction: None,
                    provider_options,
                    public_api: true,
                },
                stream: input.stream,
                usage: input
                    .stream_options
                    .is_some_and(|value| value.include_usage),
                surface,
            })
        }
        Surface::Responses => {
            let mut input: Responses =
                serde_json::from_value(value).map_err(|_| Failure::invalid())?;
            if input.store == Some(true) {
                return Err(Failure::invalid());
            }
            let (connection_id, model) = select(&input.model, connections)?;
            let mut history_input = input
                .input
                .take()
                .unwrap_or_else(|| Input::History(Vec::new()));
            let compaction = remove_compaction_trigger(&mut history_input)?;
            let messages = match input.provider_router_messages {
                Some(messages) => messages,
                None => history(history_input, connection_id, &model)?,
            };
            if let Some(instructions) = input.instructions {
                provider_options.insert("instructions".to_owned(), json!(instructions));
            }
            let tool_choice = input
                .tool_choice
                .map(|choice| match choice["type"].as_str() {
                    Some("function") => {
                        json!({"type":"function", "function":{"name":choice["name"]}})
                    }
                    Some("allowed_tools") => json!({
                        "type":"allowed_tools",
                        "allowed_tools": {"mode":choice["mode"],"tools":choice["tools"]},
                    }),
                    _ => choice,
                });
            let tools = input
                .tools
                .into_iter()
                .map(|FlatTool::Function(function)| Tool::Function { function })
                .collect();
            if let Some(verbosity) = input.text.as_ref().and_then(|text| text.verbosity.as_ref()) {
                provider_options.insert("verbosity".to_owned(), json!(verbosity));
            }
            if let Some(reasoning) = input.reasoning.as_ref() {
                let options: Map<String, Value> = [
                    (
                        "summary",
                        reasoning
                            .summary
                            .as_ref()
                            .or(reasoning.generate_summary.as_ref()),
                    ),
                    ("context", reasoning.context.as_ref()),
                    ("mode", reasoning.mode.as_ref()),
                ]
                .into_iter()
                .filter_map(|(key, value)| value.map(|value| (key.to_owned(), json!(value))))
                .collect();
                if !options.is_empty() {
                    provider_options.insert("reasoning_options".to_owned(), Value::Object(options));
                }
            }
            let response_format =
                input
                    .text
                    .and_then(|text| text.format)
                    .map(|format| match format {
                        FlatFormat::Text => Format::Text,
                        FlatFormat::JsonObject => Format::JsonObject,
                        FlatFormat::JsonSchema(json_schema) => Format::JsonSchema { json_schema },
                    });
            Ok(OpenAi {
                model: format!("{connection_id}/{model}"),
                request: Request {
                    request_id,
                    connection_id,
                    model,
                    messages,
                    tools,
                    reasoning_effort: input.reasoning.and_then(|value| value.effort),
                    response_format,
                    tool_choice,
                    parallel_tool_calls: input.parallel_tool_calls,
                    prompt_cache_key: cache.key,
                    prompt_cache_options: cache.options,
                    prompt_cache_retention: cache.retention,
                    compaction: compaction.then_some(true),
                    provider_options,
                    public_api: true,
                },
                stream: input.stream,
                usage: true,
                surface,
            })
        }
    }
}

fn select(name: &str, connections: &[Connection]) -> Outcome<(Uuid, String)> {
    let mut choices = connections
        .iter()
        .filter(|connection| connection.exposed)
        .flat_map(|connection| {
            connection
                .models
                .iter()
                .filter(move |model| {
                    name == model.id || name == format!("{}/{}", connection.id, model.id)
                })
                .map(|model| (connection.id, model.id.clone()))
        });
    let choice = choices.next().ok_or_else(|| {
        Failure::missing(
            "MODEL_UNAVAILABLE",
            "This model is not exposed by Provider Router.",
        )
    })?;
    if choices.next().is_some() {
        return Err(Failure::bad(
            "MODEL_AMBIGUOUS",
            "Multiple connections expose this model. Use the qualified model identifier from /v1/models.",
        ));
    }
    Ok(choice)
}

fn remove_compaction_trigger(input: &mut Input) -> Outcome<bool> {
    let Input::History(items) = input else {
        return Ok(false);
    };
    let mut compact = false;
    for (index, item) in items.iter().enumerate() {
        let InputItem::Native(item) = item else {
            continue;
        };
        if item["type"] == "compaction_trigger"
            && index + 1 == items.len()
            && item.as_object().is_some_and(|fields| fields.len() == 1)
        {
            compact = true;
        } else if !is_compaction_item(item) && item["type"] != "reasoning" {
            return Err(Failure::invalid());
        }
    }
    if compact {
        items.pop();
    }
    Ok(compact)
}

fn history(input: Input, connection_id: Uuid, model: &str) -> Outcome<Vec<Message>> {
    match input {
        Input::Text(text) => Ok(vec![Message::text(Role::User, text)]),
        Input::History(items) => items
            .into_iter()
            .map(|item| match item {
                InputItem::Function(HistoryCall::FunctionCall {
                    call_id,
                    name,
                    arguments,
                    ..
                }) => {
                    let mut message = Message::text(Role::Assistant, String::new());
                    message.tool_calls = Some(vec![ToolCall::Function {
                        id: call_id,
                        function: Invocation { name, arguments },
                    }]);
                    Ok(message)
                }
                InputItem::Output(HistoryOutput::FunctionCallOutput {
                    call_id, output, ..
                }) => {
                    let mut message = Message::text(Role::Tool, String::new());
                    message.content = match output {
                        HistoryContent::Text(text) => Content::Text(text),
                        HistoryContent::Parts(parts) => Content::Parts(
                            parts
                                .into_iter()
                                .map(HistoryPart::into_part)
                                .collect::<Outcome<_>>()?,
                        ),
                    };
                    message.tool_call_id = Some(call_id);
                    Ok(message)
                }
                InputItem::Native(item)
                    if is_compaction_item(&item) || item["type"] == "reasoning" =>
                {
                    let mut message = Message::text(Role::Assistant, String::new());
                    message.continuation = Some(Continuation {
                        connection_id,
                        model: model.to_owned(),
                        state: ContinuationState::CodexResponses { items: vec![item] },
                    });
                    Ok(message)
                }
                InputItem::Native(_) => Err(Failure::invalid()),
                InputItem::Message(input) => {
                    if matches!(input.role, Role::Tool)
                        || input.kind.is_some_and(|kind| kind != "message")
                    {
                        return Err(Failure::invalid());
                    }
                    let content = match input.content {
                        HistoryContent::Text(text) => Content::Text(text),
                        HistoryContent::Parts(parts) => Content::Parts(
                            parts
                                .into_iter()
                                .map(HistoryPart::into_part)
                                .collect::<Outcome<_>>()?,
                        ),
                    };
                    Ok(Message {
                        role: input.role,
                        content,
                        name: None,
                        tool_calls: None,
                        tool_call_id: None,
                        continuation: None,
                    })
                }
            })
            .collect(),
    }
}

pub(super) fn response(input: &OpenAi, completion: &Completion) -> Response {
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut provenance = json!({
        "provider": completion.provider, "method": completion.method,
        "connection_id": input.request.connection_id, "model": completion.model,
    });
    if let Some(duration) = completion
        .usage
        .as_ref()
        .and_then(|usage| usage.duration_ms)
    {
        provenance["model_duration_ms"] = json!(duration);
    }
    if let Some(effort) = &completion.reasoning_effort {
        provenance["reasoning_effort"] = json!(effort);
    }
    if matches!(input.surface, Surface::Responses)
        && !input.stream
        && let Some(continuation) = &completion.continuation
    {
        provenance["continuation"] = json!(continuation);
    }
    let mut cache_usage = serde_json::Map::new();
    let usage = completion.usage.as_ref();
    if let Some(tokens) = usage.and_then(|usage| usage.cached_input_tokens) {
        cache_usage.insert("cached_tokens".into(), json!(tokens));
    }
    if let Some(tokens) = usage.and_then(|usage| usage.cache_write_tokens) {
        cache_usage.insert("cache_write_tokens".into(), json!(tokens));
    }
    match input.surface {
        Surface::Chat => {
            let id = format!("chatcmpl-{}", completion.request_id);
            let usage = usage.map(|usage| json!({"prompt_tokens":usage.input_tokens, "completion_tokens":usage.output_tokens,
                "total_tokens":usage.input_tokens.saturating_add(usage.output_tokens), "prompt_tokens_details":cache_usage}));
            let choices = std::iter::once(&completion.output).chain(&completion.additional_choices);
            if !input.stream {
                let choices: Vec<_> = choices.map(|choice| {
                    let mut message = json!({"role":"assistant", "content": (!choice.content.is_empty()).then_some(&choice.content)});
                    if !choice.tool_calls.is_empty() {
                        message["tool_calls"] = json!(choice.tool_calls);
                    }
                    json!({"index":choice.index, "message":message, "finish_reason":choice.finish_reason(), "logprobs":choice.logprobs})
                }).collect();
                return Json(json!({"id":id, "object":"chat.completion", "created":created, "model":input.model,
                    "choices":choices, "usage":usage, "provider_router":provenance})).into_response();
            }
            let mut body = String::new();
            for choice in choices {
                let mut emit = |delta,
                                finish_reason: Option<FinishReason>,
                                logprobs: Option<&Value>| {
                    sse(
                        &mut body,
                        None,
                        &json!({"id":id, "object":"chat.completion.chunk", "created":created,
                        "model":input.model, "choices":[{"index":choice.index, "delta":delta, "finish_reason":finish_reason, "logprobs":logprobs}], "provider_router":provenance}),
                    );
                };
                emit(json!({"role":"assistant","content":""}), None, None);
                if !choice.content.is_empty() || choice.logprobs.is_some() {
                    emit(
                        json!({"content":choice.content}),
                        None,
                        choice.logprobs.as_ref(),
                    );
                }
                if !choice.tool_calls.is_empty() {
                    let calls: Vec<_> = choice
                        .tool_calls
                        .iter()
                        .enumerate()
                        .map(|(index, call)| {
                            let mut value = json!(call);
                            value["index"] = json!(index);
                            value
                        })
                        .collect();
                    emit(json!({"tool_calls":calls}), None, None);
                }
                emit(json!({}), Some(choice.finish_reason()), None);
            }
            if input.usage
                && let Some(usage) = usage
            {
                sse(
                    &mut body,
                    None,
                    &json!({"id":id, "object":"chat.completion.chunk", "created":created, "model":input.model, "choices":[], "usage":usage}),
                );
            }
            body.push_str("data: [DONE]\n\n");
            stream(body)
        }
        Surface::Responses => {
            let truncated = completion.output.finish_reason() == FinishReason::Length;
            let status = if truncated { "incomplete" } else { "completed" };
            let mut output: Vec<Value> = completion
                .continuation
                .as_ref()
                .and_then(|continuation| continuation.state.compaction_item())
                .into_iter()
                .cloned()
                .collect();
            if !completion.output.content.is_empty() {
                output.push(json!({"type":"message", "id":format!("msg_{}", Uuid::now_v7()), "role":"assistant", "status":status,
                    "content":[{"type":"output_text","text":completion.output.content,"annotations":[],"logprobs":[]}]}));
            }
            output.extend(completion.output.tool_calls.iter().map(|call| {
                let (id, function) = call.parts();
                json!({"type":"function_call","id":format!("fc_{}", Uuid::now_v7()),"call_id":id,"name":function.name,
                    "arguments":function.arguments,"status":status})
            }));
            let mut choice = input.request.tool_choice.clone().unwrap_or(json!("auto"));
            match choice["type"].as_str() {
                Some("function") => {
                    choice = json!({"type":"function","name":choice["function"]["name"]})
                }
                Some("allowed_tools") => {
                    choice = json!({
                        "type":"allowed_tools",
                        "mode":choice["allowed_tools"]["mode"],
                        "tools":choice["allowed_tools"]["tools"],
                    })
                }
                _ => {}
            }
            let tools: Vec<_> = input
                .request
                .tools
                .iter()
                .map(|tool| {
                    let mut value = json!(tool.function());
                    value["type"] = json!("function");
                    value
                })
                .collect();
            let usage = usage.map(|usage| {
                json!({"input_tokens":usage.input_tokens,"output_tokens":usage.output_tokens,
                "total_tokens":usage.input_tokens.saturating_add(usage.output_tokens)})
            });
            let mut object = json!({"id":format!("resp_{}", completion.request_id), "object":"response","created_at":created,"status":status,
                "error":null,"incomplete_details":truncated.then(|| json!({"reason":"max_output_tokens"})),"model":input.model,"output":output,"parallel_tool_calls":input.request.parallel_tool_calls.unwrap_or(true),
                "tool_choice":choice,"tools":tools,"metadata":{},"store":false,"provider_router":provenance,
                "usage":usage});
            if !cache_usage.is_empty() {
                object["usage"]["input_tokens_details"] = json!(cache_usage);
            }
            if !input.stream {
                return Json(object).into_response();
            }
            stream(response_events(object, &output, truncated))
        }
    }
}

fn response_events(object: Value, items: &[Value], truncated: bool) -> String {
    let mut body = String::new();
    let mut sequence = 0;
    let mut emit = |name: &str, mut payload: Value| {
        payload["type"] = json!(name);
        payload["sequence_number"] = json!(sequence);
        sequence += 1;
        sse(&mut body, Some(name), &payload);
    };
    let mut pending = object.clone();
    pending["output"] = json!([]);
    pending["usage"] = Value::Null;
    pending["incomplete_details"] = Value::Null;
    pending["status"] = json!("in_progress");
    emit("response.created", json!({"response":pending}));
    emit("response.in_progress", json!({"response":pending}));
    for (index, item) in items.iter().enumerate() {
        let mut pending = item.clone();
        pending["status"] = json!("in_progress");
        let id = &item["id"];
        if item["type"] == "message" {
            pending["content"] = json!([]);
            emit(
                "response.output_item.added",
                json!({"output_index":index, "item":pending}),
            );
            let part = &item["content"][0];
            let mut empty = part.clone();
            empty["text"] = json!("");
            emit(
                "response.content_part.added",
                json!({"item_id":id,"output_index":index,"content_index":0,"part":empty}),
            );
            emit(
                "response.output_text.delta",
                json!({"item_id":id,"output_index":index,"content_index":0,"delta":part["text"],"logprobs":[]}),
            );
            emit(
                "response.output_text.done",
                json!({"item_id":id,"output_index":index,"content_index":0,"text":part["text"],"logprobs":[]}),
            );
            emit(
                "response.content_part.done",
                json!({"item_id":id,"output_index":index,"content_index":0,"part":part}),
            );
        } else if item["type"] == "function_call" {
            pending["arguments"] = json!("");
            emit(
                "response.output_item.added",
                json!({"output_index":index, "item":pending}),
            );
            emit(
                "response.function_call_arguments.delta",
                json!({"item_id":id,"output_index":index,"delta":item["arguments"]}),
            );
            emit(
                "response.function_call_arguments.done",
                json!({"item_id":id,"output_index":index,"arguments":item["arguments"],"name":item["name"]}),
            );
        }
        emit(
            "response.output_item.done",
            json!({"output_index":index,"item":item}),
        );
    }
    let finished = if truncated {
        "response.incomplete"
    } else {
        "response.completed"
    };
    emit(finished, json!({"response":object}));
    body
}

fn sse(body: &mut String, event: Option<&str>, payload: &Value) {
    if let Some(event) = event {
        body.push_str("event: ");
        body.push_str(event);
        body.push('\n');
    }
    body.push_str("data: ");
    body.push_str(&payload.to_string());
    body.push_str("\n\n");
}

fn stream(body: String) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-cache, no-store"),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::contracts::{OutputChoice, Usage};
    use crate::domain::{Method, Model};
    use axum::body::to_bytes;

    fn wire_parity_fixtures() -> Value {
        serde_json::from_str(include_str!(
            "../../../tests/fixtures/router-wire-parity.json"
        ))
        .unwrap()
    }

    fn connection() -> Connection {
        let mut connection = Connection::new(Method::Codex);
        connection.exposed = true;
        connection.models.push(Model {
            id: "test-model".into(),
            name: "Test model".into(),
            reasoning_efforts: vec!["low".into()],
            default_reasoning_effort: Some("low".into()),
            context_window: 128_000,
            tools: true,
            structured_output: true,
            input_modalities: vec!["text".into()],
        });
        connection
    }

    fn completion(request_id: Uuid, method: Method) -> Completion {
        Completion {
            request_id,
            output: OutputChoice::default(),
            additional_choices: vec![],
            usage: Some(Usage {
                input_tokens: 2,
                output_tokens: 1,
                cached_input_tokens: None,
                cache_write_tokens: None,
                duration_ms: None,
            }),
            provider: method.provider().into(),
            method,
            model: "test-model".into(),
            reasoning_effort: None,
            continuation: None,
        }
    }

    #[test]
    fn completion_checks_native_json_tool_arguments() {
        let connection = connection();
        let request_id = Uuid::now_v7();
        let request = decode(
            Surface::Responses,
            json!({
                "model": "test-model",
                "input": "Synthetic question",
                "tools": [{"type": "function", "name": "lookup", "strict": true, "parameters": {"type": "object"}}]
            }),
            std::slice::from_ref(&connection),
            request_id,
        )
        .unwrap();
        let fixtures = wire_parity_fixtures();
        let mut completion = completion(request_id, connection.method);
        for fixture in fixtures["toolArguments"].as_array().unwrap() {
            completion.output.tool_calls = vec![ToolCall::Function {
                id: "call-1".into(),
                function: Invocation {
                    name: "lookup".into(),
                    arguments: fixture["source"].as_str().unwrap().into(),
                },
            }];
            let result = request.request.evaluate(&completion, &connection);
            assert_eq!(result.is_ok(), fixture["accepted"], "{}", fixture["label"]);
            if let Err(failure) = result {
                assert_eq!(
                    (failure.status, failure.code),
                    (502, "INVALID_TOOL_ARGUMENTS")
                );
            }
        }
    }

    #[test]
    fn structured_answers_share_native_json_acceptance_with_tool_arguments() {
        let connection = connection();
        let request_id = Uuid::now_v7();
        let request = decode(
            Surface::Responses,
            json!({
                "model": "test-model",
                "input": "Synthetic question",
                "text": {"format": {"type": "json_schema", "name": "answer", "strict": true, "schema": {"type": "object"}}}
            }),
            std::slice::from_ref(&connection),
            request_id,
        )
        .unwrap();
        for fixture in wire_parity_fixtures()["toolArguments"].as_array().unwrap() {
            let mut completion = completion(request_id, connection.method);
            completion.output.content = fixture["source"].as_str().unwrap().into();
            let result = request.request.evaluate(&completion, &connection);
            assert_eq!(result.is_ok(), fixture["accepted"], "{}", fixture["label"]);
            if let Err(failure) = result {
                assert_eq!((failure.status, failure.code), (502, "INVALID_COMPLETION"));
            }
        }
    }

    #[test]
    fn structured_answers_and_tools_share_json_schema_outcomes() {
        let connection = connection();
        let model = &connection.models[0];
        let mut mismatches = Vec::new();
        for fixture in wire_parity_fixtures()["jsonSchemas"].as_array().unwrap() {
            let schema: Value = serde_json::from_str(fixture["schema"].as_str().unwrap()).unwrap();
            let source = fixture["source"].as_str().unwrap();
            for tool in [false, true] {
                let request_id = Uuid::now_v7();
                let payload = if tool {
                    json!({
                        "model": model.id, "input": "Question",
                        "tools": [{"type": "function", "name": "lookup", "strict": true, "parameters": schema}],
                    })
                } else {
                    json!({
                        "model": model.id, "input": "Question",
                        "text": {"format": {"type": "json_schema", "name": "answer", "strict": true, "schema": schema}},
                    })
                };
                let request = decode(
                    Surface::Responses,
                    payload,
                    std::slice::from_ref(&connection),
                    request_id,
                )
                .unwrap();
                let expected = match fixture["code"].as_str() {
                    Some("INVALID_SCHEMA") => Some((400, "INVALID_SCHEMA")),
                    Some("INVALID_COMPLETION") if tool => Some((502, "INVALID_TOOL_ARGUMENTS")),
                    Some("INVALID_COMPLETION") => Some((502, "INVALID_COMPLETION")),
                    None => None,
                    code => panic!("Unexpected fixture code {code:?}"),
                };
                let mut completion = completion(request_id, connection.method);
                if tool {
                    completion.output.tool_calls.push(ToolCall::Function {
                        id: "call-1".into(),
                        function: Invocation {
                            name: "lookup".into(),
                            arguments: source.into(),
                        },
                    });
                } else {
                    completion.output.content = source.into();
                }
                let outcome = request
                    .request
                    .validate(model)
                    .and_then(|()| request.request.evaluate(&completion, &connection));
                let actual = outcome.err().map(|err| (err.status, err.code));
                if actual != expected {
                    mismatches.push(format!(
                        "{} (tool: {tool}): expected {expected:?}, got {actual:?}",
                        fixture["label"],
                    ));
                }
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    }

    #[test]
    fn responses_keeps_each_text_part_in_history() {
        let fixtures = wire_parity_fixtures();
        let request = decode(
            Surface::Responses,
            json!({"model": "test-model", "input": fixtures["responsesHistory"]}),
            &[connection()],
            Uuid::now_v7(),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(request.request.messages).unwrap(),
            json!([
                {"role": "user", "content": [{"type": "text", "text": "First question."}, {"type": "text", "text": "Second question."}]},
                {"role": "assistant", "content": [{"type": "text", "text": "First answer."}, {"type": "text", "text": "Second answer."}]},
                {"role": "user", "content": "Follow-up."}
            ])
        );
    }

    #[test]
    fn responses_accept_stored_files_and_a_final_compaction_trigger() {
        let mut connection = Connection::new(crate::domain::Method::Codex);
        connection.exposed = true;
        connection.models.push(crate::domain::Model {
            id: "test-model".into(),
            name: "Test model".into(),
            reasoning_efforts: vec![],
            default_reasoning_effort: None,
            context_window: 128_000,
            tools: false,
            structured_output: false,
            input_modalities: vec!["text".into()],
        });
        let file_id = format!("file-{}", Uuid::now_v7());
        let request = json!({"model":"test-model", "input":[
            {"type":"compaction","id":"cmp_previous","encrypted_content":"opaque"},
            {"role":"user","content":[{"type":"input_file","file_id":file_id}]},
            {"type":"compaction_trigger"}
        ]});
        let parsed = decode(
            Surface::Responses,
            request.clone(),
            &[connection.clone()],
            Uuid::now_v7(),
        )
        .unwrap();
        let wire = serde_json::to_value(&parsed.request).unwrap();
        assert_eq!(wire["compaction"], true);
        assert_eq!(
            wire["messages"][0]["continuation"]["state"]["items"][0],
            request["input"][0]
        );
        assert_eq!(
            wire["messages"][1]["content"][0]["file"],
            json!({"file_id":file_id})
        );
        assert!(parsed.request.validate(&connection.models[0]).is_ok());

        let mut ambiguous = request.clone();
        ambiguous["input"][1]["content"][0]["filename"] = json!("note.txt");
        ambiguous["input"][1]["content"][0]["file_data"] = json!("data:text/plain;base64,SGVsbG8h");
        let rejected = decode(
            Surface::Responses,
            ambiguous,
            std::slice::from_ref(&connection),
            Uuid::now_v7(),
        );
        assert_eq!(rejected.err().unwrap().code, "INVALID_REQUEST");

        let mut invalid = request;
        invalid["input"].as_array_mut().unwrap().swap(1, 2);
        assert!(decode(Surface::Responses, invalid, &[connection], Uuid::now_v7()).is_err());
    }

    #[test]
    fn openai_prompt_cache_flags_are_accepted_as_sent() {
        let connection = connection();
        let breakpoint = json!({"mode":"explicit"});
        let flags = json!({"prompt_cache_key":"agent","prompt_cache_options":{"mode":"implicit","ttl":"30m"},
            "prompt_cache_retention":"24h"});
        let mut responses = json!({"model":"test-model", "input":[
            {"role":"developer","content":[{"type":"input_text","text":"stable","prompt_cache_breakpoint":breakpoint}]},
            {"role":"user","content":"question"}
        ]});
        let mut chat = json!({"model":"test-model", "messages":[
            {"role":"system","content":[{"type":"text","text":"stable","prompt_cache_breakpoint":breakpoint}]},
            {"role":"user","content":"question"}
        ]});
        for (surface, payload) in [
            (Surface::Responses, &mut responses),
            (Surface::Chat, &mut chat),
        ] {
            payload
                .as_object_mut()
                .unwrap()
                .extend(flags.as_object().unwrap().clone());
            let parsed = decode(
                surface,
                payload.clone(),
                std::slice::from_ref(&connection),
                Uuid::now_v7(),
            )
            .unwrap();
            let wire = serde_json::to_value(&parsed.request).unwrap();
            assert_eq!(
                wire["messages"][0]["content"][0]["prompt_cache_breakpoint"],
                breakpoint
            );
            for field in [
                "prompt_cache_key",
                "prompt_cache_options",
                "prompt_cache_retention",
            ] {
                assert_eq!(wire[field], flags[field]);
                assert!(wire["provider_options"].get(field).is_none());
            }
        }

        let mut invalid = responses.clone();
        invalid["prompt_cache_options"] = json!("implicit");
        assert!(
            decode(
                Surface::Responses,
                invalid,
                std::slice::from_ref(&connection),
                Uuid::now_v7()
            )
            .is_err()
        );
        responses["session_id"] = json!(Uuid::now_v7());
        assert!(decode(Surface::Responses, responses, &[connection], Uuid::now_v7()).is_err());
    }

    #[test]
    fn attachment_cache_boundaries_survive_responses_and_normalized_inputs() {
        let connection = connection();
        let file_id = format!("file-{}", Uuid::now_v7());
        let mark = json!({"mode":"explicit","ttl":"12h"});
        let url = "data:image/png;base64,AQI=";
        let input = json!([{"role":"user","content":[
            {"type":"input_file","filename":"sample.txt","file_data":"SGk=","prompt_cache_breakpoint":mark},
            {"type":"input_image","image_url":url,"detail":"low","prompt_cache_breakpoint":mark},
            {"type":"input_file","file_id":file_id,"prompt_cache_breakpoint":mark},
            {"type":"input_image","file_id":file_id,"detail":"auto","prompt_cache_breakpoint":mark},
            {"type":"input_text","text":"changing"}
        ]}]);
        let normalized = json!([{"role":"user","content":[
            {"type":"file","file":{"filename":"sample.txt","file_data":"SGk="},"prompt_cache_breakpoint":mark},
            {"type":"image_url","image_url":{"url":url,"detail":"low"},"prompt_cache_breakpoint":mark},
            {"type":"file","file":{"file_id":file_id},"prompt_cache_breakpoint":mark},
            {"type":"stored_image","file_id":file_id,"detail":"auto","prompt_cache_breakpoint":mark},
            {"type":"text","text":"changing"}
        ]}]);
        for (surface, payload) in [
            (
                Surface::Responses,
                json!({"model":"test-model","input":input}),
            ),
            (
                Surface::Responses,
                json!({"model":"test-model","provider_router_messages":normalized}),
            ),
            (
                Surface::Chat,
                json!({"model":"test-model","messages":normalized}),
            ),
        ] {
            let parsed = decode(
                surface,
                payload,
                std::slice::from_ref(&connection),
                Uuid::now_v7(),
            )
            .unwrap();
            assert_eq!(
                serde_json::to_value(parsed.request.messages).unwrap(),
                normalized
            );
        }
        let mut invalid = input;
        invalid[0]["content"][0]["prompt_cache_breakpoint"] = json!("explicit");
        assert!(
            decode(
                Surface::Responses,
                json!({"model":"test-model","input":invalid}),
                &[connection],
                Uuid::now_v7()
            )
            .is_err()
        );
    }

    #[test]
    fn responses_reject_file_urls_even_with_an_inline_attachment() {
        let connection = connection();
        let mut payload = json!({"model":"test-model", "input":[
            {"role":"user","content":[{"type":"input_file","filename":"note.txt","file_data":"SGVsbG8h"}]}
        ]});
        assert!(
            decode(
                Surface::Responses,
                payload.clone(),
                std::slice::from_ref(&connection),
                Uuid::now_v7(),
            )
            .is_ok()
        );
        payload["input"][0]["content"][0]["file_url"] = json!("https://storage.example/note.txt");
        let error = decode(Surface::Responses, payload, &[connection], Uuid::now_v7())
            .err()
            .unwrap();
        assert_eq!(error.code, "INVALID_REQUEST");
    }

    #[tokio::test]
    async fn responses_maps_function_history_and_streams_standard_events() -> anyhow::Result<()> {
        let connection = connection();
        let request_id = Uuid::now_v7();
        let request = decode(
            Surface::Responses,
            json!({
                "model":"test-model", "stream":true,
                "input":[
                    {"type":"function_call","call_id":"old-call","name":"balance","arguments":"{}"},
                    {"type":"function_call_output","call_id":"old-call","output":"25","status":"completed"}
                ],
                "tools":[{"type":"function","name":"balance","parameters":{"type":"object"}}],
                "tool_choice":{"type":"function","name":"balance"}
            }),
            std::slice::from_ref(&connection),
            request_id,
        )
        .unwrap();
        request.request.validate(&connection.models[0]).unwrap();
        assert_eq!(
            request.request.messages[1].tool_call_id.as_deref(),
            Some("old-call")
        );
        let mut completion = completion(request_id, connection.method);
        completion.output.tool_calls.push(ToolCall::Function {
            id: "new-call".into(),
            function: Invocation {
                name: "balance".into(),
                arguments: "{}".into(),
            },
        });
        completion.usage = Some(Usage {
            input_tokens: 10,
            output_tokens: 2,
            cached_input_tokens: Some(0),
            cache_write_tokens: Some(4),
            duration_ms: Some(125.25),
        });
        request.request.evaluate(&completion, &connection).unwrap();
        let response = response(&request, &completion);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        let body = to_bytes(response.into_body(), 64_000).await?;
        let data: Vec<Value> = std::str::from_utf8(&body)?
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(data.first().unwrap()["type"], "response.created");
        assert!(data.iter().any(
            |event| event["type"] == "response.function_call_arguments.delta"
                && event["delta"] == "{}"
        ));
        let finish = &data.last().unwrap()["response"];
        assert_eq!(finish["status"], "completed");
        assert_eq!(finish["output"][0]["call_id"], "new-call");
        assert_eq!(finish["usage"]["total_tokens"], 12);
        assert_eq!(finish["usage"]["input_tokens_details"]["cached_tokens"], 0);
        assert_eq!(
            finish["usage"]["input_tokens_details"]["cache_write_tokens"],
            4
        );
        assert_eq!(finish["provider_router"]["model_duration_ms"], 125.25);
        Ok(())
    }

    #[tokio::test]
    async fn chat_includes_requested_stream_usage_and_terminal_frame() -> anyhow::Result<()> {
        let connection = connection();
        let request_id = Uuid::now_v7();
        let request = decode(
            Surface::Chat,
            json!({
                "model":"test-model", "stream":true, "stream_options":{"include_usage":true},
                "messages":[{"role":"user","content":"Hello"}]
            }),
            &[connection],
            request_id,
        )
        .unwrap();
        let mut completion = completion(request_id, Method::Codex);
        completion.output.content = "Hello".into();
        let response = response(&request, &completion);
        let body = to_bytes(response.into_body(), 64_000).await?;
        let body = std::str::from_utf8(&body)?;
        assert!(body.contains("\"delta\":{\"content\":\"Hello\"}"));
        assert!(body.contains("\"choices\":[],") && body.contains("\"total_tokens\":3"));
        assert!(body.ends_with("data: [DONE]\n\n"));
        Ok(())
    }

    #[tokio::test]
    async fn chat_returns_each_choice_with_its_logprobs_and_finish_reason() -> anyhow::Result<()> {
        let mut connection = connection();
        connection.method = Method::Openrouter;
        let request_id = Uuid::now_v7();
        let logprobs =
            json!({"content":[{"token":"Partial","logprob":-0.1,"bytes":null,"top_logprobs":[]}]});
        let mut completion = completion(request_id, connection.method);
        completion.output.content = "First".into();
        let mut input = decode(
            Surface::Chat,
            json!({
                "model":"test-model", "n":2, "logprobs":true,
                "messages":[{"role":"user","content":"Hello"}]
            }),
            std::slice::from_ref(&connection),
            request_id,
        )
        .unwrap();
        assert_eq!(
            input
                .request
                .evaluate(&completion, &connection)
                .unwrap_err()
                .code,
            "INVALID_COMPLETION"
        );
        completion.additional_choices.push(OutputChoice {
            content: "Partial".into(),
            index: 1,
            finish_reason: Some(FinishReason::Length),
            logprobs: Some(logprobs.clone()),
            ..OutputChoice::default()
        });
        input.request.evaluate(&completion, &connection).unwrap();
        let native = serde_json::to_value(&completion)?;
        assert_eq!(native["content"], "First");
        assert!(native.get("additional_choices").is_none());
        assert!(native.get("finish_reason").is_none());
        let body = to_bytes(response(&input, &completion).into_body(), 64_000).await?;
        let result: Value = serde_json::from_slice(&body)?;
        assert_eq!(result["choices"][0]["message"]["content"], "First");
        assert_eq!(result["choices"][1]["index"], 1);
        assert_eq!(result["choices"][1]["message"]["content"], "Partial");
        assert_eq!(result["choices"][1]["finish_reason"], "length");
        assert_eq!(result["choices"][1]["logprobs"], logprobs);

        input.stream = true;
        let body = to_bytes(response(&input, &completion).into_body(), 64_000).await?;
        let body = std::str::from_utf8(&body)?;
        let chunks: Vec<Value> = body
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|data| *data != "[DONE]")
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert!(chunks.iter().any(|chunk| chunk["choices"][0]["index"] == 0
            && chunk["choices"][0]["delta"]["content"] == "First"));
        assert!(chunks.iter().any(|chunk| chunk["choices"][0]["index"] == 1
            && chunk["choices"][0]["delta"]["content"] == "Partial"
            && chunk["choices"][0]["logprobs"] == logprobs));
        assert_eq!(
            chunks.last().unwrap()["choices"][0]["finish_reason"],
            "length"
        );
        assert!(body.ends_with("data: [DONE]\n\n"));
        Ok(())
    }

    #[tokio::test]
    async fn responses_return_truncated_json_as_incomplete() -> anyhow::Result<()> {
        let connection = connection();
        let request_id = Uuid::now_v7();
        let mut input = decode(Surface::Responses, json!({
            "model":"test-model", "input":"Hello", "max_output_tokens":16,
            "text":{"format":{"type":"json_schema","name":"answer","strict":true,"schema":{"type":"object"}}}
        }), std::slice::from_ref(&connection), request_id).unwrap();
        let mut completion = completion(request_id, connection.method);
        completion.output.content = r#"{"answer":"par"#.into();
        completion.output.finish_reason = Some(FinishReason::Length);
        completion.usage = None;
        input.request.evaluate(&completion, &connection).unwrap();
        let body = to_bytes(response(&input, &completion).into_body(), 64_000).await?;
        let result: Value = serde_json::from_slice(&body)?;
        assert_eq!(result["status"], "incomplete");
        assert_eq!(result["incomplete_details"]["reason"], "max_output_tokens");
        assert_eq!(
            result["output"][0]["content"][0]["text"],
            completion.output.content
        );
        assert!(result["usage"].is_null());

        input.stream = true;
        let body = to_bytes(response(&input, &completion).into_body(), 64_000).await?;
        let data = std::str::from_utf8(&body)?
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .next_back()
            .unwrap();
        let event: Value = serde_json::from_str(data)?;
        assert_eq!(event["type"], "response.incomplete");
        assert_eq!(event["response"]["output"][0]["status"], "incomplete");

        input.request.public_api = false;
        assert_eq!(
            input
                .request
                .evaluate(&completion, &connection)
                .unwrap_err()
                .code,
            "INCOMPLETE_COMPLETION"
        );
        Ok(())
    }
}
