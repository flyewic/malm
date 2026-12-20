//! Precomputed environment cache and granular garbage collection.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use malm_core::env::EnvPatch;
use malm_core::gc::ResolvedGcConfig;
use serde::{Deserialize, Serialize};

use crate::discovery::{RawLayer, discover_raw_with_global, global_layer};
use crate::paths::MalmPaths;
use crate::write_atomic;

/// Current on-disk cache schema version.
pub const CACHE_SCHEMA_VERSION: u32 = 2;

/// Minimum age before `clean()` removes unreferenced temp files or GC root directories,
/// protecting concurrent in-flight builds.
const GC_GRACE_PERIOD: Duration = Duration::from_secs(60);

/// Throttle `mtime` bumps on cache hits so every prompt doesn't issue a write syscall
/// while keeping short `--older-than` windows (e.g. `30m`) accurate.
const MTIME_TOUCH_INTERVAL: Duration = Duration::from_mins(5);

/// Tracks where a cached environment originated so cleanup rules can filter by repo or ephemerality.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EnvSource {
    /// Legacy or unknown source.
    #[default]
    Unknown,
    /// Project environment backed by one or more `malm.toml` / global `config.toml` files.
    Project {
        /// Ordered config file paths (last is the closest project config).
        config_paths: Vec<PathBuf>,
    },
    /// Ad-hoc environment created by `malm shell` or `malm x`.
    Ephemeral {
        /// Package names included in the ephemeral environment.
        packages: Vec<String>,
    },
}

/// Minimal header for validating a cache hit without deserializing `EnvPatch` or `EnvSource`.
#[derive(Deserialize)]
struct CachedEnvHeader {
    #[serde(default)]
    version: u32,
    env_key: String,
    #[serde(default)]
    gc_roots: Vec<PathBuf>,
}

/// A cached realized environment stored under `<cache_dir>/envs/<env_key>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedEnv {
    /// Cache schema version (mismatch invalidates the entry).
    #[serde(default)]
    pub version: u32,
    /// Deterministic `blake3` environment key.
    pub env_key: String,
    /// Origin metadata for granular cleanup (repo paths or ephemeral package list).
    #[serde(default)]
    pub source: EnvSource,
    /// Complete merged [`EnvPatch`] (all backends + `[env]` vars).
    pub patch: EnvPatch,
    /// GC root symlinks or paths that must still resolve for this cache entry to be valid.
    #[serde(default)]
    pub gc_roots: Vec<PathBuf>,
}

/// Per-path retention override with `~` expanded to an absolute path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandedGcRule {
    /// Directory prefix to match.
    pub path: PathBuf,
    /// Optional retention duration override.
    pub older_than: Option<Duration>,
    /// If `true`, never clean environments under `path`.
    pub ignore: bool,
}

/// Granular options controlling [`EnvCache::clean`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "maps independent CLI cleanup flags and [gc] policy toggles"
)]
pub struct CleanOptions {
    /// Preview actions without deleting anything.
    pub dry_run: bool,
    /// Clean all non-ignored envs, GC roots, and index files.
    pub all: bool,
    /// Clean envs whose project config was deleted or whose hash changed.
    pub stale: bool,
    /// Clean all cached `malm shell` / `malm x` ephemeral environments.
    pub ephemeral: bool,
    /// Clean ephemeral environments unused for longer than this duration.
    pub ephemeral_older_than: Option<Duration>,
    /// Clean project environments unused for longer than this duration.
    pub older_than: Option<Duration>,
    /// Clean all cached Nixhub index files.
    pub index: bool,
    /// Clean Nixhub index files older than this duration.
    pub index_older_than: Option<Duration>,
    /// If non-empty, restrict project cleanup to envs matching one of these prefixes.
    pub include_repos: Vec<PathBuf>,
    /// Never clean project envs matching any of these prefixes (wins over `include_repos`).
    pub ignore_repos: Vec<PathBuf>,
    /// Per-path retention overrides (most specific matching prefix wins).
    pub rules: Vec<ExpandedGcRule>,
    /// Run `nix-collect-garbage` after unpinning GC roots.
    pub nix_gc: bool,
    /// Sweep stale repo build artifact directories (e.g. `target/`).
    pub artifacts: bool,
    /// Artifact directory names to sweep (empty defaults to `["target"]`).
    pub artifact_dirs: Vec<String>,
    /// Max idle age for artifact directories (falls back to `older_than`).
    pub artifact_older_than: Option<Duration>,
    /// Extra workspace root directories to scan for repos with artifact directories.
    pub scan_dirs: Vec<PathBuf>,
    /// Optional byte-size cap for the shared cache root (excluding `sccache`).
    pub shared_max_size: Option<u64>,
    /// Optional custom shared cache root (defaults to `<cache_dir>/shared`).
    pub shared_cache_root: Option<PathBuf>,
}

impl CleanOptions {
    /// Builds [`CleanOptions`] from a global [`ResolvedGcConfig`].
    pub fn from_gc_config(cfg: &ResolvedGcConfig) -> Self {
        Self {
            dry_run: false,
            all: false,
            stale: cfg.stale,
            ephemeral: false,
            ephemeral_older_than: cfg.ephemeral_older_than,
            older_than: cfg.older_than,
            index: false,
            index_older_than: cfg.index_older_than,
            include_repos: cfg.include_repos.iter().map(|p| expand_tilde(p)).collect(),
            ignore_repos: cfg.ignore_repos.iter().map(|p| expand_tilde(p)).collect(),
            rules: cfg
                .rules
                .iter()
                .map(|r| ExpandedGcRule {
                    path: expand_tilde(&r.path),
                    older_than: r.older_than,
                    ignore: r.ignore,
                })
                .collect(),
            nix_gc: cfg.nix_gc,
            artifacts: cfg.artifacts,
            artifact_dirs: cfg.artifact_dirs.clone(),
            artifact_older_than: cfg.artifact_older_than,
            scan_dirs: cfg
                .scan_dirs
                .iter()
                .map(|p| expand_tilde(p))
                .filter(|p| p.is_absolute())
                .collect(),
            shared_max_size: cfg.shared_max_size,
            shared_cache_root: None,
        }
    }
}

/// A single environment or artifact entry removed (or matched during `--dry-run`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CleanedItem {
    /// Short human-readable label (project dir, ephemeral package list, or env key).
    pub label: String,
    /// Reason this entry was selected for cleanup.
    pub reason: String,
    /// Approximate bytes reclaimed (or that would be reclaimed in `--dry-run`).
    pub bytes: u64,
}

/// Summary returned by [`EnvCache::clean`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct CleanReport {
    /// Whether this run was a dry run.
    pub dry_run: bool,
    /// Cached environments removed (or that would be removed).
    pub removed_envs: Vec<CleanedItem>,
    /// Repo build artifact directories removed (or that would be removed).
    pub removed_artifacts: Vec<CleanedItem>,
    /// Orphaned GC root directories removed (or that would be removed).
    pub removed_gcroots: usize,
    /// Cached index files removed (or that would be removed).
    pub removed_index_files: usize,
    /// Shared cache entries pruned to enforce `shared_max_size`.
    pub removed_shared_entries: usize,
    /// Total approximate bytes reclaimed across all cleaned categories.
    pub reclaimed_bytes: u64,
    /// Whether `nix-collect-garbage` was executed.
    pub nix_gc_ran: bool,
}

/// Expands a leading `~` or `~/` against the user's home directory.
pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return dirs::home_dir().unwrap_or_else(|| PathBuf::from(raw));
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

/// Disk-backed cache for realized environments.
#[derive(Debug, Clone)]
pub struct EnvCache {
    root: PathBuf,
    envs_dir: PathBuf,
    gcroots_dir: PathBuf,
}

impl EnvCache {
    /// Creates an [`EnvCache`] rooted at `root`.
    pub fn new(root: PathBuf, envs_dir: PathBuf, gcroots_dir: PathBuf) -> Self {
        Self {
            root,
            envs_dir,
            gcroots_dir,
        }
    }

    /// Returns the file path for a given `env_key`.
    pub fn entry_path(&self, env_key: &str) -> PathBuf {
        self.envs_dir.join(format!("{env_key}.json"))
    }

    /// Fast check for no-op prompts: verifies schema, key, and GC roots without deserializing
    /// `EnvPatch` or `EnvSource`.
    #[expect(
        clippy::verbose_file_reads,
        reason = "reuse open file descriptor to check mtime without an extra stat"
    )]
    pub fn is_valid(&self, env_key: &str) -> bool {
        let path = self.entry_path(env_key);
        let Ok(mut file) = File::open(&path) else {
            return false;
        };
        let meta = file.metadata().ok();
        let cap = meta
            .as_ref()
            .and_then(|m| usize::try_from(m.len()).ok())
            .unwrap_or(0);
        let mut bytes = Vec::with_capacity(cap);
        if file.read_to_end(&mut bytes).is_err() {
            return false;
        }
        let Ok(header) = serde_json::from_slice::<CachedEnvHeader>(&bytes) else {
            return false;
        };
        if header.version != CACHE_SCHEMA_VERSION || header.env_key != env_key {
            return false;
        }
        if header
            .gc_roots
            .iter()
            .any(|root| fs::metadata(root).is_err())
        {
            return false;
        }
        maybe_touch_mtime(&path, meta.as_ref());
        true
    }

    /// Loads a cached environment if it exists, matches the current schema, and all GC roots resolve.
    ///
    /// Touches the cache file's `mtime` on hit (throttled to [`MTIME_TOUCH_INTERVAL`]) so
    /// `--older-than` reflects last-used time without writing on every prompt.
    #[expect(
        clippy::verbose_file_reads,
        reason = "reuse open file descriptor to check mtime without an extra stat"
    )]
    pub fn read_valid(&self, env_key: &str) -> Option<CachedEnv> {
        let path = self.entry_path(env_key);
        let mut file = File::open(&path).ok()?;
        let meta = file.metadata().ok();
        let cap = meta
            .as_ref()
            .and_then(|m| usize::try_from(m.len()).ok())
            .unwrap_or(0);
        let mut bytes = Vec::with_capacity(cap);
        file.read_to_end(&mut bytes).ok()?;
        let cached: CachedEnv = serde_json::from_slice(&bytes).ok()?;
        if cached.version != CACHE_SCHEMA_VERSION || cached.env_key != env_key {
            return None;
        }
        for root in &cached.gc_roots {
            if fs::metadata(root).is_err() {
                return None;
            }
        }
        maybe_touch_mtime(&path, meta.as_ref());
        Some(cached)
    }

    /// Atomically writes a [`CachedEnv`] to disk using a unique temp file.
    ///
    /// # Errors
    ///
    /// Returns an [`std::io::Error`] if writing or persisting fails.
    pub fn write(&self, cached: &CachedEnv) -> std::io::Result<()> {
        create_private_dir(&self.envs_dir)?;
        let target = self.entry_path(&cached.env_key);
        let bytes = serde_json::to_vec(cached)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        write_atomic(&target, &bytes)
    }

    /// Performs granular cleanup of cached environments, GC roots, and index files.
    ///
    /// Callers must keep other processes from building meanwhile.
    ///
    /// # Errors
    ///
    /// Returns an [`std::io::Error`] if directory traversal fails.
    pub fn clean(&self, paths: &MalmPaths, opts: &CleanOptions) -> std::io::Result<CleanReport> {
        let mut report = CleanReport {
            dry_run: opts.dry_run,
            ..CleanReport::default()
        };
        let mut live_keys = BTreeSet::new();
        let mut known_project_dirs = BTreeSet::new();
        let mut stale_cache = StaleDiscoveryCache::new(paths);

        if self.envs_dir.is_dir() {
            for entry in fs::read_dir(&self.envs_dir)? {
                let entry = entry?;
                let path = entry.path();
                let ext = path.extension().and_then(|e| e.to_str());
                if ext == Some("tmp") {
                    if (opts.all || is_older_than(&path, GC_GRACE_PERIOD)) && !opts.dry_run {
                        drop(fs::remove_file(&path));
                    }
                    continue;
                }
                if ext != Some("json") {
                    continue;
                }

                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_owned();

                match evaluate_env_entry(
                    &path,
                    &stem,
                    &mut stale_cache,
                    &mut known_project_dirs,
                    opts,
                ) {
                    EntryDecision::Keep => {
                        live_keys.insert(stem);
                    }
                    EntryDecision::Remove { label, reason } => {
                        let mut bytes = entry_size_bytes(&path);
                        let root_dir = self.gcroots_dir.join(&stem);
                        if fs::symlink_metadata(&root_dir).is_ok() {
                            bytes = bytes.saturating_add(entry_size_bytes(&root_dir));
                            if !opts.dry_run {
                                drop(remove_path(&root_dir));
                            }
                        }
                        if !opts.dry_run {
                            drop(fs::remove_file(&path));
                        }
                        report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(bytes);
                        report.removed_envs.push(CleanedItem {
                            label,
                            reason,
                            bytes,
                        });
                    }
                }
            }
        }

        // Remove orphaned GC roots not referenced by any surviving env.
        let (gcroots, gcroot_bytes) = self.clean_orphaned_gcroots(&live_keys, opts)?;
        report.removed_gcroots = gcroots;
        report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(gcroot_bytes);

        // Clean cached index files (`<root>/index/**`).
        let index_dir = self.root.join("index");
        if (opts.all || opts.index || opts.index_older_than.is_some()) && index_dir.is_dir() {
            let (count, bytes) = clean_index_dir(
                &index_dir,
                opts.all || opts.index,
                opts.index_older_than,
                opts.dry_run,
            )?;
            report.removed_index_files = count;
            report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(bytes);
        }

        // Sweep stale repo build artifact directories (e.g. `target/`).
        if opts.artifacts {
            let (items, bytes) = clean_repo_artifacts(&known_project_dirs, opts);
            report.removed_artifacts = items;
            report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(bytes);
        }

        // Enforce optional size cap on the active shared cache root (excluding `sccache`).
        if let Some(max_bytes) = opts.shared_max_size {
            let shared_dir = opts
                .shared_cache_root
                .clone()
                .unwrap_or_else(|| paths.shared_cache_dir());
            if shared_dir.is_dir() {
                let (count, bytes) = clean_shared_cache(&shared_dir, max_bytes, opts);
                report.removed_shared_entries = count;
                report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(bytes);
            }
        }

        // Optionally trigger `nix-collect-garbage` if anything was unpinned.
        if !opts.dry_run
            && opts.nix_gc
            && (!report.removed_envs.is_empty() || report.removed_gcroots > 0)
        {
            let status = Command::new("nix-collect-garbage").status();
            if status.is_ok_and(|s| s.success()) {
                report.nix_gc_ran = true;
            }
        }

        Ok(report)
    }

    fn clean_orphaned_gcroots(
        &self,
        live_keys: &BTreeSet<String>,
        opts: &CleanOptions,
    ) -> std::io::Result<(usize, u64)> {
        let mut count = 0;
        let mut bytes = 0u64;
        if !self.gcroots_dir.is_dir() {
            return Ok((0, 0));
        }
        for entry in fs::read_dir(&self.gcroots_dir)? {
            let entry = entry?;
            let path = entry.path();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if live_keys.contains(name) {
                continue;
            }
            if opts.all || is_older_than(&path, GC_GRACE_PERIOD) {
                bytes = bytes.saturating_add(entry_size_bytes(&path));
                if !opts.dry_run {
                    drop(remove_path(&path));
                }
                count += 1;
            }
        }
        Ok((count, bytes))
    }
}

enum EntryDecision {
    Keep,
    Remove { label: String, reason: String },
}

enum CachedGlobalKey {
    Unloaded,
    Unavailable,
    Key(String),
}

/// Memoizes global config and per-directory `env_key` lookups across a `clean` pass.
struct StaleDiscoveryCache<'a> {
    paths: &'a MalmPaths,
    global_config_path: PathBuf,
    global: Option<Result<Option<RawLayer>, ()>>,
    global_key: CachedGlobalKey,
    dir_keys: BTreeMap<PathBuf, Option<String>>,
}

impl<'a> StaleDiscoveryCache<'a> {
    fn new(paths: &'a MalmPaths) -> Self {
        Self {
            paths,
            global_config_path: paths.global_config_file(),
            global: None,
            global_key: CachedGlobalKey::Unloaded,
            dir_keys: BTreeMap::new(),
        }
    }

    fn global_layer(&mut self) -> Result<Option<RawLayer>, ()> {
        self.global
            .get_or_insert_with(|| global_layer(self.paths).map_err(|_err| ()))
            .clone()
    }

    fn current_global_key(&mut self) -> Option<&str> {
        if matches!(self.global_key, CachedGlobalKey::Unloaded) {
            self.global_key = match self.global_layer() {
                Ok(layer) => CachedGlobalKey::Key(
                    crate::discovery::RawDiscovered::new(layer.into_iter().collect()).env_key,
                ),
                Err(()) => CachedGlobalKey::Unavailable,
            };
        }
        match self.global_key {
            CachedGlobalKey::Key(ref key) => Some(key.as_str()),
            CachedGlobalKey::Unloaded | CachedGlobalKey::Unavailable => None,
        }
    }

    fn current_dir_key(&mut self, dir: &Path) -> Option<&str> {
        if !self.dir_keys.contains_key(dir) {
            let key = self
                .global_layer()
                .ok()
                .and_then(|global| discover_raw_with_global(global, dir).ok())
                .map(|raw| raw.env_key);
            self.dir_keys.insert(dir.to_path_buf(), key);
        }
        self.dir_keys.get(dir).and_then(Option::as_deref)
    }
}

fn evaluate_env_entry(
    path: &Path,
    stem: &str,
    stale_cache: &mut StaleDiscoveryCache<'_>,
    known_project_dirs: &mut BTreeSet<PathBuf>,
    opts: &CleanOptions,
) -> EntryDecision {
    let Ok(bytes) = fs::read(path) else {
        return EntryDecision::Remove {
            label: short_stem(stem),
            reason: "unreadable cache file".to_owned(),
        };
    };
    let Ok(cached) = serde_json::from_slice::<CachedEnv>(&bytes) else {
        return EntryDecision::Remove {
            label: short_stem(stem),
            reason: "corrupted cache entry".to_owned(),
        };
    };

    if let EnvSource::Project { ref config_paths } = cached.source
        && let Some(primary) = config_paths.last()
        && *primary != stale_cache.global_config_path
        && let Some(dir) = primary.parent()
    {
        known_project_dirs.insert(dir.to_path_buf());
    }

    let label = describe_source(&cached.source, stem);

    if cached.version != CACHE_SCHEMA_VERSION || cached.env_key != stem {
        return EntryDecision::Remove {
            label,
            reason: "outdated cache schema".to_owned(),
        };
    }

    let roots_broken = cached
        .gc_roots
        .iter()
        .any(|root| fs::metadata(root).is_err());
    if roots_broken {
        return EntryDecision::Remove {
            label,
            reason: "broken GC root".to_owned(),
        };
    }

    match &cached.source {
        EnvSource::Project { config_paths } => evaluate_project_entry(
            path,
            &cached.env_key,
            config_paths,
            label,
            stale_cache,
            opts,
        ),
        EnvSource::Ephemeral { .. } => {
            if opts.all {
                return EntryDecision::Remove {
                    label,
                    reason: "all".to_owned(),
                };
            }
            if !opts.include_repos.is_empty() && !opts.ephemeral {
                return EntryDecision::Keep;
            }
            if opts.ephemeral {
                return EntryDecision::Remove {
                    label,
                    reason: "ephemeral".to_owned(),
                };
            }
            let effective_age = opts.ephemeral_older_than.or(opts.older_than);
            if let Some(max_age) = effective_age
                && is_older_than(path, max_age)
            {
                return EntryDecision::Remove {
                    label,
                    reason: format!("ephemeral unused > {}", format_duration(max_age)),
                };
            }
            EntryDecision::Keep
        }
        EnvSource::Unknown => {
            if opts.all {
                return EntryDecision::Remove {
                    label,
                    reason: "all".to_owned(),
                };
            }
            if let Some(max_age) = opts.older_than
                && is_older_than(path, max_age)
            {
                return EntryDecision::Remove {
                    label,
                    reason: format!("unused > {}", format_duration(max_age)),
                };
            }
            EntryDecision::Keep
        }
    }
}

fn evaluate_project_entry(
    path: &Path,
    env_key: &str,
    config_paths: &[PathBuf],
    label: String,
    stale_cache: &mut StaleDiscoveryCache<'_>,
    opts: &CleanOptions,
) -> EntryDecision {
    if is_ignored_repo(config_paths, &opts.ignore_repos) {
        return EntryDecision::Keep;
    }
    let matched_rule = best_matching_rule(config_paths, &opts.rules);
    if matched_rule.is_some_and(|r| r.ignore) {
        return EntryDecision::Keep;
    }
    if !opts.include_repos.is_empty() && !matches_any_prefix(config_paths, &opts.include_repos) {
        return EntryDecision::Keep;
    }
    if opts.all {
        return EntryDecision::Remove {
            label,
            reason: "all".to_owned(),
        };
    }

    // Explicit `--repo` with no age/stale filter means clean matching repo caches now.
    let explicit_repo_clean = !opts.include_repos.is_empty()
        && !opts.stale
        && opts.older_than.is_none()
        && matched_rule.and_then(|r| r.older_than).is_none();
    if explicit_repo_clean {
        return EntryDecision::Remove {
            label,
            reason: "matched --repo".to_owned(),
        };
    }
    if opts.stale && is_project_stale(stale_cache, config_paths, env_key) {
        return EntryDecision::Remove {
            label,
            reason: "stale (project removed or config changed)".to_owned(),
        };
    }

    let effective_age = matched_rule.and_then(|r| r.older_than).or(opts.older_than);
    if let Some(max_age) = effective_age
        && is_older_than(path, max_age)
    {
        return EntryDecision::Remove {
            label,
            reason: format!("unused > {}", format_duration(max_age)),
        };
    }

    EntryDecision::Keep
}

fn is_project_stale(
    stale_cache: &mut StaleDiscoveryCache<'_>,
    config_paths: &[PathBuf],
    cached_key: &str,
) -> bool {
    if config_paths.is_empty() {
        return true;
    }
    if config_paths.iter().any(|p| !p.is_file()) {
        return true;
    }
    let Some(primary) = config_paths.last() else {
        return true;
    };
    let current = if *primary == stale_cache.global_config_path {
        stale_cache.current_global_key()
    } else {
        stale_cache.current_dir_key(primary.parent().unwrap_or(primary))
    };
    current.is_some_and(|key| key != cached_key)
}

fn is_ignored_repo(config_paths: &[PathBuf], ignore: &[PathBuf]) -> bool {
    !ignore.is_empty() && matches_any_prefix(config_paths, ignore)
}

fn matches_any_prefix(config_paths: &[PathBuf], prefixes: &[PathBuf]) -> bool {
    config_paths.iter().any(|cfg| {
        let dir = cfg.parent().unwrap_or(cfg);
        prefixes
            .iter()
            .any(|prefix| dir.starts_with(prefix) || cfg.starts_with(prefix))
    })
}

fn best_matching_rule<'a>(
    config_paths: &[PathBuf],
    rules: &'a [ExpandedGcRule],
) -> Option<&'a ExpandedGcRule> {
    let primary = config_paths.last()?;
    let dir = primary.parent().unwrap_or(primary);
    rules
        .iter()
        .filter(|rule| dir.starts_with(&rule.path) || primary.starts_with(&rule.path))
        .max_by_key(|rule| rule.path.as_os_str().len())
}

fn describe_source(source: &EnvSource, stem: &str) -> String {
    match source {
        EnvSource::Project { config_paths } => config_paths
            .last()
            .and_then(|p| p.parent())
            .map_or_else(|| short_stem(stem), |d| d.display().to_string()),
        EnvSource::Ephemeral { packages } => {
            if packages.is_empty() {
                format!("ephemeral ({})", short_stem(stem))
            } else {
                format!("ephemeral [{}]", packages.join(", "))
            }
        }
        EnvSource::Unknown => short_stem(stem),
    }
}

fn short_stem(stem: &str) -> String {
    stem.get(..12).unwrap_or(stem).to_owned()
}

fn format_duration(dur: Duration) -> String {
    let secs = dur.as_secs();
    if secs >= 7 * 86_400 && secs.is_multiple_of(7 * 86_400) {
        format!("{}w", secs / (7 * 86_400))
    } else if secs >= 86_400 && secs.is_multiple_of(86_400) {
        format!("{}d", secs / 86_400)
    } else if secs >= 3_600 && secs.is_multiple_of(3_600) {
        format!("{}h", secs / 3_600)
    } else if secs >= 60 && secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "internal recursive helper for index cleanup"
)]
fn clean_index_dir(
    dir: &Path,
    remove_all: bool,
    older_than: Option<Duration>,
    dry_run: bool,
) -> std::io::Result<(usize, u64)> {
    let mut count = 0;
    let mut bytes = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            let (sub_count, sub_bytes) = clean_index_dir(&path, remove_all, older_than, dry_run)?;
            count += sub_count;
            bytes = bytes.saturating_add(sub_bytes);
        } else if remove_all || older_than.is_some_and(|d| is_older_than(&path, d)) {
            bytes = bytes.saturating_add(entry_size_bytes(&path));
            if !dry_run {
                drop(fs::remove_file(&path));
            }
            count += 1;
        }
    }
    Ok((count, bytes))
}

const DEFAULT_ARTIFACT_DIRS: &[&str] = &["target"];
const MAX_SCAN_DEPTH: usize = 3;

fn is_single_normal_dir_name(name: &str) -> bool {
    use std::path::Component;
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(_)), None)
    )
}

fn clean_repo_artifacts(
    known_project_dirs: &BTreeSet<PathBuf>,
    opts: &CleanOptions,
) -> (Vec<CleanedItem>, u64) {
    let names: Vec<&str> = if opts.artifact_dirs.is_empty() {
        DEFAULT_ARTIFACT_DIRS.to_vec()
    } else {
        opts.artifact_dirs
            .iter()
            .map(String::as_str)
            .filter(|name| is_single_normal_dir_name(name))
            .collect()
    };
    if names.is_empty() {
        return (Vec::new(), 0);
    }

    let mut candidates = BTreeSet::new();
    for dir in known_project_dirs {
        collect_artifact_dirs_in(dir, &names, &mut candidates);
    }
    for scan_root in &opts.scan_dirs {
        scan_for_artifact_dirs(scan_root, &names, 0, &mut candidates);
    }

    let mut seen_canonical = BTreeSet::new();
    let mut items = Vec::new();
    let mut total_bytes = 0u64;

    for artifact_path in candidates {
        let Some(repo_dir) = artifact_path.parent() else {
            continue;
        };
        if is_ignored_dir(repo_dir, &opts.ignore_repos) {
            continue;
        }
        let matched_rule = best_matching_rule_for_dir(repo_dir, &opts.rules);
        if matched_rule.is_some_and(|r| r.ignore) {
            continue;
        }
        if !opts.include_repos.is_empty()
            && !opts
                .include_repos
                .iter()
                .any(|prefix| repo_dir.starts_with(prefix))
        {
            continue;
        }

        let dir_name = artifact_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if dir_name == "target" && !is_cargo_target_dir(&artifact_path) {
            continue;
        }

        let reason = if opts.all {
            "artifact (all)".to_owned()
        } else if let Some(max_age) = matched_rule
            .and_then(|r| r.older_than)
            .or(opts.artifact_older_than)
            .or(opts.older_than)
        {
            if !is_artifact_older_than(&artifact_path, max_age) {
                continue;
            }
            format!("artifact unused > {}", format_duration(max_age))
        } else {
            // Never wipe active artifact dirs when no age filter or `--all` was given.
            continue;
        };

        let dedup_key = fs::canonicalize(&artifact_path).unwrap_or_else(|_| artifact_path.clone());
        if !seen_canonical.insert(dedup_key) {
            continue;
        }

        let bytes = entry_size_bytes(&artifact_path);
        if !opts.dry_run && remove_path(&artifact_path).is_err() {
            continue;
        }
        total_bytes = total_bytes.saturating_add(bytes);
        items.push(CleanedItem {
            label: artifact_path.display().to_string(),
            reason,
            bytes,
        });
    }

    (items, total_bytes)
}

fn collect_artifact_dirs_in(dir: &Path, names: &[&str], out: &mut BTreeSet<PathBuf>) {
    for name in names {
        if !is_single_normal_dir_name(name) {
            continue;
        }
        let candidate = dir.join(name);
        if let Ok(meta) = fs::symlink_metadata(&candidate)
            && meta.is_dir()
        {
            out.insert(candidate);
        }
    }
}

fn scan_for_artifact_dirs(dir: &Path, names: &[&str], depth: usize, out: &mut BTreeSet<PathBuf>) {
    if depth > MAX_SCAN_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        if names.contains(&name) {
            out.insert(path);
            continue;
        }
        scan_for_artifact_dirs(&path, names, depth + 1, out);
    }
}

/// Checks whether a `target/` directory looks like a Cargo build directory before deleting it.
fn is_cargo_target_dir(path: &Path) -> bool {
    const CACHEDIR_SIG: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

    let tag_path = path.join("CACHEDIR.TAG");
    if let Ok(meta) = fs::symlink_metadata(&tag_path)
        && meta.is_file()
        && let Ok(mut file) = File::open(&tag_path)
    {
        let mut buf = [0u8; 43];
        if file.read_exact(&mut buf).is_ok() && buf == *CACHEDIR_SIG {
            return true;
        }
    }
    let is_regular_file = |p: PathBuf| fs::symlink_metadata(p).is_ok_and(|m| m.is_file());
    let is_real_dir = |p: PathBuf| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());

    is_regular_file(path.join(".rustc_info.json"))
        || is_real_dir(path.join("debug").join(".fingerprint"))
        || is_real_dir(path.join("release").join(".fingerprint"))
}

fn is_ignored_dir(dir: &Path, ignore: &[PathBuf]) -> bool {
    !ignore.is_empty() && ignore.iter().any(|prefix| dir.starts_with(prefix))
}

fn best_matching_rule_for_dir<'a>(
    dir: &Path,
    rules: &'a [ExpandedGcRule],
) -> Option<&'a ExpandedGcRule> {
    rules
        .iter()
        .filter(|rule| dir.starts_with(&rule.path))
        .max_by_key(|rule| rule.path.as_os_str().len())
}

/// Walks `dir` iteratively without following symlinks and returns `true` only if every readable
/// entry is at least `grace` old. Fails closed (`false`) if any directory cannot be read.
fn is_artifact_older_than(dir: &Path, grace: Duration) -> bool {
    let now = SystemTime::now();
    let is_fresh = |t: SystemTime| now.duration_since(t).is_ok_and(|age| age < grace);
    let mut stack = vec![dir.to_path_buf()];

    while let Some(current) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&current) else {
            return false;
        };
        if let Ok(modified) = meta.modified()
            && is_fresh(modified)
        {
            return false;
        }
        if meta.is_symlink() || !meta.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&current) else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return false;
            };
            stack.push(entry.path());
        }
    }
    true
}

/// Returns the newest modification time found anywhere inside `root` without following symlinks.
fn newest_mtime_recursive(root: &Path) -> SystemTime {
    let mut newest = SystemTime::UNIX_EPOCH;
    let mut stack = vec![root.to_path_buf()];

    while let Some(current) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&current) else {
            continue;
        };
        if let Ok(modified) = meta.modified() {
            newest = newest.max(modified);
        }
        if meta.is_symlink() || !meta.is_dir() {
            continue;
        }
        if let Ok(entries) = fs::read_dir(&current) {
            for entry in entries.flatten() {
                stack.push(entry.path());
            }
        }
    }
    newest
}

/// Prunes entries under the shared cache root (skipping `sccache`, which manages its own LRU cap)
/// oldest-first by recursive newest mtime until the total size fits within `max_bytes`.
fn clean_shared_cache(shared_dir: &Path, max_bytes: u64, opts: &CleanOptions) -> (usize, u64) {
    let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total = 0u64;

    let Ok(read) = fs::read_dir(shared_dir) else {
        return (0, 0);
    };
    for entry in read.flatten() {
        let path = entry.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name == "sccache" {
            continue;
        }
        if fs::symlink_metadata(&path).is_err() {
            continue;
        }
        let bytes = entry_size_bytes(&path);
        let mtime = newest_mtime_recursive(&path);
        total = total.saturating_add(bytes);
        entries.push((path, bytes, mtime));
    }

    if total <= max_bytes {
        return (0, 0);
    }

    entries.sort_by_key(|(_, _, mtime)| *mtime);
    let mut removed_count = 0;
    let mut reclaimed = 0u64;
    for (path, bytes, _) in entries {
        if total <= max_bytes {
            break;
        }
        if !opts.dry_run && remove_path(&path).is_err() {
            continue;
        }
        total = total.saturating_sub(bytes);
        reclaimed = reclaimed.saturating_add(bytes);
        removed_count += 1;
    }
    (removed_count, reclaimed)
}

/// Computes the size of a file or directory iteratively without following symlinks, deduplicating
/// Unix hardlinks when `nlink > 1`.
fn entry_size_bytes(root: &Path) -> u64 {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt as _;

    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    #[cfg(unix)]
    let mut seen_inodes = BTreeSet::new();

    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_symlink() {
            continue;
        }
        if meta.is_file() {
            #[cfg(unix)]
            if meta.nlink() > 1 && !seen_inodes.insert((meta.dev(), meta.ino())) {
                continue;
            }
            total = total.saturating_add(meta.len());
            continue;
        }
        if !meta.is_dir() {
            continue;
        }
        if let Ok(entries) = fs::read_dir(&path) {
            for entry in entries.flatten() {
                stack.push(entry.path());
            }
        }
    }
    total
}

fn maybe_touch_mtime(path: &Path, meta: Option<&fs::Metadata>) {
    let needs_touch = meta
        .and_then(|m| m.modified().ok())
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_none_or(|age| age >= MTIME_TOUCH_INTERVAL);
    if needs_touch {
        touch_mtime(path);
    }
}

fn touch_mtime(path: &Path) {
    if let Ok(file) = OpenOptions::new().write(true).open(path) {
        drop(file.set_modified(SystemTime::now()));
    }
}

pub(crate) fn create_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(path)
    }
}

fn is_older_than(path: &Path, grace: Duration) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age >= grace)
}

fn remove_path(path: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}
