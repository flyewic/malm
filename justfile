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

install-shell shell="":
    #!/usr/bin/env bash
    set -euo pipefail
    target_shell="{{ shell }}"
    if [[ -z "$target_shell" ]]; then
      target_shell="$(basename "${SHELL:-}")"
    fi
    case "$target_shell" in
      zsh)
        rc="${ZDOTDIR:-$HOME}/.zshrc"
        line='eval "$(malm activate zsh)"'
        touch "$rc"
        if grep -Fq "$line" "$rc"; then
          echo "malm zsh hook already present in $rc"
        else
          printf '\n# malm\n%s\n' "$line" >> "$rc"
          echo "added malm zsh hook to $rc (restart your shell or run: source $rc)"
        fi
        ;;
      bash)
        rc="$HOME/.bashrc"
        line='eval "$(malm activate bash)"'
        touch "$rc"
        if grep -Fq "$line" "$rc"; then
          echo "malm bash hook already present in $rc"
        else
          printf '\n# malm\n%s\n' "$line" >> "$rc"
          echo "added malm bash hook to $rc (restart your shell or run: source $rc)"
        fi
        ;;
      fish)
        conf_dir="${XDG_CONFIG_HOME:-$HOME/.config}/fish/conf.d"
        conf="$conf_dir/malm.fish"
        mkdir -p "$conf_dir"
        printf 'malm activate fish | source\n' > "$conf"
        echo "wrote malm fish hook to $conf (restart your shell or run: source $conf)"
        ;;
      *)
        echo "unsupported or undetected shell: '$target_shell' (pass: just install-shell zsh|bash|fish)" >&2
        exit 1
        ;;
    esac

uninstall:
    rm -f "{{ bindir }}/malm"
