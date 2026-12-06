use std::sync::LazyLock;

use scraper::{Html, Selector};
use tokio::sync::OnceCell;

use crate::App;
use crate::html::{heading_option, option_name, selector};
use crate::http::Http;
use crate::sources::options::{Catalogue, OptionDoc};
use crate::tool_error::{ToolError, ToolResult, error};

static OPTION_HEADINGS: LazyLock<Selector> = LazyLock::new(|| selector("main > h2[id]"));

#[derive(Clone, Copy)]
pub enum ModuleSource {
    Microvm,
    FlakeParts,
}

impl ModuleSource {
    fn label(self) -> &'static str {
        match self {
            Self::Microvm => "MicroVM.nix",
            Self::FlakeParts => "flake-parts core",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModulePage {
    MicrovmHost,
    MicrovmGuest,
    FlakePartsCore,
}

impl ModulePage {
    fn url(self) -> &'static str {
        match self {
            Self::MicrovmHost => "https://microvm-nix.github.io/microvm.nix/host-options.html",
            Self::MicrovmGuest => "https://microvm-nix.github.io/microvm.nix/microvm-options.html",
            Self::FlakePartsCore => "https://flake.parts/options/flake-parts.html",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::MicrovmHost => "MicroVM.nix host",
            Self::MicrovmGuest => "MicroVM.nix guest",
            Self::FlakePartsCore => "flake-parts core",
        }
    }
}

fn parse_catalogue(html: &str, page: ModulePage) -> Vec<OptionDoc> {
    Html::parse_document(html)
        .select(&OPTION_HEADINGS)
        .filter_map(|heading| {
            let name = option_name(heading);
            let anchor = heading.attr("id")?;
            let is_option = match page {
                ModulePage::MicrovmHost | ModulePage::MicrovmGuest => name.starts_with("microvm."),
                ModulePage::FlakePartsCore => anchor.starts_with("opt-"),
            };
            if name.is_empty() || !is_option {
                return None;
            }
            let mut option = heading_option(heading, name, page.url());
            option.module = page.label();
            option.url = format!("{}#{anchor}", page.url());
            Some(option)
        })
        .collect()
}

async fn fetch_catalogue(http: &Http, page: ModulePage) -> Result<Vec<OptionDoc>, ToolError> {
    let response = http.send(http.get(page.url()), 30).await.and_then(|response| response.ok());
    let response = response
        .map_err(|failure| error(format!("Failed to fetch {} options: {failure}", page.label()), "API_ERROR"))?;
    let options = tokio::task::spawn_blocking(move || parse_catalogue(&response.text(), page))
        .await
        .map_err(|failure| error(format!("Failed to parse {} options: {failure}", page.label()), "API_ERROR"))?;
    if options.is_empty() {
        return Err(error(
            format!("Failed to parse {} options: no options found at {}", page.label(), page.url()),
            "API_ERROR",
        ));
    }
    Ok(options)
}

#[derive(Default)]
pub(crate) struct ModuleOptionsCache {
    microvm: OnceCell<Vec<OptionDoc>>,
    flake_parts: OnceCell<Vec<OptionDoc>>,
}

impl ModuleOptionsCache {
    async fn load(&self, http: &Http, source: ModuleSource) -> Result<&[OptionDoc], ToolError> {
        let cell = match source {
            ModuleSource::Microvm => &self.microvm,
            ModuleSource::FlakeParts => &self.flake_parts,
        };
        cell.get_or_try_init(|| async {
            let options = match source {
                ModuleSource::Microvm => {
                    let (mut host, guest) = tokio::try_join!(
                        fetch_catalogue(http, ModulePage::MicrovmHost),
                        fetch_catalogue(http, ModulePage::MicrovmGuest),
                    )?;
                    host.extend(guest);
                    host
                }
                ModuleSource::FlakeParts => fetch_catalogue(http, ModulePage::FlakePartsCore).await?,
            };
            Ok(options)
        })
        .await
        .map(Vec::as_slice)
    }
}

pub async fn search(app: &App, source: ModuleSource, query: &str, limit: i64) -> ToolResult {
    let options = app.caches.module_options.load(&app.http, source).await?;
    Catalogue::new(options, source.label()).search(query, query, limit)
}

pub async fn info(app: &App, source: ModuleSource, name: &str) -> ToolResult {
    let options = app.caches.module_options.load(&app.http, source).await?;
    Catalogue::new(options, source.label()).info(name, name)
}

pub async fn stats(app: &App, source: ModuleSource) -> ToolResult {
    let options = app.caches.module_options.load(&app.http, source).await?;
    Catalogue::new(options, source.label()).stats()
}

pub async fn browse(app: &App, source: ModuleSource, prefix: &str, limit: i64) -> ToolResult {
    let options = app.caches.module_options.load(&app.http, source).await?;
    Catalogue::new(options, source.label()).browse(prefix, limit)
}
