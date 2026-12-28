//! Process-local caches. There is no persistent cache or database, and nothing
//! here is per-client: every entry is a catalogue any request may reuse.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use futures::{StreamExt, stream};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::{Mutex, OnceCell};

use crate::config::{
    DARWIN_URL, FALLBACK_STABLE_ALIAS, FALLBACK_UNSTABLE_ALIAS, FLAKE_INDEX, GITHUB_API, HOME_MANAGER_URL,
    NIXDEV_SEARCH_INDEX, NIXOS_API, NIXVIM_OPTIONS_CHUNKS_BASE, NOOGLE_API,
};
use crate::html::{self, strip_html};
use crate::http::{FetchError, Http};
use crate::sources::options::OptionDoc;
use crate::text::{collapse, json_text, str_of, strings, strip, truthy};

pub type Channels = IndexMap<String, String>;

const DISCOVERY_RETRY_COOLDOWN: Duration = Duration::from_secs(30);
const CHANNEL_TTL: Duration = Duration::from_secs(300);
const PROBE_CONCURRENCY: usize = 8;

type Release = (u64, u64);

fn release_key(version: &str) -> Option<Release> {
    let (major, minor) = version.split_once('.')?;
    Some((parse_digits(major)?, parse_digits(minor)?))
}

fn parse_digits(number: &str) -> Option<u64> {
    if number.bytes().all(|b| b.is_ascii_digit()) { number.parse().ok() } else { None }
}

/// Split `latest-<gen>-nixos-<channel>` into generation and channel.
fn parse_channel_alias(alias: &str) -> Option<(u64, &str)> {
    let (generation, channel) = alias.strip_prefix("latest-")?.split_once("-nixos-")?;
    if channel != "unstable" {
        release_key(channel)?;
    }
    Some((parse_digits(generation)?, channel))
}

fn parse_flake_alias(alias: &str) -> Option<u64> {
    parse_digits(alias.strip_prefix("latest-")?.strip_suffix("-group-manual")?)
}

fn fallback_release() -> &'static str {
    parse_channel_alias(FALLBACK_STABLE_ALIAS).map_or("", |(_, version)| version)
}

fn fallback_channels() -> Channels {
    [
        ("unstable", FALLBACK_UNSTABLE_ALIAS),
        (fallback_release(), FALLBACK_STABLE_ALIAS),
        ("stable", FALLBACK_STABLE_ALIAS),
        ("beta", FALLBACK_STABLE_ALIAS),
    ]
    .into_iter()
    .map(|(channel, alias)| (channel.to_owned(), alias.to_owned()))
    .collect()
}

async fn list_aliases(http: &Http) -> Channels {
    let request = http.get(&format!("{NIXOS_API}/_cat/aliases?format=json&h=alias,index"));
    let request = request.basic_auth(crate::config::NIXOS_AUTH.0, Some(crate::config::NIXOS_AUTH.1));
    let entries = match http.send(request, 10).await {
        Ok(resp) if resp.status() == 200 => resp.json().unwrap_or(Value::Null),
        _ => return Channels::new(),
    };
    let mut aliases = Channels::new();
    for entry in entries.as_array().into_iter().flatten() {
        let alias = str_of(entry, "alias");
        if parse_channel_alias(alias).is_none() && parse_flake_alias(alias).is_none() {
            continue;
        }
        let target = str_of(entry, "index");
        aliases
            .entry(alias.to_owned())
            .and_modify(|known| {
                if known != target {
                    known.clear();
                }
            })
            .or_insert_with(|| target.to_owned());
    }
    aliases
}

async fn document_count(http: &Http, alias: &str) -> Option<i64> {
    let request = http.post_es(&format!("{NIXOS_API}/{alias}/_count"), &json!({"query": {"match_all": {}}}));
    let data = http.send_once(request, 10).await.ok()?.ok().ok()?.json().ok()?;
    data.get("count")?.as_i64().filter(|count| *count >= 0)
}

/// A failed count leaves the newest alias usable with an unknown count. Skip
/// only aliases known to be empty while Hydra is still filling them.
async fn pick_index(http: &Http, mut candidates: Vec<(u64, String)>) -> Option<(String, Option<i64>)> {
    candidates.sort_unstable_by_key(|(generation, _)| Reverse(*generation));
    for (_, alias) in candidates {
        let count = document_count(http, &alias).await;
        if count != Some(0) {
            return Some((alias, count));
        }
    }
    None
}

/// Branch-off creates `<version>-beta`; only an exact final release tag
/// promotes a newer numbered index to `stable`.
async fn final_release_tag(http: &Http, version: &str) -> bool {
    let tag = format!("refs/tags/{version}");
    let request = http.get(&format!("{GITHUB_API}/repos/NixOS/nixpkgs/git/ref/tags/{version}"));
    http.send_once(request, 4)
        .await
        .is_ok_and(|response| response.status() == 200 && response.json().is_ok_and(|data| str_of(&data, "ref") == tag))
}

async fn confirmed_release(http: &Http, channels: &Channels, known: Release) -> Release {
    let candidates: Vec<_> = channels
        .keys()
        .filter_map(|version| {
            let key = release_key(version)?;
            (key > known).then(|| (version.clone(), key))
        })
        .collect();
    let mut probes = stream::iter(candidates)
        .map(|(version, key)| async move { final_release_tag(http, &version).await.then_some(key) })
        .buffered(PROBE_CONCURRENCY);
    while let Some(confirmed) = probes.next().await {
        if let Some(key) = confirmed {
            return key;
        }
    }
    known
}

pub(crate) struct ChannelListing {
    pub(crate) resolved: Channels,
    pub(crate) counts: HashMap<String, i64>,
    pub(crate) using_fallback: bool,
    aliases: Arc<Channels>,
    stable_release: Release,
}

impl ChannelListing {
    async fn build(http: &Http, aliases: Arc<Channels>, known_stable: Release) -> Self {
        let mut groups = HashMap::<_, Vec<_>>::new();
        for alias in aliases.keys() {
            if let Some((generation, name)) = parse_channel_alias(alias) {
                groups.entry(name.to_owned()).or_default().push((generation, alias.clone()));
            }
        }
        let mut groups: Vec<_> = groups.into_iter().collect();
        groups.sort_unstable_by_key(|(name, _)| (Reverse(name == "unstable"), Reverse(release_key(name))));
        let mut probes = stream::iter(groups)
            .map(|(name, candidates)| async move { (name, pick_index(http, candidates).await) })
            .buffered(PROBE_CONCURRENCY);
        let mut resolved = Channels::new();
        let mut counts = HashMap::new();
        while let Some((name, picked)) = probes.next().await {
            if let Some((alias, count)) = picked {
                if let Some(count) = count {
                    counts.insert(alias.clone(), count);
                }
                resolved.insert(name, alias);
            }
        }
        drop(probes);

        let stable_release = confirmed_release(http, &resolved, known_stable).await;
        let mut releases = resolved.iter().filter_map(|(name, alias)| Some((release_key(name)?, alias)));
        let beta = releases.clone().next().map(|(_, alias)| alias.clone());
        let stable = releases.find(|(release, _)| *release <= stable_release).map(|(_, alias)| alias.clone());
        if let Some(stable) = stable {
            resolved.insert("stable".to_owned(), stable);
        }
        if let Some(beta) = beta {
            resolved.insert("beta".to_owned(), beta);
        }
        let using_fallback = resolved.is_empty();
        if using_fallback {
            resolved = fallback_channels();
        }
        Self { resolved, counts, using_fallback, aliases, stable_release }
    }

    pub(crate) fn indexed_target(&self, alias: &str) -> Option<&str> {
        indexed_target(&self.aliases, alias)
    }
}

fn indexed_target<'a>(aliases: &'a Channels, alias: &str) -> Option<&'a str> {
    aliases.get(alias).map(String::as_str).filter(|target| !target.is_empty())
}

struct DiscoveredAliases {
    aliases: Arc<Channels>,
    at: Instant,
}

/// Independent initialization keeps a flake lookup from waiting for channel
/// counts. Dropping the querying future also drops its upstream requests.
#[derive(Default)]
struct ChannelSnapshot {
    discovery: OnceCell<DiscoveredAliases>,
    listing: OnceCell<Arc<ChannelListing>>,
}

impl ChannelSnapshot {
    async fn aliases(&self, http: &Http) -> &Arc<Channels> {
        let result = self
            .discovery
            .get_or_init(|| async {
                let aliases = Arc::new(list_aliases(http).await);
                DiscoveredAliases { aliases, at: Instant::now() }
            })
            .await;
        &result.aliases
    }

    fn expired(&self) -> bool {
        self.discovery.get().is_some_and(|discovered| {
            let ttl = if discovered.aliases.is_empty() { DISCOVERY_RETRY_COOLDOWN } else { CHANNEL_TTL };
            discovered.at.elapsed() >= ttl
        })
    }
}

#[derive(Default)]
struct ChannelState {
    snapshot: Arc<ChannelSnapshot>,
    latest_stable: Option<Release>,
    refreshed_after_404: HashMap<String, Instant>,
}

#[derive(Default)]
pub struct ChannelCache {
    state: Mutex<ChannelState>,
}

impl ChannelCache {
    async fn snapshot(&self) -> (Arc<ChannelSnapshot>, Release) {
        let mut state = self.state.lock().await;
        if state.snapshot.expired() {
            state.snapshot = Arc::default();
        }
        let stable = state.latest_stable.or_else(|| release_key(fallback_release())).unwrap_or_default();
        (state.snapshot.clone(), stable)
    }

    pub(crate) async fn listing(&self, http: &Http) -> Arc<ChannelListing> {
        let (snapshot, stable) = self.snapshot().await;
        let listing = snapshot
            .listing
            .get_or_init(|| async {
                let aliases = snapshot.aliases(http).await;
                Arc::new(ChannelListing::build(http, aliases.clone(), stable).await)
            })
            .await;
        if listing.stable_release > stable {
            let mut state = self.state.lock().await;
            state.latest_stable = state.latest_stable.max(Some(listing.stable_release));
        }
        listing.clone()
    }

    pub async fn resolved(&self, http: &Http) -> Channels {
        self.listing(http).await.resolved.clone()
    }

    pub(crate) async fn indexed_target(&self, alias: &str) -> Option<String> {
        let state = self.state.lock().await;
        let discovered = state.snapshot.discovery.get()?;
        indexed_target(&discovered.aliases, alias).map(str::to_owned)
    }

    pub(crate) async fn refresh_after_404(&self, alias: &str) {
        let mut state = self.state.lock().await;
        state.refreshed_after_404.retain(|_, at| at.elapsed() < DISCOVERY_RETRY_COOLDOWN);
        if state.refreshed_after_404.contains_key(alias)
            || state
                .snapshot
                .discovery
                .get()
                .is_some_and(|discovered| !discovered.aliases.is_empty() && !discovered.aliases.contains_key(alias))
        {
            return;
        }
        state.refreshed_after_404.insert(alias.to_owned(), Instant::now());
        state.snapshot = Arc::default();
    }

    /// Live `latest-<gen>-group-manual` alias, or the `FLAKE_INDEX` fallback.
    pub async fn flake_index(&self, http: &Http) -> String {
        let (snapshot, _) = self.snapshot().await;
        snapshot
            .aliases(http)
            .await
            .keys()
            .filter_map(|alias| Some((parse_flake_alias(alias)?, alias)))
            .max()
            .map_or_else(|| FLAKE_INDEX.to_owned(), |(_, alias)| alias.clone())
    }
}

fn nixvim_option(option: &Value) -> OptionDoc {
    OptionDoc {
        name: str_of(option, "name").to_owned(),
        r#type: str_of(option, "type").to_owned(),
        description: strip_html(str_of(option, "description")),
        default: strip_html(str_of(option, "default")),
        example: strip_html(str_of(option, "example")),
        declarations: strings(option.get("declarations")),
        ..OptionDoc::default()
    }
}

/// The Sphinx search index, reduced to the fields search reads. A term seen in
/// a single document is stored upstream as a bare int; here it is always a list.
#[derive(Debug, Default)]
pub struct NixDevIndex {
    pub docnames: Vec<String>,
    pub titles: Vec<String>,
    pub terms: HashMap<String, Vec<usize>>,
    pub titleterms: HashMap<String, Vec<usize>>,
}

fn term_map(value: Option<&Value>) -> HashMap<String, Vec<usize>> {
    let id = |value: &Value| value.as_u64().map(|id| id as usize);
    value
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(term, raw)| {
            let ids = match raw {
                Value::Array(items) => items.iter().filter_map(id).collect(),
                other => id(other).into_iter().collect(),
            };
            (term.clone(), ids)
        })
        .collect()
}

/// Parse `Search.setIndex({...})`.
pub fn parse_nixdev_index(script: &str) -> Result<NixDevIndex, String> {
    let body = strip(script)
        .strip_prefix("Search.setIndex(")
        .and_then(|rest| rest.strip_suffix(')'))
        .ok_or("Unexpected search index format")?;
    let index: Value = serde_json::from_str(body).map_err(|err| err.to_string())?;
    Ok(NixDevIndex {
        docnames: strings(index.get("docnames")),
        titles: strings(index.get("titles")),
        terms: term_map(index.get("terms")),
        titleterms: term_map(index.get("titleterms")),
    })
}

/// One Noogle function, with its derived text computed once at load.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NoogleDoc {
    pub path: String,
    pub signature: String,
    pub aliases: Vec<String>,
    /// Markdown, as published. Tags such as `<nixpkgs>` are Nix syntax, not HTML.
    pub description: String,
    pub example: String,
    /// The Nix expression that defines the function. A partially applied function
    /// is defined by its own binding, its lambda belongs to the generic wrapper.
    pub definition: String,
    /// Primop arity and argument names, for builtins.
    pub primop: Option<(String, Vec<String>)>,
    pub position_file: String,
    pub position_line: Option<String>,
}

static BLANK_LINES: LazyLock<Regex> = LazyLock::new(|| crate::text::regex(r"\n{3,}"));
static STORE_ROOT: LazyLock<Regex> = LazyLock::new(|| crate::text::regex(r"^/nix/store/[^/]+/"));

fn markdown(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    BLANK_LINES.replace_all(strip(&text), "\n\n").into_owned()
}

fn dotted(parts: &Value) -> String {
    match parts {
        Value::Array(items) => items.iter().map(json_text).collect::<Vec<_>>().join("."),
        other => json_text(other),
    }
}

impl NoogleDoc {
    pub fn from_json(doc: &Value) -> Self {
        let meta = doc.get("meta").filter(|meta| meta.is_object()).unwrap_or(&Value::Null);
        let content = doc.get("content").filter(|content| content.is_object()).unwrap_or(&Value::Null);

        let path = match meta.get("path").filter(|path| truthy(path)) {
            Some(path) => dotted(path),
            None => meta.get("title").filter(|title| truthy(title)).map(json_text).unwrap_or_default(),
        };
        // `meta.signature` is the live field; `content.signature`/`content.type`
        // are kept for documents shaped differently.
        let signature = [meta.get("signature"), content.get("signature"), content.get("type")]
            .into_iter()
            .flatten()
            .find(|value| truthy(value))
            .map(|value| collapse(&json_text(value)))
            .unwrap_or_default();
        let aliases = meta.get("aliases").and_then(Value::as_array).into_iter().flatten().map(dotted).collect();
        let description = [content.get("content"), content.get("lambda").and_then(|lambda| lambda.get("content"))]
            .into_iter()
            .flatten()
            .find(|value| truthy(value))
            .map(|value| markdown(&json_text(value)))
            .unwrap_or_default();
        let applied = meta.get("count_applied").and_then(Value::as_u64).is_some_and(|count| count > 0);
        let (first, second) = if applied { ("attr", "lambda") } else { ("lambda", "attr") };
        let definition = [first, second]
            .iter()
            .map(|origin| strip(str_of(meta, &format!("{origin}_expr"))))
            .find(|expression| !expression.is_empty())
            .unwrap_or_default()
            .to_owned();
        let primop = meta
            .get("primop_meta")
            .and_then(|primop| Some((primop.get("arity").filter(|arity| !arity.is_null())?, primop)))
            .map(|(arity, primop)| (json_text(arity), strings(primop.get("args"))));
        let position = [
            meta.get("position"),
            meta.get(format!("{first}_position")),
            meta.get(format!("{second}_position")),
            meta.pointer("/content_meta/position"),
            content.pointer("/source/position"),
        ]
        .into_iter()
        .flatten()
        .find(|position| !str_of(position, "file").is_empty())
        .unwrap_or(&Value::Null);
        Self {
            path,
            signature,
            aliases,
            description,
            example: markdown(str_of(content, "example")),
            definition,
            primop,
            position_file: STORE_ROOT.replace(str_of(position, "file"), "").into_owned(),
            position_line: position.get("line").filter(|line| truthy(line)).map(json_text),
        }
    }
}

pub(crate) fn describe(err: &FetchError, what: &str, index: &str) -> String {
    match err {
        FetchError::Timeout => format!("Timeout fetching {what}"),
        FetchError::Parse(msg) => format!("Failed to parse {index}: {msg}"),
        other => format!("Failed to fetch {index}: {other}"),
    }
}

type Shared<T> = OnceCell<Arc<T>>;

#[derive(Default)]
pub struct Caches {
    pub(crate) nur: crate::sources::nur::NurCache,
    pub(crate) flake_archives: crate::sources::flake_inputs::FlakeArchiveCache,
    pub channels: ChannelCache,
    pub(crate) module_options: crate::sources::module_options::ModuleOptionsCache,
    pub branch_revs: Mutex<HashMap<String, (String, Instant)>>,
    home_manager: Shared<Vec<OptionDoc>>,
    darwin: Shared<Vec<OptionDoc>>,
    nixvim: Shared<Vec<OptionDoc>>,
    nvf: Shared<Vec<OptionDoc>>,
    nixdev: Shared<NixDevIndex>,
    noogle: Shared<Vec<NoogleDoc>>,
}

/// Which HTML-parsed catalogue a shared option handler serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HtmlSource {
    HomeManager,
    Darwin,
}

impl HtmlSource {
    pub fn display_name(self) -> &'static str {
        match self {
            Self::HomeManager => "Home Manager",
            Self::Darwin => "nix-darwin",
        }
    }

    fn url(self) -> &'static str {
        match self {
            Self::HomeManager => HOME_MANAGER_URL,
            Self::Darwin => DARWIN_URL,
        }
    }
}

pub(crate) async fn off_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.map_err(|err| err.to_string())
}

impl Caches {
    /// Fetch, parse, and cache a full HTML option catalogue. Parsed once per
    /// process, off the async workers: Home Manager's document is ~4 MB.
    pub async fn html_options(&self, http: &Http, source: HtmlSource) -> Result<Arc<Vec<OptionDoc>>, String> {
        let cell = match source {
            HtmlSource::HomeManager => &self.home_manager,
            HtmlSource::Darwin => &self.darwin,
        };
        cell.get_or_try_init(|| async {
            let url = source.url();
            let fetch = |err: FetchError| format!("Failed to fetch docs: {err}");
            let resp = http.send(http.get(url), 30).await.and_then(|resp| resp.ok()).map_err(fetch)?;
            let page = resp.text();
            let options = off_thread(move || html::parse_options(&page, url)).await?;
            if options.is_empty() {
                return Err(format!("Failed to parse {} options: no options found", source.display_name()));
            }
            Ok(Arc::new(options))
        })
        .await
        .cloned()
    }

    /// Walk NuschtOS chunks until a 404. A 404 on the *first* chunk almost
    /// always means a layout change, and a non-list mid-sequence fails loud so a
    /// partial option set is never cached.
    pub async fn nixvim_options(&self, http: &Http) -> Result<Arc<Vec<OptionDoc>>, String> {
        self.nixvim
            .get_or_try_init(|| async {
                let fetch = |err: FetchError| describe(&err, "Nixvim options", "Nixvim options");
                let mut chunks = Vec::new();
                for chunk_id in 0.. {
                    let url = format!("{NIXVIM_OPTIONS_CHUNKS_BASE}/{chunk_id}.json");
                    let resp = http.send(http.get(&url), 30).await.map_err(fetch)?;
                    if resp.status() == 404 {
                        if chunk_id == 0 {
                            return Err(format!(
                                "First Nixvim options chunk returned 404 at {url}; \
                                 the NuschtOS data layout may have changed again."
                            ));
                        }
                        break;
                    }
                    match resp.ok().and_then(|resp| resp.json()).map_err(fetch)? {
                        Value::Array(chunk) => chunks.push(chunk),
                        _ => {
                            return Err(format!("Unexpected Nixvim options payload at {url}: expected JSON list."));
                        }
                    }
                }
                let options =
                    off_thread(move || chunks.iter().flatten().map(nixvim_option).collect::<Vec<_>>()).await?;
                Ok(Arc::new(options))
            })
            .await
            .cloned()
    }

    pub async fn nvf_options(&self, http: &Http) -> Result<Arc<Vec<OptionDoc>>, String> {
        self.nvf
            .get_or_try_init(|| async { crate::sources::nvf::fetch_options(http).await.map(Arc::new) })
            .await
            .cloned()
    }

    pub async fn nixdev_index(&self, http: &Http) -> Result<Arc<NixDevIndex>, String> {
        self.nixdev
            .get_or_try_init(|| async {
                let fetch = |err: FetchError| describe(&err, "nix.dev search index", "nix.dev index");
                let resp = http.send(http.get(NIXDEV_SEARCH_INDEX), 30).await.and_then(|r| r.ok()).map_err(fetch)?;
                let script = resp.text();
                let index = off_thread(move || parse_nixdev_index(&script)).await?;
                Ok(Arc::new(index.map_err(|err| format!("Failed to parse nix.dev index: {err}"))?))
            })
            .await
            .cloned()
    }

    pub async fn noogle(&self, http: &Http) -> Result<Arc<Vec<NoogleDoc>>, String> {
        self.noogle
            .get_or_try_init(|| async {
                let fetch = |err: FetchError| describe(&err, "Noogle data", "Noogle data");
                let resp = http.send(http.get(NOOGLE_API), 60).await.and_then(|r| r.ok()).map_err(fetch)?;
                let payload = resp.json().map_err(fetch)?;
                let docs = off_thread(move || {
                    let data = payload.get("data").and_then(Value::as_array);
                    data.into_iter().flatten().map(NoogleDoc::from_json).collect::<Vec<_>>()
                })
                .await?;
                Ok(Arc::new(docs))
            })
            .await
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_snapshots_expire_and_discovery_failures_retry_sooner() {
        let at = Instant::now() - DISCOVERY_RETRY_COOLDOWN;
        let aliases: Channels = [(FALLBACK_UNSTABLE_ALIAS.to_owned(), "index".to_owned())].into_iter().collect();
        let fresh = ChannelSnapshot {
            discovery: OnceCell::new_with(Some(DiscoveredAliases { aliases: Arc::new(aliases.clone()), at })),
            ..ChannelSnapshot::default()
        };
        let expired = ChannelSnapshot {
            discovery: OnceCell::new_with(Some(DiscoveredAliases {
                aliases: Arc::new(aliases),
                at: Instant::now() - CHANNEL_TTL,
            })),
            ..ChannelSnapshot::default()
        };
        let failed = ChannelSnapshot {
            discovery: OnceCell::new_with(Some(DiscoveredAliases { aliases: Arc::default(), at })),
            ..ChannelSnapshot::default()
        };
        assert!(!fresh.expired());
        assert!(expired.expired());
        assert!(failed.expired());
    }

    #[test]
    fn channel_alias_parsing() {
        assert_eq!(parse_channel_alias("latest-46-nixos-unstable"), Some((46, "unstable")));
        assert_eq!(parse_channel_alias("latest-50-nixos-26.05"), Some((50, "26.05")));
        assert_eq!(parse_channel_alias("latest-50-nixos-foo"), None);
        assert_eq!(parse_channel_alias("latest-x-nixos-unstable"), None);
        assert_eq!(parse_flake_alias("latest-51-group-manual"), Some(51));
    }

    #[test]
    fn nixdev_index_normalizes_single_ids() {
        let index = parse_nixdev_index(
            r#"Search.setIndex({"docnames":["a"],"titles":["A"],"terms":{"x":0,"y":[0,2]},"titleterms":{}})"#,
        );
        let index = index.ok().unwrap_or_default();
        assert_eq!(index.terms["x"], vec![0]);
        assert_eq!(index.terms["y"], vec![0, 2]);
        assert!(parse_nixdev_index("nope").is_err());
    }

    #[test]
    fn noogle_doc_extracts_fields() {
        let doc = NoogleDoc::from_json(&json!({
            "meta": {
                "path": ["lib", "strings", "concat"],
                "signature": "concat  ::\n a -> a",
                "aliases": [["lib", "concat"], "other"],
                "primop_meta": {"arity": 2, "args": ["a", "b"]},
                "position": {"file": "lib/strings.nix", "line": 12}
            },
            "content": {"content": "\nJoins <nixpkgs>\n\n\n\n```nix\nx\n```\n", "example": "x"}
        }));
        assert_eq!(doc.path, "lib.strings.concat");
        assert_eq!(doc.signature, "concat :: a -> a");
        assert_eq!(doc.aliases, ["lib.concat", "other"]);
        assert_eq!(doc.description, "Joins <nixpkgs>\n\n```nix\nx\n```");
        assert_eq!(doc.example, "x");
        assert_eq!(doc.primop, Some(("2".to_owned(), vec!["a".to_owned(), "b".to_owned()])));
        assert_eq!(doc.position_line.as_deref(), Some("12"));
    }

    #[test]
    fn noogle_definition_and_position_follow_partial_application() {
        let doc = |applied: u64| {
            NoogleDoc::from_json(&json!({"meta": {
                "path": ["lib", "f"], "position": null, "count_applied": applied,
                "attr_expr": "f = g 1;", "attr_position": {"file": "/nix/store/abc-source/lib/a.nix", "line": 1},
                "lambda_expr": "g = x: y: x;", "lambda_position": {"file": "/nix/store/abc-source/lib/b.nix", "line": 2}
            }}))
        };
        let (plain, applied) = (doc(0), doc(1));
        assert_eq!((plain.definition.as_str(), plain.position_file.as_str()), ("g = x: y: x;", "lib/b.nix"));
        assert_eq!((applied.definition.as_str(), applied.position_file.as_str()), ("f = g 1;", "lib/a.nix"));
    }

    #[test]
    fn noogle_falls_back_to_title_and_lambda() {
        let doc = NoogleDoc::from_json(&json!({
            "meta": {"title": "builtins.map"},
            "content": {"type": "a -> b", "lambda": {"content": "doc"}}
        }));
        assert_eq!(doc.path, "builtins.map");
        assert_eq!(doc.signature, "a -> b");
        assert_eq!(doc.description, "doc");
    }
}
