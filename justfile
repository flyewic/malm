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
    if [[ -z "$bindir" || "$bindir" != /* ]]; then
      echo "error: install directory must be absolute (got '$bindir'); set PREFIX or BINDIR" >&2
      exit 1
    fi
    target_dir="$(cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')"
    if [[ -z "$target_dir" ]]; then
      target_dir="${CARGO_TARGET_DIR:-target}"
    fi
    install -d "$bindir"
    install -m 755 "$target_dir/release/malm" "$bindir/malm"

install-shell $shell="":
    #!/usr/bin/env bash
    set -euo pipefail
    bindir="${BINDIR:-${PREFIX:-${HOME}/.local}/bin}"
    if [[ -z "$bindir" || "$bindir" != /* ]]; then
      echo "error: install directory must be absolute (got '$bindir'); set PREFIX or BINDIR" >&2
      exit 1
    fi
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
        if grep -Fxq "$line" "$rc"; then
          echo "malm zsh hook already present in $rc"
        else
          tmp="$(mktemp)"
          { grep -Ev 'malm.*activate[[:space:]]+zsh' "$rc" || true; printf '\n# malm\n%s\n' "$line"; } > "$tmp"
          cat "$tmp" > "$rc"
          rm -f "$tmp"
          echo "updated malm zsh hook in $rc (restart your shell or run: source $rc)"
        fi
        ;;
      bash)
        rc="$HOME/.bashrc"
        line="if [[ -x $posix_bin ]]; then eval \"\$($posix_bin activate bash)\"; fi"
        touch "$rc"
        if grep -Fxq "$line" "$rc"; then
          echo "malm bash hook already present in $rc"
        else
          tmp="$(mktemp)"
          { grep -Ev 'malm.*activate[[:space:]]+bash' "$rc" || true; printf '\n# malm\n%s\n' "$line"; } > "$tmp"
          cat "$tmp" > "$rc"
          rm -f "$tmp"
          echo "updated malm bash hook in $rc (restart your shell or run: source $rc)"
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
    if [[ -z "$bindir" || "$bindir" != /* ]]; then
      echo "error: install directory must be absolute (got '$bindir'); set PREFIX or BINDIR" >&2
      exit 1
    fi
    rm -f "$bindir/malm"
    rm -f "${XDG_CONFIG_HOME:-$HOME/.config}/fish/conf.d/malm.fish"
    for rc in "${ZDOTDIR:-$HOME}/.zshrc" "$HOME/.bashrc"; do
      [[ -f "$rc" ]] || continue
      if grep -Eq 'malm.*activate[[:space:]]+(zsh|bash)' "$rc"; then
        tmp="$(mktemp)"
        { grep -Ev 'malm.*activate[[:space:]]+(zsh|bash)' "$rc" || true; } > "$tmp"
        cat "$tmp" > "$rc"
        rm -f "$tmp"
      fi
    done
