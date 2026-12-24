//! Shell tab-completion scripts for bash, zsh, and fish.

use malm_core::shell::Shell;

/// Shell tab-completion scripts for bash, zsh, and fish (replaces `clap_complete`).
pub(crate) fn render_completions(shell: Shell) -> &'static str {
    match shell {
        Shell::Bash => BASH_COMPLETIONS,
        Shell::Zsh => ZSH_COMPLETIONS,
        Shell::Fish => FISH_COMPLETIONS,
    }
}

const BASH_COMPLETIONS: &str = r#"_malm() {
    local cur prev words cword
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"
    local cmds="init use remove install update list run tasks check validate types explain shell x search versions activate completions hook-env doctor clean cache help"
    if [[ ${COMP_CWORD} -eq 1 ]]; then
        COMPREPLY=( $(compgen -W "${cmds} --json --skill --help --version" -- "${cur}") )
        return 0
    fi
    case "${COMP_WORDS[1]}" in
        init)
            COMPREPLY=( $(compgen -W "--luau --flake --json" -- "${cur}") )
            ;;
        run)
            local task="" seen_dd=0 i w
            local -a prior=()
            for ((i = 2; i < COMP_CWORD; i++)); do
                w="${COMP_WORDS[i]}"
                if [[ "$w" == "--" ]]; then
                    seen_dd=1
                    break
                elif [[ -z "$task" ]]; then
                    case "$w" in
                        --dry-run|-y|--yes|--no-deps|--json|-*) ;;
                        *) task="$w" ;;
                    esac
                else
                    prior+=("$w")
                fi
            done
            if [[ $seen_dd -eq 1 ]]; then
                return 0
            elif [[ -z "$task" ]]; then
                if [[ "$cur" == -* ]]; then
                    COMPREPLY=( $(compgen -W "--dry-run -y --yes --no-deps --json" -- "${cur}") )
                else
                    local tasks
                    tasks="$(malm __complete tasks 2>/dev/null | cut -f1)"
                    COMPREPLY=( $(compgen -W "${tasks}" -- "${cur}") )
                fi
            else
                local targs
                targs="$(malm __complete task-args "${task}" --cur "${cur}" -- "${prior[@]}" 2>/dev/null | cut -f1)"
                COMPREPLY=( $(compgen -W "${targs}" -- "${cur}") )
            fi
            ;;
        tasks)
            COMPREPLY=( $(compgen -W "-a --all --json" -- "${cur}") )
            ;;
        types)
            COMPREPLY=( $(compgen -W "--setup --json" -- "${cur}") )
            ;;
        explain)
            COMPREPLY=( $(compgen -W "malm.luau malm.luau.task malm.luau.ctx malm.luau.ctx.fs malm.luau.ctx.path malm.luau.ctx.json malm.luau.ctx.style malm.luau.ctx.ui malm.toml backends cache env flake gc versions luau task ctx ctx.fs ctx.path ctx.json ctx.style ctx.ui fs path json style ui toml devshell --json" -- "${cur}") )
            ;;
        validate)
            COMPREPLY=( $(compgen -W "--backend --json" -- "${cur}") )
            ;;
        help)
            COMPREPLY=( $(compgen -W "${cmds}" -- "${cur}") )
            ;;
        activate|completions)
            COMPREPLY=( $(compgen -W "bash zsh fish" -- "${cur}") )
            ;;
        cache)
            COMPREPLY=( $(compgen -W "gc" -- "${cur}") )
            ;;
        use)
            COMPREPLY=( $(compgen -W "--lib --backend --global -g --json" -- "${cur}") )
            ;;
        remove)
            if [[ "$cur" == -* ]]; then
                COMPREPLY=( $(compgen -W "--tool --lib --global -g --json" -- "${cur}") )
            else
                local -a pkg_flags=()
                local i w
                for ((i = 2; i < COMP_CWORD; i++)); do
                    w="${COMP_WORDS[i]}"
                    case "$w" in
                        --tool) pkg_flags=(--tool) ;;
                        --lib) pkg_flags=(--lib) ;;
                    esac
                done
                local pkgs
                pkgs="$(malm __complete packages "${pkg_flags[@]}" 2>/dev/null | cut -f1)"
                COMPREPLY=( $(compgen -W "${pkgs}" -- "${cur}") )
            fi
            ;;
        update)
            if [[ "$cur" == -* ]]; then
                COMPREPLY=( $(compgen -W "--json" -- "${cur}") )
            else
                local pkgs
                pkgs="$(malm __complete packages 2>/dev/null | cut -f1)"
                COMPREPLY=( $(compgen -W "${pkgs}" -- "${cur}") )
            fi
            ;;
        shell|x)
            COMPREPLY=( $(compgen -W "--flake --shell-hook --lib --backend --json" -- "${cur}") )
            ;;
        search|versions)
            COMPREPLY=( $(compgen -W "--backend --json" -- "${cur}") )
            ;;
        clean)
            COMPREPLY=( $(compgen -W "--dry-run --all --stale --ephemeral --older-than --index --repo --ignore --nix-gc --json" -- "${cur}") )
            ;;
    esac
}
complete -F _malm -o bashdefault -o default malm
"#;

const ZSH_COMPLETIONS: &str = r#"#compdef malm

_malm_complete() {
    local tag="$1" title="$2"
    shift 2
    local -a items
    local val desc
    while IFS=$'\t' read -r val desc; do
        [[ -z "$val" ]] && continue
        if [[ -n "$desc" ]]; then
            items+=("${val//:/\\:}:${desc}")
        else
            items+=("${val//:/\\:}")
        fi
    done < <(malm __complete "$@" 2>/dev/null)
    (( ${#items} )) && _describe -t "$tag" "$title" items
}

_malm_packages() {
    local -a pkg_flags=()
    if (( $words[(Ie)--tool] )); then
        pkg_flags+=(--tool)
    elif (( $words[(Ie)--lib] )); then
        pkg_flags+=(--lib)
    fi
    _malm_complete packages 'configured package' packages "${pkg_flags[@]}"
}

_malm() {
    local context state state_descr line
    local -A opt_args
    local -a commands
    commands=(
        'init:Create a starter malm.toml or malm.luau'
        'use:Add or update tools or libraries'
        'remove:Remove tools or libraries'
        'install:Resolve and realize environment'
        'update:Re-resolve version prefixes and rebuild'
        'list:List active tools and libraries'
        'run:Run a project task'
        'tasks:List project tasks'
        'check:Validate configs and typecheck malm.luau'
        'validate:Validate backend compatibility, host readiness, and lockfile checksums'
        'types:Print malm.d.luau for luau-lsp'
        'explain:Show docs for malm.luau, malm.toml, task, ctx, and more'
        'shell:Launch an ephemeral subshell'
        'x:Run a one-off command in an ephemeral env'
        'search:Search a backend package index'
        'versions:List available versions for a package'
        'activate:Print shell activation hook'
        'completions:Generate shell completion scripts'
        'hook-env:Internal prompt hook'
        'doctor:Inspect configs, cache, and active env'
        'clean:Clean cached environments and GC roots'
        'cache:Manage local cache'
        'help:Print help for malm or a subcommand'
    )
    _arguments -C \
        '--json[Emit machine-readable JSON]' \
        '--skill[Print agent skill manual]' \
        '(-h --help)'{-h,--help}'[Print help]' \
        '(-V --version)'{-V,--version}'[Print version]' \
        '1:command:->cmd' \
        '*::arg:->args'

    case "$state" in
        cmd)
            _describe -t commands 'malm command' commands
            ;;
        args)
            case "$words[1]" in
                init)
                    _arguments \
                        '--luau[Create starter malm.luau]' \
                        '--flake=[Configure flake devShell]:flake_ref:' \
                        '--json[Emit machine-readable JSON]'
                    ;;
                run)
                    local task="" seen_dd=0 i w
                    local -a prior=()
                    for ((i = 2; i < CURRENT; i++)); do
                        w="$words[i]"
                        if [[ "$w" == "--" ]]; then
                            seen_dd=1
                            break
                        elif [[ -z "$task" ]]; then
                            case "$w" in
                                --dry-run|-y|--yes|--no-deps|--json|-*) ;;
                                *) task="$w" ;;
                            esac
                        else
                            prior+=("$w")
                        fi
                    done
                    if (( seen_dd )); then
                        _files
                    elif [[ -z "$task" ]]; then
                        if [[ "$words[CURRENT]" == -* ]]; then
                            _arguments \
                                '--dry-run[Preview steps without executing]' \
                                '(-y --yes)'{-y,--yes}'[Skip confirmation prompts]' \
                                '--no-deps[Skip task dependencies]' \
                                '--json[Emit machine-readable JSON]'
                        else
                            _malm_complete tasks 'malm task' tasks
                        fi
                    else
                        _malm_complete task-args 'task argument' task-args "$task" --cur "$words[CURRENT]" -- "${prior[@]}"
                    fi
                    ;;
                tasks)
                    _arguments '(-a --all)'{-a,--all}'[Include private tasks]'
                    ;;
                types)
                    _arguments '--setup[Write .malm/malm.luau and configure .luaurc]'
                    ;;
                remove)
                    _arguments \
                        '--tool[Only remove from tools]' \
                        '--lib[Only remove from libraries]' \
                        '(-g --global)'{-g,--global}'[Edit global config]' \
                        '--json[Emit machine-readable JSON]' \
                        '*:package:_malm_packages'
                    ;;
                update)
                    _arguments \
                        '--json[Emit machine-readable JSON]' \
                        '*:package:_malm_packages'
                    ;;
                explain)
                    _values 'topic' malm.luau malm.luau.task malm.luau.ctx malm.luau.ctx.fs malm.luau.ctx.path malm.luau.ctx.json malm.luau.ctx.style malm.luau.ctx.ui malm.toml backends cache env flake gc versions luau task ctx ctx.fs ctx.path ctx.json ctx.style ctx.ui fs path json style ui toml devshell
                    ;;
                validate)
                    _arguments '--backend[Test compatibility against backend]:backend:(nix aqua)'
                    ;;
                help)
                    _describe -t commands 'malm command' commands
                    ;;
                activate|completions)
                    _values 'shell' bash zsh fish
                    ;;
                cache)
                    _values 'action' gc
                    ;;
                shell|x)
                    _arguments \
                        '--flake[Use Nix flake devShell]:flake_ref:' \
                        '--shell-hook[Capture shellHook env diff at build time]' \
                        '--lib[Treat specs as libraries]' \
                        '--backend[Explicit backend override]:backend:(nix aqua)' \
                        '--json[Emit machine-readable JSON]'
                    ;;
                clean)
                    _arguments \
                        '--dry-run[Preview without deleting]' \
                        '--all[Clean all caches]' \
                        '--stale[Clean stale project caches]' \
                        '--ephemeral[Clean ephemeral caches]' \
                        '--older-than[Clean envs unused for longer than duration]:duration:' \
                        '--index[Clean index files]' \
                        '*--repo[Restrict to repo path]:path:_files -/' \
                        '*--ignore[Protect repo path]:path:_files -/' \
                        '--nix-gc[Run nix-collect-garbage]'
                    ;;
            esac
            ;;
    esac
}

compdef _malm malm
"#;

const FISH_COMPLETIONS: &str = r#"function __fish_malm_run_complete
    set -l tokens (commandline -opc)
    set -l cur (commandline -ct)
    set -l seen_run 0
    set -l task ''
    set -l prior
    for tok in $tokens[2..]
        if test $seen_run -eq 0
            if test "$tok" = run
                set seen_run 1
            end
            continue
        end
        if test "$tok" = --
            return
        end
        if test -z "$task"
            switch $tok
                case '-*'
                    continue
                case '*'
                    set task $tok
            end
        else
            set -a prior $tok
        end
    end
    if test -z "$task"
        malm __complete tasks 2>/dev/null
    else
        malm __complete task-args $task --cur $cur -- $prior 2>/dev/null
    end
end

function __fish_malm_packages
    set -l tokens (commandline -opc)
    set -l flags
    if contains -- --tool $tokens
        set -a flags --tool
    else if contains -- --lib $tokens
        set -a flags --lib
    end
    malm __complete packages $flags 2>/dev/null
end

complete -c malm -f
complete -c malm -n '__fish_use_subcommand' -a 'init' -d 'Create a starter malm.toml or malm.luau'
complete -c malm -n '__fish_use_subcommand' -a 'use' -d 'Add or update tools or libraries'
complete -c malm -n '__fish_use_subcommand' -a 'remove' -d 'Remove tools or libraries'
complete -c malm -n '__fish_use_subcommand' -a 'install' -d 'Resolve and realize environment'
complete -c malm -n '__fish_use_subcommand' -a 'update' -d 'Re-resolve version prefixes and rebuild'
complete -c malm -n '__fish_use_subcommand' -a 'list' -d 'List active tools and libraries'
complete -c malm -n '__fish_use_subcommand' -a 'run' -d 'Run a project task'
complete -c malm -n '__fish_use_subcommand' -a 'tasks' -d 'List project tasks'
complete -c malm -n '__fish_use_subcommand' -a 'check' -d 'Validate configs and typecheck malm.luau'
complete -c malm -n '__fish_use_subcommand' -a 'validate' -d 'Validate backend compatibility, host readiness, and lockfile checksums'
complete -c malm -n '__fish_use_subcommand' -a 'types' -d 'Print malm.d.luau for luau-lsp'
complete -c malm -n '__fish_use_subcommand' -a 'explain' -d 'Show docs for malm.luau, malm.toml, task, ctx, and more'
complete -c malm -n '__fish_use_subcommand' -a 'help' -d 'Print help for malm or a subcommand'
complete -c malm -n '__fish_use_subcommand' -a 'shell' -d 'Launch an ephemeral subshell'
complete -c malm -n '__fish_use_subcommand' -a 'x' -d 'Run a one-off command in an ephemeral env'
complete -c malm -n '__fish_use_subcommand' -a 'search' -d 'Search a backend package index'
complete -c malm -n '__fish_use_subcommand' -a 'versions' -d 'List available versions'
complete -c malm -n '__fish_use_subcommand' -a 'activate' -d 'Print shell activation hook'
complete -c malm -n '__fish_use_subcommand' -a 'completions' -d 'Generate shell completions'
complete -c malm -n '__fish_use_subcommand' -a 'doctor' -d 'Inspect configs, cache, and active env'
complete -c malm -n '__fish_use_subcommand' -a 'clean' -d 'Clean cached environments and GC roots'
complete -c malm -n '__fish_use_subcommand' -a 'cache' -d 'Manage local cache'
complete -c malm -n '__fish_seen_subcommand_from init' -l luau -d 'Create starter malm.luau'
complete -c malm -n '__fish_seen_subcommand_from init' -l flake -d 'Configure [flake] devShell'
complete -c malm -n '__fish_seen_subcommand_from run' -l dry-run -d 'Preview steps without executing'
complete -c malm -n '__fish_seen_subcommand_from run' -s y -l yes -d 'Skip confirmation prompts'
complete -c malm -n '__fish_seen_subcommand_from run' -l no-deps -d 'Skip task dependencies'
complete -c malm -n '__fish_seen_subcommand_from run' -a '(__fish_malm_run_complete)'
complete -c malm -n '__fish_seen_subcommand_from tasks' -s a -l all -d 'Include private tasks'
complete -c malm -n '__fish_seen_subcommand_from types' -l setup -d 'Write .malm/malm.luau and configure .luaurc'
complete -c malm -n '__fish_seen_subcommand_from explain' -a 'malm.luau malm.luau.task malm.luau.ctx malm.luau.ctx.fs malm.luau.ctx.path malm.luau.ctx.json malm.luau.ctx.style malm.luau.ctx.ui malm.toml backends cache env flake gc versions luau task ctx ctx.fs ctx.path ctx.json ctx.style ctx.ui fs path json style ui toml devshell'
complete -c malm -n '__fish_seen_subcommand_from validate' -l backend -x -a 'nix aqua' -d 'Test compatibility against backend'
complete -c malm -n '__fish_seen_subcommand_from help' -a 'init use remove install update list run tasks check validate types explain shell x search versions activate completions doctor clean cache help'
complete -c malm -n '__fish_seen_subcommand_from activate completions' -a 'bash zsh fish'
complete -c malm -n '__fish_seen_subcommand_from cache' -a 'gc'
complete -c malm -n '__fish_seen_subcommand_from use shell x' -l lib -d 'Treat specs as libraries'
complete -c malm -n '__fish_seen_subcommand_from shell x' -l flake -d 'Use Nix flake devShell'
complete -c malm -n '__fish_seen_subcommand_from shell x' -l shell-hook -d 'Capture shellHook env diff at build time'
complete -c malm -n '__fish_seen_subcommand_from use remove' -s g -l global -d 'Edit global config'
complete -c malm -n '__fish_seen_subcommand_from remove' -l tool -d 'Only remove from tools'
complete -c malm -n '__fish_seen_subcommand_from remove' -l lib -d 'Only remove from libraries'
complete -c malm -n '__fish_seen_subcommand_from remove' -a '(__fish_malm_packages)'
complete -c malm -n '__fish_seen_subcommand_from update' -a '(malm __complete packages 2>/dev/null)'
complete -c malm -n '__fish_seen_subcommand_from clean' -l dry-run -d 'Preview without deleting'
complete -c malm -n '__fish_seen_subcommand_from clean' -l all -d 'Clean all caches'
complete -c malm -n '__fish_seen_subcommand_from clean' -l stale -d 'Clean stale project caches'
complete -c malm -n '__fish_seen_subcommand_from clean' -l ephemeral -d 'Clean ephemeral caches'
complete -c malm -n '__fish_seen_subcommand_from clean' -l index -d 'Clean index files'
complete -c malm -n '__fish_seen_subcommand_from clean' -l nix-gc -d 'Run nix-collect-garbage'
"#;
