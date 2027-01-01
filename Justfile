set shell := ["bash", "-euo", "pipefail", "-c"]
set positional-arguments

# Show available recipes.
default:
    @just --list

alias lint := check

# Format supported repository files using pinned tools.
fmt:
    @cargo fmt --all
    @nixfmt devenv.nix flake.nix src/sources/*.nix
    @shfmt -ln bash -i 2 -w .upstream-changes.sh
    @just --unstable --fmt
    @biome format --write .

# Check formatting without changing files.
fmt-check:
    @cargo fmt --all -- --check
    @nixfmt --check devenv.nix flake.nix src/sources/*.nix
    @shfmt -ln bash -i 2 -d .upstream-changes.sh
    @just --unstable --fmt --check
    @biome format .

# Check formatting, Nix sources and all Rust targets.
check: fmt-check
    @statix check .
    @deadnix --fail .
    @cargo clippy --locked --all-targets -- -D warnings

# Run the checks and tests, evaluate the flake and build the package.
verify: check
    @cargo test --locked --all-targets
    @nix flake check --no-build --all-systems --no-write-lock-file
    @nix build --no-link --no-write-lock-file .#mcp-nixos

# Build and test the server using Sangulum and the locked Cargo dependencies.
sangulum *args:
    @nix develop --no-write-lock-file .#sangulum -c sangulum verify mcp-nixos "$@"

# Run the application; forwards arguments to the binary.
start *args:
    @cargo run --locked -- "$@"

# Run project tests; accepts cargo test arguments.
test *args:
    @cargo test --locked "$@"

# Query the real upstream services; accepts test name filters.
live *args:
    @cargo test --locked --test live -- --ignored "$@"

# List changes in the original Python server that are not reviewed yet.
upstream:
    @./.upstream-changes.sh

# Build the application.
build *args:
    @cargo build --locked "$@"
