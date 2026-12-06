//! Nixvim options source.

use crate::App;
use crate::sources::options::{Catalogue, OptionDoc};
use crate::tool_error::{ToolError, ToolResult, error};

fn catalogue(options: &[OptionDoc]) -> Catalogue<'_> {
    let mut catalogue = Catalogue::new(options, "Nixvim");
    catalogue.info_heading = "Nixvim Option";
    catalogue
}

fn api_error(failure: String) -> ToolError {
    error(failure, "API_ERROR")
}

pub async fn search_nixvim(app: &App, query: &str, limit: i64) -> ToolResult {
    let options = app.caches.nixvim_options(&app.http).await.map_err(api_error)?;
    catalogue(&options).search(query, query, limit)
}

pub async fn info_nixvim(app: &App, name: &str) -> ToolResult {
    let options = app.caches.nixvim_options(&app.http).await.map_err(api_error)?;
    catalogue(&options).info(name, name)
}

pub async fn stats_nixvim(app: &App) -> ToolResult {
    let options = app.caches.nixvim_options(&app.http).await.map_err(api_error)?;
    catalogue(&options).stats()
}

pub async fn browse_nixvim(app: &App, prefix: &str, limit: i64) -> ToolResult {
    let options = app.caches.nixvim_options(&app.http).await.map_err(api_error)?;
    catalogue(&options).browse(prefix, limit)
}
