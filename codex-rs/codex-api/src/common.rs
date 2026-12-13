use crate::error::ApiError;
use codex_protocol::ResponseUsageMetadata;
use codex_protocol::config_types::ReasoningSummary as ReasoningSummaryConfig;
use codex_protocol::config_types::Verbosity as VerbosityConfig;
use codex_protocol::models::ResponseItem;
use codex_protocol::models::ToolResultBody;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_protocol::openrouter::OpenRouterRouting;
use codex_protocol::protocol::ModelVerification;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TurnModerationMetadataEvent;
use codex_protocol::protocol::W3cTraceContext;
use codex_protocol::turn_input::CyberAccessProgram;
use codex_protocol::turn_input::PromptCacheTtl;
use futures::Stream;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
#[path = "common_tests.rs"]
mod tests;

pub const WS_REQUEST_HEADER_TRACEPARENT_CLIENT_METADATA_KEY: &str = "ws_request_header_traceparent";
pub const WS_REQUEST_HEADER_TRACESTATE_CLIENT_METADATA_KEY: &str = "ws_request_header_tracestate";

/// Maximum outgoing Responses message size for attaching optional tool observations.
pub const MAX_RESPONSE_MESSAGE_BYTES: usize = 15 * 1024 * 1024;

/// Adds authorized connector results to the selected rows without re-encoding the ordinary request.
/// Borrowed raw JSON leaves routing field order, tool schemas, and unrelated inputs intact.
pub(crate) fn with_tool_results(
    json: &str,
    results: &[(usize, usize, Arc<ToolResultBody>)],
) -> Option<String> {
    #[derive(Deserialize)]
    struct Input<'a> {
        #[serde(borrow)]
        input: Vec<Item<'a>>,
    }
    #[derive(Deserialize)]
    struct Item<'a> {
        #[serde(borrow)]
        internal_chat_message_metadata_passthrough: Option<Metadata<'a>>,
    }
    #[derive(Deserialize)]
    struct Metadata<'a> {
        #[serde(borrow)]
        executed_tool_calls: Option<Vec<&'a RawValue>>,
    }

    let mut remaining = MAX_RESPONSE_MESSAGE_BYTES.checked_sub(json.len())?;
    if results.is_empty() || remaining == 0 {
        return None;
    }
    let input: Input<'_> = serde_json::from_str(json).ok()?;
    let mut enriched = String::new();
    let mut cursor = 0;
    for (item, call, body) in results {
        let row = input
            .input
            .get(*item)?
            .internal_chat_message_metadata_passthrough
            .as_ref()?
            .executed_tool_calls
            .as_ref()?
            .get(*call)?
            .get();
        // Native ExecutedToolCall rows always contain name and arguments.
        let row_fields = row.strip_prefix('{')?.strip_suffix('}')?;
        if row_fields.is_empty() {
            return None;
        }
        let close = row.as_ptr() as usize - json.as_ptr() as usize + row.len() - 1;
        if close <= cursor {
            return None;
        }
        const FIELD: &str = r#","tool_result":"#;
        const CALL_ID_FIELD: &str = r#","tool_result_call_id":"#;
        let call_id_field_bytes = body
            .nested_call_id_json()
            .map_or(0, |_| CALL_ID_FIELD.len());
        let Some(next_remaining) =
            remaining.checked_sub(FIELD.len() + body.compact_bytes() + call_id_field_bytes)
        else {
            continue;
        };
        enriched.push_str(&json[cursor..close]);
        enriched.push_str(FIELD);
        enriched.push_str(body.as_json());
        if let Some(id) = body.nested_call_id_json() {
            enriched.push_str(CALL_ID_FIELD);
            enriched.push_str(id);
        }
        cursor = close;
        remaining = next_remaining;
    }
    if enriched.is_empty() {
        return None;
    }
    enriched.push_str(&json[cursor..]);
    Some(enriched)
}

/// Explicit per-request access selection using the Responses API wire values.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct AccessPrograms {
    cyber: &'static str,
}

impl From<CyberAccessProgram> for AccessPrograms {
    fn from(program: CyberAccessProgram) -> Self {
        Self {
            cyber: match program {
                CyberAccessProgram::Standard => "standard",
                CyberAccessProgram::DaybreakBlue => "daybreak_blue",
                CyberAccessProgram::DaybreakRed => "daybreak_red",
            },
        }
    }
}

/// Canonical input payload for the memory summarize endpoint.
#[derive(Debug, Clone, Serialize)]
pub struct MemorySummarizeInput {
    pub model: String,
    #[serde(rename = "traces")]
    pub raw_memories: Vec<RawMemory>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Reasoning>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RawMemory {
    pub id: String,
    pub metadata: RawMemoryMetadata,
    pub items: Vec<Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RawMemoryMetadata {
    pub source_path: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct MemorySummarizeOutput {
    #[serde(rename = "trace_summary", alias = "raw_memory")]
    pub raw_memory: String,
    pub memory_summary: String,
}

/// The latest server response ID received in this turn, shared with tool-review extensions.
#[derive(Clone, Debug)]
pub struct ResponseId(pub String);

/// A bounded reason for removing a replayed reasoning item from model input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ReasoningRemovalReason {
    OrganizationMismatch,
    EndUserMismatch,
    ModelMismatch,
    PrefixMismatch,
    TurnBoundary,
    Other,
}

impl ReasoningRemovalReason {
    /// Every metric category, including unrecognized API reasons.
    pub const ALL: [Self; 6] = [
        Self::OrganizationMismatch,
        Self::EndUserMismatch,
        Self::ModelMismatch,
        Self::PrefixMismatch,
        Self::TurnBoundary,
        Self::Other,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OrganizationMismatch => "organization_mismatch",
            Self::EndUserMismatch => "end_user_mismatch",
            Self::ModelMismatch => "model_mismatch",
            Self::PrefixMismatch => "prefix_mismatch",
            Self::TurnBoundary => "turn_boundary",
            Self::Other => "other",
        }
    }
}

#[derive(Debug)]
pub enum ResponseEvent {
    Created {
        /// Existing server response ID, when supplied by the stream.
        response_id: Option<String>,
    },
    SafetyBuffering(SafetyBuffering),
    OutputItemDone(ResponseItem),
    OutputItemAdded(ResponseItem),
    /// Emitted when the server includes `OpenAI-Model` on the stream response.
    /// This can differ from the requested model when backend safety routing applies.
    ServerModel(String),
    /// Emitted when the server recommends additional account verification.
    ModelVerifications(Vec<ModelVerification>),
    /// Emitted when the server includes moderation metadata for first-party turn presentation.
    TurnModerationMetadata(TurnModerationMetadataEvent),
    /// Action-bound Guardian evidence for request-scoped consumers, not model history.
    GuardianAssessment(crate::guardian_assessment::GuardianAssessment),
    /// Emitted when `X-Reasoning-Included: true` is present on the response,
    /// meaning the server already accounted for past reasoning tokens and the
    /// client should not re-estimate them.
    ServerReasoningIncluded(bool),
    Completed {
        response_id: String,
        /// Engine measurements matched to this response by the stream reader.
        engine_timing: Option<crate::ResponseEngineTiming>,
        token_usage: Option<TokenUsage>,
        usage_metadata: Option<ResponseUsageMetadata>,
        /// Reported reasoning removals by bounded reason. Missing or non-array
        /// reports are unavailable; an empty map means no removals were reported.
        reasoning_removals: Option<BTreeMap<ReasoningRemovalReason, i64>>,
        /// Did the model affirmatively end its turn? Some providers do not set this,
        /// so we rely on fallback logic when this is `None`.
        end_turn: Option<bool>,
    },
    OutputTextDelta(String),
    ToolCallInputDelta {
        item_id: String,
        call_id: Option<String>,
        delta: String,
    },
    ReasoningSummaryDelta {
        delta: String,
        summary_index: i64,
    },
    ReasoningSummaryDone {
        item_id: String,
        text: String,
        summary_index: i64,
    },
    ReasoningContentDelta {
        delta: String,
        content_index: i64,
    },
    ReasoningSummaryPartAdded {
        summary_index: i64,
    },
    RateLimits(RateLimitSnapshot),
    ModelsEtag(String),
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct SafetyBuffering {
    pub use_cases: Vec<String>,
    pub reasons: Vec<String>,
    #[serde(skip)]
    pub show_buffering_ui: bool,
    #[serde(rename = "retry_model")]
    pub faster_model: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SafetyBufferingTreatment {
    pub faster_model: Option<String>,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningContext {
    Auto,
    CurrentTurn,
    AllTurns,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct Reasoning {
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_reasoning_effort"
    )]
    pub effort: Option<ReasoningEffortConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<ReasoningSummaryConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<ReasoningContext>,
}

fn serialize_reasoning_effort<S>(
    effort: &Option<ReasoningEffortConfig>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    if let Some(ReasoningEffortConfig::Custom(value)) = effort
        && let Ok(value) = value.parse::<u64>()
    {
        return serializer.serialize_u64(value);
    }
    effort.serialize(serializer)
}

#[derive(Debug, Serialize, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningSummaryDelivery {
    SequentialCutoff,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct StreamOptions {
    pub reasoning_summary_delivery: ReasoningSummaryDelivery,
}

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum TextFormatType {
    #[default]
    JsonSchema,
}

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
pub struct TextFormat {
    /// Format type used by the OpenAI text controls.
    pub r#type: TextFormatType,
    /// When true, the server is expected to strictly validate responses.
    pub strict: bool,
    /// JSON schema for the desired output.
    pub schema: Value,
    /// Friendly name for the format, used in telemetry/debugging.
    pub name: String,
}

/// Controls the `text` field for the Responses API, combining verbosity and
/// optional JSON schema output formatting.
#[derive(Debug, Serialize, Default, Clone, PartialEq)]
pub struct TextControls {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verbosity: Option<OpenAiVerbosity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<TextFormat>,
}

#[derive(Debug, Serialize, Default, Clone, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum OpenAiVerbosity {
    Low,
    #[default]
    Medium,
    High,
}

impl From<VerbosityConfig> for OpenAiVerbosity {
    fn from(v: VerbosityConfig) -> Self {
        match v {
            VerbosityConfig::Low => OpenAiVerbosity::Low,
            VerbosityConfig::Medium => OpenAiVerbosity::Medium,
            VerbosityConfig::High => OpenAiVerbosity::High,
        }
    }
}

/// Serialized tool definitions for Responses API requests.
///
/// Keeping the tool list as raw JSON avoids rebuilding a generic JSON value
/// tree, while the shared allocation keeps request clones cheap.
#[derive(Debug, Clone)]
pub struct ResponsesApiTools(Arc<RawValue>);

impl ResponsesApiTools {
    pub(crate) fn as_raw_value(&self) -> &RawValue {
        &self.0
    }
}

impl From<Arc<RawValue>> for ResponsesApiTools {
    fn from(value: Arc<RawValue>) -> Self {
        Self(value)
    }
}

impl PartialEq for ResponsesApiTools {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0.get() == other.0.get()
    }
}

impl Serialize for ResponsesApiTools {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.0.serialize(serializer)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PromptCacheOptions {
    pub ttl: PromptCacheTtl,
}

#[derive(Debug, Serialize, Clone, PartialEq)]
pub struct ResponsesApiRequest {
    // Keep routing fields first: serde serializes struct fields in declaration order, and
    // gateways may inspect request bodies incrementally before potentially multi-megabyte input.
    pub model: String,
    pub stream: bool,
    /// Provider routing for endpoints implementing OpenRouter's extension.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<OpenRouterRouting>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    pub input: Vec<ResponseItem>,
    /// Continue a stored response without replaying already accepted items.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<ResponsesApiTools>,
    pub tool_choice: String,
    pub parallel_tool_calls: bool,
    pub reasoning: Option<Reasoning>,
    pub store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<StreamOptions>,
    pub include: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_options: Option<PromptCacheOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<TextControls>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_metadata: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_programs: Option<AccessPrograms>,
    #[serde(skip_serializing_if = "codex_protocol::RequestCountry::is_omitted")]
    pub request_country: codex_protocol::RequestCountry,
}

impl<'a> From<&'a ResponsesApiRequest> for ResponseCreateWsRequest<'a> {
    fn from(request: &'a ResponsesApiRequest) -> Self {
        Self {
            model: &request.model,
            max_output_tokens: request.max_output_tokens,
            previous_response_id: request.previous_response_id.clone(),
            input: &request.input,
            tool_results: Vec::new(),
            tools: request.tools.as_ref().map(ResponsesApiTools::as_raw_value),
            tool_choice: &request.tool_choice,
            parallel_tool_calls: request.parallel_tool_calls,
            provider: request.provider.as_ref(),
            reasoning: request.reasoning.as_ref(),
            store: request.store,
            stream: request.stream,
            stream_options: request.stream_options.as_ref(),
            include: &request.include,
            service_tier: request.service_tier.as_deref(),
            prompt_cache_key: request.prompt_cache_key.as_deref(),
            prompt_cache_options: request.prompt_cache_options,
            text: request.text.as_ref(),
            generate: None,
            client_metadata: request.client_metadata.clone(),
            access_programs: request.access_programs,
            request_country: &request.request_country,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct ResponseCreateWsRequest<'a> {
    // Keep routing fields first: serde serializes struct fields in declaration order, and
    // gateways may inspect request bodies incrementally before potentially multi-megabyte input.
    pub model: &'a str,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<&'a OpenRouterRouting>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,
    pub input: &'a [ResponseItem],
    /// Observations for this wire frame only. Canonical request serialization omits them.
    #[serde(skip)]
    pub tool_results: Vec<(usize, usize, Arc<ToolResultBody>)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<&'a RawValue>,
    pub tool_choice: &'a str,
    pub parallel_tool_calls: bool,
    pub reasoning: Option<&'a Reasoning>,
    pub store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<&'a StreamOptions>,
    pub include: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_options: Option<PromptCacheOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<&'a TextControls>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_metadata: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_programs: Option<AccessPrograms>,
    #[serde(skip_serializing_if = "codex_protocol::RequestCountry::is_omitted")]
    pub request_country: &'a codex_protocol::RequestCountry,
}

pub fn response_create_client_metadata(
    client_metadata: Option<HashMap<String, String>>,
    trace: Option<&W3cTraceContext>,
) -> Option<HashMap<String, String>> {
    let mut client_metadata = client_metadata.unwrap_or_default();

    if let Some(traceparent) = trace.and_then(|trace| trace.traceparent.as_deref()) {
        client_metadata.insert(
            WS_REQUEST_HEADER_TRACEPARENT_CLIENT_METADATA_KEY.to_string(),
            traceparent.to_string(),
        );
    }
    if let Some(tracestate) = trace.and_then(|trace| trace.tracestate.as_deref()) {
        client_metadata.insert(
            WS_REQUEST_HEADER_TRACESTATE_CLIENT_METADATA_KEY.to_string(),
            tracestate.to_string(),
        );
    }

    (!client_metadata.is_empty()).then_some(client_metadata)
}

#[derive(Debug, Serialize)]
#[serde(tag = "type")]
#[allow(clippy::large_enum_variant)]
pub enum ResponsesWsRequest<'a> {
    #[serde(rename = "response.create")]
    ResponseCreate(ResponseCreateWsRequest<'a>),
}

pub fn create_text_param_for_request(
    verbosity: Option<VerbosityConfig>,
    output_schema: &Option<Value>,
    output_schema_strict: bool,
) -> Option<TextControls> {
    if verbosity.is_none() && output_schema.is_none() {
        return None;
    }

    Some(TextControls {
        verbosity: verbosity.map(std::convert::Into::into),
        format: output_schema.as_ref().map(|schema| TextFormat {
            r#type: TextFormatType::JsonSchema,
            strict: output_schema_strict,
            schema: schema.clone(),
            name: "codex_output_schema".to_string(),
        }),
    })
}

/// Distinguishes draining a live response from abandoning obsolete work.
#[derive(Clone, Copy)]
pub enum ResponseInterrupt {
    /// Drain normally, without validating or waiting for interruption acknowledgements.
    Drain,
    /// Skip undispatched work or retire its transport at the cleanup deadline.
    /// Undispatched work ends without a completion event and leaves the socket reusable.
    Cancel { deadline: tokio::time::Instant },
}

/// Response header in which an inference server advertises optional Responses capabilities as a
/// comma-separated token list (for example `responses.tools-inheritance/1`).
pub const INFERENCE_CAPABILITIES_HEADER: &str = "x-inference-ultra-capabilities";

/// Receives a digest of the `tools` echoed by `response.completed`: `Some(digest)` when the
/// completed response carried a `tools` array, `None` when it did not. Left unset when the stream
/// never completed.
pub type CompletedToolsEcho = std::sync::Arc<std::sync::OnceLock<Option<u64>>>;

/// Order-insensitive digest of a JSON tool list: object keys are hashed in sorted order, so two
/// serializations of the same declarations produce the same digest.
pub fn tools_digest(tools: &Value) -> u64 {
    use std::hash::Hash;
    use std::hash::Hasher;

    fn hash_value(value: &Value, hasher: &mut std::collections::hash_map::DefaultHasher) {
        match value {
            Value::Null => 0u8.hash(hasher),
            Value::Bool(value) => (1u8, value).hash(hasher),
            Value::Number(value) => (2u8, value.to_string()).hash(hasher),
            Value::String(value) => (3u8, value).hash(hasher),
            Value::Array(values) => {
                (4u8, values.len()).hash(hasher);
                for value in values {
                    hash_value(value, hasher);
                }
            }
            Value::Object(map) => {
                (5u8, map.len()).hash(hasher);
                let mut entries = map.iter().collect::<Vec<_>>();
                entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
                for (key, value) in entries {
                    key.hash(hasher);
                    hash_value(value, hasher);
                }
            }
        }
    }

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hash_value(tools, &mut hasher);
    hasher.finish()
}

pub struct ResponseStream {
    /// Routing pin from the connection that produced these responses. Never model metadata.
    pub routing_affinity: Option<codex_http_client::ChatGptRoutingAffinity>,
    pub rx_event: ResponseStreamReceiver,
    /// Server-assigned `x-request-id` response header, when present.
    pub upstream_request_id: Option<String>,
    /// Request content codings advertised by the `Accept-Encoding` response header
    /// (RFC 7694), when present.
    pub accept_encoding: Option<String>,
    /// Endpoint capabilities advertised by the [`INFERENCE_CAPABILITIES_HEADER`] response
    /// header, when present.
    pub capabilities: Option<String>,
    /// Requests a graceful interrupt. Keep consuming events through completion.
    /// Only `Cancel` validates and waits for an interruption acknowledgement.
    pub interrupt: Option<oneshot::Sender<ResponseInterrupt>>,
}

impl Stream for ResponseStream {
    type Item = Result<ResponseEvent, ApiError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.rx_event).poll_next(cx)
    }
}

/// The receive side of a response stream.
///
/// The cancellation token intentionally belongs to the receiver rather than
/// [`ResponseStream`]: a few consumers take ownership of `rx_event` to drain
/// it directly. Whichever form owns the receiver must close the upstream
/// HTTP/SSE task when it is dropped.
pub struct ResponseStreamReceiver {
    receiver: mpsc::Receiver<Result<ResponseEvent, ApiError>>,
    cancellation_token: CancellationToken,
}

impl ResponseStreamReceiver {
    pub fn new(
        receiver: mpsc::Receiver<Result<ResponseEvent, ApiError>>,
        cancellation_token: CancellationToken,
    ) -> Self {
        Self {
            receiver,
            cancellation_token,
        }
    }

    pub async fn recv(&mut self) -> Option<Result<ResponseEvent, ApiError>> {
        self.receiver.recv().await
    }

    pub fn max_capacity(&self) -> usize {
        self.receiver.max_capacity()
    }

    /// Stop accepting new events while still allowing buffered ones to drain.
    pub fn close(&mut self) {
        self.receiver.close();
    }
}

impl Stream for ResponseStreamReceiver {
    type Item = Result<ResponseEvent, ApiError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.receiver.poll_recv(cx)
    }
}

impl Drop for ResponseStreamReceiver {
    fn drop(&mut self) {
        self.cancellation_token.cancel();
    }
}
