# mcp-nixos

A Rust [Model Context Protocol](https://modelcontextprotocol.io/) server for looking up
Nix packages, module options, flakes and package history. It returns plain text and
communicates over stdio. It supports MCP revisions `2026-07-28` and `2025-11-25`.

## Connect a client

With Nix and flakes enabled, add this entry to your MCP client's configuration and
reload the client. Run `nix run github:timfewi/nixos-mcp-rust -- --version` to check
that the server launches.

```json
{
  "mcpServers": {
    "nixos": {
      "command": "nix",
      "args": ["run", "github:timfewi/nixos-mcp-rust"]
    }
  }
}
```

To install without Nix on Linux or macOS, use Cargo. Building from source requires
Rust 1.90 or later, a C compiler, CMake and Perl. Point your client at `mcp-nixos`
on its PATH with an empty argument list.

```sh
cargo install --locked --git https://github.com/timfewi/nixos-mcp-rust
```

To pin the server in a Nix project, add `inputs.mcp-nixos.url = "github:timfewi/nixos-mcp-rust";`
and use `mcp-nixos.packages.${system}.default`. The flake also exports
`overlays.default` for consumers that install `pkgs.mcp-nixos`.

## Tools

Pass these arguments to the named tool in your MCP client.

| Lookup                                   | Tool           | Arguments                                                                                                     |
| ---------------------------------------- | -------------- | ------------------------------------------------------------------------------------------------------------- |
| Package in a release channel             | `nix`          | `{"action":"info","query":"ripgrep","channel":"stable"}`                                                      |
| Home Manager options                     | `nix`          | `{"action":"browse","source":"home-manager","query":"programs.git"}`                                          |
| Inputs in the local lockfile             | `nix`          | `{"action":"flake-inputs","type":"lock","flake_dir":"."}`                                                     |
| Package at the project's pinned revision | `nix`          | `{"action":"info","source":"pinned","query":"ripgrep","flake_dir":".","system":"x86_64-linux"}`               |
| Option at the project's pinned revision  | `nix`          | `{"action":"info","source":"pinned","type":"option","query":"services.nginx.enable","system":"x86_64-linux"}` |
| Cached binary for a system               | `nix`          | `{"action":"cache","query":"hello","system":"aarch64-linux"}`                                                 |
| Versions and nixpkgs commits             | `nix_versions` | `{"package":"ripgrep","limit":3}`                                                                             |

Online queries use the upstream catalogues directly. Local queries run on the
server's machine. Set `flake_dir` to the project directory when the client starts
the server elsewhere. Pinned lookups and flake archiving require the Nix CLI. Pinned
options cover the NixOS modules of the locked nixpkgs input. File lookup requires
`nix-locate` and a nix-index database. Use `NIX_INDEX_DATABASE` to select its directory.

See the [tool reference](src/nix_tool.md) for examples. The MCP `tools/list`
response includes the accepted `action`, `source` and `type` values.

If you have older calls saved, replace `action=options` with `action=browse`.
For `action=flake-inputs`, put the directory in `flake_dir` and use `type=list`
or omit `type`. For file reads, omit `limit` for up to 500 lines; an explicit
`limit=20` now means 20 lines.

## Development

From a clone, build and test with Cargo alone using the prerequisites above.

```sh
cargo build --locked
cargo test --locked
cargo run --locked -- --version
```

On Linux with Nix and devenv 2.4 or later, use the pinned development environment
for formatting, Nix checks and Clippy.

```sh
devenv shell
just check
just test
just start --version
```

`just verify` also runs the test suite, evaluates the flake for all supported systems
and builds the release package. Tests use local upstream fixtures and
exercise both MCP revisions over stdio. Run `just start` to serve a client until stdin
closes. Connect to this checkout with the [local MCP configuration](.mcp.json).

On x86-64 Linux with Nix, Just and [Sangulum Build](https://github.com/timfewi/sangulum.build)
installed, run `just sangulum` to build the release binary and run the offline suite.
The dedicated `nix develop .#sangulum` shell supplies Cargo 1.100, the locked crates
and the same AWS-LC shared library as the Nix package. Use `just sangulum --stats`
to check build reuse. The tests run on every request.
To keep the executable, use `just sangulum --keep-outputs local` with a fresh name.
Sangulum saves it under `outputs/local/build/mcp-nixos` in its state directory.

The fixtures cannot notice that a website changed its format. `just live` queries the
real services and fails when a source returns too little. This project shares no code
with the Python original, so its fixes have to be ported by hand. `just upstream`
lists the changes made after the commit in `.upstream-revision`. Update that file once
they are reviewed. Both run every Monday in the [upstream workflow](.github/workflows/upstream.yml).

For a Cargo build on Linux or Apple Silicon, `nix develop` provides the build tools.
Run `nix build` to produce `result/bin/mcp-nixos`, or `nix run . -- --version` for a smoke test.

This fork is a Rust rewrite of the original server by James Brink. [Upstream project](https://github.com/utensils/mcp-nixos) · [MIT license](LICENSE)
