//! Shared lookup and presentation for option catalogues.

use std::cmp::Reverse;

use crate::text::{by_count_then_key, casefold, collapse, commas, ellipsize, score_option_match, strip, tally};
use crate::tool_error::{ToolResult, error};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OptionDoc {
    pub name: String,
    pub r#type: String,
    pub description: String,
    pub default: String,
    pub example: String,
    pub declarations: Vec<String>,
    pub url: String,
    pub module: &'static str,
}

pub(crate) struct Catalogue<'a> {
    options: &'a [OptionDoc],
    label: &'static str,
    pub(crate) category: fn(&str) -> Option<&str>,
    pub(crate) info_heading: &'static str,
    pub(crate) track: Option<&'static str>,
}

pub(crate) fn root(name: &str) -> &str {
    name.split_once('.').map_or(name, |(root, _)| root)
}

pub(crate) fn prefix_matches(name: &str, folded_prefix: &str) -> bool {
    let name = casefold(name);
    name == folded_prefix || name.strip_prefix(folded_prefix).is_some_and(|suffix| suffix.starts_with('.'))
}

impl<'a> Catalogue<'a> {
    pub(crate) fn new(options: &'a [OptionDoc], label: &'static str) -> Self {
        Self { options, label, category: |name| Some(root(name)), info_heading: "Option", track: None }
    }

    pub(crate) fn search(&self, query: &str, lookup: &str, limit: i64) -> ToolResult {
        let mut matches: Vec<_> = self
            .options
            .iter()
            .filter_map(|option| {
                let score = score_option_match(&option.name, &option.description, lookup);
                (score > 0).then(|| (Reverse(score), casefold(&option.name), option))
            })
            .collect();
        matches.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        matches.truncate(limit as usize);
        let label = self.label;
        if matches.is_empty() {
            return Ok(format!("No {label} options found matching '{query}'"));
        }
        let title = format!("Found {} {label} options matching '{query}':", matches.len());
        Ok(format_list(title, matches.into_iter().map(|(_, _, option)| option), true))
    }

    pub(crate) fn info(&self, name: &str, lookup: &str) -> ToolResult {
        let key = casefold(lookup);
        let exact = self.options.iter().find(|option| option.name == lookup);
        if let Some(option) = exact.or_else(|| self.options.iter().find(|option| casefold(&option.name) == key)) {
            return Ok(self.format_info(option));
        }
        let mut similar: Vec<_> = self
            .options
            .iter()
            .filter_map(|option| {
                let folded = casefold(&option.name);
                folded.contains(&key).then_some((folded, option.name.as_str()))
            })
            .collect();
        similar.sort_unstable();
        let similar: Vec<_> = similar.into_iter().take(5).map(|(_, name)| name).collect();
        let mut message = format!("Option '{name}' not found");
        if !similar.is_empty() {
            message.push_str(&format!(". Similar: {}", similar.join(", ")));
        }
        Err(error(message, "NOT_FOUND"))
    }

    fn format_info(&self, option: &OptionDoc) -> String {
        let mut lines = vec![format!("{}: {}", self.info_heading, option.name)];
        for (label, value) in [
            ("Module", option.module),
            ("Type", &option.r#type),
            ("Description", &option.description),
            ("Default", &option.default),
            ("Example", &option.example),
        ] {
            if !value.is_empty() {
                lines.push(format!("{label}: {value}"));
            }
        }
        lines.extend(option.declarations.iter().map(|value| format!("Declared in: {value}")));
        if !option.url.is_empty() {
            lines.push(format!("Documentation: {}", option.url));
        }
        lines.join("\n")
    }

    fn categories(&self) -> Vec<(String, i64)> {
        by_count_then_key(tally(self.options.iter().filter_map(|option| (self.category)(&option.name))))
    }

    pub(crate) fn stats(&self) -> ToolResult {
        let categories = self.categories();
        let mut lines = vec![format!("{} Statistics:", self.label)];
        if let Some(track) = self.track {
            lines.push(format!("* Documentation track: {track}"));
        }
        lines.push(format!("* Total options: {}", commas(self.options.len() as i64)));
        for (module, count) in tally(self.options.iter().map(|option| option.module).filter(|name| !name.is_empty())) {
            lines.push(format!("* {module}: {} options", commas(count)));
        }
        lines.push(format!("* Categories: {}", categories.len()));
        lines.push("* Top categories:".to_owned());
        lines.extend(categories.into_iter().take(5).map(|(name, count)| format!("  - {name}: {}", commas(count))));
        Ok(lines.join("\n"))
    }

    pub(crate) fn browse(&self, prefix: &str, limit: i64) -> ToolResult {
        let label = self.label;
        let prefix = strip(prefix).trim_end_matches('.');
        let limit = limit as usize;
        if prefix.is_empty() {
            let categories = self.categories();
            let mut lines = vec![format!("{label} categories ({} total):\n", categories.len())];
            let remaining = categories.len().saturating_sub(limit);
            lines.extend(categories.into_iter().take(limit).map(|(name, count)| format!("* {name} ({count} options)")));
            if remaining > 0 {
                lines.push(format!("... and {remaining} more categories"));
            }
            return Ok(lines.join("\n"));
        }
        let folded = casefold(prefix);
        let mut matches: Vec<_> = self.options.iter().filter(|option| prefix_matches(&option.name, &folded)).collect();
        if matches.is_empty() {
            return Ok(format!("No {label} options found with prefix '{prefix}'"));
        }
        matches.sort_by_cached_key(|option| casefold(&option.name));
        let mut result = format_list(
            format!("{label} options with prefix '{prefix}' ({} found):", commas(matches.len() as i64)),
            matches.iter().copied().take(limit),
            false,
        );
        let remaining = matches.len().saturating_sub(limit);
        if remaining > 0 {
            result.push_str(&format!("\n\n... and {} more options", commas(remaining as i64)));
        }
        Ok(result)
    }
}

fn format_list<'a>(title: String, options: impl Iterator<Item = &'a OptionDoc>, show_default: bool) -> String {
    let mut lines = vec![title];
    for option in options {
        lines.push(String::new());
        if option.module.is_empty() {
            lines.push(format!("* {}", option.name));
        } else {
            lines.push(format!("* {} ({})", option.name, option.module));
        }
        if !option.r#type.is_empty() {
            lines.push(format!("  Type: {}", option.r#type));
        }
        if show_default && !option.default.is_empty() {
            lines.push(format!("  Default: {}", ellipsize(&collapse(&option.default), 120)));
        }
        if !option.description.is_empty() {
            lines.push(format!("  {}", ellipsize(&collapse(&option.description), 200)));
        }
    }
    lines.join("\n")
}
