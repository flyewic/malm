use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use malm_backend::{
    Backend, BackendError, BackendRegistry, RealizeRequest, RealizedEnv, ResolveContext,
    SearchResult,
};
use malm_core::env::{ENV_DIFF_VAR, ENV_HASH_VAR, EnvPatch};
use malm_core::lockfile::{LockedPackage, Lockfile, PackageKind};
use malm_core::shell::Shell;
use malm_core::task::TaskError;
use malm_core::version::{PackageSpec, VersionReq};
use tempfile::TempDir;

use super::{
    ConfigTarget, EMPTY_HASH_PREFIX, Engine, EngineError, HookOutput, InstallSummary, TaskDepsMode,
    TaskVisibility,
};
use crate::cache::CleanOptions;
use crate::paths::MalmPaths;

#[derive(Default)]
struct MockState {
    realize_calls: AtomicUsize,
    fail_realize: AtomicBool,
    has_new_release: AtomicBool,
}

struct MockBackend(Arc<MockState>);

impl Backend for MockBackend {
    fn name(&self) -> &'static str {
        "mock"
    }

    fn resolve(
        &self,
        name: &str,
        kind: PackageKind,
        req: &VersionReq,
        ctx: &ResolveContext<'_>,
    ) -> Result<LockedPackage, BackendError> {
        let mut versions = vec!["1.0.0".to_owned(), "1.2.3".to_owned(), "1.2.5".to_owned()];
        if ctx.refresh && self.0.has_new_release.load(Ordering::SeqCst) {
            versions.push("1.2.6".to_owned());
        }
        let best = req
            .select_best(&versions)
            .filter(|_| name != "typo")
            .ok_or_else(|| BackendError::NoMatchingVersion {
                name: name.to_owned(),
                requested: req.to_string(),
                available: versions.join(", "),
            })?;
        Ok(LockedPackage {
            name: name.to_owned(),
            kind,
            backend: "mock".to_owned(),
            requested: req.to_string(),
            resolved_version: best.to_owned(),
            backend_data: toml::Table::new(),
        })
    }

    fn list_versions(&self, _name: &str) -> Result<Vec<String>, BackendError> {
        Ok(vec!["1.2.5".to_owned(), "1.2.3".to_owned()])
    }

    fn search(&self, query: &str) -> Result<Vec<SearchResult>, BackendError> {
        Ok(vec![SearchResult {
            name: query.to_owned(),
            summary: "mock tool".to_owned(),
        }])
    }

    fn realize(&self, req: &RealizeRequest<'_>) -> Result<RealizedEnv, BackendError> {
        self.0.realize_calls.fetch_add(1, Ordering::SeqCst);
        if self.0.fail_realize.load(Ordering::SeqCst) {
            return Err(BackendError::Realize("offline".to_owned()));
        }
        let root = req.cache_dir.join("gcroots").join(req.env_key);
        fs::create_dir_all(&root)?;
        let mut patch = EnvPatch::default();
        for pkg in req.packages {
            patch
                .path_prepend
                .push(format!("/mock/{}-{}/bin", pkg.name, pkg.resolved_version));
        }
        Ok(RealizedEnv {
            patch,
            gc_roots: vec![root],
        })
    }
}

/// Parses the single-quoted `export` / `unset` lines of a zsh script back into an env map.
fn eval(env: &mut BTreeMap<String, String>, script: &str) {
    for line in script.lines() {
        if let Some((key, value)) = line.strip_prefix("export ").and_then(|l| l.split_once('=')) {
            env.insert(key.to_owned(), value.trim_matches('\'').to_owned());
        } else if let Some(key) = line.strip_prefix("unset ") {
            env.remove(key);
        }
    }
}

struct Fixture {
    tmp: TempDir,
    state: Arc<MockState>,
    engine: Engine,
    env: BTreeMap<String, String>,
}

impl Fixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let paths = MalmPaths {
            config_dir: tmp.path().join("config"),
            cache_dir: tmp.path().join("cache"),
        };
        fs::create_dir_all(&paths.config_dir).unwrap();
        fs::write(
            paths.global_config_file(),
            "[settings]\ndefault_backend = \"mock\"\n",
        )
        .unwrap();
        let state = Arc::new(MockState::default());
        let mut registry = BackendRegistry::new();
        registry.register(Box::new(MockBackend(Arc::clone(&state))));
        Self {
            tmp,
            state,
            engine: Engine::new(paths, registry),
            env: BTreeMap::from([("PATH".to_owned(), "/usr/bin".to_owned())]),
        }
    }

    fn project(&self, name: &str, config: &str) -> PathBuf {
        let dir = self.tmp.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("malm.toml"), config).unwrap();
        dir
    }

    fn enable_auto_build(&self) {
        fs::write(
            self.engine.paths().global_config_file(),
            "[settings]\ndefault_backend = \"mock\"\nauto_build = true\n",
        )
        .unwrap();
    }

    /// Runs the hook and applies its script, like a shell prompt would.
    fn prompt(&mut self, dir: &Path) -> HookOutput {
        let out = self
            .engine
            .hook_env(dir, Shell::Zsh, &self.env, &|_| {})
            .unwrap();
        eval(&mut self.env, &out.script);
        out
    }

    fn ephemeral(&self, spec: &str) {
        let spec = PackageSpec::parse(spec).unwrap();
        drop(
            self.engine
                .ephemeral_env(&[spec], PackageKind::Tool, None)
                .unwrap(),
        );
    }

    fn use_tool(&self, dir: &Path, spec: &str) -> Result<InstallSummary, EngineError> {
        self.engine.use_packages(
            &dir.join("malm.toml"),
            dir,
            ConfigTarget::Project,
            &[PackageSpec::parse(spec).unwrap()],
            PackageKind::Tool,
            None,
        )
    }
}

fn read(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name)).unwrap()
}

#[test]
fn warns_once_then_activates_after_install_and_reverts_on_leave() {
    let mut fx = Fixture::new();
    let dir = fx.project("p", "[tools]\ndemo = \"1.2\"\n[env]\nHELLO = \"world\"\n");

    assert!(fx.prompt(&dir).notice.unwrap().contains("malm install"));
    assert_eq!(fx.prompt(&dir), HookOutput::default());

    let summary = fx.engine.install(&dir).unwrap();
    assert!(summary.lockfile_updated);
    assert!(dir.join("malm.lock").is_file());

    assert!(fx.prompt(&dir).notice.is_none());
    assert_eq!(fx.env["PATH"], "/mock/demo-1.2.5/bin:/usr/bin");
    assert_eq!(fx.env["HELLO"], "world");
    assert!(fx.env.contains_key(ENV_DIFF_VAR));
    assert_eq!(fx.prompt(&dir), HookOutput::default());

    let outside = fx.tmp.path().to_path_buf();
    fx.prompt(&outside);
    assert_eq!(fx.env["PATH"], "/usr/bin");
    assert!(!fx.env.contains_key("HELLO"));
    assert!(!fx.env.contains_key(ENV_DIFF_VAR));
    // Only the marker for the global config, which declares nothing, is left.
    assert!(fx.env[ENV_HASH_VAR].starts_with(EMPTY_HASH_PREFIX));
    assert_eq!(fx.prompt(&outside), HookOutput::default());
}

#[test]
fn project_cannot_enable_auto_build() {
    let mut fx = Fixture::new();
    let dir = fx.project(
        "p",
        "[settings]\nauto_build = true\n[tools]\ndemo = \"1\"\n",
    );
    assert!(fx.prompt(&dir).notice.unwrap().contains("malm install"));
    assert_eq!(fx.state.realize_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn child_install_keeps_shadowed_pins_and_adds_inherited_ones() {
    let fx = Fixture::new();
    let parent = fx.project("p", "[tools]\nshared = \"1.0\"\n");
    fx.engine.install(&parent).unwrap();
    fs::write(
        parent.join("malm.toml"),
        "[tools]\nshared = \"1.0\"\npar = \"1\"\n",
    )
    .unwrap();
    let child = fx.project("p/child", "[tools]\nshared = \"1.2\"\n");
    fx.engine.install(&child).unwrap();

    let pins = |dir: &Path| {
        let lock = Lockfile::from_toml_str(&read(dir, "malm.lock")).unwrap();
        let versions = lock.packages.into_values();
        versions
            .map(|p| (p.name, p.resolved_version))
            .collect::<BTreeMap<_, _>>()
    };
    assert_eq!(pins(&parent)["shared"], "1.0.0");
    assert_eq!(pins(&parent)["par"], "1.2.5");
    assert_eq!(
        pins(&child),
        BTreeMap::from([("shared".to_owned(), "1.2.5".to_owned())])
    );
}

#[test]
fn failures_revert_the_previous_env_and_are_reported_once() {
    let mut fx = Fixture::new();
    let good = fx.project("good", "[env]\nSECRET = \"1\"\n");
    fx.engine.install(&good).unwrap();

    let broken = fx.project("broken", "tools = [[\n");
    fx.prompt(&good);
    let notice = fx.prompt(&broken).notice.unwrap();
    assert!(notice.contains("broken/malm.toml"), "{notice}");
    assert!(!fx.env.contains_key("SECRET"));
    assert_eq!(fx.prompt(&broken), HookOutput::default());

    fx.enable_auto_build();
    fx.engine.install(&good).unwrap();
    let offline = fx.project("offline", "[tools]\ndemo = \"1\"\n");
    fx.state.fail_realize.store(true, Ordering::SeqCst);
    fx.prompt(&good);
    assert!(fx.prompt(&offline).notice.unwrap().contains("offline"));
    assert!(!fx.env.contains_key("SECRET"));
    fx.prompt(&offline);
    fx.prompt(&offline);
    assert_eq!(fx.state.realize_calls.load(Ordering::SeqCst), 1);

    fx.state.fail_realize.store(false, Ordering::SeqCst);
    fx.engine.install(&offline).unwrap();
    fx.prompt(&offline);
    assert_eq!(fx.env["PATH"], "/mock/demo-1.2.5/bin:/usr/bin");
}

#[test]
fn reapplies_when_a_child_shell_reset_path() {
    let mut fx = Fixture::new();
    let dir = fx.project("p", "[tools]\ndemo = \"1.2\"\n");
    fx.engine.install(&dir).unwrap();
    fx.prompt(&dir);
    fx.env.insert("PATH".to_owned(), "/bin".to_owned());
    fx.prompt(&dir);
    assert_eq!(fx.env["PATH"], "/mock/demo-1.2.5/bin:/bin");
}

#[test]
fn failed_use_and_update_leave_files_untouched() {
    let fx = Fixture::new();
    let dir = fx.project("p", "# keep me\n[tools]\ndemo = \"1\" # pinned\n");
    fx.engine.install(&dir).unwrap();
    let (config, lock) = (read(&dir, "malm.toml"), read(&dir, "malm.lock"));

    assert!(fx.use_tool(&dir, "typo").is_err());
    fx.state.fail_realize.store(true, Ordering::SeqCst);
    fx.state.has_new_release.store(true, Ordering::SeqCst);
    assert!(fx.use_tool(&dir, "other").is_err());
    assert!(fx.engine.update(&dir, &[]).is_err());
    assert_eq!(read(&dir, "malm.toml"), config);
    assert_eq!(read(&dir, "malm.lock"), lock);

    fx.state.fail_realize.store(false, Ordering::SeqCst);
    fx.use_tool(&dir, "other@1.0").unwrap();
    let edited = read(&dir, "malm.toml");
    assert!(edited.contains("# keep me"));
    assert!(edited.contains("demo = \"1\" # pinned"));
    assert!(edited.contains("other = \"1.0\""));
}

#[test]
fn use_creates_a_config() {
    let mut fx = Fixture::new();
    let dir = fx.tmp.path().join("new");
    fs::create_dir_all(&dir).unwrap();
    fx.use_tool(&dir, "demo").unwrap();
    assert!(fx.prompt(&dir).notice.is_none());
    assert_eq!(fx.env["PATH"], "/mock/demo-1.2.5/bin:/usr/bin");
}

#[test]
fn remove_sticks_even_when_the_rebuild_fails() {
    let fx = Fixture::new();
    let dir = fx.project("p", "[tools]\na = \"1\"\nb = \"1\"\n");
    fx.engine.install(&dir).unwrap();
    fx.state.fail_realize.store(true, Ordering::SeqCst);

    let remove = |name: &str| {
        fx.engine
            .remove_packages(
                &dir.join("malm.toml"),
                &dir,
                ConfigTarget::Project,
                &[name.to_owned()],
                None,
            )
            .unwrap()
    };
    let summary = remove("a");
    assert_eq!(summary.removed, vec!["a"]);
    assert!(summary.rebuild_error.is_some());
    assert_eq!(read(&dir, "malm.toml"), "[tools]\nb = \"1\"\n");
    let lock = Lockfile::from_toml_str(&read(&dir, "malm.lock")).unwrap();
    assert_eq!(lock.packages.len(), 1);

    fx.state.fail_realize.store(false, Ordering::SeqCst);
    assert!(remove("b").rebuild_error.is_none());
    assert!(!dir.join("malm.lock").exists());
}

#[test]
fn update_refreshes_own_packages_and_rejects_others() {
    let fx = Fixture::new();
    let parent = fx.project("p", "[tools]\npar = \"1\"\n");
    fx.engine.install(&parent).unwrap();
    let child = fx.project("p/child", "[tools]\nkid = \"1\"\n");
    fx.engine.install(&child).unwrap();
    let lock = Lockfile::from_toml_str(&read(&child, "malm.lock")).unwrap();
    assert!(lock.get(PackageKind::Tool, "par").is_none());

    fx.state.has_new_release.store(true, Ordering::SeqCst);
    let summary = fx.engine.update(&child, &[]).unwrap();
    let versions: BTreeMap<&str, &str> = summary
        .packages
        .iter()
        .map(|p| (p.name.as_str(), p.resolved_version.as_str()))
        .collect();
    assert_eq!(versions["kid"], "1.2.6");
    assert_eq!(versions["par"], "1.2.5");

    assert!(matches!(
        fx.engine.update(&child, &["par".to_owned()]),
        Err(EngineError::InheritedPackage { .. })
    ));
    assert!(matches!(
        fx.engine.update(&child, &["nope".to_owned()]),
        Err(EngineError::UnknownPackage(_))
    ));
}

#[test]
fn clean_drops_superseded_and_deleted_projects_only() {
    let mut fx = Fixture::new();
    let kept = fx.project("kept", "[tools]\ndemo = \"1\"\n");
    fx.engine.install(&kept).unwrap();
    fx.use_tool(&kept, "other").unwrap();
    let gone = fx.project("gone", "[tools]\ndemo = \"1\"\n");
    fx.engine.install(&gone).unwrap();
    fs::remove_dir_all(&gone).unwrap();
    fx.ephemeral("demo");

    let stale = CleanOptions {
        dry_run: true,
        stale: true,
        ..CleanOptions::default()
    };
    assert_eq!(fx.engine.clean(&stale).unwrap().removed_envs.len(), 2);
    let stale = CleanOptions {
        dry_run: false,
        ..stale
    };
    assert_eq!(fx.engine.clean(&stale).unwrap().removed_envs.len(), 2);
    assert_eq!(fx.engine.clean(&stale).unwrap().removed_envs.len(), 0);
    assert!(fx.prompt(&kept).notice.is_none());
    assert_eq!(fx.env[ENV_HASH_VAR].len(), 64);
}

#[test]
fn clean_supports_ignore_and_ephemeral_filters() {
    let fx = Fixture::new();
    let kept = fx.project("kept", "[tools]\ndemo = \"1\"\n");
    fx.engine.install(&kept).unwrap();
    fx.ephemeral("demo");
    let opts = CleanOptions {
        all: true,
        ignore_repos: vec![kept.clone()],
        ..CleanOptions::default()
    };
    assert_eq!(fx.engine.clean(&opts).unwrap().removed_envs.len(), 1);
    assert!(fx.engine.doctor(&kept, &fx.env).cached);
}

#[test]
fn auto_gc_runs_after_every_command_releases_its_locks() {
    let fx = Fixture::new();
    fs::write(
        fx.engine.paths().global_config_file(),
        "[settings]\ndefault_backend = \"mock\"\n[gc]\nenabled = true\ninterval = \"0s\"\nstale = true\n",
    )
    .unwrap();
    let dir = fx.project("p", "[tools]\ndemo = \"1\"\n");
    let envs = || fs::read_dir(fx.engine.paths().envs_dir()).unwrap().count();

    fx.engine.install(&dir).unwrap();
    fx.use_tool(&dir, "other").unwrap();
    assert_eq!(envs(), 1);
    fx.state.has_new_release.store(true, Ordering::SeqCst);
    fx.engine.update(&dir, &[]).unwrap();
    assert_eq!(envs(), 1);
    fs::remove_dir_all(&dir).unwrap();
    fx.ephemeral("demo");
    assert_eq!(envs(), 1);
}

#[test]
fn a_missing_cache_entry_is_noticed_while_the_env_is_active() {
    let mut fx = Fixture::new();
    let dir = fx.project("p", "[tools]\ndemo = \"1\"\n");
    fx.engine.install(&dir).unwrap();
    fx.prompt(&dir);
    fs::remove_dir_all(fx.engine.paths().envs_dir()).unwrap();
    assert!(fx.prompt(&dir).notice.unwrap().contains("malm install"));
    assert_eq!(fx.env["PATH"], "/usr/bin");
}

#[cfg(unix)]
#[test]
fn global_use_writes_through_symlinks() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let fx = Fixture::new();
    let link = fx.engine.paths().global_config_file();
    let real = fx.tmp.path().join("dotfiles.toml");
    fs::rename(&link, &real).unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
    symlink("../dotfiles.toml", &link).unwrap();

    fx.engine
        .use_packages(
            &link,
            fx.tmp.path(),
            ConfigTarget::Global,
            &[PackageSpec::parse("demo").unwrap()],
            PackageKind::Tool,
            None,
        )
        .unwrap();
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert!(fs::read_to_string(&real).unwrap().contains("demo"));
    assert_eq!(
        fs::metadata(&real).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(fx.engine.paths().global_lock_file().is_file());
}

#[test]
fn global_use_keeps_a_built_project_active() {
    let mut fx = Fixture::new();
    let built = fx.project("built", "[tools]\ndemo = \"1\"\n");
    let unbuilt = fx.project("unbuilt", "[tools]\ndemo = \"1\"\n");
    fx.engine.install(&built).unwrap();
    for (dir, spec) in [(&built, "one"), (&unbuilt, "two")] {
        fx.engine
            .use_packages(
                &fx.engine.paths().global_config_file(),
                dir,
                ConfigTarget::Global,
                &[PackageSpec::parse(spec).unwrap()],
                PackageKind::Tool,
                None,
            )
            .unwrap();
        let is_built = spec == "one";
        assert_eq!(fx.prompt(dir).notice.is_none(), is_built, "{spec}");
    }
}

#[test]
fn concurrent_updates_do_not_lose_writes() {
    let fx = Fixture::new();
    let dir = fx.project("p", "[tools]\n");
    std::thread::scope(|scope| {
        for idx in 0..8 {
            let (fx, dir) = (&fx, &dir);
            scope.spawn(move || fx.use_tool(dir, &format!("tool{idx}")).unwrap());
        }
    });
    let lock = Lockfile::from_toml_str(&read(&dir, "malm.lock")).unwrap();
    assert_eq!(lock.packages.len(), 8);
}

#[test]
fn bare_run_requires_default_task() {
    let fx = Fixture::new();
    let dir = fx.project("p", "[tasks.test]\nrun = \"echo ok\"\n");
    let err = fx
        .engine
        .plan_task_run(&dir, None, &[], TaskDepsMode::IncludeDeps)
        .unwrap_err();
    assert!(matches!(err, EngineError::Task(TaskError::NoDefaultTask)));
}

#[test]
fn luau_overlays_toml_and_prepares_task_dag() {
    let fx = Fixture::new();
    let dir = fx.project(
        "hybrid",
        r#"
[tools]
demo = "1"
"#,
    );
    fs::write(
        dir.join("malm.luau"),
        r#"
--!strict
local malm = require("@malm")
return malm.config({
    settings = { default_task = "build" },
    env = { MODE = "scripted" },
    tasks = {
        prep = {
            desc = "Prepare",
            run = "echo prep",
            private = true,
        },
        build = {
            desc = "Build",
            depends = { "prep" },
            args = {
                { name = "target", default = "debug" },
            },
            run = "echo build {{target}}",
        },
    },
})
"#,
    )
    .unwrap();

    let report = fx.engine.check_project(&dir).unwrap();
    assert_eq!(report.tools, 1);
    assert_eq!(report.tasks, 2);
    // Global config.toml + project malm.toml + project malm.luau (toml before luau).
    assert_eq!(report.config_files.len(), 3);
    assert!(report.config_files[1].ends_with("malm.toml"));
    assert!(report.config_files[2].ends_with("malm.luau"));

    let public_tasks = fx
        .engine
        .list_tasks(&dir, TaskVisibility::PublicOnly)
        .unwrap();
    assert_eq!(public_tasks.len(), 1);
    assert_eq!(public_tasks[0].name, "build");

    let all_tasks = fx
        .engine
        .list_tasks(&dir, TaskVisibility::IncludePrivate)
        .unwrap();
    assert_eq!(all_tasks.len(), 2);
    assert!(
        all_tasks
            .iter()
            .any(|task| task.name == "build" && task.default)
    );

    let plan = fx
        .engine
        .plan_task_run(
            &dir,
            Some("build"),
            &["release".into()],
            TaskDepsMode::IncludeDeps,
        )
        .unwrap();
    assert_eq!(plan.steps.len(), 2);
    assert_eq!(plan.steps[0].name, "prep");
    assert_eq!(plan.steps[1].name, "build");
    assert_eq!(plan.steps[1].commands, vec!["echo build 'release'"]);

    let default_plan = fx
        .engine
        .plan_task_run(&dir, None, &[], TaskDepsMode::IncludeDeps)
        .unwrap();
    assert_eq!(default_plan.steps.len(), 2);
    assert_eq!(default_plan.steps[1].commands, vec!["echo build 'debug'"]);
    // Planning alone must not write malm.lock.
    assert!(!dir.join("malm.lock").exists());

    let env_patch = fx.engine.resolve_project_env(&dir).unwrap();
    assert_eq!(
        env_patch.env_set.get("MODE").map(String::as_str),
        Some("scripted")
    );
    // After resolving, the cache key must match `discover_raw` and `malm use` must preserve `malm.toml`.
    let doc = fx.engine.doctor(&dir, &BTreeMap::new());
    assert!(doc.cached, "hybrid dir must hit cache after install");
    fx.use_tool(&dir, "second").unwrap();
    let toml_text = read(&dir, "malm.toml");
    assert!(toml_text.contains("demo"));
    assert!(toml_text.contains("second"));
    // Updating a package declared in `malm.toml` must work even when `malm.luau` coexists.
    fx.engine.update(&dir, &["demo".into()]).unwrap();
}

#[test]
fn hook_env_does_not_evaluate_malm_luau_when_auto_build_is_false() {
    let mut fx = Fixture::new();
    let dir = fx.tmp.path().join("untrusted-luau");
    fs::create_dir_all(&dir).unwrap();
    // Syntax error in malm.luau would produce `failed:` if evaluated; with auto_build=false it must be `miss:`.
    fs::write(dir.join("malm.luau"), "local broken = (").unwrap();
    let out = fx.prompt(&dir);
    assert!(
        out.notice
            .as_deref()
            .is_some_and(|n| n.contains("run 'malm install'")),
        "expected miss notice without evaluating malm.luau, got: {:?}",
        out.notice
    );
}

#[test]
fn global_cache_injects_env_and_project_can_override_it() {
    let mut fx = Fixture::new();
    let global_cfg = fx.engine.paths().global_config_file();
    fs::create_dir_all(global_cfg.parent().unwrap()).unwrap();
    fs::write(
        &global_cfg,
        r#"
[settings]
default_backend = "mock"

[cache]
go = true

[cache.sccache]
enabled = true
size = "4G"

[cache.cargo]
target_dir = "per_parent"
"#,
    )
    .unwrap();

    let ws = fx.tmp.path().join("work");
    let app_a = ws.join("app-a");
    let app_b = ws.join("app-b");
    fs::create_dir_all(&app_a).unwrap();
    fs::create_dir_all(&app_b).unwrap();
    fs::write(app_a.join("malm.toml"), "[tools]\ndemo = \"1.2\"\n").unwrap();
    fs::write(app_b.join("malm.toml"), "[env]\nRUSTC_WRAPPER = \"\"\n").unwrap();

    let patch_a = fx.engine.resolve_project_env(&app_a).unwrap();
    let patch_b = fx.engine.resolve_project_env(&app_b).unwrap();
    let shared = fx.engine.paths().shared_cache_dir();

    assert_eq!(patch_a.env_set["RUSTC_WRAPPER"], "sccache");
    assert_eq!(
        patch_a.env_set["SCCACHE_DIR"],
        shared.join("sccache").to_string_lossy()
    );
    assert_eq!(patch_a.env_set["SCCACHE_CACHE_SIZE"], "4G");
    assert_eq!(
        patch_a.env_set["GOCACHE"],
        shared.join("go-build").to_string_lossy()
    );
    // Same parent directory -> same bucketed CARGO_TARGET_DIR.
    assert_eq!(
        patch_a.env_set["CARGO_TARGET_DIR"],
        patch_b.env_set["CARGO_TARGET_DIR"]
    );
    assert!(
        patch_a.env_set["CARGO_TARGET_DIR"]
            .starts_with(&shared.join("cargo-target").to_string_lossy().into_owned())
    );
    // Project [env] overrides global [cache].
    assert_eq!(patch_b.env_set["RUSTC_WRAPPER"], "");

    // Activation via hook_env exports the injected vars.
    let out = fx.prompt(&app_a);
    assert!(out.notice.is_none());
    assert_eq!(fx.env["RUSTC_WRAPPER"], "sccache");
}

struct FlakeMockBackend {
    host_present: AtomicBool,
    resolve_calls: AtomicUsize,
    last_refresh: AtomicBool,
    last_pkg_dir: std::sync::Mutex<Option<PathBuf>>,
}

struct FlakeBackendWrap(Arc<FlakeMockBackend>);

impl Backend for FlakeBackendWrap {
    fn name(&self) -> &'static str {
        "nix"
    }

    fn resolve(
        &self,
        name: &str,
        kind: PackageKind,
        req: &VersionReq,
        ctx: &ResolveContext<'_>,
    ) -> Result<LockedPackage, BackendError> {
        self.0.resolve_calls.fetch_add(1, Ordering::SeqCst);
        self.0.last_refresh.store(ctx.refresh, Ordering::SeqCst);
        let mut data = toml::Table::new();
        if ctx.flake_ref.is_some() {
            data.insert("explicit_flake".to_owned(), toml::Value::Boolean(true));
        }
        Ok(LockedPackage {
            name: name.to_owned(),
            kind,
            backend: "nix".to_owned(),
            requested: ctx.flake_ref.map_or_else(|| req.to_string(), str::to_owned),
            resolved_version: "1.100.0".to_owned(),
            backend_data: data,
        })
    }

    fn list_versions(&self, _name: &str) -> Result<Vec<String>, BackendError> {
        Ok(vec!["1.100.0".to_owned()])
    }

    fn search(&self, _query: &str) -> Result<Vec<SearchResult>, BackendError> {
        Ok(Vec::new())
    }

    fn realize(&self, req: &RealizeRequest<'_>) -> Result<RealizedEnv, BackendError> {
        if let Some(dir) = req
            .package_dirs
            .get(&(PackageKind::Tool, "rust".to_owned()))
        {
            *self.0.last_pkg_dir.lock().unwrap() = Some(dir.clone());
        }
        let root = req.cache_dir.join("gcroots").join(req.env_key);
        fs::create_dir_all(&root)?;
        Ok(RealizedEnv {
            patch: EnvPatch::default(),
            gc_roots: vec![root],
        })
    }

    fn has_host_platform(&self, _pkg: &LockedPackage) -> bool {
        self.0.host_present.load(Ordering::SeqCst)
    }
}

struct AquaStubBackend;

impl Backend for AquaStubBackend {
    fn name(&self) -> &'static str {
        "aqua"
    }
    fn resolve(
        &self,
        _name: &str,
        _kind: PackageKind,
        _req: &VersionReq,
        _ctx: &ResolveContext<'_>,
    ) -> Result<LockedPackage, BackendError> {
        Err(BackendError::Realize("unused".to_owned()))
    }
    fn list_versions(&self, _name: &str) -> Result<Vec<String>, BackendError> {
        Ok(Vec::new())
    }
    fn search(&self, _query: &str) -> Result<Vec<SearchResult>, BackendError> {
        Ok(Vec::new())
    }
    fn realize(&self, _req: &RealizeRequest<'_>) -> Result<RealizedEnv, BackendError> {
        Ok(RealizedEnv::default())
    }
}

#[test]
fn flake_specs_validate_list_and_re_resolve_on_missing_host_platform() {
    let tmp = TempDir::new().unwrap();
    let backend = Arc::new(FlakeMockBackend {
        host_present: AtomicBool::new(true),
        resolve_calls: AtomicUsize::new(0),
        last_refresh: AtomicBool::new(true),
        last_pkg_dir: std::sync::Mutex::new(None),
    });

    let mut reg = BackendRegistry::new();
    reg.register(Box::new(FlakeBackendWrap(Arc::clone(&backend))));
    reg.register(Box::new(AquaStubBackend));
    let paths = MalmPaths {
        config_dir: tmp.path().join("config"),
        cache_dir: tmp.path().join("cache"),
    };
    let engine = Engine::new(paths, reg);

    let parent = tmp.path().join("parent");
    let child = parent.join("child");
    fs::create_dir_all(&child).unwrap();
    fs::write(
        parent.join("malm.toml"),
        "[tools]\nrust = { flake = \".#dev-rust\" }\n",
    )
    .unwrap();
    fs::write(child.join("malm.toml"), "[env]\nFOO = \"bar\"\n").unwrap();

    engine.install(&child).unwrap();
    assert_eq!(backend.resolve_calls.load(Ordering::SeqCst), 1);
    // Inherited parent flake passes parent's dir in `package_dirs`, not child's dir.
    assert_eq!(
        backend.last_pkg_dir.lock().unwrap().as_deref(),
        Some(parent.as_path())
    );

    // Clean validate on nix, unsupported_flake error on --backend aqua.
    let ok_report = engine.validate_project(&child, None).unwrap();
    assert!(ok_report.ok);
    assert_eq!(ok_report.diagnostics, []);

    let aqua_report = engine.validate_project(&child, Some("aqua")).unwrap();
    assert!(!aqua_report.ok);
    assert!(
        aqua_report
            .diagnostics
            .iter()
            .any(|d| d.code == "unsupported_flake")
    );

    // When `has_host_platform` returns false, `list_packages` reports unlocked and `install`
    // re-resolves with `refresh = false`.
    backend.host_present.store(false, Ordering::SeqCst);
    let listed = engine.list_packages(&child).unwrap();
    assert_eq!(listed[0].locked, None);

    engine.install(&child).unwrap();
    assert_eq!(backend.resolve_calls.load(Ordering::SeqCst), 2);
    assert!(!backend.last_refresh.load(Ordering::SeqCst));
}

struct DevShellMockBackend {
    calls: AtomicUsize,
    last_shell_hook: AtomicBool,
}

struct DevShellBackendWrap(Arc<DevShellMockBackend>);

impl Backend for DevShellBackendWrap {
    fn name(&self) -> &'static str {
        "nix"
    }

    fn resolve(
        &self,
        name: &str,
        kind: PackageKind,
        req: &VersionReq,
        _ctx: &ResolveContext<'_>,
    ) -> Result<LockedPackage, BackendError> {
        Ok(LockedPackage {
            name: name.to_owned(),
            kind,
            backend: "nix".to_owned(),
            requested: req.to_string(),
            resolved_version: "1.0.0".to_owned(),
            backend_data: toml::Table::new(),
        })
    }

    fn list_versions(&self, _name: &str) -> Result<Vec<String>, BackendError> {
        Ok(vec!["1.0.0".to_owned()])
    }

    fn search(&self, _query: &str) -> Result<Vec<SearchResult>, BackendError> {
        Ok(Vec::new())
    }

    fn realize(&self, req: &RealizeRequest<'_>) -> Result<RealizedEnv, BackendError> {
        let mut patch = EnvPatch::default();
        for pkg in req.packages {
            patch
                .path_prepend
                .push(format!("/nix/store/tool-{}/bin", pkg.name));
        }
        Ok(RealizedEnv {
            patch,
            gc_roots: Vec::new(),
        })
    }

    fn realize_flake_dev_shell(
        &self,
        req: &malm_backend::FlakeDevShellRequest<'_>,
    ) -> Result<RealizedEnv, BackendError> {
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        self.0
            .last_shell_hook
            .store(req.run_shell_hook, Ordering::SeqCst);
        let mut patch = EnvPatch::default();
        patch
            .path_prepend
            .push("/nix/store/flake-rust/bin".to_owned());
        patch
            .env_set
            .insert("FLAKE_VAR".to_owned(), "from-flake".to_owned());
        patch
            .env_set
            .insert("SHARED_VAR".to_owned(), "from-flake".to_owned());
        if req.run_shell_hook {
            patch.env_set.insert("HOOK_RAN".to_owned(), "1".to_owned());
        }
        Ok(RealizedEnv {
            patch,
            gc_roots: Vec::new(),
        })
    }
}

#[test]
fn flake_devshell_layers_watches_auto_flake_and_ephemeral() {
    let tmp = TempDir::new().unwrap();
    let mock = Arc::new(DevShellMockBackend {
        calls: AtomicUsize::new(0),
        last_shell_hook: AtomicBool::new(false),
    });
    let mut reg = BackendRegistry::new();
    reg.register(Box::new(DevShellBackendWrap(Arc::clone(&mock))));
    let paths = MalmPaths {
        config_dir: tmp.path().join("config"),
        cache_dir: tmp.path().join("cache"),
    };
    fs::create_dir_all(&paths.config_dir).unwrap();
    fs::write(
        paths.global_config_file(),
        "[settings]\nauto_build = true\nauto_flake = true\n",
    )
    .unwrap();
    let engine = Engine::new(paths, reg);

    // 1. Explicit [flake] + [tools] + [env] + watch invalidation + shell_hook gating.
    let proj = tmp.path().join("proj");
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("flake.nix"), "{ outputs = _: {}; }").unwrap();
    fs::write(proj.join("rust-toolchain.toml"), "channel = \"1.85\"").unwrap();
    fs::write(
        proj.join("malm.toml"),
        r#"
[flake]
dev_shell = ".#default"
watch = ["rust-toolchain.toml"]
shell_hook = true

[tools]
ripgrep = "latest"

[env]
SHARED_VAR = "from-malm"
"#,
    )
    .unwrap();

    // Auto-build on `cd` must NOT execute shell_hook when global `allow_shell_hook` is false.
    let empty_env = BTreeMap::new();
    let hook_out = engine
        .hook_env(&proj, Shell::Bash, &empty_env, &|_| {})
        .unwrap();
    assert_ne!(hook_out.script, "");
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
    assert!(!mock.last_shell_hook.load(Ordering::SeqCst));
    assert!(hook_out.script.contains("FLAKE_VAR"));
    assert!(hook_out.script.contains("from-malm"));
    let tool_pos = hook_out.script.find("/nix/store/tool-ripgrep/bin").unwrap();
    let flake_pos = hook_out.script.find("/nix/store/flake-rust/bin").unwrap();
    assert!(tool_pos < flake_pos);

    // Explicit `malm install` honors shell_hook = true.
    engine.install(&proj).unwrap();
    assert!(mock.last_shell_hook.load(Ordering::SeqCst));
    let doctor = engine.doctor(&proj, &empty_env);
    assert_eq!(doctor.flake_dev_shell.as_deref(), Some(".#default"));
    assert!(doctor.cached);

    // Changing a watched file invalidates cache and `clean --stale` removes it.
    fs::write(proj.join("rust-toolchain.toml"), "channel = \"1.86\"").unwrap();
    assert!(!engine.doctor(&proj, &empty_env).cached);
    let stale_report = engine
        .clean(&CleanOptions {
            stale: true,
            ..CleanOptions::default()
        })
        .unwrap();
    assert_eq!(stale_report.removed_envs.len(), 1);

    // 2. Bare flake.nix repo with global auto_flake = true requires one-time `malm install`.
    let bare = tmp.path().join("bare-flake");
    fs::create_dir_all(&bare).unwrap();
    fs::write(bare.join("flake.nix"), "{ outputs = _: {}; }").unwrap();

    let bare_hook = engine
        .hook_env(&bare, Shell::Bash, &empty_env, &|_| {})
        .unwrap();
    assert!(
        bare_hook
            .notice
            .unwrap_or_default()
            .contains("malm install")
    );
    assert_eq!(mock.calls.load(Ordering::SeqCst), 2);

    engine.install(&bare).unwrap();
    assert_eq!(mock.calls.load(Ordering::SeqCst), 3);
    let bare_hit = engine
        .hook_env(&bare, Shell::Bash, &empty_env, &|_| {})
        .unwrap();
    assert!(bare_hit.notice.is_none());
    assert!(bare_hit.script.contains("FLAKE_VAR"));

    // 3. Ephemeral flake devShell caches and reuses entry.
    let eph1 = engine
        .ephemeral_flake_env(&bare, ".#default", crate::ShellHookMode::Skip)
        .unwrap();
    assert_eq!(
        eph1.env_set.get("FLAKE_VAR").map(String::as_str),
        Some("from-flake")
    );
    let calls_after_eph1 = mock.calls.load(Ordering::SeqCst);
    let _eph2 = engine
        .ephemeral_flake_env(&bare, ".#default", crate::ShellHookMode::Skip)
        .unwrap();
    assert_eq!(mock.calls.load(Ordering::SeqCst), calls_after_eph1);
}
