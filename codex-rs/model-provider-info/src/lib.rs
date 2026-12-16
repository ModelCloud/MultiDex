//! Registry of model providers supported by Codex.
//!
//! Providers can be defined in two places:
//!   1. Built-in defaults compiled into the binary so Codex works out-of-the-box.
//!   2. User-defined entries inside `~/.codex/config.toml` under the `model_providers`
//!      key. These override or extend the defaults at runtime.
//!
//! API provider construction applies the process-wide managed residency policy also
//! used by default HTTP headers.

use codex_client::OPENAI_ORGANIZATION_HEADER;
use codex_client::OPENAI_PROJECT_HEADER;
use codex_client::Provider as ApiProvider;
use codex_client::RetryConfig as ApiRetryConfig;
pub use codex_client::is_azure_provider_name;
use codex_protocol::auth::AuthMode;
use codex_protocol::config_types::ModelProviderAuthInfo;
use codex_protocol::error::CodexErr;
use codex_protocol::error::EnvVarError;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::openrouter::OpenRouterRouting;
use codex_utils_redacted_string::RedactedString;
use http::HeaderMap;
use http::header::HeaderName;
use http::header::HeaderValue;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroU64;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::PoisonError;
use std::sync::RwLock;
use std::time::Duration;

mod capabilities;
mod gateway_oauth;
mod oauth_session;
pub use capabilities::ModelProviderCapabilities;
pub use capabilities::RemoteCompactionSupport;
pub use gateway_oauth::GatewayOAuthConfig;
pub use gateway_oauth::GatewayOAuthDelivery;
pub use gateway_oauth::GatewayOAuthSettings;
pub use gateway_oauth::OpenAiDelivery;
pub use oauth_session::OAuthCredentialsStore;
pub use oauth_session::OAuthSessionConfig;

pub const RESIDENCY_HEADER_NAME: &str = "x-openai-internal-codex-residency";

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ResidencyRequirement {
    Us,
}

static REQUIREMENTS_RESIDENCY: RwLock<Option<ResidencyRequirement>> = RwLock::new(None);

/// Sets the process-wide residency requirement loaded from managed configuration.
pub fn set_managed_residency_requirement(enforce_residency: Option<ResidencyRequirement>) {
    // Recover the stored policy if the lock is poisoned rather than silently disabling it.
    *REQUIREMENTS_RESIDENCY
        .write()
        .unwrap_or_else(PoisonError::into_inner) = enforce_residency;
}

/// Returns the current process-wide managed residency requirement.
pub fn read_managed_residency_requirement() -> Option<ResidencyRequirement> {
    *REQUIREMENTS_RESIDENCY
        .read()
        .unwrap_or_else(PoisonError::into_inner)
}

const DEFAULT_STREAM_IDLE_TIMEOUT_MS: u64 = 300_000;
const DEFAULT_STREAM_MAX_RETRIES: u64 = 5;
const DEFAULT_REQUEST_MAX_RETRIES: u64 = 4;
/// Delay between automatic retries when the provider reports the model is at
/// capacity (`server_is_overloaded`). Such retries never count against
/// `stream_max_retries` and repeat indefinitely until capacity frees up.
const DEFAULT_SERVER_OVERLOADED_RETRY_DELAY_MS: u64 = 1_000;
/// Environment variable that overrides the at-capacity retry delay for every
/// provider, including providers that cannot be configured in TOML such as the
/// built-in OpenAI provider.
const SERVER_OVERLOADED_RETRY_DELAY_ENV_VAR: &str = "CODEX_SERVER_OVERLOADED_RETRY_DELAY_MS";
const DEFAULT_CREDENTIAL_EXPORT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_AWS_AUTH_REFRESH_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_WEBSOCKET_CONNECT_TIMEOUT_MS: u64 = 15_000;
/// Hard cap for user-configured `stream_max_retries`.
const MAX_STREAM_MAX_RETRIES: u64 = 100;
/// Hard cap for user-configured `request_max_retries`.
const MAX_REQUEST_MAX_RETRIES: u64 = 100;

pub const OPENAI_PROVIDER_NAME: &str = "OpenAI";
const OPENAI_ACTOR_AUTHORIZATION_HEADER: &str = "x-openai-actor-authorization";
pub const OPENAI_PROVIDER_ID: &str = "openai";
/// The additive local provider bundled by the MultiDex distribution.
///
/// A configured provider with this ID targets ModelCloud's Responses endpoint,
/// which supports stored-response continuation. Keep this provider-specific so
/// arbitrary OpenAI-compatible endpoints retain the conservative stateless
/// default.
pub const MULTIDEX_PROVIDER_ID: &str = "multidex";
/// The canonical model ID served by the bundled MultiDex endpoint.
pub use codex_protocol::openai_models::LOCAL_DEEPSEEK_FLASH_MODEL_ID as MULTIDEX_MODEL_ID;
/// MultiDex may spend several minutes prefilling a very large prompt before it
/// emits the next SSE event. Keep the stream alive for up to 15 minutes so the
/// client does not treat a valid cold prefill as a dead connection.
const MULTIDEX_STREAM_IDLE_TIMEOUT_MS: u64 = 900_000;
/// Omnigent creates a session-private provider ID for a MultiDex endpoint.
pub fn is_multidex_provider_id(provider_id: &str) -> bool {
    provider_id == MULTIDEX_PROVIDER_ID || provider_id.starts_with("omnigent-multidex-")
}
/// ModelCloud model IDs served by the configured MultiDex endpoint.
pub fn is_multidex_model(model: &str) -> bool {
    matches!(
        model,
        MULTIDEX_MODEL_ID | codex_protocol::openai_models::PREVIOUS_LOCAL_DEEPSEEK_FLASH_MODEL_ID
    )
}
/// The built-in OpenRouter provider: OpenRouter's aggregate Responses
/// endpoint with its `provider` routing extensions.
pub const OPENROUTER_PROVIDER_ID: &str = "openrouter";
pub const OPENROUTER_DSV41_FLASH_MODEL_ID: &str = "deepseek/deepseek-v4.1-flash-1214";
pub fn is_openrouter_model(model: &str) -> bool {
    codex_protocol::openai_models::canonical_hosted_deepseek_model(model)
        == OPENROUTER_DSV41_FLASH_MODEL_ID
}
const OPENROUTER_PROVIDER_NAME: &str = "OpenRouter";
pub const OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const LITHOS_PROVIDER_ID: &str = "lithos";
pub const LITHOS_MODEL_IDS: [&str; 3] = [
    "deepseek-ai/DeepSeek-V4.1-Flash",
    "deepseek-ai/DeepSeek-V4.1-Flash-fast",
    "deepseek-ai/DeepSeek-V4.1-Flash-ultra",
];
pub fn is_lithos_model(model: &str) -> bool {
    LITHOS_MODEL_IDS.contains(&model)
}
pub const WAFER_PROVIDER_ID: &str = "wafer";
pub const WAFER_DSV41_FLASH_MODEL_ID: &str = "DeepSeek-V4.1-Flash-1214";
pub const WAFER_US_BASE_URL: &str = "https://us.pass.wafer.ai/v1";
pub fn is_wafer_model(model: &str) -> bool {
    codex_protocol::openai_models::canonical_hosted_deepseek_model(model)
        == WAFER_DSV41_FLASH_MODEL_ID
}
pub const SAIL_PROVIDER_ID: &str = "sail";
pub const SAIL_BASE_URL: &str = "https://api.sailresearch.com/v1";
pub use codex_protocol::openai_models::SAIL_DSV41_FLASH_MODEL_ID;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SailTier {
    Asap,
    Balanced,
    Flex,
}

impl SailTier {
    pub fn label(self) -> &'static str {
        match self {
            Self::Asap => "ASAP",
            Self::Balanced => "Balanced",
            Self::Flex => "Flex",
        }
    }

    pub fn wire_value(self) -> &'static str {
        match self {
            Self::Asap => "asap",
            Self::Balanced => "balanced",
            Self::Flex => "flex",
        }
    }
}

pub fn sail_tier(model: &str) -> Option<SailTier> {
    use codex_protocol::openai_models::SAIL_DSV41_FLASH_BALANCED_MODEL_ID;
    use codex_protocol::openai_models::SAIL_DSV41_FLASH_FLEX_MODEL_ID;

    match codex_protocol::openai_models::canonical_hosted_deepseek_model(model) {
        SAIL_DSV41_FLASH_MODEL_ID => Some(SailTier::Asap),
        SAIL_DSV41_FLASH_BALANCED_MODEL_ID => Some(SailTier::Balanced),
        SAIL_DSV41_FLASH_FLEX_MODEL_ID => Some(SailTier::Flex),
        _ => None,
    }
}

pub fn is_sail_model(model: &str) -> bool {
    sail_tier(model).is_some()
}
pub const DEEPINFRA_PROVIDER_ID: &str = "deepinfra";
pub const DEEPINFRA_BASE_URL: &str = "https://api.deepinfra.com/v1/openai";
pub const DEEPINFRA_DSV41_FLASH_WIRE_MODEL_ID: &str = "deepseek-ai/DeepSeek-V4.1-Flash-1214";
pub const DEEPINFRA_DSV41_FLASH_AUTO_MODEL_ID: &str = "deepinfra/deepseek-v4.1-flash-1214-auto";
pub const DEEPINFRA_DSV41_FLASH_FLEX_MODEL_ID: &str = "deepinfra/deepseek-v4.1-flash-1214-flex";
pub const DEEPINFRA_DSV41_FLASH_PRIORITY_MODEL_ID: &str =
    "deepinfra/deepseek-v4.1-flash-1214-priority";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeepInfraVariant {
    Auto,
    Flex,
    Priority,
}

impl DeepInfraVariant {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Flex => "Flex",
            Self::Priority => "Priority",
        }
    }

    pub fn initial_service_tier(self) -> &'static str {
        match self {
            Self::Auto | Self::Flex => "flex",
            Self::Priority => "priority",
        }
    }
}

pub fn deepinfra_variant(model: &str) -> Option<DeepInfraVariant> {
    match codex_protocol::openai_models::canonical_hosted_deepseek_model(model) {
        DEEPINFRA_DSV41_FLASH_AUTO_MODEL_ID => Some(DeepInfraVariant::Auto),
        DEEPINFRA_DSV41_FLASH_FLEX_MODEL_ID => Some(DeepInfraVariant::Flex),
        DEEPINFRA_DSV41_FLASH_PRIORITY_MODEL_ID => Some(DeepInfraVariant::Priority),
        _ => None,
    }
}
pub fn is_deepinfra_model(model: &str) -> bool {
    deepinfra_variant(model).is_some()
}
pub const CHATGPT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
pub const AMAZON_BEDROCK_PROVIDER_NAME: &str = "Amazon Bedrock";
pub const AMAZON_BEDROCK_PROVIDER_ID: &str = "amazon-bedrock";
pub const AMAZON_BEDROCK_RUNTIME_PROVIDER_NAME: &str = "Amazon Bedrock Runtime";
pub const AMAZON_BEDROCK_RUNTIME_PROVIDER_ID: &str = "amazon-bedrock-runtime";
pub const GCP_PROVIDER_NAME: &str = "Google Cloud Vertex AI";
pub const GCP_PROVIDER_ID: &str = "gcp";
pub const AMAZON_BEDROCK_GPT_5_5_MODEL_ID: &str = "openai.gpt-5.5";
pub const AMAZON_BEDROCK_GPT_5_6_SOL_MODEL_ID: &str = "openai.gpt-5.6-sol";
pub const AMAZON_BEDROCK_GPT_6_1_SOL_MODEL_ID: &str = "openai.gpt-6.1-sol";
pub const AMAZON_BEDROCK_GPT_6_1_TERRA_MODEL_ID: &str = "openai.gpt-6.1-terra";
pub const AMAZON_BEDROCK_GPT_6_2_ASTRA_MODEL_ID: &str = "openai.gpt-6.2-astra";
pub const AMAZON_BEDROCK_GPT_6_2_SOL_MODEL_ID: &str = "openai.gpt-6.2-sol";
pub const AMAZON_BEDROCK_GPT_6_3_ASTRA_MODEL_ID: &str = "openai.gpt-6.3-astra";
pub const AMAZON_BEDROCK_GPT_6_SOL_MODEL_ID: &str = "openai.gpt-6-sol";
pub const AMAZON_BEDROCK_GPT_6_LUNA_MODEL_ID: &str = "openai.gpt-6-luna";
pub const AMAZON_BEDROCK_GPT_6_ASTRA_MODEL_ID: &str = "openai.gpt-6-astra";
pub const AMAZON_BEDROCK_GPT_5_6_TERRA_MODEL_ID: &str = "openai.gpt-5.6-terra";
pub const AMAZON_BEDROCK_GPT_5_6_LUNA_MODEL_ID: &str = "openai.gpt-5.6-luna";
pub const AMAZON_BEDROCK_RUNTIME_GLOBAL_GPT_5_6_TERRA_MODEL_ID: &str =
    "global.openai.gpt-5.6-terra";
pub const AMAZON_BEDROCK_RUNTIME_GLOBAL_GPT_5_6_LUNA_MODEL_ID: &str = "global.openai.gpt-5.6-luna";
pub const AMAZON_BEDROCK_DEFAULT_BASE_URL: &str =
    "https://bedrock-mantle.us-east-1.api.aws/openai/v1";
const AMAZON_BEDROCK_MANTLE_CLIENT_AGENT_HEADER: &str = "x-amzn-mantle-client-agent";
const AMAZON_BEDROCK_MANTLE_CLIENT_AGENT_VALUE: &str = "codex";
const CHAT_WIRE_API_REMOVED_ERROR: &str = "`wire_api = \"chat\"` is no longer supported.\nHow to fix: set `wire_api = \"responses\"` in your provider config.\nMore info: https://github.com/openai/codex/discussions/7782";
pub const LEGACY_OLLAMA_CHAT_PROVIDER_ID: &str = "ollama-chat";
pub const OLLAMA_CHAT_PROVIDER_REMOVED_ERROR: &str = "`ollama-chat` is no longer supported.\nHow to fix: replace `ollama-chat` with `ollama` in `model_provider`, `oss_provider`, or `--local-provider`.\nMore info: https://github.com/openai/codex/discussions/7782";

/// Wire protocol that the provider speaks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum WireApi {
    /// The Responses API exposed by OpenAI at `/v1/responses`.
    #[default]
    Responses,
}

impl fmt::Display for WireApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = match self {
            Self::Responses => "responses",
        };
        f.write_str(value)
    }
}

impl<'de> Deserialize<'de> for WireApi {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "responses" => Ok(Self::Responses),
            "chat" => Err(serde::de::Error::custom(CHAT_WIRE_API_REMOVED_ERROR)),
            _ => Err(serde::de::Error::unknown_variant(&value, &["responses"])),
        }
    }
}

/// Whether continuation requests may rely on the provider inheriting stored tools.
///
/// Configured as `"auto"`, `true`, or `false`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(from = "ToolInheritanceConfig", into = "ToolInheritanceConfig")]
pub enum ToolInheritance {
    /// Omit tools only for endpoints that advertise tool inheritance.
    #[default]
    Auto,
    /// Always allow omitting unchanged tools on continuations.
    Enabled,
    /// Always send the full tool list.
    Disabled,
}

impl ToolInheritance {
    pub fn is_auto(&self) -> bool {
        *self == Self::Auto
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum ToolInheritanceMode {
    Auto,
}

/// `"auto"`, `true`, or `false`.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
enum ToolInheritanceConfig {
    Enabled(bool),
    Mode(ToolInheritanceMode),
}

impl From<ToolInheritanceConfig> for ToolInheritance {
    fn from(value: ToolInheritanceConfig) -> Self {
        match value {
            ToolInheritanceConfig::Enabled(true) => Self::Enabled,
            ToolInheritanceConfig::Enabled(false) => Self::Disabled,
            ToolInheritanceConfig::Mode(ToolInheritanceMode::Auto) => Self::Auto,
        }
    }
}

impl From<ToolInheritance> for ToolInheritanceConfig {
    fn from(value: ToolInheritance) -> Self {
        match value {
            ToolInheritance::Auto => Self::Mode(ToolInheritanceMode::Auto),
            ToolInheritance::Enabled => Self::Enabled(true),
            ToolInheritance::Disabled => Self::Enabled(false),
        }
    }
}

impl JsonSchema for ToolInheritance {
    fn schema_name() -> String {
        "ToolInheritance".to_string()
    }

    fn json_schema(generator: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
        ToolInheritanceConfig::json_schema(generator)
    }
}

/// Request-body compression configured for a provider's Responses requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum RequestCompression {
    /// Negotiate: use zstd while the endpoint accepts it, and fall back to plain bodies when it
    /// advertises or demonstrates that it cannot decode them.
    Auto,
    /// Send uncompressed request bodies.
    None,
    /// Compress request bodies with zstd (`Content-Encoding: zstd`).
    Zstd,
}

/// Serializable representation of a provider definition.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ModelProviderInfo {
    /// Friendly display name.
    #[serde(default)]
    pub name: String,
    /// Base URL for the provider's OpenAI-compatible API.
    pub base_url: Option<String>,
    /// Optional full URL for a Codex-native model catalog. When unset, OpenAI discovery
    /// uses the Codex backend unless `base_url` overrides the inference endpoint.
    /// The endpoint must serve the Codex catalog format, not the public `/v1/models` API.
    ///
    /// For built-in OpenAI, set this under `[model_providers.openai]`; other non-default
    /// provider overrides are rejected. The URL must use HTTPS and an allowed ChatGPT
    /// host. Other hosts require a custom provider. Inference still uses `openai_base_url`.
    ///
    /// Catalog requests use the provider's credentials, including an API key or ChatGPT
    /// access token. Only configure an endpoint you trust with those credentials.
    /// Setting this URL does not grant catalog access or guarantee that the endpoint
    /// accepts a regional API key. Existing discovery gates and entitlement checks apply.
    pub model_catalog_url: Option<RedactedString>,
    /// Full URL of the provider's current-user spend endpoint (typically /v1/usage/me).
    /// Only configure a trusted endpoint. Reads use the provider's credentials.
    /// When omitted, account/rateLimits/read keeps its existing account backend.
    pub usage_url: Option<RedactedString>,
    /// Environment variable that stores the user's API key for this provider.
    pub env_key: Option<String>,

    /// Optional instructions to help the user get a valid value for the
    /// variable and set it.
    pub env_key_instructions: Option<String>,
    /// Value to use with `Authorization: Bearer <token>` header. Use of this
    /// config is discouraged in favor of `env_key` for security reasons, but
    /// this may be necessary when using this programmatically.
    pub experimental_bearer_token: Option<RedactedString>,
    /// Command-backed bearer-token configuration for this provider.
    pub auth: Option<ModelProviderAuthInfo>,
    /// Gateway access token from OAuth or a credential export command.
    pub gateway_oauth: Option<GatewayOAuthConfig>,
    /// AWS SigV4 auth configuration for this provider.
    pub aws: Option<ModelProviderAwsAuthInfo>,
    /// Google Cloud project ID for the built-in GCP provider. Takes precedence
    /// over `GOOGLE_CLOUD_PROJECT` when deriving the Vertex AI endpoint.
    pub project_id: Option<String>,
    /// Google Cloud location for the built-in GCP provider. Takes precedence
    /// over `GOOGLE_CLOUD_LOCATION`; defaults to `global` when neither is set.
    pub location: Option<String>,
    /// Absolute path to a Google ADC credential file. For GCP, overrides
    /// GOOGLE_APPLICATION_CREDENTIALS in the auth command's environment only.
    pub credential_file: Option<PathBuf>,
    /// Which wire protocol this provider expects.
    #[serde(default)]
    pub wire_api: WireApi,
    /// Optional API capability overrides for a custom Responses-compatible provider.
    /// Unspecified capabilities retain their existing provider defaults.
    pub capabilities: Option<ModelProviderCapabilities>,
    /// Optional query parameters to append to the base URL.
    pub query_params: Option<HashMap<String, RedactedString>>,
    /// Additional HTTP headers to include in requests to this provider where
    /// the (key, value) pairs are the header name and value.
    pub http_headers: Option<HashMap<String, RedactedString>>,
    /// Optional HTTP headers to include in requests to this provider where the
    /// (key, value) pairs are the header name and _environment variable_ whose
    /// value should be used. If the environment variable is not set, or the
    /// value is empty, the header will not be included in the request.
    pub env_http_headers: Option<HashMap<String, String>>,
    /// Maximum number of times to retry a failed HTTP request to this provider.
    pub request_max_retries: Option<u64>,
    /// Number of times to retry reconnecting a dropped streaming response before failing.
    pub stream_max_retries: Option<u64>,
    /// Idle timeout (in milliseconds) to wait for activity on a streaming response before treating
    /// the connection as lost.
    pub stream_idle_timeout_ms: Option<u64>,
    /// Maximum time (in milliseconds) to wait for a websocket connection attempt before treating
    /// it as failed.
    pub websocket_connect_timeout_ms: Option<u64>,
    /// Delay (in milliseconds) before retrying a request that failed because the
    /// model is at capacity (`server_is_overloaded`). Capacity retries are
    /// unbounded and never consume `stream_max_retries`. Defaults to 1000ms;
    /// `CODEX_SERVER_OVERLOADED_RETRY_DELAY_MS` overrides it globally when unset.
    pub server_overloaded_retry_delay_ms: Option<u64>,
    /// Does this provider require an OpenAI API key or ChatGPT login token? If true,
    /// the user is presented with a login screen on first run, and credentials are
    /// stored using the backend selected by `cli_auth_credentials_store`.
    /// If false (the default), the login screen is skipped, and the API key
    /// (if needed) comes from the environment variable specified by `env_key`.
    #[serde(default)]
    pub requires_openai_auth: bool,
    /// Whether this provider supports the Responses API WebSocket transport.
    #[serde(default)]
    pub supports_websockets: bool,
    /// Whether the provider stores Responses and supports `previous_response_id` continuation.
    ///
    /// This is opt-in because enabling it changes data-retention semantics: every request in a
    /// potentially continued turn is sent with `store=true`.
    #[serde(default)]
    pub supports_responses_continuation: bool,
    /// Whether this provider supports the standalone web-search endpoint.
    #[serde(default)]
    pub supports_standalone_web_search: bool,
    /// Runtime-only opt-in for internal metadata, independent of the destination check.
    /// This cannot be loaded from or written to serialized provider configuration.
    #[serde(skip)]
    #[schemars(skip)]
    pub include_internal_metadata: bool,
    /// Runtime-only MultiDex compatibility, assigned from the configured provider ID.
    /// Generic Responses providers retain upstream authentication and capability defaults.
    #[serde(skip)]
    #[schemars(skip)]
    pub multidex_compatibility: bool,
    /// Request-body compression for Responses requests sent to this provider.
    ///
    /// When unset, the built-in OpenAI provider keeps its existing behavior (zstd only with
    /// ChatGPT authentication and request compression enabled), MultiDex providers (`multidex`
    /// and `omnigent-multidex-*`, served by Lite) use `"auto"`, and every other provider sends
    /// plain bodies. `"auto"` sends zstd
    /// until the endpoint advertises (via an `Accept-Encoding` response header) or demonstrates
    /// (HTTP 400, 415, or 422) that it cannot decode it, then resends that request uncompressed
    /// and keeps plain bodies for that endpoint. `"zstd"` always compresses and `"none"` never
    /// does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_compression: Option<RequestCompression>,
    /// Whether continuation requests may omit `tools` and rely on the provider reusing the
    /// stored `tools` of the response referenced by `previous_response_id`.
    ///
    /// `"auto"` (the default) omits them only for an endpoint whose latest response advertised
    /// the `responses.tools-inheritance/1` capability. `true` always allows omission and `false`
    /// never does. Even when allowed, only a continuation whose tool declarations are identical
    /// to the request that produced the referenced response omits `tools`; first requests,
    /// changed tools, and requests after any failure send the full list. If a response to a
    /// tool-less continuation does not echo the same tools, omission stops for that endpoint.
    /// It has no effect unless the provider uses `previous_response_id` continuation
    /// (`supports_responses_continuation`).
    #[serde(default, skip_serializing_if = "ToolInheritance::is_auto")]
    pub inherits_tools_on_continuation: ToolInheritance,
    /// OpenRouter provider-routing preferences, forwarded verbatim as the
    /// request's top-level `provider` object. Only meaningful for providers
    /// that implement OpenRouter's extended Responses API.
    pub provider: Option<OpenRouterRouting>,
}

/// AWS SigV4 auth configuration for a model provider.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct ModelProviderAwsAuthInfo {
    /// AWS profile name to use. When unset, the AWS SDK default chain decides.
    pub profile: Option<String>,
    /// AWS region to use for provider-specific endpoints.
    pub region: Option<String>,
    /// Optional command whose exported credentials replace the AWS SDK credential chain.
    pub credential_export: Option<AwsCredentialExportConfig>,
    /// Optional command used to reauthenticate after a refreshable AWS auth failure.
    pub auth_refresh: Option<AwsAuthRefreshConfig>,
}

/// Command used to export credentials for a model provider.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct CredentialExportConfig {
    /// Executable to invoke directly, without a shell.
    pub command: String,
    /// Arguments passed to the credential export command.
    #[serde(default)]
    pub args: Vec<RedactedString>,
    /// Maximum time to wait for the credential export command to complete.
    #[serde(default = "default_credential_export_timeout_ms")]
    pub timeout_ms: NonZeroU64,
}

pub type AwsCredentialExportConfig = CredentialExportConfig;

impl CredentialExportConfig {
    pub fn validate(&self, field: &str) -> Result<(), String> {
        if self.command.trim().is_empty() {
            return Err(format!("provider {field}.command must not be empty"));
        }
        let path = Path::new(&self.command);
        let mut components = path.components();
        let bare = matches!((components.next(), components.next()),
            (Some(Component::Normal(name)), None) if name == path.as_os_str());
        if !path.is_absolute() && !bare {
            return Err(format!(
                "provider {field}.command must be an absolute path or a bare executable name"
            ));
        }
        Ok(())
    }

    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.get())
    }
}

fn default_credential_export_timeout_ms() -> NonZeroU64 {
    match NonZeroU64::new(DEFAULT_CREDENTIAL_EXPORT_TIMEOUT_MS) {
        Some(timeout_ms) => timeout_ms,
        None => panic!("credential export timeout must be non-zero"),
    }
}

/// Command used to refresh AWS credentials for a model provider.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct AwsAuthRefreshConfig {
    /// Executable to invoke directly, without a shell.
    pub command: String,
    /// Arguments passed to the refresh command.
    #[serde(default)]
    pub args: Vec<RedactedString>,
    /// Maximum time to wait for the refresh command to complete.
    #[serde(default = "default_aws_auth_refresh_timeout_ms")]
    pub timeout_ms: NonZeroU64,
}

impl AwsAuthRefreshConfig {
    pub fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout_ms.get())
    }
}

fn default_aws_auth_refresh_timeout_ms() -> NonZeroU64 {
    match NonZeroU64::new(DEFAULT_AWS_AUTH_REFRESH_TIMEOUT_MS) {
        Some(timeout_ms) => timeout_ms,
        None => panic!("AWS auth refresh timeout must be non-zero"),
    }
}

impl ModelProviderInfo {
    /// Checks that a configured Bedrock entry only customizes supported fields.
    /// Call this on the override before merging it with the built-in provider.
    pub fn validate_bedrock_override(&self) -> Result<(), String> {
        let unsupported_fields = Self {
            base_url: None,
            auth: None,
            aws: None,
            http_headers: None,
            ..self.clone()
        };
        if unsupported_fields != Self::default() {
            return Err("only supports changing \
`base_url`, `auth`, `http_headers`, `aws.profile`, `aws.region`, `aws.credential_export`, \
and `aws.auth_refresh`; \
other non-default provider fields are not supported"
                .to_string());
        }
        Ok(())
    }

    /// Checks the credential-file path for a GCP provider or built-in GCP override.
    pub fn validate_gcp_credential_file(&self) -> Result<(), String> {
        if let Some(credential_file) = &self.credential_file
            && !credential_file.is_absolute()
        {
            return Err("provider credential_file must be an absolute path".to_string());
        }
        Ok(())
    }

    pub fn validate(&self) -> std::result::Result<(), String> {
        if self.is_gcp() {
            self.validate_gcp_credential_file()?;
        }
        if let Some(url) = &self.usage_url {
            codex_http_client::validate_endpoint_url(url, "usage_url")?;
            if uses_builtin_auth(&self.name) {
                return Err("usage_url requires a custom provider".into());
            }
        }
        if let Some(gateway) = &self.gateway_oauth {
            gateway.validate(self)?;
        }
        if let Some(aws) = self.aws.as_ref() {
            if self.supports_websockets {
                // TODO(celia-oai): Support AWS SigV4 signing for WebSocket
                // upgrade requests before allowing AWS-authenticated providers
                // to enable Responses-over-WebSocket.
                return Err("provider aws cannot be combined with supports_websockets".to_string());
            }

            let mut conflicts = Vec::new();
            if self.env_key.is_some() {
                conflicts.push("env_key");
            }
            if self.experimental_bearer_token.is_some() {
                conflicts.push("experimental_bearer_token");
            }
            if self.auth.is_some() {
                conflicts.push("auth");
            }
            if self.requires_openai_auth {
                conflicts.push("requires_openai_auth");
            }

            if !conflicts.is_empty() {
                return Err(format!(
                    "provider aws cannot be combined with {}",
                    conflicts.join(", ")
                ));
            }

            if let Some(credential_export) = aws.credential_export.as_ref() {
                if aws.profile.is_some() {
                    return Err(
                        "provider aws.credential_export cannot be combined with aws.profile"
                            .to_string(),
                    );
                }
                credential_export.validate("aws.credential_export")?;
            }

            if let Some(auth_refresh) = aws.auth_refresh.as_ref() {
                if auth_refresh.command.trim().is_empty() {
                    return Err("provider aws.auth_refresh.command must not be empty".to_string());
                }
                if auth_refresh.command != "aws" {
                    return Err("provider aws.auth_refresh.command must be `aws`".to_string());
                }
            }
        }

        let Some(auth) = self.auth.as_ref() else {
            return Ok(());
        };

        if auth.command.trim().is_empty() {
            return Err("provider auth.command must not be empty".to_string());
        }

        let mut conflicts = Vec::new();
        if self.env_key.is_some() {
            conflicts.push("env_key");
        }
        if self.experimental_bearer_token.is_some() {
            conflicts.push("experimental_bearer_token");
        }
        if self.requires_openai_auth {
            conflicts.push("requires_openai_auth");
        }

        if conflicts.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "provider auth cannot be combined with {}",
                conflicts.join(", ")
            ))
        }
    }

    /// Resolve configured request headers before choosing credentials or a runtime.
    pub fn build_header_map(&self) -> CodexResult<HeaderMap> {
        let capacity = self.http_headers.as_ref().map_or(0, HashMap::len)
            + self.env_http_headers.as_ref().map_or(0, HashMap::len);
        let mut headers = HeaderMap::with_capacity(capacity);
        if let Some(extra) = &self.http_headers {
            for (k, v) in extra {
                if let (Ok(name), Ok(value)) =
                    (HeaderName::try_from(k), HeaderValue::try_from(v.as_str()))
                {
                    headers.insert(name, value);
                }
            }
        }

        if let Some(env_headers) = &self.env_http_headers {
            for (header, env_var) in env_headers {
                if let Ok(val) = std::env::var(env_var)
                    && !val.trim().is_empty()
                    && let (Ok(name), Ok(value)) =
                        (HeaderName::try_from(header), HeaderValue::try_from(val))
                {
                    headers.insert(name, value);
                }
            }
        }

        Ok(headers)
    }

    /// Builds an API provider with managed residency taking precedence over configured headers.
    pub fn to_api_provider(&self, auth_mode: Option<AuthMode>) -> CodexResult<ApiProvider> {
        let default_base_url = if matches!(
            auth_mode,
            Some(
                AuthMode::Chatgpt
                    | AuthMode::ChatgptAuthTokens
                    | AuthMode::Headers
                    | AuthMode::AgentIdentity
                    | AuthMode::PersonalAccessToken
            )
        ) {
            CHATGPT_CODEX_BASE_URL
        } else {
            "https://api.openai.com/v1"
        };
        let base_url = self
            .base_url
            .clone()
            .unwrap_or_else(|| default_base_url.to_string());

        let mut headers = self.build_header_map()?;
        if let Some(requirement) = read_managed_residency_requirement() {
            let value = match requirement {
                ResidencyRequirement::Us => HeaderValue::from_static("us"),
            };
            headers.insert(RESIDENCY_HEADER_NAME, value);
        }
        let retry = ApiRetryConfig {
            max_attempts: self.request_max_retries(),
            base_delay: Duration::from_millis(200),
            retry_429: false,
            retry_5xx: true,
            retry_transport: true,
        };

        Ok(ApiProvider {
            name: self.name.clone(),
            base_url,
            query_params: self.query_params.clone().map(|params| {
                params
                    .into_iter()
                    .map(|(name, value)| (name, value.into_inner()))
                    .collect()
            }),
            headers,
            retry,
            stream_idle_timeout: self.stream_idle_timeout(),
        })
    }

    /// If `env_key` is Some, returns the API key for this provider if present
    /// (and non-empty) in the environment. If `env_key` is required but
    /// cannot be found, returns an error.
    pub fn api_key(&self) -> CodexResult<Option<String>> {
        match &self.env_key {
            Some(env_key) => {
                let api_key = std::env::var(env_key)
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .ok_or_else(|| {
                        CodexErr::EnvVar(EnvVarError {
                            var: env_key.clone(),
                            instructions: self.env_key_instructions.clone(),
                        })
                    })?;
                Ok(Some(api_key))
            }
            None => Ok(None),
        }
    }

    /// Effective maximum number of request retries for this provider.
    pub fn request_max_retries(&self) -> u64 {
        self.request_max_retries
            .unwrap_or(DEFAULT_REQUEST_MAX_RETRIES)
            .min(MAX_REQUEST_MAX_RETRIES)
    }

    /// Effective maximum number of stream reconnection attempts for this provider.
    pub fn stream_max_retries(&self) -> u64 {
        self.stream_max_retries
            .unwrap_or(DEFAULT_STREAM_MAX_RETRIES)
            .min(MAX_STREAM_MAX_RETRIES)
    }

    /// Effective idle timeout for streaming responses.
    pub fn stream_idle_timeout(&self) -> Duration {
        self.stream_idle_timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(Duration::from_millis(DEFAULT_STREAM_IDLE_TIMEOUT_MS))
    }

    /// Effective delay before retrying an at-capacity (`server_is_overloaded`)
    /// request. The provider field wins, then the global env override, then the
    /// 1s default.
    pub fn server_overloaded_retry_delay(&self) -> Duration {
        if let Some(delay_ms) = self.server_overloaded_retry_delay_ms {
            return Duration::from_millis(delay_ms);
        }
        let env_delay_ms = std::env::var(SERVER_OVERLOADED_RETRY_DELAY_ENV_VAR)
            .ok()
            .and_then(|raw| raw.parse::<u64>().ok());
        Duration::from_millis(env_delay_ms.unwrap_or(DEFAULT_SERVER_OVERLOADED_RETRY_DELAY_MS))
    }

    /// Effective timeout for websocket connect attempts.
    pub fn websocket_connect_timeout(&self) -> Duration {
        self.websocket_connect_timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(Duration::from_millis(DEFAULT_WEBSOCKET_CONNECT_TIMEOUT_MS))
    }

    pub fn create_openai_provider(base_url: Option<String>) -> ModelProviderInfo {
        ModelProviderInfo {
            name: OPENAI_PROVIDER_NAME.into(),
            base_url,
            model_catalog_url: None,
            usage_url: None,
            env_key: None,
            env_key_instructions: None,
            experimental_bearer_token: None,
            auth: None,
            gateway_oauth: None,
            aws: None,
            wire_api: WireApi::Responses,
            query_params: None,
            http_headers: Some(
                [("version".to_string(), env!("CARGO_PKG_VERSION").into())]
                    .into_iter()
                    .collect(),
            ),
            env_http_headers: Some(
                [
                    (
                        OPENAI_ORGANIZATION_HEADER.to_string(),
                        "OPENAI_ORGANIZATION".to_string(),
                    ),
                    (
                        OPENAI_PROJECT_HEADER.to_string(),
                        "OPENAI_PROJECT".to_string(),
                    ),
                ]
                .into_iter()
                .collect(),
            ),
            // Use global defaults for retry/timeout unless overridden in config.toml.
            request_max_retries: None,
            stream_max_retries: None,
            stream_idle_timeout_ms: None,
            websocket_connect_timeout_ms: None,
            server_overloaded_retry_delay_ms: None,
            requires_openai_auth: true,
            supports_websockets: true,
            supports_responses_continuation: false,
            multidex_compatibility: false,
            request_compression: None,
            inherits_tools_on_continuation: Default::default(),
            supports_standalone_web_search: true,
            capabilities: None,
            project_id: None,
            location: None,
            credential_file: None,
            include_internal_metadata: true,
            provider: None,
        }
    }

    pub fn create_amazon_bedrock_provider(
        aws: Option<ModelProviderAwsAuthInfo>,
    ) -> ModelProviderInfo {
        ModelProviderInfo {
            name: AMAZON_BEDROCK_PROVIDER_NAME.into(),
            // The runtime provider derives the regional Mantle endpoint when
            // this is unset. A configured value is therefore unambiguously an
            // endpoint override.
            base_url: None,
            model_catalog_url: None,
            usage_url: None,
            env_key: None,
            env_key_instructions: None,
            experimental_bearer_token: None,
            auth: None,
            gateway_oauth: None,
            aws: Some(aws.unwrap_or(ModelProviderAwsAuthInfo {
                profile: None,
                region: None,
                credential_export: None,
                auth_refresh: None,
            })),
            wire_api: WireApi::Responses,
            query_params: None,
            http_headers: Some(HashMap::from([(
                AMAZON_BEDROCK_MANTLE_CLIENT_AGENT_HEADER.to_string(),
                AMAZON_BEDROCK_MANTLE_CLIENT_AGENT_VALUE.into(),
            )])),
            env_http_headers: None,
            request_max_retries: None,
            stream_max_retries: None,
            stream_idle_timeout_ms: None,
            websocket_connect_timeout_ms: None,
            server_overloaded_retry_delay_ms: None,
            requires_openai_auth: false,
            supports_websockets: false,
            supports_responses_continuation: false,
            multidex_compatibility: false,
            request_compression: None,
            inherits_tools_on_continuation: Default::default(),
            supports_standalone_web_search: false,
            capabilities: None,
            project_id: None,
            location: None,
            credential_file: None,
            include_internal_metadata: false,
            provider: None,
        }
    }

    pub fn create_amazon_bedrock_runtime_provider(
        aws: Option<ModelProviderAwsAuthInfo>,
    ) -> ModelProviderInfo {
        let mut provider = Self::create_amazon_bedrock_provider(aws);
        provider.name = AMAZON_BEDROCK_RUNTIME_PROVIDER_NAME.into();
        provider
    }

    pub fn create_gcp_provider() -> ModelProviderInfo {
        ModelProviderInfo {
            name: GCP_PROVIDER_NAME.into(),
            base_url: None,
            model_catalog_url: None,
            usage_url: None,
            env_key: None,
            env_key_instructions: None,
            experimental_bearer_token: None,
            // Config loading supplies default command auth after resolving its working directory.
            auth: None,
            gateway_oauth: None,
            aws: None,
            capabilities: None,
            wire_api: WireApi::Responses,
            query_params: None,
            http_headers: None,
            env_http_headers: None,
            request_max_retries: None,
            stream_max_retries: None,
            stream_idle_timeout_ms: None,
            websocket_connect_timeout_ms: None,
            server_overloaded_retry_delay_ms: None,
            requires_openai_auth: false,
            supports_websockets: false,
            supports_responses_continuation: false,
            multidex_compatibility: false,
            request_compression: None,
            inherits_tools_on_continuation: Default::default(),
            supports_standalone_web_search: false,
            project_id: None,
            location: None,
            credential_file: None,
            include_internal_metadata: false,
            provider: None,
        }
    }

    /// OpenRouter aggregates upstream inference providers behind one
    /// Responses endpoint. Credentials come only from the config file —
    /// `experimental_bearer_token` in `[model_providers.openrouter]` — so API
    /// keys never ride the process environment. OpenRouter `provider`
    /// routing stays opt-in through `[model_providers.openrouter.provider]`.
    pub fn create_openrouter_provider() -> ModelProviderInfo {
        ModelProviderInfo {
            name: OPENROUTER_PROVIDER_NAME.into(),
            base_url: Some(OPENROUTER_BASE_URL.into()),
            model_catalog_url: None,
            usage_url: None,
            env_key: None,
            env_key_instructions: None,
            experimental_bearer_token: None,
            auth: None,
            gateway_oauth: None,
            aws: None,
            capabilities: None,
            wire_api: WireApi::Responses,
            query_params: None,
            http_headers: None,
            env_http_headers: None,
            request_max_retries: None,
            stream_max_retries: None,
            stream_idle_timeout_ms: None,
            websocket_connect_timeout_ms: None,
            server_overloaded_retry_delay_ms: None,
            requires_openai_auth: false,
            supports_websockets: false,
            supports_responses_continuation: false,
            multidex_compatibility: false,
            request_compression: None,
            inherits_tools_on_continuation: Default::default(),
            supports_standalone_web_search: false,
            project_id: None,
            location: None,
            credential_file: None,
            include_internal_metadata: false,
            provider: None,
        }
    }

    /// Whether explicit Cyber programs may be selected and forwarded to this provider.
    /// Use the configured provider ID, never its user-controlled display name, for defaults.
    pub fn supports_cyber_access_programs(&self, provider_id: &str) -> bool {
        self.capabilities
            .and_then(|capabilities| capabilities.cyber_access_programs)
            .unwrap_or(provider_id == OPENAI_PROVIDER_ID)
    }

    pub fn is_openai(&self) -> bool {
        self.name == OPENAI_PROVIDER_NAME
    }

    pub fn supports_codex_backend_routes(&self) -> bool {
        self.is_openai()
            && self.base_url.as_deref().is_none_or(|base_url| {
                base_url
                    .trim_end_matches('/')
                    .ends_with("/backend-api/codex")
            })
    }

    pub fn uses_openai_actor_authorization(&self) -> bool {
        !self.requires_openai_auth
            && self.http_headers.as_ref().is_some_and(|headers| {
                headers.iter().any(|(name, value)| {
                    name.eq_ignore_ascii_case(OPENAI_ACTOR_AUTHORIZATION_HEADER)
                        && !value.trim().is_empty()
                })
            })
    }

    pub fn is_amazon_bedrock(&self) -> bool {
        self.name == AMAZON_BEDROCK_PROVIDER_NAME
            || self.name == AMAZON_BEDROCK_RUNTIME_PROVIDER_NAME
    }

    pub fn is_amazon_bedrock_runtime(&self) -> bool {
        self.name == AMAZON_BEDROCK_RUNTIME_PROVIDER_NAME
    }

    pub fn is_gcp(&self) -> bool {
        self.name == GCP_PROVIDER_NAME
    }

    pub fn is_openrouter(&self) -> bool {
        self.name == OPENROUTER_PROVIDER_NAME
    }

    pub fn is_wafer(&self) -> bool {
        self.name == "Wafer"
    }

    pub fn is_sail(&self) -> bool {
        self.name == "Sail"
    }

    pub fn is_deepinfra(&self) -> bool {
        self.name == "DeepInfra"
    }

    pub fn is_lithos(&self) -> bool {
        self.name == "Lithos"
    }

    /// Whether this provider does not expose the Responses API and must be
    /// reached through the Chat Completions wire adapter. Providers that
    /// support Responses must use that wire by default.
    pub fn uses_chat_completions(&self) -> bool {
        self.is_lithos()
    }

    /// Whether tool definitions must be flattened out of Responses `namespace`
    /// objects before this provider receives them.
    ///
    /// MultiDex/Lite, DeepInfra, and Wafer use the portable function-tool
    /// surface. The Chat Completions adapter only translates top-level
    /// `function` and `custom` tools. A namespace tool on any of these wires
    /// is rejected before the request leaves the client.
    pub fn needs_flat_tool_namespaces(&self) -> bool {
        self.multidex_compatibility
            || self.is_deepinfra()
            || self.is_wafer()
            || self.is_sail()
            || self.uses_chat_completions()
    }

    pub fn create_lithos_provider() -> ModelProviderInfo {
        let mut provider = Self::create_openrouter_provider();
        provider.name = "Lithos".into();
        provider.base_url = Some("https://api.lithosai.cloud/v1".into());
        provider.multidex_compatibility = true;
        provider.stream_max_retries = Some(0);
        provider.request_max_retries = Some(0);
        provider.stream_idle_timeout_ms = Some(MULTIDEX_STREAM_IDLE_TIMEOUT_MS);
        provider.capabilities = Some(ModelProviderCapabilities {
            external_web_access: Some(false),
            remote_compaction: Some(RemoteCompactionSupport::Unsupported),
            ..Default::default()
        });
        provider
    }

    pub fn create_wafer_provider() -> ModelProviderInfo {
        let mut provider = Self::create_openrouter_provider();
        provider.name = "Wafer".into();
        provider.base_url = Some(WAFER_US_BASE_URL.into());
        provider.request_max_retries = Some(0);
        provider.stream_max_retries = Some(0);
        provider.capabilities = Some(ModelProviderCapabilities {
            external_web_access: Some(false),
            remote_compaction: Some(RemoteCompactionSupport::Unsupported),
            ..Default::default()
        });
        provider
    }

    pub fn create_sail_provider() -> ModelProviderInfo {
        let mut provider = Self::create_openrouter_provider();
        provider.name = "Sail".into();
        provider.base_url = Some(SAIL_BASE_URL.into());
        // Balanced can spend five minutes queued before the first output.
        provider.stream_idle_timeout_ms = Some(360_000);
        provider.request_max_retries = Some(0);
        provider.stream_max_retries = Some(0);
        provider.capabilities = Some(ModelProviderCapabilities {
            external_web_access: Some(false),
            remote_compaction: Some(RemoteCompactionSupport::Unsupported),
            ..Default::default()
        });
        provider
    }

    pub fn create_deepinfra_provider() -> ModelProviderInfo {
        let mut provider = Self::create_openrouter_provider();
        provider.name = "DeepInfra".into();
        provider.base_url = Some(DEEPINFRA_BASE_URL.into());
        provider.request_max_retries = Some(0);
        provider.stream_max_retries = Some(0);
        provider.capabilities = Some(ModelProviderCapabilities {
            external_web_access: Some(false),
            remote_compaction: Some(RemoteCompactionSupport::Unsupported),
            ..Default::default()
        });
        provider
    }

    /// Whether this provider serves a Codex-shaped model catalog for
    /// API-key discovery. Providers that cannot (OpenRouter, OSS endpoints)
    /// always resolve models from bundled or fallback metadata.
    pub fn supports_api_key_models(&self) -> bool {
        self.model_catalog_url.is_some() || (self.is_openai() && self.base_url.is_none())
    }

    pub fn has_command_auth(&self) -> bool {
        self.auth.is_some()
    }
}

pub const DEFAULT_LMSTUDIO_PORT: u16 = 1234;
pub const DEFAULT_OLLAMA_PORT: u16 = 11434;

pub const LMSTUDIO_OSS_PROVIDER_ID: &str = "lmstudio";
pub const OLLAMA_OSS_PROVIDER_ID: &str = "ollama";

/// Whether the provider name selects built-in authentication, even with a custom ID.
pub fn uses_builtin_auth(name: &str) -> bool {
    matches!(
        name,
        OPENAI_PROVIDER_NAME
            | AMAZON_BEDROCK_PROVIDER_NAME
            | AMAZON_BEDROCK_RUNTIME_PROVIDER_NAME
            | GCP_PROVIDER_NAME
    )
}

/// Built-in default provider list.
pub fn built_in_model_providers(
    openai_base_url: Option<String>,
) -> HashMap<String, ModelProviderInfo> {
    use ModelProviderInfo as P;
    let openai_provider = P::create_openai_provider(openai_base_url);
    let amazon_bedrock_provider = P::create_amazon_bedrock_provider(/*aws*/ None);
    let amazon_bedrock_runtime_provider =
        P::create_amazon_bedrock_runtime_provider(/*aws*/ None);
    let gcp_provider = P::create_gcp_provider();

    // Bundle OpenAI, supported cloud-hosted OpenAI backends, and local OSS providers.
    // Other compatible providers can be added through `model_providers` in config.toml.
    [
        (OPENAI_PROVIDER_ID, openai_provider),
        (AMAZON_BEDROCK_PROVIDER_ID, amazon_bedrock_provider),
        (GCP_PROVIDER_ID, gcp_provider),
        (
            AMAZON_BEDROCK_RUNTIME_PROVIDER_ID,
            amazon_bedrock_runtime_provider,
        ),
        (OPENROUTER_PROVIDER_ID, P::create_openrouter_provider()),
        (LITHOS_PROVIDER_ID, P::create_lithos_provider()),
        (WAFER_PROVIDER_ID, P::create_wafer_provider()),
        (SAIL_PROVIDER_ID, P::create_sail_provider()),
        (DEEPINFRA_PROVIDER_ID, P::create_deepinfra_provider()),
        (
            OLLAMA_OSS_PROVIDER_ID,
            create_oss_provider(DEFAULT_OLLAMA_PORT, WireApi::Responses),
        ),
        (
            LMSTUDIO_OSS_PROVIDER_ID,
            create_oss_provider(DEFAULT_LMSTUDIO_PORT, WireApi::Responses),
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

/// Merge configured providers into the built-in provider catalog.
///
/// Configured providers extend the built-in set. Built-in providers are not
/// generally overridable. OpenAI allows a catalog URL override, while the
/// cloud-hosted OpenAI providers allow a limited
/// set of endpoint, authentication, header, and cloud-specific overrides.
pub fn merge_configured_model_providers(
    mut model_providers: HashMap<String, ModelProviderInfo>,
    configured_model_providers: HashMap<String, ModelProviderInfo>,
) -> Result<HashMap<String, ModelProviderInfo>, String> {
    for (key, mut provider) in configured_model_providers {
        // MultiDex owns this provider ID and its endpoint implements stored
        // Responses continuation. Existing MultiDex configurations predate the
        // capability flag, so make the supported behavior available without a
        // per-host configuration migration. All other configured providers
        // remain opt-in because `store=true` changes retention semantics.
        provider.multidex_compatibility = is_multidex_provider_id(&key);
        if provider.multidex_compatibility {
            provider.supports_responses_continuation = true;
            // Keep generic retries off for large MultiDex prompts. The Responses
            // client handles one reconnect when a request drops before headers.
            provider.request_max_retries = Some(0);
            provider.stream_max_retries = Some(0);
            provider.stream_idle_timeout_ms = Some(MULTIDEX_STREAM_IDLE_TIMEOUT_MS);
        }
        if key == "openai" {
            // Keep the built-in identity, inference routing, and authentication.
            // Only catalog routing is configurable through this provider entry.
            if let Some(catalog_url) = provider.model_catalog_url.take()
                && let Some(built_in_provider) = model_providers.get_mut(&key)
            {
                let allowed = catalog_url.parse::<http::Uri>().ok().is_some_and(|uri| {
                    uri.scheme_str() == Some("https")
                        && uri.host().is_some_and(|host| {
                            codex_http_client::is_allowed_chatgpt_host(&host.to_ascii_lowercase())
                        })
                        && uri
                            .authority()
                            .is_some_and(|authority| !authority.as_str().contains('@'))
                });
                if !allowed {
                    return Err("model_providers.openai.model_catalog_url must use an allowed ChatGPT host. If you need to use a 3rd party host, configure a custom model_provider".to_string());
                }
                built_in_provider.model_catalog_url = Some(catalog_url);
            }
        } else if matches!(
            key.as_str(),
            AMAZON_BEDROCK_PROVIDER_ID | AMAZON_BEDROCK_RUNTIME_PROVIDER_ID
        ) {
            provider
                .validate_bedrock_override()
                .map_err(|message| format!("model_providers.{key} {message}"))?;
            let base_url_override = provider.base_url.take();
            let auth_override = provider.auth.take();
            let aws_override = provider.aws.take();
            let http_headers_override = provider.http_headers.take();
            if let Some(built_in_provider) = model_providers.get_mut(&key) {
                built_in_provider.base_url = base_url_override;
                built_in_provider.auth = auth_override;
                if let Some(aws_override) = aws_override {
                    built_in_provider.aws = Some(aws_override);
                }
                if let Some(http_headers_override) = http_headers_override {
                    built_in_provider
                        .http_headers
                        .get_or_insert_default()
                        .extend(http_headers_override);
                }
            }
        } else if key == GCP_PROVIDER_ID {
            merge_gcp_provider_overrides(model_providers.get_mut(&key), provider)?;
        } else if key == OPENROUTER_PROVIDER_ID
            || key == LITHOS_PROVIDER_ID
            || key == WAFER_PROVIDER_ID
            || key == SAIL_PROVIDER_ID
            || key == DEEPINFRA_PROVIDER_ID
        {
            if matches!(
                key.as_str(),
                LITHOS_PROVIDER_ID | WAFER_PROVIDER_ID | SAIL_PROVIDER_ID | DEEPINFRA_PROVIDER_ID
            ) && provider.provider.is_some()
            {
                return Err(format!(
                    "{key} does not support OpenRouter provider routing options"
                ));
            }
            let provider_override = provider.provider.take();
            let base_url_override = provider.base_url.take();
            if key == WAFER_PROVIDER_ID
                && base_url_override
                    .as_deref()
                    .is_some_and(|url| url.trim_end_matches('/') != WAFER_US_BASE_URL)
            {
                return Err("model_providers.wafer.base_url must use the Wafer US endpoint".into());
            }
            if key == SAIL_PROVIDER_ID
                && base_url_override
                    .as_deref()
                    .is_some_and(|url| url.trim_end_matches('/') != SAIL_BASE_URL)
            {
                return Err("model_providers.sail.base_url must use the Sail API endpoint".into());
            }
            if key == DEEPINFRA_PROVIDER_ID
                && base_url_override
                    .as_deref()
                    .is_some_and(|url| url.trim_end_matches('/') != DEEPINFRA_BASE_URL)
            {
                return Err(
                    "model_providers.deepinfra.base_url must use the DeepInfra API endpoint".into(),
                );
            }
            let auth_override = provider.auth.take();
            let http_headers_override = provider.http_headers.take();
            if provider.env_key.is_some() {
                return Err(format!(
                    "model_providers.{key} does not support `env_key`; use \
`experimental_bearer_token` to store the credential in config.toml"
                ));
            }
            let bearer_token_override = provider.experimental_bearer_token.take();
            if provider != ModelProviderInfo::default() {
                return Err(format!(
                    "model_providers.{key} only supports changing \
`provider`, `base_url`, `auth`, `http_headers`, and `experimental_bearer_token`; other non-default provider fields are not supported"
                ));
            }

            if let Some(built_in_provider) = model_providers.get_mut(&key) {
                if provider_override.is_some() {
                    built_in_provider.provider = provider_override;
                }
                if let Some(base_url_override) = base_url_override {
                    built_in_provider.base_url = Some(base_url_override);
                }
                if let Some(auth_override) = auth_override {
                    built_in_provider.auth = Some(auth_override);
                }
                if let Some(http_headers_override) = http_headers_override {
                    built_in_provider
                        .http_headers
                        .get_or_insert_default()
                        .extend(http_headers_override);
                }
                if let Some(bearer_token_override) = bearer_token_override {
                    built_in_provider.experimental_bearer_token = Some(bearer_token_override);
                    // api_key() errors when the env var is absent instead of
                    // falling through to the token, so a configured literal
                    // token must replace any built-in env_key outright.
                    built_in_provider.env_key = None;
                }
            }
        } else {
            model_providers.entry(key).or_insert(provider);
        }
    }

    Ok(model_providers)
}

/// Validates GCP overrides and applies them when the built-in provider is present.
pub fn merge_gcp_provider_overrides(
    built_in: Option<&mut ModelProviderInfo>,
    mut overrides: ModelProviderInfo,
) -> Result<(), String> {
    overrides
        .validate_gcp_credential_file()
        .and_then(|()| overrides.validate())
        .map_err(|message| format!("model_providers.{GCP_PROVIDER_ID} {message}"))?;
    let base_url = overrides.base_url.take();
    let auth = overrides.auth.take();
    let credential_file = overrides.credential_file.take();
    let http_headers = overrides.http_headers.take();
    let project_id = overrides.project_id.take();
    let location = overrides.location.take();
    if overrides != ModelProviderInfo::default() {
        return Err(format!(
            "model_providers.{GCP_PROVIDER_ID} only supports changing \
`base_url`, `auth`, `http_headers`, `project_id`, `location`, and `credential_file`; other non-default provider fields are not supported"
        ));
    }

    if let Some(provider) = built_in {
        provider.project_id = project_id;
        provider.location = location;
        provider.credential_file = credential_file;
        if let Some(base_url) = base_url {
            provider.base_url = Some(base_url);
        }
        if let Some(auth) = auth {
            provider.auth = Some(auth);
        }
        if let Some(http_headers) = http_headers {
            provider
                .http_headers
                .get_or_insert_default()
                .extend(http_headers);
        }
    }
    Ok(())
}

pub fn create_oss_provider(default_provider_port: u16, wire_api: WireApi) -> ModelProviderInfo {
    // These CODEX_OSS_ environment variables are experimental: we may
    // switch to reading values from config.toml instead.
    let default_codex_oss_base_url = format!(
        "http://localhost:{codex_oss_port}/v1",
        codex_oss_port = std::env::var("CODEX_OSS_PORT")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .and_then(|value| value.parse::<u16>().ok())
            .unwrap_or(default_provider_port)
    );

    let codex_oss_base_url = std::env::var("CODEX_OSS_BASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or(default_codex_oss_base_url);
    create_oss_provider_with_base_url(&codex_oss_base_url, wire_api)
}

pub fn create_oss_provider_with_base_url(base_url: &str, wire_api: WireApi) -> ModelProviderInfo {
    ModelProviderInfo {
        name: "gpt-oss".into(),
        base_url: Some(base_url.into()),
        model_catalog_url: None,
        usage_url: None,
        env_key: None,
        env_key_instructions: None,
        experimental_bearer_token: None,
        auth: None,
        gateway_oauth: None,
        aws: None,
        wire_api,
        query_params: None,
        http_headers: None,
        env_http_headers: None,
        request_max_retries: None,
        stream_max_retries: None,
        stream_idle_timeout_ms: None,
        websocket_connect_timeout_ms: None,
        server_overloaded_retry_delay_ms: None,
        requires_openai_auth: false,
        supports_websockets: false,
        supports_responses_continuation: false,
        multidex_compatibility: false,
        request_compression: None,
        inherits_tools_on_continuation: Default::default(),
        supports_standalone_web_search: false,
        capabilities: None,
        project_id: None,
        location: None,
        credential_file: None,
        include_internal_metadata: false,
        provider: None,
    }
}

#[cfg(test)]
#[path = "model_provider_info_tests.rs"]
mod tests;
