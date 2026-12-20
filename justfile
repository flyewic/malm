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
    cargo build --release -p malm --target-dir target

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

# Removes the binary and any hook that install-shell added
uninstall:
    #!/usr/bin/env bash
    set -euo pipefail
    bindir="${BINDIR:-${PREFIX:-${HOME}/.local}/bin}"
    malm_bin="$bindir/malm"
    rm -f "$malm_bin"
    posix_bin="'${malm_bin//\'/\'\\\'\'}'"
    fish_escaped="${malm_bin//\\/\\\\}"
    fish_escaped="${fish_escaped//\'/\\\'}"
    fish_bin="'${fish_escaped}'"
    for shell in zsh bash; do
      rc="$HOME/.bashrc"
      [[ "$shell" == zsh ]] && rc="${ZDOTDIR:-$HOME}/.zshrc"
      line="if [[ -x $posix_bin ]]; then eval \"\$($posix_bin activate $shell)\"; fi"
      old="[[ -x \"$malm_bin\" ]] && eval \"\$(\"$malm_bin\" activate $shell)\""
      if [[ -f "$rc" ]] && grep -Fxq -e "$line" -e "$old" "$rc"; then
        kept="$(grep -Fxv -e "$line" -e "$old" -e "# malm" "$rc" || true)"
        # Write through the existing file so a symlinked rc stays a symlink.
        printf '%s\n' "$kept" > "$rc"
        echo "removed malm $shell hook from $rc"
      fi
    done
    conf="${XDG_CONFIG_HOME:-$HOME/.config}/fish/conf.d/malm.fish"
    if [[ -f "$conf" ]] && grep -Fq -e "$fish_bin activate fish" -e "\"$malm_bin\" activate fish" "$conf"; then
      rm -f "$conf"
      echo "removed $conf"
    fi
