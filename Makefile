.PHONY: build test install release

build:
	cargo build --bin decipher --bin decipher-tui

test:
	cargo test --workspace

install:
	cargo install --path crates/cli

release:
	cargo build --release --bin decipher --bin decipher-tui
	@if [ "$$(uname -s)" = "Darwin" ]; then \
		xattr -cr target/release/decipher target/release/decipher-tui; \
		codesign -s - --force target/release/decipher; \
		codesign -s - --force target/release/decipher-tui; \
	fi
	@echo "Release binaries ready: target/release/decipher, target/release/decipher-tui"
