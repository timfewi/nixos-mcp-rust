//! Noogle source (noogle.dev - Nix function API search).

use crate::App;
use crate::caches::NoogleDoc;
use crate::sources::options::prefix_matches;
use crate::text::{by_count, by_count_then_key, casefold, collapse, commas, ellipsize, strip, tally};
use crate::tool_error::{ToolError, ToolResult, error};

const DEFINITION_LIMIT: usize = 2500;

fn api_error(failure: String) -> ToolError {
    error(failure, "API_ERROR")
}

fn score(doc: &NoogleDoc, query: &str) -> i32 {
    let path = casefold(&doc.path);
    if path == query {
        100
    } else if path.rsplit('.').next() == Some(query) {
        // Exact function name: `map` must outrank `concatMap`.
        80
    } else if path.contains(query) {
        if path.ends_with(query) { 50 } else { 30 }
    } else if doc.aliases.iter().any(|alias| casefold(alias).contains(query)) {
        40
    } else if casefold(&doc.description).contains(query) {
        10
    } else {
        0
    }
}

/// Search Noogle functions by name, path, or documentation content.
pub async fn search_noogle(app: &App, query: &str, limit: i64) -> ToolResult {
    let docs = app.caches.noogle(&app.http).await.map_err(api_error)?;
    let query_folded = casefold(query);
    let mut matches: Vec<(i32, &NoogleDoc)> =
        docs.iter().map(|doc| (score(doc, &query_folded), doc)).filter(|(score, _)| *score > 0).collect();
    if matches.is_empty() {
        return Ok(format!("No Noogle functions found matching '{query}'"));
    }
    matches.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| casefold(&a.1.path).cmp(&casefold(&b.1.path))));
    matches.truncate(limit as usize);

    let mut results = vec![format!("Found {} Noogle functions matching '{query}':\n", matches.len())];
    for (_, doc) in matches {
        results.push(format!("* {}", doc.path));
        if !doc.signature.is_empty() {
            results.push(format!("  Type: {}", ellipsize(&doc.signature, 100)));
        }
        if !doc.description.is_empty() {
            results.push(format!("  {}", ellipsize(&collapse(&doc.description), 200)));
        }
        if !doc.aliases.is_empty() {
            results.push(format!("  Aliases: {}", doc.aliases[..doc.aliases.len().min(3)].join(", ")));
        }
        results.push(String::new());
    }
    Ok(strip(&results.join("\n")).to_owned())
}

/// Prefer the document whose canonical path is the queried name, then one that
/// lists it as an alias. Alias groups can be large, and the first document in
/// index order is not the one the user asked about.
fn find_doc<'a>(docs: &'a [NoogleDoc], name_folded: &str) -> (Option<&'a NoogleDoc>, Vec<&'a str>) {
    let mut alias_match = None;
    let mut partial = Vec::new();
    for doc in docs {
        let path = casefold(&doc.path);
        if path == name_folded {
            return (Some(doc), partial);
        }
        if alias_match.is_none() && doc.aliases.iter().any(|alias| casefold(alias) == name_folded) {
            alias_match = Some(doc);
        } else if path.contains(name_folded) {
            partial.push(doc.path.as_str());
        }
    }
    (alias_match, partial)
}

/// Get detailed info for a specific Noogle function.
pub async fn info_noogle(app: &App, name: &str) -> ToolResult {
    let docs = app.caches.noogle(&app.http).await.map_err(api_error)?;
    let (found, partial) = find_doc(&docs, &casefold(name));
    let Some(doc) = found else {
        if partial.is_empty() {
            return Err(error(format!("Noogle function '{name}' not found"), "NOT_FOUND"));
        }
        let suggestions = partial[..partial.len().min(5)].join(", ");
        return Err(error(format!("Function '{name}' not found. Similar: {suggestions}"), "NOT_FOUND"));
    };

    let mut results = vec![format!("Noogle Function: {}", doc.path)];
    if !doc.signature.is_empty() {
        results.push(format!("Type: {}", doc.signature));
    }
    results.push(format!("Path: {}", doc.path));
    if !doc.aliases.is_empty() {
        results.push(format!("Aliases: {}", doc.aliases.join(", ")));
    }
    if let Some((arity, args)) = &doc.primop {
        results.push(if args.is_empty() {
            format!("Primop: Yes (arity: {arity})")
        } else {
            format!("Primop: Yes (arity: {arity}, args: {})", args.join(", "))
        });
    }
    results.push(String::new());
    if !doc.description.is_empty() {
        results.push("Description:".to_owned());
        results.push(doc.description.clone());
        results.push(String::new());
    }
    if !doc.example.is_empty() {
        results.push("Example:".to_owned());
        results.push(ellipsize(&doc.example, 500));
        results.push(String::new());
    }
    if !doc.definition.is_empty() {
        results.push("Definition:".to_owned());
        results.push(ellipsize(&doc.definition, DEFINITION_LIMIT));
        results.push(String::new());
    }
    if !doc.position_file.is_empty() {
        results.push(match &doc.position_line {
            Some(line) => format!("Source: {}:{line}", doc.position_file),
            None => format!("Source: {}", doc.position_file),
        });
    }
    Ok(strip(&results.join("\n")).to_owned())
}

/// `lib.strings.concat` -> `lib.strings`, `builtins.map` -> `builtins`; dot-less
/// paths are their own category.
fn category(path: &str) -> &str {
    let mut dots = path.match_indices('.').map(|(end, _)| end);
    let first = dots.next();
    dots.next().or(first).map_or(path, |end| &path[..end])
}

fn categories(docs: &[NoogleDoc]) -> Vec<(String, i64)> {
    tally(docs.iter().map(|doc| category(&doc.path)))
}

/// Get Noogle statistics.
pub async fn stats_noogle(app: &App) -> ToolResult {
    let docs = app.caches.noogle(&app.http).await.map_err(api_error)?;
    let counts = categories(&docs);
    let with_signatures = docs.iter().filter(|doc| !doc.signature.is_empty()).count();
    let with_docs = docs.iter().filter(|doc| !doc.description.is_empty()).count();
    let mut results = vec![
        "Noogle Statistics:".to_owned(),
        format!("* Total functions: {}", commas(docs.len() as i64)),
        format!("* With type signatures: {}", commas(with_signatures as i64)),
        format!("* With documentation: {}", commas(with_docs as i64)),
        format!("* Categories: {}", counts.len()),
        "* Top categories:".to_owned(),
    ];
    for (cat, count) in by_count(counts).into_iter().take(10) {
        results.push(format!("  - {cat}: {count}"));
    }
    results.push(String::new());
    results.push("Data source: noogle.dev (updated daily)".to_owned());
    Ok(results.join("\n"))
}

/// Browse Noogle functions by prefix, or list categories if no prefix.
pub async fn browse_noogle(app: &App, prefix: &str, limit: i64) -> ToolResult {
    let docs = app.caches.noogle(&app.http).await.map_err(api_error)?;
    Ok(browse(&docs, prefix, limit as usize))
}

fn browse(docs: &[NoogleDoc], prefix: &str, limit: usize) -> String {
    let prefix = strip(prefix).trim_end_matches('.');
    if prefix.is_empty() {
        let counts = categories(docs);
        let mut results = vec![format!("Noogle function categories ({} total):\n", counts.len())];
        let remaining = counts.len().saturating_sub(limit);
        for (cat, count) in by_count_then_key(counts).into_iter().take(limit) {
            results.push(format!("* {cat} ({count} functions)"));
        }
        if remaining > 0 {
            results.push(format!("... and {remaining} more categories"));
        }
        return results.join("\n");
    }
    let folded = casefold(prefix);
    let mut matches: Vec<_> = docs.iter().filter(|doc| prefix_matches(&doc.path, &folded)).collect();
    if matches.is_empty() {
        return format!("No Noogle functions found with prefix '{prefix}'");
    }
    matches.sort_by_cached_key(|doc| casefold(&doc.path));
    let mut results = vec![format!("Noogle functions with prefix '{prefix}' ({} found):\n", matches.len())];
    for doc in matches.iter().take(limit) {
        results.push(format!("* {}", doc.path));
        if !doc.signature.is_empty() {
            results.push(format!("  Type: {}", ellipsize(&doc.signature, 80)));
        }
        if !doc.description.is_empty() {
            results.push(format!("  {}", ellipsize(&collapse(&doc.description), 150)));
        }
        results.push(String::new());
    }
    let remaining = matches.len().saturating_sub(limit);
    if remaining > 0 {
        results.push(format!("... and {remaining} more functions"));
    }
    strip(&results.join("\n")).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(path: &str) -> NoogleDoc {
        NoogleDoc { path: path.to_owned(), ..NoogleDoc::default() }
    }

    #[test]
    fn exact_function_name_outranks_substring() {
        assert_eq!(score(&doc("lib.lists.map"), "map"), 80);
        assert_eq!(score(&doc("lib.lists.concatmap"), "map"), 50);
        assert_eq!(score(&doc("lib.mapattrs"), "map"), 30);
        assert_eq!(score(&doc("map"), "map"), 100);
    }

    #[test]
    fn exact_path_beats_alias() {
        let mut aliased = doc("lib.trivial.id");
        aliased.aliases = vec!["id".to_owned()];
        let docs = vec![aliased, doc("id")];
        assert_eq!(find_doc(&docs, "id").0.map(|d| d.path.as_str()), Some("id"));
    }

    #[test]
    fn browse_folds_names_and_limits_results() {
        let docs = [doc("lib.Straße.first"), doc("lib.Straße.second"), doc("lib.Straßenbahn.other")];
        let text = browse(&docs, "LIB.STRASSE.", 1);
        assert!(text.contains("(2 found)"), "{text}");
        assert!(text.contains("* lib.Straße.first") && !text.contains("lib.Straße.second"), "{text}");
        assert!(text.ends_with("... and 1 more functions"), "{text}");
    }

    #[test]
    fn categories_name_the_enclosing_module() {
        assert_eq!(category("lib.strings.concat"), "lib.strings");
        assert_eq!(category("pkgs.a.b.c"), "pkgs.a");
        assert_eq!(category("lib.id"), "lib");
        assert_eq!(category("map"), "map");
    }
}
