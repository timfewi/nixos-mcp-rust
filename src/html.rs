//! HTML text extraction and option catalogue parsing.

use std::collections::HashSet;
use std::sync::LazyLock;

use scraper::node::Node;
use scraper::{ElementRef, Html, Selector};

use crate::sources::options::OptionDoc;
use crate::text::{collapse, strip, words};

pub fn selector(css: &str) -> Selector {
    #[allow(clippy::expect_used)]
    Selector::parse(css).expect("static CSS selector is valid")
}

fn collect(element: ElementRef<'_>, skip: &HashSet<ego_tree::NodeId>, out: &mut Vec<String>) {
    for child in element.children() {
        if skip.contains(&child.id()) {
            continue;
        }
        match child.value() {
            Node::Text(text) => out.push(text.to_string()),
            Node::Element(el) if matches!(el.name(), "script" | "style" | "template") => {}
            Node::Element(_) => {
                if let Some(child) = ElementRef::wrap(child) {
                    collect(child, skip, out);
                }
            }
            _ => {}
        }
    }
}

fn pieces(element: ElementRef<'_>, skip: &HashSet<ego_tree::NodeId>) -> Vec<String> {
    let mut out = Vec::new();
    collect(element, skip, &mut out);
    out
}

/// BeautifulSoup `get_text(sep, strip=...)`.
pub fn get_text(element: ElementRef<'_>, separator: &str, strip_nodes: bool) -> String {
    let parts = pieces(element, &HashSet::new());
    if strip_nodes {
        let kept: Vec<&str> = parts.iter().map(|part| strip(part)).filter(|part| !part.is_empty()).collect();
        kept.join(separator)
    } else {
        parts.join(separator)
    }
}

/// Text of a fragment with every `selectors` match removed, joined by spaces.
pub fn fragment_text_without(html: &str, selectors: &[&str]) -> String {
    let doc = Html::parse_fragment(html);
    let mut skip = HashSet::new();
    for css in selectors {
        skip.extend(doc.select(&selector(css)).map(|el| el.id()));
    }
    pieces(doc.root_element(), &skip).join(" ")
}

/// Elements that separate words even without whitespace in the markup.
fn is_block(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "br"
            | "caption"
            | "dd"
            | "details"
            | "div"
            | "dl"
            | "dt"
            | "figcaption"
            | "figure"
            | "footer"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hr"
            | "li"
            | "main"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "summary"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "tr"
            | "ul"
    )
}

fn plain_text(element: ElementRef<'_>, out: &mut String) {
    for child in element.children() {
        match child.value() {
            Node::Text(text) => out.push_str(text),
            Node::Element(el) if matches!(el.name(), "script" | "style" | "template") => out.push(' '),
            Node::Element(el) => {
                let block = is_block(el.name());
                if block {
                    out.push(' ');
                }
                if let Some(child) = ElementRef::wrap(child) {
                    plain_text(child, out);
                }
                if block {
                    out.push(' ');
                }
            }
            _ => {}
        }
    }
}

fn prose(element: ElementRef<'_>) -> String {
    let mut text = String::new();
    plain_text(element, &mut text);
    collapse(&text)
}

/// Text of a code block. Highlighters mark line breaks with `<br>` and indent
/// with non-breaking spaces.
fn code_text(element: ElementRef<'_>) -> String {
    fn walk(element: ElementRef<'_>, out: &mut String) {
        for child in element.children() {
            match child.value() {
                Node::Text(text) => out.push_str(text),
                Node::Element(el) if el.name() == "br" => out.push('\n'),
                Node::Element(_) => {
                    if let Some(child) = ElementRef::wrap(child) {
                        walk(child, out);
                    }
                }
                _ => {}
            }
        }
    }
    let mut text = String::new();
    walk(element, &mut text);
    let text = text.replace('\u{a0}', " ");
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    strip(&lines.join("\n")).to_owned()
}

/// Prose with embedded code blocks: prose is collapsed, code keeps its lines.
pub(crate) fn rich_text(element: ElementRef<'_>) -> String {
    fn flush(prose: &mut String, parts: &mut Vec<String>) {
        let text = collapse(prose);
        if !text.is_empty() {
            parts.push(text);
        }
        prose.clear();
    }
    fn walk(element: ElementRef<'_>, prose: &mut String, parts: &mut Vec<String>) {
        for child in element.children() {
            match child.value() {
                Node::Text(text) => prose.push_str(text),
                Node::Element(el) if matches!(el.name(), "script" | "style" | "template") => {}
                Node::Element(el) => {
                    let Some(child) = ElementRef::wrap(child) else { continue };
                    if el.name() == "pre" {
                        flush(prose, parts);
                        parts.push(code_text(child));
                    } else if is_block(el.name()) {
                        prose.push(' ');
                        walk(child, prose, parts);
                        prose.push(' ');
                    } else {
                        walk(child, prose, parts);
                    }
                }
                _ => {}
            }
        }
    }
    let (mut prose, mut parts) = (String::new(), Vec::new());
    walk(element, &mut prose, &mut parts);
    flush(&mut prose, &mut parts);
    parts.join("\n")
}

/// Strip HTML tags and clean up text for plain text output.
pub fn strip_html(html: &str) -> String {
    if !html.contains(['<', '&']) {
        return collapse(html);
    }
    prose(Html::parse_fragment(html).root_element())
}

static OPT_HEADING: LazyLock<Selector> = LazyLock::new(|| selector(r#"h2[id^="opt-"]"#));
static HEADER_ANCHOR: LazyLock<Selector> = LazyLock::new(|| selector("a.header"));
static DT: LazyLock<Selector> = LazyLock::new(|| selector("dt"));
static TERM: LazyLock<Selector> = LazyLock::new(|| selector("span.term"));
static ANCHOR_ID: LazyLock<Selector> = LazyLock::new(|| selector("a[id]"));
static LINKS: LazyLock<Selector> = LazyLock::new(|| selector("a[href]"));
static PRE: LazyLock<Selector> = LazyLock::new(|| selector("pre"));

#[derive(Clone, Copy)]
enum Section {
    Description,
    Type,
    Default,
    Example,
    Declarations,
}

const METADATA: [(&str, Section); 4] = [
    ("Type:", Section::Type),
    ("Default:", Section::Default),
    ("Example:", Section::Example),
    ("Declared by:", Section::Declarations),
];

fn append_block(field: &mut String, value: &str) {
    if value.is_empty() {
        return;
    }
    if !field.is_empty() {
        field.push('\n');
    }
    field.push_str(value);
}

fn declarations(block: ElementRef<'_>, url: &str, fallback: &str) -> Vec<String> {
    let base = reqwest::Url::parse(url).ok();
    let mut values: Vec<_> = block
        .select(&LINKS)
        .filter_map(|link| {
            let href = link.attr("href")?;
            let link = reqwest::Url::parse(href).ok().or_else(|| base.as_ref()?.join(href).ok())?;
            matches!(link.scheme(), "http" | "https").then(|| link.to_string())
        })
        .collect();
    if values.is_empty() && !fallback.is_empty() {
        values.push(fallback.to_owned());
    }
    values
}

pub(crate) fn value_text(block: ElementRef<'_>) -> String {
    let tag = block.value().name();
    if matches!(tag, "pre" | "programlisting") {
        return code_text(block);
    }
    if let Some(pre) = block.select(&PRE).next() {
        return code_text(pre);
    }
    prose(block)
}

fn read_blocks<'a>(name: String, blocks: impl Iterator<Item = ElementRef<'a>>, url: &str) -> OptionDoc {
    let mut option = OptionDoc { name, ..OptionDoc::default() };
    let mut section = Section::Description;
    for block in blocks {
        let tag = block.value().name();
        let full_text = prose(block);
        let label = if matches!(tag, "p" | "div" | "span") {
            METADATA.iter().find(|(label, _)| full_text.starts_with(label))
        } else {
            None
        };
        let value = if let Some((label, next)) = label {
            section = *next;
            if let Some(pre) = block.select(&PRE).next() {
                value_text(pre)
            } else {
                strip(full_text.strip_prefix(label).unwrap_or(&full_text)).to_owned()
            }
        } else if matches!(tag, "pre" | "programlisting") || block.select(&PRE).next().is_some() {
            value_text(block)
        } else {
            full_text
        };
        match section {
            Section::Description => append_block(&mut option.description, &value),
            Section::Type => append_block(&mut option.r#type, &value),
            Section::Default => append_block(&mut option.default, &value),
            Section::Example => append_block(&mut option.example, &value),
            Section::Declarations => option.declarations.extend(declarations(block, url, &value)),
        }
    }
    option
}

/// mdBook reads `__config__` and `_name_` in an option path as emphasis.
/// Restore the underscores the rendered heading lost.
pub(crate) fn option_name(heading: ElementRef<'_>) -> String {
    fn walk(element: ElementRef<'_>, out: &mut String) {
        for child in element.children() {
            if let Node::Text(text) = child.value() {
                out.push_str(strip(text));
            } else if let Some(child) = ElementRef::wrap(child) {
                let marker = match child.value().name() {
                    "strong" => "__",
                    "em" => "_",
                    _ => "",
                };
                out.push_str(marker);
                walk(child, out);
                out.push_str(marker);
            }
        }
    }
    let mut name = String::new();
    walk(heading.select(&HEADER_ANCHOR).next().unwrap_or(heading), &mut name);
    name
}

/// Read an mdBook option's blocks up to the next top-level section.
pub(crate) fn heading_option(heading: ElementRef<'_>, name: String, url: &str) -> OptionDoc {
    let blocks = heading
        .next_siblings()
        .filter_map(ElementRef::wrap)
        .take_while(|block| !matches!(block.value().name(), "h1" | "h2"));
    read_blocks(name, blocks, url)
}

fn dt_name(dt: ElementRef<'_>, url: &str) -> String {
    if let Some(term) = dt.select(&TERM).next() {
        return get_text(term, "", true);
    }
    if url.contains("home-manager")
        && let Some(id) = dt.select(&ANCHOR_ID).next().and_then(|anchor| anchor.attr("id"))
        && let Some(name) = id.strip_prefix("opt-")
    {
        return name.replace("_name_", "<name>");
    }
    get_text(dt, "", true)
}

/// Parse a full mdBook (Home Manager) or DocBook (nix-darwin) catalogue.
pub fn parse_options(html: &str, url: &str) -> Vec<OptionDoc> {
    let doc = Html::parse_document(html);
    if doc.select(&OPT_HEADING).next().is_some() {
        return doc
            .select(&OPT_HEADING)
            .filter_map(|heading| {
                let name = option_name(heading);
                (!name.is_empty()).then(|| heading_option(heading, name, url))
            })
            .collect();
    }
    doc.select(&DT)
        .filter_map(|dt| {
            let name = dt_name(dt, url);
            if name.is_empty() || (!name.contains('.') && words(&name).count() > 1) {
                return None;
            }
            let dd = dt.next_siblings().find_map(ElementRef::wrap)?;
            if dd.value().name() != "dd" {
                return None;
            }
            let mut blocks = dd.children().filter_map(ElementRef::wrap).peekable();
            if blocks.peek().is_none() {
                return Some(OptionDoc { name, description: prose(dd), ..OptionDoc::default() });
            }
            Some(read_blocks(name, blocks, url))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_html_collapses_whitespace_and_tags() {
        assert_eq!(strip_html(""), "");
        assert_eq!(strip_html("<p>Hello   <b>world</b>!</p><p>Next.</p>"), "Hello world! Next.");
        assert_eq!(strip_html("a &amp; b"), "a & b");
        assert_eq!(strip_html("plain   text"), "plain text");
    }

    #[test]
    fn text_skips_scripts_styles_and_comments() {
        assert_eq!(strip_html("<p>a<script>x()</script><style>p{}</style><!-- c -->b</p>"), "a b");
    }

    #[test]
    fn mdbook_parses_description_and_type() {
        let html = r##"<main><h2 id="opt-programs.git.enable"><a class="header" href="#x">programs.git.enable</a></h2>
<p>Whether to enable <em>Git</em>.</p>
<p><em>Type:</em> boolean</p>
<p><em>Default:</em> false</p>
<p><em>Example:</em></p><pre><code>{
  enable = true;
}</code></pre>
<p><em>Declared by:</em></p><ul><li><a href="https://example.org/options.nix">options.nix</a></li></ul>
<h2 id="opt-b"><a class="header" href="#y">b.c</a></h2><p>Next.</p></main>"##;
        let options = parse_options(html, "https://example.org/print.html");
        assert_eq!(options.len(), 2);
        assert_eq!(options[0].name, "programs.git.enable");
        assert_eq!(options[0].description, "Whether to enable Git.");
        assert_eq!(options[0].r#type, "boolean");
        assert_eq!(options[0].default, "false");
        assert_eq!(options[0].example, "{\n  enable = true;\n}");
        assert_eq!(options[0].declarations, ["https://example.org/options.nix"]);
        assert_eq!(options[1].description, "Next.");
    }

    #[test]
    fn mdbook_names_keep_underscores_read_as_emphasis() {
        let html = r##"<h2 id="opt-a.settings.__config__.newver"><a class="header" href="#x">a.settings.<strong>config</strong>.newver</a></h2>
<h2 id="opt-b._x_"><a class="header" href="#y">b.<em>x</em></a></h2>
<h2 id="opt-c._name_.d"><a class="header" href="#z">c.&lt;name&gt;.d</a></h2>"##;
        let names: Vec<_> = parse_options(html, "u").into_iter().map(|option| option.name).collect();
        assert_eq!(names, ["a.settings.__config__.newver", "b._x_", "c.<name>.d"]);
    }

    #[test]
    fn rich_text_separates_prose_from_highlighted_code() {
        let html = "<div><p>Use <code>nil</code>.</p><pre><code><span>{</span><br>&nbsp;&nbsp;a&nbsp;=&nbsp;1;  <br>}</code></pre><p>Or\nnixd.</p></div>";
        let doc = Html::parse_fragment(html);
        assert_eq!(rich_text(doc.root_element()), "Use nil.\n{\n  a = 1;\n}\nOr nixd.");
    }

    #[test]
    fn table_cells_and_headings_do_not_join_words() {
        assert_eq!(strip_html("<h3>Title</h3>Text<table><tr><td>a</td><td>b</td></tr></table>"), "Title Text a b");
    }

    #[test]
    fn docbook_parses_definition_lists() {
        let html = r#"<dl><dt><span class="term"><code>system.defaults.dock.autohide</code></span></dt>
<dd><p>Whether to hide the <em>dock</em>.</p><p>Another paragraph.</p>
<p><span class="emphasis"><em>Type:</em></span> null or boolean</p>
<p><span class="emphasis"><em>Default:</em></span> <code>null</code></p>
<p><span class="emphasis"><em>Example:</em></span></p><pre><code>true</code></pre>
<p><em>Declared by:</em></p><ul><li><a href="../dock.nix">dock.nix</a></li></ul></dd>
<dt>Not an option name</dt><dd><p>skip</p></dd></dl>"#;
        let options = parse_options(html, "https://example.org/manual/index.html");
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].name, "system.defaults.dock.autohide");
        assert_eq!(options[0].description, "Whether to hide the dock.\nAnother paragraph.");
        assert_eq!(options[0].r#type, "null or boolean");
        assert_eq!(options[0].default, "null");
        assert_eq!(options[0].example, "true");
        assert_eq!(options[0].declarations, ["https://example.org/dock.nix"]);
    }

    #[test]
    fn descriptions_are_not_truncated() {
        let body = "x".repeat(300);
        let html = format!(r#"<h2 id="opt-a"><a class="header">a.b</a></h2><p>{body}</p>"#);
        assert_eq!(parse_options(&html, "u")[0].description, body);
    }
}
