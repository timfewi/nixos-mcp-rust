//! MCP tools, tool routing and the protocol surface.
//!
//! Native 2026-07-28 requests carry their own metadata. The SDK also negotiates
//! 2025-11-25 sessions for existing Codex, Claude, OMP and MemoryCreep clients.
//! Caches in [`crate::App`] hold upstream catalogues, never client state.

use std::borrow::Cow;
use std::fmt;
use std::sync::{Arc, LazyLock};

use rmcp::ErrorData;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, DiscoverResult, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::{RequestContext, RoleServer};

use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::App;
use crate::caches::HtmlSource::{Darwin, HomeManager};
use crate::config::{DEFAULT_LINE_LIMIT, MAX_LINE_LIMIT, VERSION};
use crate::sources::base::{browse_options, info_html_options, list_channels, search_html_options, stats_html_options};
use crate::sources::flake_inputs::{
    flake_inputs_list, flake_inputs_lock, flake_inputs_ls, flake_inputs_read, pinned_info,
};
use crate::sources::flakehub::{info_flakehub, search_flakehub, stats_flakehub};
use crate::sources::flakes::{search_flakes, stats_flakes};
use crate::sources::module_options::{
    self,
    ModuleSource::{FlakeParts, Microvm},
};
use crate::sources::nixdev::{info_nixdev, search_nixdev};
use crate::sources::nixhub::{
    check_binary_cache, fetch_pkg, first_programs, format_release, info_nixhub, program_summary, search_nixhub,
};
use crate::sources::nixos::{info_nixos, search_nixos, stats_nixos};
use crate::sources::nixvim::{browse_nixvim, info_nixvim, search_nixvim, stats_nixvim};
use crate::sources::noogle::{browse_noogle, info_noogle, search_noogle, stats_noogle};
use crate::sources::nvf::{browse_nvf, info_nvf, search_nvf, stats_nvf};
use crate::sources::store::{store_ls, store_read};
use crate::sources::wiki::{info_wiki, search_wiki};
use crate::sources::{locate, nur, pinned_options};
use crate::text::str_of;
use crate::tool_error::{ToolError, ToolResult, err, error};

const INSTRUCTIONS: &str = include_str!("instructions.md");
const NIX_DESCRIPTION: &str = include_str!("nix_tool.md");
const NIX_SCHEMA: &str = include_str!("nix_schema.json");
const NIX_VERSIONS_SCHEMA: &str = include_str!("nix_versions_schema.json");

/// The tool catalogue is compiled in, so clients may cache it for a day.
const TOOL_LIST_TTL_MS: u64 = 86_400_000;

const SUPPORTED_VERSIONS: &[ProtocolVersion] = &[ProtocolVersion::V_2026_07_28, ProtocolVersion::V_2025_11_25];

macro_rules! tool_values {
    ($name:ident { $($variant:ident => $value:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
        pub enum $name {
            $(#[serde(rename = $value)] $variant),+
        }

        impl $name {
            const VALUES: &[&str] = &[$($value),+];

            fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $value),+ }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str(self.as_str())
            }
        }
    };
}

tool_values!(Action {
    Search => "search",
    Info => "info",
    Stats => "stats",
    Browse => "browse",
    Channels => "channels",
    FlakeInputs => "flake-inputs",
    Cache => "cache",
    Store => "store",
});

tool_values!(Source {
    Nixos => "nixos",
    HomeManager => "home-manager",
    Darwin => "darwin",
    Flakes => "flakes",
    Flakehub => "flakehub",
    Nixvim => "nixvim",
    Nvf => "nvf",
    Wiki => "wiki",
    NixDev => "nix-dev",
    Noogle => "noogle",
    Nixhub => "nixhub",
    Microvm => "microvm",
    FlakeParts => "flake-parts",
    Nur => "nur",
    NixLocate => "nix-locate",
    Pinned => "pinned",
});

fn default_source() -> Source {
    Source::Nixos
}

tool_values!(Kind {
    Packages => "packages",
    Options => "options",
    Programs => "programs",
    Flakes => "flakes",
    Package => "package",
    Option => "option",
    List => "list",
    Ls => "ls",
    Read => "read",
    Lock => "lock",
});

fn default_directory() -> String {
    ".".to_owned()
}
fn default_input() -> String {
    "nixpkgs".to_owned()
}
fn default_version() -> String {
    "latest".to_owned()
}
const DEFAULT_RESULT_LIMIT: i64 = 20;
fn default_versions_limit() -> i64 {
    10
}

/// Models regularly send `"20"` or `20.0` for integer arguments.
fn lenient_int<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    let value = Value::deserialize(deserializer)?;
    let parsed = match &value {
        Value::Number(number) => {
            number.as_i64().or_else(|| number.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))
        }
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    };
    parsed.ok_or_else(|| serde::de::Error::custom(format!("expected an integer, got {value}")))
}

fn optional_kind<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Kind>, D::Error> {
    Kind::deserialize(deserializer).map(Some)
}

fn optional_int<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
    lenient_int(deserializer).map(Some)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NixParams {
    pub action: Action,
    #[serde(default)]
    pub query: String,
    #[serde(default = "default_source")]
    pub source: Source,
    #[serde(default, rename = "type", deserialize_with = "optional_kind")]
    pub kind: Option<Kind>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default = "default_directory")]
    pub flake_dir: String,
    #[serde(default = "default_input")]
    pub input: String,
    #[serde(default, deserialize_with = "optional_int")]
    pub limit: Option<i64>,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default)]
    pub system: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NixVersionsParams {
    pub package: String,
    #[serde(default)]
    pub version: String,
    #[serde(default = "default_versions_limit", deserialize_with = "lenient_int")]
    pub limit: i64,
}

fn unsupported(params: &NixParams) -> ToolError {
    err(format!("Action '{}' is not available for source={}", params.action, params.source))
}

fn reject_pinned_channel(params: &NixParams) -> Result<(), ToolError> {
    if params.channel.is_some() {
        return Err(err("Pinned lookups use flake.lock. Omit channel."));
    }
    Ok(())
}

async fn search(app: &App, params: &NixParams, limit: i64) -> ToolResult {
    let NixParams { query, source, kind, channel, .. } = params;
    let channel = channel.as_deref().unwrap_or("unstable");
    if query.is_empty() {
        return Err(err(r#"Query required for search. Example: {"action": "search", "query": "firefox"}"#));
    }
    match source {
        Source::Nixos => {
            let kind = kind.unwrap_or(Kind::Packages);
            if !matches!(kind, Kind::Packages | Kind::Options | Kind::Programs | Kind::Flakes) {
                return Err(err("For NixOS search, type must be packages, options, programs, or flakes"));
            }
            search_nixos(app, query, kind.as_str(), limit, channel).await
        }
        Source::Microvm => module_options::search(app, Microvm, query, limit).await,
        Source::FlakeParts => module_options::search(app, FlakeParts, query, limit).await,
        Source::Nur => nur::search(app, query, limit as usize).await,
        Source::NixLocate => locate::search(query, limit as usize).await,
        Source::HomeManager => search_html_options(app, HomeManager, query, limit).await,
        Source::Darwin => search_html_options(app, Darwin, query, limit).await,
        Source::Flakes => search_flakes(app, query, limit).await,
        Source::Flakehub => search_flakehub(app, query, limit).await,
        Source::Nixvim => search_nixvim(app, query, limit).await,
        Source::Nvf => search_nvf(app, query, limit).await,
        Source::Wiki => search_wiki(app, query, limit).await,
        Source::NixDev => search_nixdev(app, query, limit).await,
        Source::Noogle => search_noogle(app, query, limit).await,
        Source::Nixhub => search_nixhub(app, query, limit).await,
        Source::Pinned => Err(unsupported(params)),
    }
}

async fn info(app: &App, params: &NixParams) -> ToolResult {
    let NixParams { query, source, kind, channel, .. } = params;
    if query.is_empty() {
        return Err(err(r#"Name required for info. Example: {"action": "info", "query": "firefox"}"#));
    }
    match source {
        Source::Flakes => Err(err("action=info is not supported for source=flakes. Use action=search instead.")),
        Source::Nixos => {
            let kind = match kind.unwrap_or(Kind::Package) {
                Kind::Package | Kind::Packages => "package",
                Kind::Option | Kind::Options => "option",
                _ => return Err(err("For NixOS info, type must be package or option")),
            };
            info_nixos(app, query, kind, channel.as_deref().unwrap_or("unstable")).await
        }
        Source::Microvm => module_options::info(app, Microvm, query).await,
        Source::FlakeParts => module_options::info(app, FlakeParts, query).await,
        Source::Nur => nur::info(app, query).await,
        Source::Pinned => {
            let NixParams { flake_dir, input, system, .. } = params;
            reject_pinned_channel(params)?;
            match kind.unwrap_or(Kind::Package) {
                Kind::Package | Kind::Packages => pinned_info(flake_dir, input, query, system).await,
                Kind::Option | Kind::Options => pinned_options::info(flake_dir, input, query, system).await,
                _ => Err(err("For pinned info, type must be package or option")),
            }
        }
        Source::HomeManager => info_html_options(app, HomeManager, query).await,
        Source::Darwin => info_html_options(app, Darwin, query).await,
        Source::Flakehub => info_flakehub(app, query).await,
        Source::Nixvim => info_nixvim(app, query).await,
        Source::Nvf => info_nvf(app, query).await,
        Source::Wiki => info_wiki(app, query).await,
        Source::NixDev => info_nixdev(app, query).await,
        Source::Noogle => info_noogle(app, query).await,
        Source::Nixhub => info_nixhub(app, query).await,
        Source::NixLocate => Err(unsupported(params)),
    }
}

async fn stats(app: &App, params: &NixParams) -> ToolResult {
    match params.source {
        Source::Nixos => stats_nixos(app, params.channel.as_deref().unwrap_or("unstable")).await,
        Source::Microvm => module_options::stats(app, Microvm).await,
        Source::FlakeParts => module_options::stats(app, FlakeParts).await,
        Source::HomeManager => stats_html_options(app, HomeManager).await,
        Source::Darwin => stats_html_options(app, Darwin).await,
        Source::Flakes => stats_flakes(app).await,
        Source::Flakehub => stats_flakehub(app).await,
        Source::Nixvim => stats_nixvim(app).await,
        Source::Nvf => stats_nvf(app).await,
        Source::Noogle => stats_noogle(app).await,
        source @ (Source::Wiki | Source::NixDev | Source::Nixhub) => {
            Err(err(format!("Stats not available for source={source}.")))
        }
        _ => Err(unsupported(params)),
    }
}

async fn browse(app: &App, params: &NixParams, limit: i64) -> ToolResult {
    let query = &params.query;
    match params.source {
        Source::Nixos => {
            Err(err("For NixOS options, use action=search with type=options, or action=info with type=option"))
        }
        Source::Microvm => module_options::browse(app, Microvm, query, limit).await,
        Source::FlakeParts => module_options::browse(app, FlakeParts, query, limit).await,
        Source::HomeManager => browse_options(app, HomeManager, query, limit).await,
        Source::Darwin => browse_options(app, Darwin, query, limit).await,
        Source::Nixvim => browse_nixvim(app, query, limit).await,
        Source::Nvf => browse_nvf(app, query, limit).await,
        Source::Noogle => browse_noogle(app, query, limit).await,
        Source::Pinned => {
            let NixParams { flake_dir, input, system, .. } = params;
            reject_pinned_channel(params)?;
            pinned_options::browse(flake_dir, input, query, system, limit as usize).await
        }
        _ => Err(unsupported(params)),
    }
}

async fn flake_inputs(app: &App, params: &NixParams, limit: usize) -> ToolResult {
    let NixParams { query, kind, flake_dir, .. } = params;
    match kind.unwrap_or(Kind::List) {
        Kind::Lock => flake_inputs_lock(flake_dir, query, limit).await,
        Kind::List => flake_inputs_list(app, flake_dir).await,
        Kind::Ls if query.is_empty() => Err(err("Query required for ls (input name or input:path)")),
        Kind::Ls => flake_inputs_ls(app, flake_dir, query, limit).await,
        Kind::Read if query.is_empty() => Err(err("Query required for read (input:path format)")),
        Kind::Read => flake_inputs_read(app, flake_dir, query, limit).await,
        _ => Err(err("Type must be one of: list, ls, read, lock for flake-inputs")),
    }
}

async fn store(params: NixParams, limit: usize) -> ToolResult {
    let NixParams { query, kind, .. } = params;
    if query.is_empty() {
        return Err(err("Query required for store (absolute /nix/store/ path)"));
    }
    let operation = match kind {
        Some(Kind::Ls) => store_ls,
        Some(Kind::Read) => store_read,
        _ => return Err(err("Type must be one of: ls, read for store")),
    };
    tokio::task::spawn_blocking(move || operation(&query, limit)).await.map_err(err)?
}

impl NixParams {
    fn result_limit(&self) -> Result<i64, ToolError> {
        let reads_lines = matches!(self.action, Action::FlakeInputs | Action::Store) && self.kind == Some(Kind::Read);
        let (default, max) =
            if reads_lines { (DEFAULT_LINE_LIMIT, MAX_LINE_LIMIT) } else { (DEFAULT_RESULT_LIMIT, 100) };
        let limit = self.limit.unwrap_or(default);
        if !(1..=max).contains(&limit) {
            return Err(err(format!("Limit must be 1-{max} for this operation")));
        }
        Ok(limit)
    }
}

/// Route a `nix` tool call.
pub async fn nix(app: &App, params: NixParams) -> ToolResult {
    let limit = params.result_limit()?;
    match params.action {
        Action::Search => search(app, &params, limit).await,
        Action::Info => info(app, &params).await,
        Action::Stats => stats(app, &params).await,
        Action::Browse => browse(app, &params, limit).await,
        Action::Channels => list_channels(app).await,
        Action::FlakeInputs => flake_inputs(app, &params, limit as usize).await,
        Action::Cache if params.query.is_empty() => Err(err("Package name required for cache action")),
        Action::Cache if params.channel.is_some() => Err(err(
            "The cache action resolves versions with NixHub. It does not support a channel. Omit channel and optionally specify version and system.",
        )),
        Action::Cache if !matches!(params.source, Source::Nixos | Source::Nixhub) => {
            Err(err("The cache action uses source=nixhub."))
        }
        Action::Cache => check_binary_cache(app, &params.query, &params.version, &params.system).await,
        Action::Store => store(params, limit as usize).await,
    }
}

/// Get package version history from NixHub.io.
pub async fn nix_versions(app: &App, params: NixVersionsParams) -> ToolResult {
    let NixVersionsParams { package, version, limit } = params;
    if crate::text::strip(&package).is_empty() {
        return Err(err("Package name required"));
    }
    if !package.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        return Err(err("Invalid package name"));
    }
    if !(1..=50).contains(&limit) {
        return Err(err("Limit must be 1-50"));
    }
    let data = fetch_pkg(app, &package).await?;
    let Some(releases) = data.as_array().filter(|releases| !releases.is_empty()) else {
        return Err(error(format!("Package '{package}' not found"), "NOT_FOUND"));
    };
    let limit = limit as usize;

    if !version.is_empty() {
        if let Some(release) = releases.iter().find(|release| str_of(release, "version") == version) {
            let mut lines = vec![format!("Found {package} version {version}\n")];
            lines.extend(format_release(release));
            return Ok(lines.join("\n"));
        }
        let available: Vec<&str> = releases.iter().take(limit).map(|release| str_of(release, "version")).collect();
        return Err(error(
            format!("Version {version} not found for {package}\nAvailable: {}", available.join(", ")),
            "NOT_FOUND",
        ));
    }

    let latest = &releases[0];
    let mut results = vec![format!("Package: {package}")];
    for (label, key) in [("License", "license"), ("Homepage", "homepage")] {
        let value = str_of(latest, key);
        if !value.is_empty() {
            results.push(format!("{label}: {value}"));
        }
    }
    let programs = first_programs(latest);
    if !programs.is_empty() {
        results.push(format!("Programs: {}", program_summary(&programs)));
    }
    results.push(format!("Total versions: {}", releases.len()));
    results.push(String::new());

    let shown = &releases[..releases.len().min(limit)];
    results.push(format!("Recent versions ({} of {}):\n", shown.len(), releases.len()));
    for release in shown {
        results.extend(format_release(release));
        results.push(String::new());
    }
    Ok(crate::text::strip(&results.join("\n")).to_owned())
}

fn schema(source: &str) -> Arc<JsonObject> {
    #[allow(clippy::expect_used)]
    Arc::new(serde_json::from_str(source).expect("embedded tool schema is a JSON object"))
}

fn nix_schema() -> Arc<JsonObject> {
    let mut schema = schema(NIX_SCHEMA);
    let properties = &mut Arc::make_mut(&mut schema)["properties"];
    for (field, values) in [("action", Action::VALUES), ("source", Source::VALUES), ("type", Kind::VALUES)] {
        properties[field]["enum"] = serde_json::json!(values);
    }
    properties["source"]["default"] = serde_json::json!(default_source().as_str());
    schema
}

/// Neither tool changes projects or system configuration. Archiving flake inputs
/// only adds fetched sources to the Nix store.
static TOOLS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
    let read_only = || ToolAnnotations::new().read_only(true);
    vec![
        Tool::new("nix", NIX_DESCRIPTION, nix_schema()).with_title("Nix").with_annotations(read_only()),
        Tool::new("nix_versions", "Get package version history from NixHub.io.", schema(NIX_VERSIONS_SCHEMA))
            .with_title("Nix Versions")
            .with_annotations(read_only()),
    ]
});

#[derive(Clone)]
pub struct Server {
    app: Arc<App>,
}

impl Server {
    pub fn new(app: Arc<App>) -> Self {
        Self { app }
    }

    async fn dispatch(app: Arc<App>, name: String, arguments: Value) -> Result<ToolResult, ErrorData> {
        let invalid = |failure: serde_json::Error| format!("Invalid arguments for tool '{name}': {failure}");
        Ok(match name.as_str() {
            "nix" => match serde_json::from_value(arguments) {
                Ok(params) => nix(&app, params).await,
                Err(failure) => Err(err(invalid(failure))),
            },
            "nix_versions" => match serde_json::from_value(arguments) {
                Ok(params) => nix_versions(&app, params).await,
                Err(failure) => Err(err(invalid(failure))),
            },
            other => return Err(ErrorData::invalid_params(format!("Unknown tool: {other}"), None)),
        })
    }
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("mcp-nixos", VERSION))
            .with_instructions(INSTRUCTIONS)
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(SUPPORTED_VERSIONS)
    }

    async fn discover(&self, _context: RequestContext<RoleServer>) -> Result<DiscoverResult, ErrorData> {
        let mut result = DiscoverResult::from_server_info(SUPPORTED_VERSIONS.to_vec(), self.get_info());
        result.ttl_ms = TOOL_LIST_TTL_MS;
        result.cache_scope = CacheScope::Public;
        Ok(result)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(TOOLS.clone())
            .with_ttl_ms(TOOL_LIST_TTL_MS)
            .with_cache_scope(CacheScope::Public))
    }

    /// Tool work runs in its own task: a cancellation aborts it (dropping any
    /// in-flight HTTP request or `nix` child), and a bug that panics becomes a
    /// tool error instead of taking the request down silently.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name = request.name.into_owned();
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        let work = tokio::spawn(Self::dispatch(self.app.clone(), name, arguments));
        let abort = work.abort_handle();
        let result = tokio::select! {
            joined = work => joined.unwrap_or_else(|failure| Ok(Err(err(format!("Tool failed: {failure}")))))?,
            () = context.ct.cancelled() => {
                abort.abort();
                return Err(ErrorData::internal_error("Request cancelled", None));
            }
        };
        let response = match result {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err(failure) => CallToolResult::error(vec![ContentBlock::text(failure.to_string())]),
        };
        Ok(response.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn params(value: Value) -> Result<NixParams, serde_json::Error> {
        serde_json::from_value(value)
    }

    #[test]
    fn schema_matches_arguments() -> Result<(), serde_json::Error> {
        let schema = nix_schema();
        let parsed = params(json!({"action": "search"}))?;
        let properties = &schema["properties"];
        assert_eq!(properties["source"]["default"], parsed.source.as_str());
        assert_eq!(properties["version"]["default"], parsed.version);
        assert_eq!(properties["flake_dir"]["default"], parsed.flake_dir);
        assert_eq!(properties["input"]["default"], parsed.input);

        let mut sample = serde_json::Map::new();
        for (key, field) in properties.as_object().into_iter().flatten() {
            let value = match key.as_str() {
                "limit" => json!(1),
                "action" | "source" | "type" => field["enum"][0].clone(),
                _ => json!("x"),
            };
            sample.insert(key.clone(), value);
        }
        params(Value::Object(sample))?;
        Ok(())
    }

    #[test]
    fn integers_accept_numeric_strings_and_whole_floats() {
        let limit = |value: Value| params(json!({"action": "search", "limit": value})).ok().and_then(|p| p.limit);
        assert_eq!(limit(json!("5")), Some(5));
        assert_eq!(limit(json!(5.0)), Some(5));
        assert_eq!(limit(json!(5.5)), None);
        assert_eq!(limit(json!("many")), None);
    }

    #[test]
    fn unknown_arguments_are_rejected() {
        assert!(params(json!({"action": "search", "bogus": 1})).is_err());
    }

    #[test]
    fn read_limit_defaults_only_when_omitted() {
        let read_limit = |limit| {
            let mut args = json!({"action": "store", "type": "read"});
            if let Some(limit) = limit {
                args["limit"] = json!(limit);
            }
            params(args).ok().and_then(|p| p.result_limit().ok())
        };
        assert_eq!(read_limit(None), Some(500));
        assert_eq!(read_limit(Some(20)), Some(20));
        assert_eq!(read_limit(Some(2000)), Some(2000));
        assert_eq!(read_limit(Some(2001)), None);
    }
}
