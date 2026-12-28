//! Checks against the real upstream services. Run them with `just live`.
//!
//! Fixtures cannot notice that a site changed its layout. These tests ask every
//! source for something that is certain to exist and for a plausible catalogue
//! size, so a parser that silently loses most entries fails.

#![allow(clippy::unwrap_used)]

mod common;

use common::call;
use mcp_nixos::App;
use mcp_nixos::http::Http;
use mcp_nixos::server::{NixVersionsParams, nix_versions};
use serde_json::{Value, json};

fn app() -> App {
    App::new(Http::new(None).unwrap())
}

async fn expect(args: Value, needles: &[&str]) -> String {
    let text = call(&app(), args.clone()).await;
    for needle in needles {
        assert!(text.contains(needle), "{args} should mention {needle:?}:\n{text}");
    }
    text
}

/// Read `* <label>: 1,234` from a statistics response.
async fn expect_count(source: &str, label: &str, minimum: u64) {
    let text = expect(json!({"action": "stats", "source": source}), &[]).await;
    let prefix = format!("* {label}: ");
    let count = text.lines().find_map(|line| line.strip_prefix(&prefix)).map(|count| count.replace(',', ""));
    let count: Option<u64> = count.and_then(|count| count.parse().ok());
    assert!(count >= Some(minimum), "{source} should list at least {minimum} {label}:\n{text}");
}

#[tokio::test]
#[ignore = "requires network access"]
async fn channels_are_discovered() {
    let text = expect(json!({"action": "channels"}), &["* unstable -> ", "* stable (current: ", "* beta -> "]).await;
    assert!(!text.to_lowercase().contains("fallback"), "channel discovery failed:\n{text}");
}

#[tokio::test]
#[ignore = "requires network access"]
async fn nixos_packages_and_programs() {
    expect(json!({"action": "info", "query": "ripgrep"}), &["Attribute: ripgrep\n", "Version: "]).await;
    expect(json!({"action": "search", "query": "rg", "type": "programs"}), &["* rg (provided by ripgrep)"]).await;
    expect_count("nixos", "Packages", 80_000).await;
}

#[tokio::test]
#[ignore = "requires network access"]
async fn nixos_options_rank_the_module_first() {
    for (query, expected) in [("nginx", "* services.nginx."), ("docker", "* virtualisation.docker.")] {
        let text = expect(json!({"action": "search", "query": query, "type": "options", "limit": 5}), &[]).await;
        let first = text.lines().find(|line| line.starts_with("* ")).unwrap_or_default();
        assert!(first.starts_with(expected), "{query} should list {expected} first:\n{text}");
    }
    expect_count("nixos", "Options", 15_000).await;
}

#[tokio::test]
#[ignore = "requires network access"]
async fn home_manager_options() {
    expect_count("home-manager", "Total options", 4_000).await;
    let query = json!({"action": "info", "source": "home-manager", "query": "programs.git.enable"});
    expect(query, &["Type: boolean", "Default: ", "Declared in: "]).await;
}

#[tokio::test]
#[ignore = "requires network access"]
async fn darwin_options() {
    expect_count("darwin", "Total options", 800).await;
    let query = json!({"action": "info", "source": "darwin", "query": "system.defaults.dock.autohide"});
    expect(query, &["Type: null or boolean", "Default: ", "Declared in: "]).await;
}

#[tokio::test]
#[ignore = "requires network access"]
async fn nixvim_options() {
    expect_count("nixvim", "Total options", 10_000).await;
}

#[tokio::test]
#[ignore = "requires network access"]
async fn nvf_options() {
    expect_count("nvf", "Total options", 2_000).await;
    let query = json!({"action": "info", "source": "nvf", "query": "vim.lsp.enable"});
    expect(query, &["Type: boolean", "Default: false", "Declared in: "]).await;
}

#[tokio::test]
#[ignore = "requires network access"]
async fn module_documentation() {
    expect_count("microvm", "Total options", 100).await;
    expect_count("flake-parts", "Total options", 20).await;
}

#[tokio::test]
#[ignore = "requires network access"]
async fn noogle_functions() {
    expect_count("noogle", "Total functions", 1_500).await;
    let query = json!({"action": "info", "source": "noogle", "query": "lib.strings.concatMapStrings"});
    expect(query, &["Type: concatMapStrings ::", "Definition:\nconcatMapStrings = ", "Source: lib/strings.nix:"]).await;
}

#[tokio::test]
#[ignore = "requires network access"]
async fn wiki_articles() {
    let text = expect(json!({"action": "search", "source": "wiki", "query": "flakes"}), &["* Flakes\n"]).await;
    assert!(!text.contains("* Flakes/zh"), "translations should be dropped:\n{text}");
    expect(json!({"action": "info", "source": "wiki", "query": "Flakes"}), &["Wiki: Flakes\n"]).await;
}

#[tokio::test]
#[ignore = "requires network access"]
async fn nix_dev_pages() {
    let search = json!({"action": "search", "source": "nix-dev", "query": "nix language"});
    expect(search, &["https://nix.dev/tutorials/nix-language"]).await;
    expect(json!({"action": "info", "source": "nix-dev", "query": "tutorials/nix-language"}), &["Title: "]).await;
}

#[tokio::test]
#[ignore = "requires network access"]
async fn nixhub_history_and_binary_cache() {
    let params: NixVersionsParams = serde_json::from_value(json!({"package": "ripgrep", "limit": 3})).unwrap();
    let text = nix_versions(&app(), params).await.unwrap();
    assert!(text.contains("Nixpkgs commit: "), "{text}");
    let cache = json!({"action": "cache", "query": "hello", "system": "x86_64-linux"});
    expect(cache, &["Store path: /nix/store/", "Status: CACHED"]).await;
}

#[tokio::test]
#[ignore = "requires network access"]
async fn flake_catalogues() {
    expect(json!({"action": "search", "source": "flakes", "query": "home-manager"}), &["Repository: "]).await;
    expect(json!({"action": "info", "source": "flakehub", "query": "NixOS/nixpkgs"}), &["Latest Version: "]).await;
    expect(json!({"action": "search", "source": "nur", "query": "firefox"}), &["* "]).await;
}
