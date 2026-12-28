//! NixOS Wiki source (wiki.nixos.org).

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::LazyLock;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use regex::Regex;
use serde_json::Value;

use crate::App;
use crate::config::WIKI_API;
use crate::html::{fragment_text_without, strip_html};
use crate::http::FetchError;
use crate::text::{collapse, commas, ellipsize, str_of, strip};
use crate::tool_error::{ToolError, ToolResult, err, error};

/// Rendered-page chrome that carries no article content: the language bar,
/// maintenance notices, citation markers, references and edit-section links.
const CHROME_SELECTORS: [&str; 6] =
    [".mw-pt-languages", ".noprint", ".box", ".mw-references-wrap", "sup.reference", ".mw-editsection"];
const NOT_FOUND_CODES: [&str; 3] = ["missingtitle", "invalidtitle", "nosuchsection"];
const EXTRACT_LIMIT: usize = 1500;

/// `urllib.parse.quote(value, safe="")`.
const QUOTE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'_').remove(b'.').remove(b'-').remove(b'~');

/// Subpage names the Translate extension uses for language versions.
const LANGUAGES: [&str; 48] = [
    "ar", "bg", "bn", "ca", "cs", "da", "de", "el", "en", "eo", "es", "et", "eu", "fa", "fi", "fr", "gl", "he", "hi",
    "hr", "hu", "id", "it", "ja", "ko", "lt", "lv", "nb", "nl", "no", "pl", "pt", "pt-br", "ro", "ru", "sk", "sl",
    "sr", "sv", "th", "tr", "uk", "vi", "zh", "zh-cn", "zh-hans", "zh-hant", "zh-tw",
];

/// Results the search API returns per request at most.
const MAX_FETCH: i64 = 50;

// The wiki's Translate markup is not rendered, so `<translate>` tags and
// `<!--T:123-->` unit markers survive into the page text as literal strings.
static TRANSLATE_MARKUP: LazyLock<Regex> =
    LazyLock::new(|| crate::text::regex(r"</?(?:translate|tvar\b[^>]*)>|<!--T:\d+-->"));

/// Wikitext a search snippet quotes verbatim, with its plain-text form. The
/// template rule runs twice for one level of nesting. Snippets are cut at a
/// fixed length, so links can lack either end.
static WIKITEXT: LazyLock<[(Regex, &str); 8]> = LazyLock::new(|| {
    [
        (r"\{\{[^{}]*\}\}", " "),
        (r"\{\{[^{}]*\}\}", " "),
        (r"\[\[(?:[^|\]]*\|)?([^\]]+)\]\]", "$1"),
        (r"^(\.{3})?[^\[\]]*\|([^|\[\]]+)\]\]", "$1$2"),
        (r"\[\[(?:[^|\]]*\|)?([^|\]]*)$", "$1"),
        (r"\[https?://\S+(?:\s+([^\]]+))?\]", "$1"),
        (r"={2,}\s*([^=]+?)\s*={2,}", "$1"),
        (r"'{2,}", ""),
    ]
    .map(|(pattern, replacement)| (crate::text::regex(pattern), replacement))
});
static TEMPLATE_PARAMETER: LazyLock<Regex> = LazyLock::new(|| crate::text::regex(r"(?:^|\|)\s*[a-zA-Z0-9_-]+\s*="));
static SPACE_BEFORE_PUNCT: LazyLock<Regex> = LazyLock::new(|| crate::text::regex(r"\s+([,.;:!?)\]])"));

fn describe(failure: &FetchError) -> ToolError {
    match failure {
        FetchError::Timeout => error("Wiki API timed out", "TIMEOUT"),
        FetchError::Parse(msg) => err(msg),
        other => error(format!("Wiki API error: {other}"), "API_ERROR"),
    }
}

fn page_url(title: &str) -> String {
    format!("https://wiki.nixos.org/wiki/{}", utf8_percent_encode(&title.replace(' ', "_"), QUOTE))
}

fn is_translation(title: &str) -> bool {
    title.rsplit_once('/').is_some_and(|(_, language)| LANGUAGES.contains(&language.to_lowercase().as_str()))
}

/// Reduce a search snippet to readable text. The API escapes markup quoted from
/// the page, some of it twice. A snippet cut out of the middle of a template has
/// no readable text and yields an empty string.
fn clean_snippet(raw: &str) -> String {
    let mut text = Cow::Borrowed(raw);
    for _ in 0..2 {
        text = Cow::Owned(TRANSLATE_MARKUP.replace_all(&strip_html(&text), " ").into_owned());
    }
    for (pattern, replacement) in WIKITEXT.iter() {
        text = Cow::Owned(pattern.replace_all(&text, *replacement).into_owned());
    }
    let text = collapse(&text);
    let text = SPACE_BEFORE_PUNCT.replace_all(&text, "$1");
    if text.contains('|') && TEMPLATE_PARAMETER.find_iter(&text).count() >= 2 {
        return String::new();
    }
    text.into_owned()
}

/// Search NixOS Wiki via MediaWiki API. Translations and redirects are dropped,
/// so the request asks for spare results. Its generator adds the page info that
/// marks redirects.
pub async fn search_wiki(app: &App, query: &str, limit: i64) -> ToolResult {
    // "home-manager" -> "home manager" finds the "Home Manager" page.
    let normalized = query.replace('-', " ");
    let fetched = (limit * 4).max(limit + 10).min(MAX_FETCH).to_string();
    let params = [
        ("action", "query"),
        ("list", "search"),
        ("srsearch", normalized.as_str()),
        ("srlimit", fetched.as_str()),
        ("generator", "search"),
        ("gsrsearch", normalized.as_str()),
        ("gsrlimit", fetched.as_str()),
        ("prop", "info"),
        ("format", "json"),
        ("utf8", "1"),
    ];
    let request = app.http.get(WIKI_API).query(&params);
    let data = match app.http.send(request, 15).await.and_then(|resp| resp.ok()?.json()) {
        Ok(data) => data,
        Err(failure) => return Err(describe(&failure)),
    };
    let items = data.pointer("/query/search").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    if items.is_empty() {
        return Ok(format!("No wiki articles found matching '{query}'"));
    }
    let pages = data.pointer("/query/pages").and_then(Value::as_object);
    let redirects: HashSet<&str> = pages
        .into_iter()
        .flat_map(|pages| pages.values())
        .filter(|page| page.get("redirect").is_some())
        .map(|page| str_of(page, "title"))
        .collect();
    let is_article = |item: &&Value| {
        let title = str_of(item, "title");
        !redirects.contains(title) && !is_translation(title)
    };
    let mut articles: Vec<&Value> = items.iter().filter(is_article).collect();
    if articles.is_empty() {
        articles = items.iter().collect();
    }
    articles.truncate(limit as usize);
    let mut results = vec![format!("Found {} wiki articles matching '{query}':\n", articles.len())];
    for item in articles {
        let title = str_of(item, "title");
        results.push(format!("* {title}"));
        results.push(format!("  {}", page_url(title)));
        let snippet = clean_snippet(str_of(item, "snippet"));
        if !snippet.is_empty() {
            results.push(format!("  {}", ellipsize(&snippet, 200)));
        }
        let wordcount = item.get("wordcount").and_then(Value::as_i64).unwrap_or(0);
        if wordcount != 0 {
            results.push(format!("  ({} words)", commas(wordcount)));
        }
        results.push(String::new());
    }
    Ok(strip(&results.join("\n")).to_owned())
}

/// Flatten the rendered intro section to plain text, dropping page chrome.
fn wiki_html_to_text(html: &str) -> String {
    let text = fragment_text_without(html, &CHROME_SELECTORS);
    let text = collapse(&TRANSLATE_MARKUP.replace_all(&text, " "));
    SPACE_BEFORE_PUNCT.replace_all(&text, "$1").into_owned()
}

/// Get the intro section of a wiki page as plain text.
///
/// wiki.nixos.org does not install the TextExtracts extension, so `action=parse`
/// on section 0 renders the intro, which is then stripped to text.
pub async fn info_wiki(app: &App, title: &str) -> ToolResult {
    let params = [
        ("action", "parse"),
        ("page", title),
        ("prop", "text"),
        ("section", "0"),
        ("redirects", "1"),
        ("disabletoc", "1"),
        ("disablelimitreport", "1"),
        ("disableeditsection", "1"),
        ("format", "json"),
    ];
    let request = app.http.get(WIKI_API).query(&params);
    let data = match app.http.send(request, 15).await.and_then(|resp| resp.ok()?.json()) {
        Ok(data) => data,
        Err(failure) => return Err(describe(&failure)),
    };
    if let Some(failure) = data.get("error") {
        let code = str_of(failure, "code");
        if NOT_FOUND_CODES.contains(&code) {
            return Err(error(format!("Wiki page '{title}' not found"), "NOT_FOUND"));
        }
        let info = failure.get("info").and_then(Value::as_str).unwrap_or(code);
        return Err(error(format!("Wiki API error: {info}"), "API_ERROR"));
    }
    let parsed = data.get("parse").unwrap_or(&Value::Null);
    let page_title = parsed.get("title").and_then(Value::as_str).unwrap_or(title);
    let extract = wiki_html_to_text(parsed.pointer("/text/*").and_then(Value::as_str).unwrap_or(""));

    let mut results = vec![format!("Wiki: {page_title}"), format!("URL: {}", page_url(page_title)), String::new()];
    if !extract.is_empty() {
        results.push(ellipsize(&extract, EXTRACT_LIMIT));
    }
    Ok(results.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_urls_quote_like_python() {
        assert_eq!(page_url("Home Manager"), "https://wiki.nixos.org/wiki/Home_Manager");
        assert_eq!(page_url("C++/Foo"), "https://wiki.nixos.org/wiki/C%2B%2B%2FFoo");
    }

    #[test]
    fn translations_are_language_subpages() {
        assert!(is_translation("Flakes/zh") && is_translation("NixOS/Install/pt-BR"));
        assert!(!is_translation("Flakes") && !is_translation("Nixpkgs/Overlays") && !is_translation("de"));
    }

    #[test]
    fn snippets_drop_wikitext() {
        for (raw, expected) in [
            (r#"use <span class="searchmatch">flake</span>s &amp;mdash; now"#, "use flakes — now"),
            ("&lt;translate&gt;&lt;!--T:4--&gt; Hi &lt;tvar name=1&gt;x&lt;/tvar&gt;&lt;/translate&gt; .", "Hi x."),
            ("== Setup == See [[Nix (language)|Nix]] and [https://x.dev the docs]", "Setup See Nix and the docs"),
            ("''Note'' {{ic|a {{b}}}} done", "Note done"),
            ("...page|the page]] then [[Other|oth", "...the page then oth"),
            ("...ber=13.8|title=Experimental Features|subsection=xp", ""),
        ] {
            assert_eq!(clean_snippet(raw), expected, "{raw}");
        }
    }

    #[test]
    fn wiki_text_drops_chrome_and_translate_markup() {
        let html = r#"<div class="mw-pt-languages">English</div><p>Hello <sup class="reference">[1]</sup>, wiki
&lt;translate&gt;x&lt;/translate&gt; &lt;!--T:12--&gt; end .</p><div class="box">stub</div>"#;
        assert_eq!(wiki_html_to_text(html), "Hello, wiki x end.");
    }
}
