//! Shell activation hook templates and escaped env mutation rendering.

use std::fmt::Write as _;
use std::str::FromStr;

use thiserror::Error;

use crate::env::{ENV_DIFF_VAR, ENV_HASH_VAR, EnvMutation};

/// Returns `true` if `key` is a valid POSIX/Fish shell variable identifier (`[A-Za-z_][A-Za-z0-9_]*`).
pub fn is_valid_shell_ident(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Names that bash, zsh, or fish treat specially, or that malm uses itself.
///
/// Exporting these either fails (aborting the hook's `eval` in zsh), silently rewrites shell state
/// (zsh ties `path` to `PATH`), or replaces the hook.
const RESERVED_ENV_NAMES: &[&str] = &[
    "_",
    "BASHOPTS",
    "BASHPID",
    "BASH_VERSINFO",
    "EGID",
    "EUID",
    "GID",
    "PPID",
    "PROMPT_COMMAND",
    "PWD",
    "SHELLOPTS",
    "SHLVL",
    "UID",
    "USERNAME",
    "argv",
    "cdpath",
    "fignore",
    "fpath",
    "funcstack",
    "history",
    "mailpath",
    "manpath",
    "module_path",
    "path",
    "pipestatus",
    "psvar",
    "signals",
    "status",
    "watch",
    "zsh_eval_context",
    ENV_HASH_VAR,
    ENV_DIFF_VAR,
];

/// Returns `true` if `[env]` must not set `key` because a supported shell or malm owns it.
pub fn is_reserved_env_name(key: &str) -> bool {
    RESERVED_ENV_NAMES.contains(&key)
}

/// Supported interactive shells for `malm activate` and `malm hook-env`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    /// GNU Bash.
    Bash,
    /// Z shell.
    Zsh,
    /// Friendly Interactive Shell.
    Fish,
}

/// Error returned when parsing an unknown shell name.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("unsupported shell `{0}` (expected bash, zsh, or fish)")]
pub struct ShellParseError(pub String);

impl FromStr for Shell {
    type Err = ShellParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "bash" => Ok(Self::Bash),
            "zsh" => Ok(Self::Zsh),
            "fish" => Ok(Self::Fish),
            other => Err(ShellParseError(other.to_owned())),
        }
    }
}

impl Shell {
    /// Canonical lowercase CLI name for this shell.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Zsh => "zsh",
            Self::Fish => "fish",
        }
    }
}

/// Renders the shell activation snippet printed by `malm activate <shell>`.
pub fn render_activate(shell: Shell, exe: &str) -> String {
    let quoted_exe = match shell {
        Shell::Bash | Shell::Zsh => posix_quote(exe),
        Shell::Fish => fish_quote(exe),
    };

    match shell {
        Shell::Zsh => format!(
            "_malm_hook() {{\n  eval \"$({quoted_exe} hook-env --shell zsh)\"\n}}\ntypeset -ag chpwd_functions precmd_functions\nif (( ${{chpwd_functions[(Ie)_malm_hook]}} == 0 )); then\n  chpwd_functions=(_malm_hook \"${{chpwd_functions[@]}}\")\nfi\nif (( ${{precmd_functions[(Ie)_malm_hook]}} == 0 )); then\n  precmd_functions=(_malm_hook \"${{precmd_functions[@]}}\")\nfi\n_malm_hook\n"
        ),
        Shell::Bash => format!(
            "_malm_hook() {{\n  local previous_exit_status=$?\n  eval \"$({quoted_exe} hook-env --shell bash)\"\n  return $previous_exit_status\n}}\nif [[ \"$(declare -p PROMPT_COMMAND 2>/dev/null)\" == \"declare -a\"* ]]; then\n  _malm_has_hook=0\n  for _malm_pc in \"${{PROMPT_COMMAND[@]}}\"; do\n    if [[ \"$_malm_pc\" == \"_malm_hook\" ]]; then _malm_has_hook=1; break; fi\n  done\n  if (( _malm_has_hook == 0 )); then\n    PROMPT_COMMAND=(_malm_hook \"${{PROMPT_COMMAND[@]}}\")\n  fi\n  unset _malm_has_hook _malm_pc\nelse\n  _malm_pc=\"${{PROMPT_COMMAND:-}}\"\n  while [[ \"$_malm_pc\" == [[:space:]\\;]* ]]; do _malm_pc=\"${{_malm_pc#?}}\"; done\n  if [[ ! \"$_malm_pc\" =~ (^|[[:space:]\\;])_malm_hook($|[[:space:]\\;]) ]]; then\n    PROMPT_COMMAND=\"_malm_hook${{_malm_pc:+;$_malm_pc}}\"\n  fi\n  unset _malm_pc\nfi\n_malm_hook\n"
        ),
        Shell::Fish => format!(
            "function _malm_hook --on-variable PWD --on-event fish_prompt --description 'malm directory hook'\n  {quoted_exe} hook-env --shell fish | source\nend\n_malm_hook\n"
        ),
    }
}

/// Renders environment mutations plus internal state variables (`__MALM_HASH`, `__MALM_DIFF`)
/// into shell commands ready for `eval` / `source`.
pub fn render_mutations(
    shell: Shell,
    mutations: &[EnvMutation],
    active_hash: Option<&str>,
    diff_b64: Option<&str>,
) -> String {
    let mut out = String::new();

    // State goes first: if a later assignment aborts the `eval`, the revert record already exists.
    match active_hash {
        Some(hash) => emit_set(&mut out, shell, ENV_HASH_VAR, hash),
        None => emit_unset(&mut out, shell, ENV_HASH_VAR),
    }

    match diff_b64 {
        Some(diff) => emit_set(&mut out, shell, ENV_DIFF_VAR, diff),
        None => emit_unset(&mut out, shell, ENV_DIFF_VAR),
    }

    for mutation in mutations {
        match mutation {
            EnvMutation::Set { key, value } => emit_set(&mut out, shell, key, value),
            EnvMutation::Unset { key } => emit_unset(&mut out, shell, key),
        }
    }

    out
}

fn emit_set(out: &mut String, shell: Shell, key: &str, value: &str) {
    if !is_valid_shell_ident(key) {
        return;
    }
    match shell {
        Shell::Bash | Shell::Zsh => {
            let quoted = posix_quote(value);
            write_line(out, format_args!("export {key}={quoted}"));
        }
        Shell::Fish => {
            if key == "PATH" {
                if value.is_empty() {
                    write_line(out, format_args!("set -gx PATH"));
                } else {
                    let parts: Vec<String> = value.split(':').map(fish_quote).collect();
                    write_line(out, format_args!("set -gx PATH {}", parts.join(" ")));
                }
            } else {
                let quoted = fish_quote(value);
                write_line(out, format_args!("set -gx {key} {quoted}"));
            }
        }
    }
}

fn emit_unset(out: &mut String, shell: Shell, key: &str) {
    if !is_valid_shell_ident(key) {
        return;
    }
    match shell {
        Shell::Bash | Shell::Zsh => {
            write_line(out, format_args!("unset {key}"));
        }
        Shell::Fish => {
            write_line(out, format_args!("set -ge {key}"));
        }
    }
}

fn write_line(out: &mut String, args: std::fmt::Arguments<'_>) {
    if out.write_fmt(args).is_ok() {
        out.push('\n');
    }
}

pub(crate) fn posix_quote(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('\'');
    for ch in input.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn fish_quote(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('\'');
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::{
        Shell, fish_quote, is_valid_shell_ident, posix_quote, render_activate, render_mutations,
    };
    use crate::env::EnvMutation;

    #[test]
    fn renders_posix_and_fish_mutations() {
        let muts = vec![
            EnvMutation::Set {
                key: "GREETING".to_owned(),
                value: "it's working".to_owned(),
            },
            EnvMutation::Set {
                key: "BAD;id".to_owned(),
                value: "nope".to_owned(),
            },
            EnvMutation::Unset {
                key: "OLD_VAR".to_owned(),
            },
        ];

        let zsh = render_mutations(Shell::Zsh, &muts, Some("abc"), Some("diff"));
        assert!(zsh.contains("export GREETING='it'\\''s working'\n"));
        assert!(!zsh.contains("BAD;id"));
        assert!(zsh.contains("unset OLD_VAR\n"));
        assert!(zsh.contains("export __MALM_HASH='abc'\n"));

        let fish = render_mutations(Shell::Fish, &muts, None, None);
        assert!(fish.contains("set -gx GREETING 'it\\'s working'\n"));
        assert!(fish.contains("set -ge OLD_VAR\n"));
        assert!(fish.contains("set -ge __MALM_HASH\n"));
    }

    #[test]
    fn fish_empty_path_does_not_add_cwd() {
        let muts = vec![EnvMutation::Set {
            key: "PATH".to_owned(),
            value: String::new(),
        }];
        let fish = render_mutations(Shell::Fish, &muts, None, None);
        assert!(fish.contains("set -gx PATH\n"));
        assert!(!fish.contains("set -gx PATH ''"));
    }

    #[test]
    fn renders_activate_hooks() {
        let zsh = render_activate(Shell::Zsh, "malm");
        assert!(zsh.contains("precmd_functions"));
        assert!(zsh.contains("chpwd_functions"));
        assert!(render_activate(Shell::Bash, "malm").contains("PROMPT_COMMAND"));
        let fish = render_activate(Shell::Fish, "malm");
        assert!(fish.contains("--on-event fish_prompt"));
        assert!(fish.contains("--on-variable PWD"));
    }

    #[test]
    fn validates_shell_identifiers() {
        assert!(is_valid_shell_ident("FOO_1"));
        assert!(is_valid_shell_ident("_BAR"));
        assert!(!is_valid_shell_ident(""));
        assert!(!is_valid_shell_ident("1FOO"));
        assert!(!is_valid_shell_ident("FOO-BAR"));
        assert!(!is_valid_shell_ident("FOO;id"));
    }

    /// Strict POSIX single-quote parser matching the output grammar of `posix_quote`:
    /// concatenated `'...'` segments separated only by `\'`.
    fn unquote_posix(quoted: &str) -> Result<String, String> {
        let mut rest = quoted;
        let mut out = String::new();
        while !rest.is_empty() {
            if let Some(after_open) = rest.strip_prefix('\'') {
                let (segment, after_close) = after_open
                    .split_once('\'')
                    .ok_or_else(|| format!("unclosed POSIX single quote in {quoted:?}"))?;
                out.push_str(segment);
                rest = after_close;
            } else if let Some(after_esc) = rest.strip_prefix("\\'") {
                out.push('\'');
                rest = after_esc;
            } else {
                return Err(format!("unexpected unquoted POSIX sequence: {rest:?}"));
            }
        }
        Ok(out)
    }

    /// Strict Fish single-quote parser: `'...'` where only `\\` and `\'` are escape sequences.
    fn unquote_fish(quoted: &str) -> Result<String, String> {
        let inner = quoted
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
            .ok_or_else(|| format!("missing Fish outer quotes in {quoted:?}"))?;
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => match chars.next() {
                    Some('\\') => out.push('\\'),
                    Some('\'') => out.push('\''),
                    other => return Err(format!("unexpected Fish escape \\{other:?}")),
                },
                '\'' => return Err(format!("unescaped single quote in Fish string {quoted:?}")),
                _ => out.push(ch),
            }
        }
        Ok(out)
    }

    proptest! {
        #[test]
        fn proptest_posix_and_fish_quoting_roundtrip_arbitrary_strings(
            s in "\\PC{0,64}",
        ) {
            let pq = posix_quote(&s);
            prop_assert_eq!(unquote_posix(&pq), Ok(s.clone()));

            let fq = fish_quote(&s);
            prop_assert_eq!(unquote_fish(&fq), Ok(s));
        }

        #[test]
        fn proptest_render_mutations_drops_invalid_identifiers(
            key in "\\PC{0,24}",
            value in "[A-Za-z0-9_:/-]{0,16}",
        ) {
            let muts = vec![
                EnvMutation::Set { key: key.clone(), value },
                EnvMutation::Unset { key: key.clone() },
            ];
            for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
                let rendered = render_mutations(shell, &muts, None, None);
                // Lines 1-2 are __MALM_HASH and __MALM_DIFF unsets.
                let extra_lines = rendered.lines().count().saturating_sub(2);
                if is_valid_shell_ident(&key) {
                    prop_assert_eq!(extra_lines, 2);
                } else {
                    prop_assert_eq!(extra_lines, 0);
                }
            }
        }
    }
}
