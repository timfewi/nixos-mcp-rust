//! Configuration constants for the MCP-NixOS server.

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const USER_AGENT: &str = concat!("mcp-nixos/", env!("CARGO_PKG_VERSION"));

pub const NIXOS_API: &str = "https://search.nixos.org/backend";
pub const NIXOS_AUTH: (&str, &str) = ("aWVSALXpZv", "X8gPHnzL52wFEekuxsfQ9cSh");

/// Last-resort aliases, verified against search.nixos.org on 2026-12-06.
/// Hydra retires old generations, so discovery retries after an outage.
pub const FALLBACK_UNSTABLE_ALIAS: &str = "latest-53-nixos-unstable";
pub const FALLBACK_STABLE_ALIAS: &str = "latest-53-nixos-26.11";

/// The print view keeps the complete option catalogue in one document.
pub const HOME_MANAGER_URL: &str = "https://nix-community.github.io/home-manager/print.html";
pub const DARWIN_URL: &str = "https://nix-darwin.github.io/nix-darwin/manual/index.html";
/// Fallback only: the live `latest-<gen>-group-manual` alias is discovered at runtime.
pub const FLAKE_INDEX: &str = "latest-53-group-manual";

pub const FLAKEHUB_API: &str = "https://api.flakehub.com";
pub const GITHUB_API: &str = "https://api.github.com";

/// `chunks/N.json` holds ~300 options each; we walk chunks until a 404.
pub const NIXVIM_OPTIONS_CHUNKS_BASE: &str = "https://nix-community.github.io/nixvim/search/data/options/chunks";
pub const NVF_OPTIONS_URL: &str = "https://nvf.notashelf.dev/options.html";
pub const WIKI_API: &str = "https://wiki.nixos.org/w/api.php";
pub const NIXDEV_SEARCH_INDEX: &str = "https://nix.dev/searchindex.js";
pub const NIXDEV_BASE_URL: &str = "https://nix.dev";
pub const NOOGLE_API: &str = "https://noogle.dev/api/v1/data";
pub const NIXHUB_API: &str = "https://search.devbox.sh";
pub const CACHE_NIXOS_ORG: &str = "https://cache.nixos.org";

/// Largest file `store` and `flake-inputs` will read.
pub const MAX_FILE_SIZE: u64 = 1024 * 1024;
pub const DEFAULT_LINE_LIMIT: i64 = 500;
pub const MAX_LINE_LIMIT: i64 = 2000;

/// Upper bound on any upstream response body. The Noogle catalogue is the
/// largest legitimate payload; this exists so a misbehaving upstream cannot
/// exhaust memory.
pub const MAX_RESPONSE_BYTES: usize = 128 * 1024 * 1024;
