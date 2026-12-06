//! NVF options source.
//!
//! NVF publishes its catalogue under `vim.*`. The NixOS and Home Manager modules
//! wrap it under `programs.nvf.settings.vim.*`, and callers may also use the
//! shorter `programs.nvf.vim.*`; every wrapper normalizes to the canonical
//! `vim.*` form before lookup or prefix browsing.

use crate::App;
use crate::sources::options::{Catalogue, OptionDoc, root};
use crate::text::strip;
use crate::tool_error::{ToolError, ToolResult, error};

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
    fn categories_use_two_components_under_vim() {
        assert_eq!(category("vim.languages.nix.enable"), Some("vim.languages"));
        assert_eq!(category("vim"), Some("vim"));
        assert_eq!(category("other.thing"), Some("other"));
    }
}
