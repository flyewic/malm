--!strict
-- Project tasks for `malm`. Run `malm tasks` to list, `malm run <task>` to execute.

local malm = require("@malm")

local function resolve_bindir(ctx: malm.TaskContext): string
    local home = ctx.env("HOME") or ""
    local prefix = ctx.env("PREFIX") or `{home}/.local`
    local bindir = ctx.env("BINDIR") or `{prefix}/bin`
    if bindir == "" or string.sub(bindir, 1, 1) ~= "/" then
        error(`install directory must be absolute (got '{bindir}'); set PREFIX or BINDIR`)
    end
    return bindir
end

local function posix_quote(value: string): string
    return "'" .. string.gsub(value, "'", "'\\''") .. "'"
end

local function fish_quote(value: string): string
    local escaped = string.gsub(value, "\\", "\\\\")
    escaped = string.gsub(escaped, "'", "\\'")
    return "'" .. escaped .. "'"
end

local function split_lines(text: string): { string }
    local lines: { string } = {}
    for line in string.gmatch(text .. "\n", "([^\n]*)\n") do
        table.insert(lines, line)
    end
    if #lines > 0 and lines[#lines] == "" then
        table.remove(lines)
    end
    return lines
end

local function install_posix_hook(ctx: malm.TaskContext, shell: string, rc: string, malm_bin: string)
    local line = `if [[ -x {posix_quote(malm_bin)} ]]; then eval "$({posix_quote(malm_bin)} activate {shell})"; fi`
    local existing = ctx.fs.read(rc) or ""
    local lines = split_lines(existing)

    for _, existing_line in lines do
        if existing_line == line then
            ctx.print(`malm {shell} hook already present in {rc}`)
            return
        end
    end

    local kept: { string } = {}
    for _, existing_line in lines do
        if not string.match(existing_line, `malm.*activate%s+{shell}`) then
            table.insert(kept, existing_line)
        end
    end
    table.insert(kept, "")
    table.insert(kept, "# malm")
    table.insert(kept, line)

    ctx.fs.write(rc, table.concat(kept, "\n") .. "\n")
    ctx.print(`updated malm {shell} hook in {rc} (restart your shell or run: source {rc})`)
end

malm.task("check", function(t)
    t.desc("Run fmt, crate layering, clippy (-D warnings), and workspace tests")
    t.run("cargo run -p xtask -- check")
end)

malm.task("deps", function(t)
    t.desc("Verify unidirectional crate layering")
    t.run("cargo run -p xtask -- deps")
end)

malm.task("fmt", function(t)
    t.desc("Format all workspace crates")
    t.run("cargo fmt --all")
end)

malm.task("test", function(t)
    t.desc("Run workspace test suite")
    t.run("cargo test --workspace")
end)

malm.task("build", function(t)
    t.desc("Build release malm binary")
    t.run("cargo build --release -p malm")
end)

malm.task("install", function(t)
    t.desc("Build and install malm to BINDIR/PREFIX (~/.local/bin)")
    t.depends("build")
    t.on_run(function(ctx)
        local bindir = resolve_bindir(ctx)
        local meta = ctx.capture({ "cargo", "metadata", "--format-version", "1", "--no-deps" })
        local target_dir = string.match(meta.stdout, '"target_directory":"([^"]+)"')
            or ctx.env("CARGO_TARGET_DIR")
            or "target"

        ctx.fs.mkdir(bindir)
        local src = ctx.path.join(target_dir, "release", "malm")
        local dst = ctx.path.join(bindir, "malm")
        ctx.fs.copy(src, dst)
        ctx.fs.chmod(dst, 0x1ed) -- 0755
        ctx.print(`installed {dst}`)
    end)
end)

malm.task("install-shell", function(t)
    t.desc("Install shell activation hook for zsh, bash, or fish")
    t.arg("shell", { default = "", desc = "Target shell (zsh, bash, or fish)" })
    t.on_run(function(ctx)
        local bindir = resolve_bindir(ctx)
        local malm_bin = ctx.path.join(bindir, "malm")
        local home = ctx.env("HOME") or ""

        local target_shell = ctx.args.shell
        if target_shell == "" then
            target_shell = ctx.path.basename(ctx.env("SHELL") or "")
        end

        if target_shell == "zsh" then
            local rc_dir = ctx.env("ZDOTDIR") or home
            ctx.fs.mkdir(rc_dir)
            install_posix_hook(ctx, "zsh", ctx.path.join(rc_dir, ".zshrc"), malm_bin)
        elseif target_shell == "bash" then
            install_posix_hook(ctx, "bash", ctx.path.join(home, ".bashrc"), malm_bin)
        elseif target_shell == "fish" then
            local xdg = ctx.env("XDG_CONFIG_HOME") or ctx.path.join(home, ".config")
            local conf_dir = ctx.path.join(xdg, "fish", "conf.d")
            local conf = ctx.path.join(conf_dir, "malm.fish")
            local quoted = fish_quote(malm_bin)
            ctx.fs.mkdir(conf_dir)
            ctx.fs.write(conf, `if test -x {quoted}\n  {quoted} activate fish | source\nend\n`)
            ctx.print(`wrote malm fish hook to {conf} (restart your shell or run: source {conf})`)
        else
            error(
                `unsupported or undetected shell: '{target_shell}' (pass: malm run install-shell zsh|bash|fish)`
            )
        end
    end)
end)

malm.task("uninstall", function(t)
    t.desc("Remove the installed malm binary and any shell hooks added by install-shell")
    t.on_run(function(ctx)
        local bindir = resolve_bindir(ctx)
        local malm_bin = ctx.path.join(bindir, "malm")
        local home = ctx.env("HOME") or ""

        ctx.fs.remove(malm_bin)

        local shells = {
            { name = "zsh", rc = ctx.path.join(ctx.env("ZDOTDIR") or home, ".zshrc") },
            { name = "bash", rc = ctx.path.join(home, ".bashrc") },
        }
        for _, entry in shells do
            local existing = ctx.fs.read(entry.rc)
            if existing ~= nil then
                local line = `if [[ -x {posix_quote(malm_bin)} ]]; then eval "$({posix_quote(malm_bin)} activate {entry.name})"; fi`
                local old = `[[ -x "{malm_bin}" ]] && eval "$("{malm_bin}" activate {entry.name})"`
                local lines = split_lines(existing)
                local found = false
                for _, l in lines do
                    if l == line or l == old then
                        found = true
                        break
                    end
                end
                if found then
                    local kept: { string } = {}
                    for _, l in lines do
                        if l ~= line and l ~= old and l ~= "# malm" then
                            table.insert(kept, l)
                        end
                    end
                    ctx.fs.write(entry.rc, table.concat(kept, "\n") .. "\n")
                    ctx.print(`removed malm {entry.name} hook from {entry.rc}`)
                end
            end
        end

        local xdg = ctx.env("XDG_CONFIG_HOME") or ctx.path.join(home, ".config")
        local conf = ctx.path.join(xdg, "fish", "conf.d", "malm.fish")
        local fish_content = ctx.fs.read(conf)
        if fish_content ~= nil then
            local needle1 = `{fish_quote(malm_bin)} activate fish`
            local needle2 = `"{malm_bin}" activate fish`
            if
                string.find(fish_content, needle1, 1, true) ~= nil
                or string.find(fish_content, needle2, 1, true) ~= nil
            then
                ctx.fs.remove(conf)
                ctx.print(`removed {conf}`)
            end
        end
    end)
end)
