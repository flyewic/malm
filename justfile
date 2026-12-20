set shell := ["bash", "-euo", "pipefail", "-c"]

prefix := env("PREFIX", env("HOME", "") + "/.local")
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
    #!/usr/bin/env bash
    set -euo pipefail
    bindir="${BINDIR:-${PREFIX:-${HOME}/.local}/bin}"
    install -d "$bindir"
    install -m 755 target/release/malm "$bindir/malm"

install-shell $shell="":
    #!/usr/bin/env bash
    set -euo pipefail
    bindir="${BINDIR:-${PREFIX:-${HOME}/.local}/bin}"
    malm_bin="$bindir/malm"
    # Single-quote the binary path safely for POSIX/fish rc snippets.
    posix_bin="'${malm_bin//\'/\'\\\'\'}'"
    fish_escaped="${malm_bin//\\/\\\\}"
    fish_escaped="${fish_escaped//\'/\\\'}"
    fish_bin="'${fish_escaped}'"

    target_shell="${shell:-}"
    if [[ -z "$target_shell" ]]; then
      target_shell="$(basename "${SHELL:-}")"
    fi
    case "$target_shell" in
      zsh)
        rc_dir="${ZDOTDIR:-$HOME}"
        rc="$rc_dir/.zshrc"
        line="if [[ -x $posix_bin ]]; then eval \"\$($posix_bin activate zsh)\"; fi"
        mkdir -p "$rc_dir"
        touch "$rc"
        if grep -Eq '^[[:space:]]*[^#]*malm["'\'']?[[:space:]]+activate[[:space:]]+zsh' "$rc"; then
          echo "malm zsh hook already present in $rc"
        else
          printf '\n# malm\n%s\n' "$line" >> "$rc"
          echo "added malm zsh hook to $rc (restart your shell or run: source $rc)"
        fi
        ;;
      bash)
        rc="$HOME/.bashrc"
        line="if [[ -x $posix_bin ]]; then eval \"\$($posix_bin activate bash)\"; fi"
        touch "$rc"
        if grep -Eq '^[[:space:]]*[^#]*malm["'\'']?[[:space:]]+activate[[:space:]]+bash' "$rc"; then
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
        printf 'if test -x %s\n  %s activate fish | source\nend\n' "$fish_bin" "$fish_bin" > "$conf"
        echo "wrote malm fish hook to $conf (restart your shell or run: source $conf)"
        ;;
      *)
        echo "unsupported or undetected shell: '$target_shell' (pass: just install-shell zsh|bash|fish)" >&2
        exit 1
        ;;
    esac

uninstall:
    #!/usr/bin/env bash
    set -euo pipefail
    bindir="${BINDIR:-${PREFIX:-${HOME}/.local}/bin}"
    rm -f "$bindir/malm"
