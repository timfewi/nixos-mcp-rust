//! Functionality shared across data sources.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::time::{Duration, Instant};

use futures::{StreamExt, stream};
use reqwest::header::{ACCEPT, USER_AGENT};
use serde_json::{Value, json};

use crate::App;
use crate::caches::{ChannelListing, Channels, HtmlSource};
use crate::config::{GITHUB_API, NIXOS_API};
use crate::http::FetchError;
use crate::sources::options::{Catalogue, OptionDoc};
use crate::text::str_of;
use crate::tool_error::{ToolError, ToolResult, err};

/// Per-process lifetime of a GitHub branch HEAD lookup, so a long-running server
/// does not keep reporting a stale HEAD after upstream advances.
const BRANCH_REV_TTL: Duration = Duration::from_secs(600);

fn channel_suggestions(channels: &Channels, invalid: &str) -> String {
    let available: Vec<&str> = channels.keys().map(String::as_str).collect();
    let invalid_lower = invalid.to_lowercase();
    let mut suggestions: Vec<&str> = available
        .iter()
        .copied()
        .filter(|channel| {
            let channel = channel.to_lowercase();
            channel.contains(&invalid_lower) || invalid_lower.contains(&channel)
        })
        .collect();
    if suggestions.is_empty() {
        let is_version = |ch: &&&str| ch.contains('.') && ch.replace('.', "").chars().all(|c| c.is_ascii_digit());
        let mut common = vec!["unstable", "stable", "beta"];
        common.extend(available.iter().filter(is_version).copied().take(2));
        suggestions = common.into_iter().filter(|ch| available.contains(ch)).collect();
        if suggestions.is_empty() {
            suggestions = available.into_iter().take(4).collect();
        }
    }
    format!("Available channels: {}", suggestions.join(", "))
}

/// Run a search against the NixOS Elasticsearch index. `rescore` is a top-level
/// search-body key, used to re-rank the top window after the main query.
pub(crate) async fn es_query(
    app: &App,
    index: &str,
    query: Value,
    size: i64,
    rescore: Option<Value>,
) -> Result<Vec<Value>, EsError> {
    let mut body = json!({"query": query, "size": size});
    if let Some(rescore) = rescore {
        body["rescore"] = rescore;
    }
    let data = es_response(app, index, "_search", &body).await?;
    data.pointer("/hits/hits").and_then(Value::as_array).cloned().ok_or_else(|| EsError::invalid("hits.hits"))
}

#[derive(Debug)]
pub(crate) enum EsError {
    Fetch(FetchError),
    Tool(ToolError),
}

impl EsError {
    pub(crate) fn invalid(field: &str) -> Self {
        Self::Fetch(FetchError::Parse(format!("Invalid Elasticsearch response field: {field}")))
    }

    pub(crate) fn is_not_found(&self) -> bool {
        matches!(self, Self::Fetch(FetchError::Status(404, _)))
    }
}

impl From<EsError> for ToolError {
    fn from(failure: EsError) -> Self {
        match failure {
            EsError::Fetch(failure) => err(format!("API error: {failure}")),
            EsError::Tool(failure) => failure,
        }
    }
}

pub(crate) async fn es_response(app: &App, index: &str, operation: &str, body: &Value) -> Result<Value, EsError> {
    let request = app.http.post_es(&format!("{NIXOS_API}/{index}/{operation}"), body);
    app.http.send(request, 10).await.and_then(|resp| resp.ok()?.json()).map_err(EsError::Fetch)
}

pub(crate) async fn es_count(app: &App, index: &str, kind: &str) -> Result<i64, EsError> {
    let data = es_response(app, index, "_count", &json!({"query": {"term": {"type": kind}}})).await?;
    data.get("count").and_then(Value::as_i64).filter(|count| *count >= 0).ok_or_else(|| EsError::invalid("count"))
}

pub(crate) async fn with_nixos_index<F>(app: &App, channel: &str, mut run: impl FnMut(String) -> F) -> ToolResult
where
    F: Future<Output = Result<String, EsError>> + Send,
{
    let channels = app.caches.channels.resolved(&app.http).await;
    let Some(index) = channels.get(channel) else {
        return Err(err(format!("Invalid channel '{channel}'. {}", channel_suggestions(&channels, channel))));
    };
    let result = run(index.clone()).await;
    if result.as_ref().is_err_and(EsError::is_not_found) {
        app.caches.channels.refresh_after_404(index).await;
        let updated = app.caches.channels.resolved(&app.http).await;
        if let Some(index) = updated.get(channel) {
            return run(index.clone()).await.map_err(ToolError::from);
        }
    }
    result.map_err(ToolError::from)
}

const BRANCH_REV_CONCURRENCY: usize = 8;

fn index_channel(index: &str) -> Option<&str> {
    index.split_once("-nixos-").map(|(_, channel)| channel)
}

/// The commit embedded in an unstable ES index name, if any.
pub(crate) fn embedded_commit(index: &str) -> Option<&str> {
    let (_, commit) = index.rsplit_once('-')?;
    (commit.len() == 40 && commit.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then_some(commit)
}

#[derive(Debug, PartialEq, Eq)]
enum Revision {
    /// Embedded in the ES index name: the data was built from exactly this commit.
    Indexed(String),
    /// Best-effort branch HEAD: a pointer to the channel, not a claim about the
    /// indexed data.
    BranchHead(String),
    Unknown,
}

async fn channel_revision(app: &App, listing: &ChannelListing, index: &str) -> Revision {
    if let Some(commit) = listing.indexed_target(index).and_then(embedded_commit) {
        return Revision::Indexed(commit.to_owned());
    }
    let Some(channel) = index_channel(index) else {
        return Revision::Unknown;
    };
    let branch = format!("nixos-{channel}");
    let cached = app.caches.branch_revs.lock().await.get(&branch).cloned();
    if let Some((rev, at)) = &cached
        && at.elapsed() < BRANCH_REV_TTL
    {
        return Revision::BranchHead(rev.clone());
    }

    let request = app
        .http
        .get(&format!("{GITHUB_API}/repos/NixOS/nixpkgs/commits/{branch}"))
        .header(ACCEPT, "application/vnd.github+json")
        .header(USER_AGENT, crate::config::USER_AGENT);
    if let Ok(resp) = app.http.send_once(request, 4).await {
        let data = if resp.status() == 200 { resp.json().ok() } else { None };
        let rev = data.as_ref().map_or("", |data| str_of(data, "sha"));
        if !rev.is_empty() {
            app.caches.branch_revs.lock().await.insert(branch, (rev.to_owned(), Instant::now()));
            return Revision::BranchHead(rev.to_owned());
        }
    }
    // Better to surface last-known HEAD than nothing.
    cached.map_or(Revision::Unknown, |(rev, _)| Revision::BranchHead(rev))
}

/// List available NixOS channels with status, document counts, and revisions.
pub async fn list_channels(app: &App) -> ToolResult {
    let listing = app.caches.channels.listing(&app.http).await;
    let listing = listing.as_ref();
    let indexes: BTreeSet<_> = listing.resolved.values().cloned().collect();
    let revisions: HashMap<_, _> = stream::iter(indexes)
        .map(|index| async move {
            let revision = channel_revision(app, listing, &index).await;
            (index, revision)
        })
        .buffer_unordered(BRANCH_REV_CONCURRENCY)
        .collect()
        .await;
    let mut results = Vec::new();
    if listing.using_fallback {
        results.push("WARNING: Using fallback channels (no usable search aliases discovered)\n".to_owned());
    }
    results.push("NixOS Channels:\n".to_owned());

    let mut channels: Vec<_> = listing.resolved.iter().collect();
    channels.sort_unstable();
    for (name, index) in channels {
        let channel = index_channel(index);
        let label = match (name.as_str(), channel) {
            ("stable", Some(version)) => format!("* {name} (current: {version})"),
            _ => format!("* {name}"),
        };
        results.push(format!("{label} -> {index}"));
        let status = match listing.counts.get(index) {
            Some(count) => format!("  Status: Available ({} documents)", crate::text::commas(*count)),
            None => "  Status: Unknown (document count unavailable)".to_owned(),
        };
        results.push(status);
        if let Some(channel) = channel {
            results.push(format!("  Branch: nixos-{channel}"));
        }
        match revisions.get(index.as_str()) {
            Some(Revision::Indexed(rev)) => results.push(format!("  Revision (indexed): {rev}")),
            Some(Revision::BranchHead(rev)) => {
                results.push(format!("  Branch HEAD: {rev} (upstream; may be ahead of indexed data)"));
            }
            Some(Revision::Unknown) | None => {}
        }
        results.push(String::new());
    }
    results.push(
        "Note: 'stable' selects the newest confirmed release with a search index; \
         'beta' selects the newest numbered release index even before the final release. \
         'Revision (indexed)' is the exact commit the search index was built from \
         (safe to compare against `nix_versions`). 'Branch HEAD' is the upstream \
         branch tip, fetched best-effort from GitHub and cached for up to \
         10 minutes per process — it may be a few commits ahead of the \
         indexed data or a few minutes stale from the upstream ref."
            .to_owned(),
    );
    Ok(crate::text::strip(&results.join("\n")).to_owned())
}

fn option_category(name: &str) -> Option<&str> {
    let (cat, _) = name.split_once('.')?;
    let mut chars = cat.chars();
    let valid_start = chars.next().is_some_and(|c| c.is_alphabetic() || c == '_');
    let identifier = valid_start && chars.all(|c| c.is_alphanumeric() || c == '_');
    let lower = cat.chars().any(char::is_lowercase) && !cat.chars().any(char::is_uppercase);
    (cat.chars().count() > 1 && identifier && lower).then_some(cat)
}

fn html_catalogue(options: &[OptionDoc], source: HtmlSource) -> Catalogue<'_> {
    let mut catalogue = Catalogue::new(options, source.display_name());
    catalogue.category = option_category;
    catalogue
}

pub async fn search_html_options(app: &App, source: HtmlSource, query: &str, limit: i64) -> ToolResult {
    let options = app.caches.html_options(&app.http, source).await.map_err(err)?;
    html_catalogue(&options, source).search(query, query, limit)
}

pub async fn info_html_options(app: &App, source: HtmlSource, name: &str) -> ToolResult {
    let options = app.caches.html_options(&app.http, source).await.map_err(err)?;
    html_catalogue(&options, source).info(name, name)
}

pub async fn stats_html_options(app: &App, source: HtmlSource) -> ToolResult {
    let options = app.caches.html_options(&app.http, source).await.map_err(err)?;
    html_catalogue(&options, source).stats()
}

pub async fn browse_options(app: &App, source: HtmlSource, prefix: &str, limit: i64) -> ToolResult {
    let options = app.caches.html_options(&app.http, source).await.map_err(err)?;
    html_catalogue(&options, source).browse(prefix, limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_names_identify_channels() {
        assert_eq!(index_channel("latest-1-nixos-unstable"), Some("unstable"));
        assert_eq!(index_channel("latest-50-nixos-26.05"), Some("26.05"));
        assert_eq!(index_channel("weird"), None);
    }

    #[test]
    fn embedded_commit_requires_40_hex() {
        let commit = "b12141ef619e0a9c1c84dc8c684040326f27cdcc";
        assert_eq!(embedded_commit(&format!("nixos-46-unstable-{commit}")), Some(commit));
        assert_eq!(embedded_commit("latest-46-nixos-unstable"), None);
    }

    #[test]
    fn categories_require_lowercase_identifiers() {
        assert_eq!(option_category("programs.git.enable"), Some("programs"));
        assert_eq!(option_category("uninstall"), None);
        assert_eq!(option_category("Foo.bar"), None);
        assert_eq!(option_category("x.bar"), None);
        assert_eq!(option_category("<name>.bar"), None);
    }
}
