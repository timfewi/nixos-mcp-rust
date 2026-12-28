//! NVF options source.
//!
//! NVF publishes its catalogue under `vim.*`. The NixOS and Home Manager modules
//! wrap it under `programs.nvf.settings.vim.*`, and callers may also use the
//! shorter `programs.nvf.vim.*`; every wrapper normalizes to the canonical
//! `vim.*` form before lookup or prefix browsing.
//!
//! The options page holds only the first options. The rest load from chunk files
//! listed in the page, together with an index of every option. A result that does
//! not cover the index is an error, never a shorter catalogue.

use std::collections::HashSet;
use std::sync::LazyLock;

use futures::{StreamExt, TryStreamExt, stream};
use reqwest::Url;
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;

use crate::App;
use crate::caches::{describe, off_thread};
use crate::config::NVF_OPTIONS_URL;
use crate::html::{get_text, rich_text, selector};
use crate::http::Http;
use crate::sources::options::{Catalogue, OptionDoc, root};
use crate::text::strip;
use crate::tool_error::{ToolError, ToolResult, error};

const CHUNK_CONCURRENCY: usize = 8;

static OPTION: LazyLock<Selector> = LazyLock::new(|| selector(r#".option[id^="option-"]"#));
static ANCHOR: LazyLock<Selector> = LazyLock::new(|| selector(".option-name .option-anchor"));
static DESCRIPTION: LazyLock<Selector> = LazyLock::new(|| selector(".option-description"));
static DETAIL_LABEL: LazyLock<Selector> = LazyLock::new(|| selector("dl.option-details > dt"));
static SOURCE_LINK: LazyLock<Selector> = LazyLock::new(|| selector("dl.option-sources a[href]"));
static CHUNK: LazyLock<Selector> = LazyLock::new(|| selector(".options-chunk[data-src]"));
static CHUNK_INDEX: LazyLock<Selector> = LazyLock::new(|| selector("script#options-chunk-manifest"));

const CANONICAL_ROOT: &str = "vim";
const ROOT_ALIASES: [&str; 3] = ["config.programs.nvf.settings.vim", "programs.nvf.settings.vim", "programs.nvf.vim"];

/// Normalize a canonical or wrapped NVF option path. Only recognized roots are
/// rewritten; ordinary keywords and wrapper-only options such as
/// `programs.nvf.enable` pass through. Prefix comparison is case-insensitive
/// while the suffix keeps its spelling.
pub fn normalize_path(value: &str) -> String {
    let path = strip(value);
    for alias in ROOT_ALIASES {
        if let Some(head) = path.get(..alias.len())
            && head.eq_ignore_ascii_case(alias)
        {
            let suffix = &path[alias.len()..];
            if suffix.is_empty() || suffix.starts_with('.') {
                return format!("{CANONICAL_ROOT}{suffix}");
            }
        }
    }
    path.to_owned()
}

fn is_canonical(name: &str) -> bool {
    root(name) == CANONICAL_ROOT
}

/// The options page or one of its chunks. Options are keyed by element id, which
/// is also the key in the index: a wildcard reads `*` in the name and `_` there.
struct Page {
    options: Vec<(String, OptionDoc)>,
    chunk_urls: Vec<Url>,
    indexed: HashSet<String>,
}

fn detail(option: ElementRef<'_>, label: &str) -> String {
    option
        .select(&DETAIL_LABEL)
        .find(|term| get_text(*term, "", true) == label)
        .and_then(|term| term.next_siblings().find_map(ElementRef::wrap))
        .filter(|value| value.value().name() == "dd")
        .map(rich_text)
        .unwrap_or_default()
}

fn parse_option(option: ElementRef<'_>, base: &Url) -> Option<(String, OptionDoc)> {
    let id = option.attr("id")?.strip_prefix("option-")?;
    let name = get_text(option.select(&ANCHOR).next()?, "", true);
    if !is_canonical(&name) {
        return None;
    }
    let mut url = base.clone();
    url.set_fragment(Some(&format!("option-{id}")));
    let link = |link: ElementRef<'_>| Some(base.join(link.attr("href")?).ok()?.to_string());
    let doc = OptionDoc {
        name,
        r#type: detail(option, "Type"),
        description: option.select(&DESCRIPTION).next().map(rich_text).unwrap_or_default(),
        default: detail(option, "Default"),
        example: detail(option, "Example"),
        declarations: option.select(&SOURCE_LINK).filter_map(link).collect(),
        url: url.to_string(),
        ..OptionDoc::default()
    };
    Some((id.to_owned(), doc))
}

fn parse_page(html: &str) -> Result<Page, String> {
    let base = Url::parse(NVF_OPTIONS_URL).map_err(|failure| failure.to_string())?;
    let doc = Html::parse_document(html);
    let mut chunk_urls = Vec::new();
    for source in doc.select(&CHUNK).filter_map(|chunk| chunk.attr("data-src")) {
        let url = base.join(source).map_err(|failure| format!("Invalid NVF options chunk {source}: {failure}"))?;
        if url.origin() != base.origin() {
            return Err(format!("Refusing cross-origin NVF options chunk: {url}"));
        }
        if !chunk_urls.contains(&url) {
            chunk_urls.push(url);
        }
    }
    let index = doc.select(&CHUNK_INDEX).next().map(|script| get_text(script, "", false));
    let index: Value = index.and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
    let indexed = index.get("option_chunks").and_then(Value::as_object);
    let indexed = indexed.into_iter().flat_map(|index| index.keys());
    let indexed = indexed.filter_map(|key| key.strip_prefix("option-")).filter(|id| is_canonical(id));
    Ok(Page {
        options: doc.select(&OPTION).filter_map(|option| parse_option(option, &base)).collect(),
        indexed: indexed.map(str::to_owned).collect(),
        chunk_urls,
    })
}

async fn fetch_page(http: &Http, url: &str) -> Result<Page, String> {
    let response = http.send(http.get(url), 30).await.and_then(|response| response.ok());
    let html = response.map_err(|failure| describe(&failure, "NVF options", "NVF options"))?.text();
    off_thread(move || parse_page(&html)).await?
}

/// Fetch the options page and every chunk it declares.
pub(crate) async fn fetch_options(http: &Http) -> Result<Vec<OptionDoc>, String> {
    let page = fetch_page(http, NVF_OPTIONS_URL).await?;
    if !page.chunk_urls.is_empty() && page.indexed.is_empty() {
        return Err("Failed to parse NVF options: chunk index missing or empty".to_owned());
    }
    let chunks: Vec<Page> = stream::iter(page.chunk_urls)
        .map(|url| async move { fetch_page(http, url.as_str()).await })
        .buffered(CHUNK_CONCURRENCY)
        .try_collect()
        .await?;

    let mut seen = HashSet::new();
    let mut options = Vec::new();
    for (id, option) in page.options.into_iter().chain(chunks.into_iter().flat_map(|chunk| chunk.options)) {
        if seen.insert(id) {
            options.push(option);
        }
    }
    if options.is_empty() {
        return Err("Failed to parse NVF options: no canonical vim.* options found".to_owned());
    }
    let missing = page.indexed.iter().filter(|id| !seen.contains(*id));
    if let Some(first) = missing.clone().min() {
        return Err(format!("Failed to parse NVF options: {} indexed options missing (e.g. {first})", missing.count()));
    }
    Ok(options)
}

/// The first two components for `vim.*`, the root for other names.
fn category(name: &str) -> Option<&str> {
    let root = root(name);
    if root.eq_ignore_ascii_case(CANONICAL_ROOT) {
        let end = name.match_indices('.').nth(1).map_or(name.len(), |(end, _)| end);
        Some(&name[..end])
    } else {
        (!root.is_empty()).then_some(root)
    }
}

fn catalogue(options: &[OptionDoc]) -> Catalogue<'_> {
    let mut catalogue = Catalogue::new(options, "NVF");
    catalogue.category = category;
    catalogue.info_heading = "NVF Option";
    catalogue.track = Some("unstable");
    catalogue
}

fn api_error(failure: String) -> ToolError {
    error(failure, "API_ERROR")
}

pub async fn search_nvf(app: &App, query: &str, limit: i64) -> ToolResult {
    let options = app.caches.nvf_options(&app.http).await.map_err(api_error)?;
    catalogue(&options).search(strip(query), &normalize_path(query), limit)
}

pub async fn info_nvf(app: &App, name: &str) -> ToolResult {
    let options = app.caches.nvf_options(&app.http).await.map_err(api_error)?;
    catalogue(&options).info(strip(name), &normalize_path(name))
}

pub async fn stats_nvf(app: &App) -> ToolResult {
    let options = app.caches.nvf_options(&app.http).await.map_err(api_error)?;
    catalogue(&options).stats()
}

pub async fn browse_nvf(app: &App, prefix: &str, limit: i64) -> ToolResult {
    let options = app.caches.nvf_options(&app.http).await.map_err(api_error)?;
    catalogue(&options).browse(&normalize_path(prefix), limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapped_paths_normalize() {
        assert_eq!(normalize_path("programs.nvf.settings.vim.lsp.enable"), "vim.lsp.enable");
        assert_eq!(normalize_path("config.programs.nvf.settings.vim"), "vim");
        assert_eq!(normalize_path("  PROGRAMS.nvf.vim.Theme "), "vim.Theme");
        assert_eq!(normalize_path("programs.nvf.enable"), "programs.nvf.enable");
        assert_eq!(normalize_path("lsp"), "lsp");
    }

    #[test]
    fn pages_yield_canonical_options_chunks_and_the_index() -> Result<(), String> {
        let page = parse_page(
            r##"<div class="options-container"><div class="option" id="option-vim.maps._.expr">
<h3 class="option-name"><a class="option-anchor" href="#option-vim.maps._.expr">vim.maps.*.expr</a></h3>
<div class="option-description"><html><head></head><body><p>Use   an expression.</p></body></html></div>
<dl class="option-details"><dt>Type</dt><dd class="option-value"><code>boolean</code></dd>
<dt>Default</dt><dd class="option-value"><html><body><pre><code><span>{</span><br>&nbsp;&nbsp;x<br><span>}</span></code></pre></body></html></dd></dl>
<dl class="option-details option-sources"><dt>Declared in</dt><dd><code><a href="https://x.dev/a.nix">a</a></code></dd></dl></div>
<div class="option" id="option-mnw"><h3 class="option-name"><a class="option-anchor">mnw</a></h3></div></div>
<div class="options-chunk" data-src="assets/one.html"></div><div class="options-chunk" data-src="assets/one.html"></div>
<script type="application/json" id="options-chunk-manifest">{"option_chunks":{"option-vim.maps._.expr":0,"option-mnw":0}}</script>"##,
        )?;
        assert_eq!(page.options.len(), 1);
        let (id, option) = &page.options[0];
        assert_eq!((id.as_str(), option.name.as_str()), ("vim.maps._.expr", "vim.maps.*.expr"));
        assert_eq!(option.r#type, "boolean");
        assert_eq!(option.description, "Use an expression.");
        assert_eq!(option.default, "{\n  x\n}");
        assert_eq!(option.declarations, ["https://x.dev/a.nix"]);
        assert_eq!(option.url, "https://nvf.notashelf.dev/options.html#option-vim.maps._.expr");
        let urls: Vec<_> = page.chunk_urls.iter().map(Url::as_str).collect();
        assert_eq!(urls, ["https://nvf.notashelf.dev/assets/one.html"]);
        assert_eq!(page.indexed, HashSet::from(["vim.maps._.expr".to_owned()]));
        Ok(())
    }

    #[test]
    fn chunks_from_another_origin_are_refused() {
        let page = parse_page(r#"<div class="options-chunk" data-src="https://evil.example/x.html"></div>"#);
        assert!(page.is_err_and(|failure| failure.contains("cross-origin")));
    }

    #[test]
    fn categories_use_two_components_under_vim() {
        assert_eq!(category("vim.languages.nix.enable"), Some("vim.languages"));
        assert_eq!(category("vim"), Some("vim"));
        assert_eq!(category("other.thing"), Some("other"));
    }
}
