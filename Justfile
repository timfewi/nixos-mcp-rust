set shell := ["bash", ".githooks/just-shell"]
set positional-arguments

# Show available recipes.
default:
    @just --list

# Refresh the local Tabula table and open it in a browser.
tabula-view:
    @nix run github:timfewi/tabula-repo/a939a9236bc9de28c3ebd30f216f37fbe70f5c7d -- view . --open

# Install Git hooks after reviewing existing configuration.
hooks:
    @python3 .githooks/setup.py

# Run declared fast checks; accepts checkflow options such as --json.
lint *args:
    @checkflow fast "$@"

# Run the declared full gate; accepts checkflow options such as --json.
verify *args:
    @checkflow full "$@"

# Format supported repository files using pinned tools.
fmt:
    @python3 .githooks/checks/format.py write rust

# Check formatting without changing files.
fmt-check:
    @python3 .githooks/checks/format.py check rust

# Alias for the declared fast gate.
check *args:
    @checkflow fast "$@"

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
