.PHONY: fmt fmt-check lint test build bindings check

fmt:
	cargo fmt

fmt-check:
	cargo fmt --check

lint:
	cargo clippy --all-targets -- -D warnings

test:
	cargo test

build:
	cargo build --target wasm32v1-none --release

bindings:
	./scripts/generate-bindings.sh

check: fmt-check lint test build
