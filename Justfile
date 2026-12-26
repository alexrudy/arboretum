#!/usr/bin/env just --justfile

# Run all checks
all: fmt check-all clippy docs test check-web
    @echo "All checks passed 🍻"

# Run formatting and clippy checks
lint: fmt clippy
    @echo "Linting passed 🧹"

alias c := check

# Check compilation
check:
    cargo check --all-targets --all-features

# Check compilation with each feature on its own
check-all: check
    cargo hack check --all --target-dir target/hack/ --no-private --each-feature --no-dev-deps

# Run clippy, with and without optional features
clippy:
    cargo clippy --locked --all-targets --all-features -- -D warnings
    cargo clippy --locked --all-targets -- -D warnings

# Run fmt checks
fmt:
    cargo fmt --all --check

alias d := docs
alias doc := docs

# Build documentation
docs:
    cargo doc --all-features --no-deps

# Build and read documentation
read: docs
    cargo doc --all-features --no-deps --open

alias t := test

# Run the Rust tests; args filter by test name.
test *args:
    cargo test --locked --all-features {{ args }}

# Build the release binary, with the web UI embedded
build:
    cargo build --release --locked --all-features

# Run deny checks
deny:
    cargo deny check

# Type check the web UI
check-web:
    cd web && npm ci && npm run check

# Run the web UI tests (needs `npx playwright install` once)
test-web:
    cd web && npm test

# Run the server, web dev server and trace generator together
dev:
    #!/usr/bin/env bash
    set -euo pipefail
    trap 'kill 0' SIGINT
    cargo run --bin arboretum &
    (cd web && npm run dev) &
    (cd arbor-gen && cargo run -- --quiet) &
    wait

# Run the backend server with all features
dev-backend:
    cargo run --all-features --bin arboretum

# Run the frontend Vite development server
dev-frontend:
    cd web && npm run dev

# Run the trace generator
dev-gen:
    cd arbor-gen && cargo run

# Run the terminal UI
dev-tui:
    cargo run --all-features --bin arboretum -- tui

# Create a config file from the example
init-config:
    cp config.example.toml config.toml
    @echo "Created config.toml from example"
