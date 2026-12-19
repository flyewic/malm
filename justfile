set shell := ["bash", "-euo", "pipefail", "-c"]

prefix := env("PREFIX", env("HOME") + "/.local")
bindir := env("BINDIR", prefix + "/bin")

default: check

check:
    cargo run -p xtask -- check

deps:
    cargo run -p xtask -- deps

fmt:
    cargo fmt --all

test:
    cargo test --workspace

build:
    cargo build --release -p malm

install: build
    install -d "{{ bindir }}"
    install -m 755 target/release/malm "{{ bindir }}/malm"

uninstall:
    rm -f "{{ bindir }}/malm"
