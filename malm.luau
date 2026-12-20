--!strict
-- Project tasks for `malm`. Run `malm tasks` to list, `malm run <task>` to execute.
-- Generate editor types with `malm types > malm.d.luau`.

local install_script = [=[
bash -euo pipefail <<'EOF'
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
EOF
]=]

local install_shell_script = [=[
bash -euo pipefail -s -- {{shell}} <<'EOF'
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

target_shell="${1:-}"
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
    echo "unsupported or undetected shell: '$target_shell' (pass: malm run install-shell zsh|bash|fish)" >&2
    exit 1
    ;;
esac
EOF
]=]

local uninstall_script = [=[
bash -euo pipefail <<'EOF'
bindir="${BINDIR:-${PREFIX:-${HOME}/.local}/bin}"
if [[ -z "$bindir" || "$bindir" != /* ]]; then
  echo "error: install directory must be absolute (got '$bindir'); set PREFIX or BINDIR" >&2
  exit 1
fi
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
EOF
]=]

local cfg: MalmConfig = {
    tasks = {
        check = {
            desc = "Run fmt, crate layering, clippy (-D warnings), and workspace tests",
            run = "cargo run -p xtask -- check",
        },
        deps = {
            desc = "Verify unidirectional crate layering",
            run = "cargo run -p xtask -- deps",
        },
        fmt = {
            desc = "Format all workspace crates",
            run = "cargo fmt --all",
        },
        test = {
            desc = "Run workspace test suite",
            run = "cargo test --workspace",
        },
        build = {
            desc = "Build release malm binary",
            run = "cargo build --release -p malm",
        },
        install = {
            desc = "Build and install malm to BINDIR/PREFIX (~/.local/bin)",
            depends = { "build" },
            run = install_script,
        },
        ["install-shell"] = {
            desc = "Install shell activation hook for zsh, bash, or fish",
            args = {
                { name = "shell", default = "", desc = "Target shell (zsh, bash, or fish)" },
            },
            run = install_shell_script,
        },
        uninstall = {
            desc = "Remove the installed malm binary and any shell hooks added by install-shell",
            run = uninstall_script,
        },
    },
}

return cfg
