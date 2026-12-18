# API contract

The public inference API implements a documented subset of the OpenAI API. Set an OpenAI SDK's `baseURL` to `http://127.0.0.1:47831/v1` and its `apiKey` to the client key when authentication is enabled. New installations do not require keys; SDKs that require a nonempty key can use `local` as a placeholder while key requirements are disabled. Native application accounts and provider credentials are not API inputs. The API listens on loopback by default. Linux hosts can enable an additional [Docker bridge listener](getting-started.md#connect-docker-containers-on-the-same-linux-server) on the same port.

Local access defaults to no authentication. When **Require client API keys** is enabled, every endpoint except `/health` requires `Authorization: Bearer CLIENT_KEY`. Browser access is disabled by default. In API access, approve each exact HTTPS website origin (for example `https://app.example`) under Approved website origins; loopback HTTP origins are supported for development. Origins cannot contain paths, trailing slashes or wildcards. Approved origins receive CORS headers on successes and errors, and OPTIONS accepts GET, POST and DELETE with authorization, content-type and x-request-id headers. Requests from other origins are rejected before authentication or inference. Local Host headers remain checked against the listener to prevent DNS rebinding. Browser access does not expose settings, provider credentials or account-management operations.

On Linux, `container_bridge_host` must be an RFC 1918 IPv4 or unique-local IPv6 address assigned to the Linux bridge device `docker0` or a Docker-named bridge `br-<12-hex network ID>`. The bridge listener accepts connections only from addresses inside a local Docker bridge network, so hosts that merely route to the bridge address, for example over a VPN, are refused. Setting it also admits the configured bridge IP and `host.docker.internal` as Host authorities with the configured port, for example `172.17.0.1:47831` and `host.docker.internal:47831`. Use brackets around an IPv6 address in URLs and Host headers. Both listeners use the same client-key policy and exact browser origin rules.

## GET /health

This public identity probe returns installation identity, protocol compatibility and the `authentication_required` flag:

```json
{"name":"provider-router","protocol_version":1,"instance_id":"019a1111-1111-7111-8111-111111111111","version":"0.1.0","authentication_required":false}
```

## GET /v1/connectivity

A lightweight connection check uses the same client-key policy as inference. It returns Router identity, authentication policy, counts of exposed providers and models, and `ready` indicating whether at least one model is exposed. Router reports native compaction and prompt cache breakpoint support. `file_references` is true when the request uses a registered client key. The `signed_file_uploads` compatibility flag is always false. Upstream account validity is checked during inference.

```json
{"name":"provider-router","protocol_version":1,"instance_id":"019a1111-1111-7111-8111-111111111111","version":"0.1.0","authentication_required":false,"ready":true,"providers":1,"models":2,"file_references":false,"signed_file_uploads":false,"compaction":true,"prompt_cache_breakpoints":true}
```

A browser integration should first ask the user to connect, explain how to approve its own exact origin in Router, and handle local-network permission denial and unavailable services. Browser CORS approval and client API keys are separate controls. Enabling CORS does not disable required-key authentication. Each browser controls access from hosted HTTPS pages to HTTP localhost; use loopback targets and test supported browsers. `GET /health` remains available without a key, but browser origins still need approval. CLI clients without an Origin header remain compatible.

## GET /v1/models

Model discovery uses the OpenAI list shape. Every ID qualifies a model with its exposed connection identity. This allows two subscriptions to expose the same upstream model independently.

```json
{"object":"list","data":[{"id":"019a1111-1111-7111-8111-111111111111/gpt-6-luna","object":"model","created":0,"owned_by":"openai"}]}
```

The `provider_router` extension on each model contains `connection_id`, `connection_name`, `provider`, `method`, upstream `model`, model `name`, allowed `reasoning_efforts`, `default_reasoning_effort`, `context_window`, `tools`, `structured_output`, and `input_modalities`. Requests can select only an exposed model and an allowed effort. When a request omits effort, Router uses the configured default or the first allowed effort. If the model has no reasoning effort settings, the provider uses its own default. When a connection enables **Expose all models**, Router fetches its live catalog on each model-listing call (falling back to the last-known catalog if the upstream fetch fails) and exposes every model with all reasoning efforts reported by the provider.

An unqualified upstream model ID is accepted only when exactly one exposed connection offers it. Ambiguous IDs are rejected before inference.

## POST /v1/chat/completions

Supported request fields are `model`, `messages`, `tools`, `tool_choice`, `parallel_tool_calls`, `response_format`, `reasoning_effort`, `stream`, and `stream_options.include_usage`, along with generation controls such as `max_completion_tokens`, `temperature`, and `top_p`. Messages retain system/developer/user/assistant/tool roles, assistant `tool_calls`, and `tool_call_id` associations. User messages accept text, image, and audio parts, subject to the selected provider and model. They accept PDF file data or stored PDF files as `{"type":"file","file":{"file_id":"file-…"}}`. Function tools use normal OpenAI JSON schemas. Structured output uses `response_format.type = "json_schema"`.

```json
{
  "model": "019a1111-1111-7111-8111-111111111111/gpt-6-luna",
  "messages": [{
    "role": "user",
    "content": [
      {"type": "text", "text": "What does the document say?"},
      {"type": "file", "file": {"file_id": "file-019a1111-1111-7111-8111-111111111111"}}
    ]
  }]
}
```

Responses use standard `chat.completion` objects, assistant messages, function calls, finish reasons and token usage. When supported by the selected provider, `n`, `logprobs`, and `top_logprobs` request multiple choices and token log probabilities. Router preserves every choice and its finish reason. If the number of choices differs from `n`, Router returns `INVALID_COMPLETION`. A completion cut short by a token limit includes its partial output and `finish_reason: "length"`. The optional `provider_router` extension records the actual connection, upstream model, provider, implementation method and reasoning effort. Standard SDKs can ignore this extension.

With `stream: true`, the service returns `chat.completion.chunk` SSE frames, a final finish reason, an optional usage-only chunk, and `data: [DONE]`. Version 1 buffers provider inference and then emits valid completion chunks; it does not promise token-by-token latency.

## POST /v1/responses

Supported request fields are `model`, `instructions`, `input`, `tools`, `tool_choice`, `parallel_tool_calls`, `text.format`, `reasoning.effort`, `stream` and `store: false`, along with generation controls such as `max_output_tokens`, `temperature`, and `top_p`. Input accepts a string, role-bearing messages, `function_call` items and their matching `function_call_output` items. File parts accept inline `file_data` or a stored `file_id`. Image parts accept `image_url` or a stored `file_id`. Function output accepts text and typed parts. Tools use Responses' flat function shape. `text.format.type = "json_schema"` requests structured output.

```json
{
  "model": "019a1111-1111-7111-8111-111111111111/gpt-6-luna",
  "input": [{
    "role": "user",
    "content": [
      {"type": "input_text", "text": "What does the note say?"},
      {"type": "input_file", "filename": "note.txt", "file_data": "data:text/plain;base64,SGVsbG8h"}
    ]
  }],
  "store": false
}
```

Completed responses use `object: "response"`, `status: "completed"`, standard message/function output items and Responses usage fields. When a token limit ends generation early, Responses returns `status: "incomplete"`, `incomplete_details.reason: "max_output_tokens"`, and any partial output. SSE emits standard response, output-item, content-part, text and function argument events, with a final `response.completed` or `response.incomplete` event. Send authoritative history on every request. Response retrieval, stored conversation IDs, background Responses, audio inputs on Responses and unsupported request fields produce a standard OpenAI error object. The continuation extension below supports provider-native encrypted reasoning state.

## POST /v1/files

Upload a file using multipart form data and a registered Router client key. Send a `file` part and a supported `purpose` value of `assistants`, `batch`, `fine-tune`, `vision`, `user_data`, or `evals`. Use `user_data` for files intended for model input. The upload limit is 512 MB per file. Batch uploads use JSONL and have a 200 MB limit. Fine-tuning uploads also use JSONL. Router rejects plain ZIP files.

An upload returns a `file` object with an opaque ID and its metadata. Batch uploads expire after 30 days by default. Other uploads persist until deletion unless you supply `expires_after[anchor]=created_at` and `expires_after[seconds]` between 3,600 and 2,592,000. References survive Router restarts. The uploading client key grants access to the stored file. Revoking a client key deletes its stored uploads.

## GET /v1/files

List the current client's active files. Use `purpose` to filter, `order` to sort by creation time, and `limit` to choose a page size from 1 through 10,000. Pass the previous page's `last_id` as `after` to continue.

## GET /v1/files/{file_id}

Retrieve metadata for an active file owned by the client. Append `/content` to download its original bytes.

## DELETE /v1/files/{file_id}

Delete an owned file and return `{"id":"file-…","object":"file","deleted":true}`. Expired, absent and foreign files all return `FILE_NOT_FOUND`. Router periodically removes expired uploads from its local profile.

If a model request returns `FILE_NOT_FOUND` before the provider call, replace the stale file ID and retry using the same request ID. Successful and cancelled requests continue to require a fresh request ID for later calls.

## POST /v1/attachment-checks

Send a Chat Completions request body with the intended model and attachments to validate file types, extraction limits and model image support locally. The endpoint uses the same client authentication. Use a fresh UUIDv7 `X-Request-ID` for each call if you supply correlation IDs. Success returns a `chat.completion` with assistant content `"Attachments fit the request."` and zero token usage. Send a separate inference request for the model answer.

```json
{
  "model": "019a1111-1111-7111-8111-111111111111/gpt-6-luna",
  "messages": [{
    "role": "user",
    "content": [{"type": "file", "file": {"filename": "note.txt", "file_data": "data:text/plain;base64,SGVsbG8h"}}]
  }]
}
```

## Attachment formats and limits

Send inline data as a filename and base64, either bare or in a data URL. Chat Completions accepts PDF files. Responses and the Router attachment-check extension accept PDF, Word, OpenDocument Text, PowerPoint, Excel, CSV, TSV, IIF, and supported text and source code formats. Plain ZIP attachments are rejected.

The Router extracts documents locally at the position of each file part. PDFs contribute available text and a rendered image per page. Select a vision-capable model for PDFs. Responses PDF `detail` can be `auto`, `low`, or `high`. Non-PDF documents contribute text.

Excel extraction displays up to the first 1,000 rows of each sheet, followed by formula text. The built-in calculation engine recalculates supported formulas locally before rendering their values. Formulas can reference other sheets and rows beyond the display limit. The Router does not run macros or fetch linked workbooks.

When the engine cannot resolve a formula, the cell shows its address and the error, for example `[Unresolved formula Plan!C4: #DIV/0!]`. If the workbook also contains a saved result, the Router labels it separately as `[cached: 42]`. That value may be out of date.

Every inference input file must be under 50 MB (50,000,000 bytes) and the combined original size may be up to 50 MB across inline, remote, and stored files. The provider applies its model context limit to processed inputs. DOCX, ODT, XLSX and XLSM archives have a 2,048-entry limit and a 64 MiB expansion limit.

| Error code | HTTP status | Meaning |
| --- | --- | --- |
| `file_too_large` | 413 | An inference file, its combined request, or an upload exceeds the applicable byte limit. |
| `FILE_ARCHIVE_LIMIT` | 413 | An Office archive exceeds the expansion guard. |
| `invalid_file_format` | 400 | The filename or file type is unsupported. |
| `FILE_IMAGES_UNSUPPORTED` | 400 | The selected model does not accept PDF page images. |
| `FILE_UNREADABLE` | 422 | The document could not be extracted. |
| `context_length_exceeded` | 400 | The upstream model reported a context overflow. |

Direct image inputs support up to 1,500 images and a 512 MB request payload, with model-specific vision limits. For stored images, Router counts the encoded image size for each file reference against the space remaining after the request body. Router checks the total from file metadata before loading the images. Responses accepts `Content-Encoding: zstd`. Compressed and decompressed bodies can each be up to 128 MiB, and the decompressed body can be up to 100 times larger than the compressed body.

## GET /v1/providers

This extension returns `{"protocol_version":1,"providers":[...]}`. Each provider entry contains `id`, `name`, `provider`, `method`, `expose_all_models` and `models`. A model includes `id`, `name`, `reasoning_efforts`, `default_reasoning_effort`, `context_window`, `tools`, `structured_output` and `input_modalities`. The model's ID in this extension is its upstream ID; `/v1/models` publishes the qualified SDK ID.

OpenRouter reasoning choices come from the published model catalog. Codex choices come from the authenticated subscription catalog. Codex inference uses direct subscription HTTP (`codex_http`). The `image` modality indicates support for images extracted from attachments. Codex and OpenRouter determine generation length. Usage reports the actual input and output tokens from the provider.

## Request cancellation and errors

Disconnecting or aborting an inference HTTP request cancels its local provider operation. A client may also supply a UUIDv7 `X-Request-ID` correlation value and call `POST /v1/inference/<request-id>/cancel` with the same client key. Other arbitrary `X-Request-ID` values are accepted as ordinary client metadata while internal inference identities remain UUIDv7. With keys enabled, cancellation cannot target another client's work. Without keys, local applications share a cancellation identity; do not rely on per-application isolation in that mode. There is no provider or funding fallback.

Errors use `{"error":{"message":"Safe explanation","type":"invalid_request_error","param":null,"code":"STABLE_CODE"}}`. Authentication, rate-limit, unsupported capability, invalid output, cancellation and provider failures have stable codes. Upstream raw errors and request contents are never reflected. Completed outputs are validated against strict JSON and tool-argument schemas. Replies marked incomplete can contain partial JSON or function arguments. The schema draft is selected from `$schema` (Draft 4, 6, 7, 2019-09 or 2020-12; 2020-12 when omitted), and an unsupported declaration returns `INVALID_SCHEMA`.

The Router maps upstream Codex and OpenRouter inference responses as follows. For embedded OpenRouter errors, it checks the top-level error first, followed by the first choice with an error.

| Upstream result | Router HTTP status | `error.code` |
| --- | --- | --- |
| 2xx | Normal completion handling | |
| Upstream context overflow with code `context_length_exceeded` | 400 | `context_length_exceeded` |
| 400, 413, 422 | 400 | `PROVIDER_REQUEST_REJECTED` |
| 401 | 502 | `PROVIDER_AUTH_REQUIRED` |
| 429 | 429 | `PROVIDER_RATE_LIMIT` |
| All other non-2xx statuses, including 403, 404 and 5xx, or a transport failure | 502 | `PROVIDER_UNAVAILABLE` |
| Embedded OpenRouter error with an integer `code` from 400 through 599 | As if the code were the upstream HTTP status | As if the code were the upstream HTTP status |
| Any other embedded OpenRouter error | 502 | `INCOMPLETE_COMPLETION` |
| Codex stream failure with `server_error` | 502 | `PROVIDER_UNAVAILABLE` |
| Codex stream failure with `rate_limit_exceeded` | 429 | `PROVIDER_RATE_LIMIT` |
| A token-limit stop on Chat Completions or Responses | 200 with partial output | |
| A token-limit stop on `/v1/inference`, any other Codex stream failure, or an incomplete stream without a valid terminal response | 502 | `INCOMPLETE_COMPLETION` |

For example, if the provider rejects the requested output schema, the Router returns this response with HTTP 400.

```json
{"error":{"message":"The provider rejected the request as invalid.","type":"invalid_request_error","param":null,"code":"PROVIDER_REQUEST_REJECTED"}}
```

Explicit client cancellation returns HTTP 499 with `error.code` set to `CANCELLED` on the in-flight inference request.

The versioned extension `POST /v1/inference` accepts an explicit UUIDv7 request and connection ID and returns the normalized completion contract. SDK clients can use the OpenAI endpoints above with the supported request fields. Chat Completions and Responses forward generation controls to the selected provider. The provider decides whether a given model supports a control.

The native response can include `continuation` with its `connection_id`, selected `model` and provider-owned `state`. Add that complete object to the corresponding assistant message on the next request, followed by any matching tool results. Codex state contains the ordered Responses items. Router authenticates OpenRouter state, including the assistant message and resolved upstream route. Replay it unchanged. Usage includes `cached_input_tokens` and `cache_write_tokens` when the provider reports them. Native inference includes the measured upstream request time in `usage.duration_ms`. OpenAI-compatible responses expose the same measurement in `provider_router.model_duration_ms`.

Non-streaming `POST /v1/responses` also returns the continuation under `provider_router.continuation`. When an application sends `provider_router_messages`, the Router uses that complete normalized history. Omit duplicate messages and attachments from `input`. A compaction request still sends its trigger in `input`.

Every inference endpoint accepts OpenAI's prompt cache controls as sent: `prompt_cache_key`, `prompt_cache_options`, `prompt_cache_retention`, and `prompt_cache_breakpoint` on text, image and file blocks, including normalized blocks in either inference extension. A Codex subscription does not accept these controls. Router removes them and groups requests that share their static opening, from the start up to the first breakpoint, or the leading system and developer messages when there is none, together with the tools, response format, model and `prompt_cache_key`. Those requests reuse one cached prefix across independent conversations. OpenRouter receives no cache controls.

## Codex Responses compaction

On a Codex subscription connection, append `{"type":"compaction_trigger"}` as the final `input` item of a stateless `POST /v1/responses` request. The completed response returns the opaque `compaction` item in `output`. Replay that item with later input as the replacement context.

With `POST /v1/inference` the equivalent request sets `compaction: true`. A successful completion has empty `content` and `tool_calls` and carries the opaque item in its Codex `continuation`. Replay it as an assistant message with empty content and that continuation on the same connection and model. Other routes return `COMPACTION_UNSUPPORTED`.
