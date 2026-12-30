# One entry point for all tasks. Install: cargo install just
set dotenv-load := false

# Rust: format, lint, test (core + CLI by default)
fmt:
    cargo fmt --all -- --check

fmt-fix:
    cargo fmt --all

lint:
    cargo clippy -p mountkeeper-core -p mountkeeper --all-targets -- -D warnings

test:
    cargo test -p mountkeeper-core -p mountkeeper

test-all:
    cargo test --workspace

build:
    cargo build -p mountkeeper-core -p mountkeeper

doc:
    RUSTDOCFLAGS="-D warnings" cargo doc -p mountkeeper-core -p mountkeeper --no-deps

deny:
    cargo deny check

# Python binding (needs a 3.11+ venv active, maturin installed)
python-build:
    maturin develop --manifest-path bindings/python/Cargo.toml

python-test:
    pytest bindings/python/tests -q

python-lint:
    ruff check bindings/python
    pyright bindings/python

# Node binding (needs pnpm + a stable Rust toolchain)
node-build:
    cd bindings/node && pnpm exec napi build --platform

node-test:
    cd bindings/node && pnpm exec vitest run

# Everything CI runs locally (except the real-NFS job, see tests/nfs/)
ci: fmt lint test deny python-lint python-test node-test
    @echo "local CI green"
