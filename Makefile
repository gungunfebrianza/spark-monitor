.PHONY: build test test-e2e install

build:
	cargo build --release

test:
	cargo test --release

# A real server on a virtual screen, driven by headless Chrome (see tests/e2e/run.sh).
test-e2e: build
	tests/e2e/run.sh

install: build
	./install.sh
