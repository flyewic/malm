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
    patch_hash: String,
    #[serde(default)]
    gc_roots: Vec<PathBuf>,
    #[serde(default)]
    watch_digests: Vec<(PathBuf, String)>,
}

/// A cached realized environment stored under `<cache_dir>/envs/<env_key>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedEnv {
    /// Cache schema version (mismatch invalidates the entry).
    #[serde(default)]
    pub version: u32,
    /// Deterministic `blake3` environment key.
    pub env_key: String,
    /// Deterministic `blake3` digest of `patch` (used as `__MALM_HASH` so in-place rebuilds
    /// under the same `env_key` trigger re-activation on the next prompt).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub patch_hash: String,
    /// Origin metadata for granular cleanup (repo paths or ephemeral package list).
    #[serde(default)]
    pub source: EnvSource,
    /// Complete merged [`EnvPatch`] (all backends + `[env]` vars).
    pub patch: EnvPatch,
    /// GC root symlinks or paths that must still resolve for this cache entry to be valid.
    #[serde(default)]
    pub gc_roots: Vec<PathBuf>,
    /// Extra watched files (`[flake].watch`) and their `blake3` hex digests at build time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub watch_digests: Vec<(PathBuf, String)>,
}

impl CachedEnv {
    /// Computes the 64-hex-char `blake3` digest of `patch`.
    pub fn compute_patch_hash(env_key: &str, patch: &EnvPatch) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(env_key.as_bytes());
        hasher.update(b"\0");
        if let Ok(bytes) = serde_json::to_vec(patch) {
            hasher.update(&bytes);
        }
        hasher.finalize().to_hex().to_string()
    }

    /// Returns the active shell marker (`__MALM_HASH`) for this cached environment.
    pub fn active_marker(&self) -> &str {
        if self.patch_hash.is_empty() {
            &self.env_key
        } else {
            &self.patch_hash
        }
    }
}

/// Maximum bytes hashed for a `[flake].watch` file (prevents OOM/hang on huge files or devices).
const MAX_WATCH_FILE_BYTES: u64 = 1024 * 1024;

/// Computes the digest token for a watched regular file (`"missing"` if absent, non-regular,
/// symlink, unreadable, or exceeding [`MAX_WATCH_FILE_BYTES`]).
///
/// Checks `symlink_metadata` before opening and `file.metadata` after opening so FIFOs, devices,
/// and symlinks cannot hang or escape the project root.
pub fn watch_file_digest(path: &Path) -> String {
    let Ok(link_meta) = fs::symlink_metadata(path) else {
        return "missing".to_owned();
    };
    if !link_meta.is_file() || link_meta.len() > MAX_WATCH_FILE_BYTES {
        return "invalid".to_owned();
    }
    let Ok(file) = File::open(path) else {
        return "missing".to_owned();
    };
    let Ok(open_meta) = file.metadata() else {
        return "invalid".to_owned();
    };
    if !open_meta.is_file() || open_meta.len() > MAX_WATCH_FILE_BYTES {
        return "invalid".to_owned();
    }
    let mut limited = file.take(MAX_WATCH_FILE_BYTES.saturating_add(1));
    let mut buf = Vec::new();
    match limited.read_to_end(&mut buf) {
        Ok(_) if u64::try_from(buf.len()).is_ok_and(|n| n <= MAX_WATCH_FILE_BYTES) => {
            blake3::hash(&buf).to_hex().to_string()
        }
        _ => "invalid".to_owned(),
    }
}

fn watch_digests_match(digests: &[(PathBuf, String)]) -> bool {
    digests
        .iter()
        .all(|(path, expected)| watch_file_digest(path) == *expected)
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
        }
    }
}

/// A single cached environment removed (or matched during `--dry-run`).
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
    /// Orphaned GC root directories removed (or that would be removed).
    pub removed_gcroots: usize,
    /// Cached index files removed (or that would be removed).
    pub removed_index_files: usize,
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

    /// Fast check for no-op prompts: verifies schema, key, GC roots, and watched files without
    /// deserializing `EnvPatch` or `EnvSource`, returning the active marker (`patch_hash` or
    /// `env_key`) when valid.
    #[expect(
        clippy::verbose_file_reads,
        reason = "reuse open file descriptor to check mtime without an extra stat"
    )]
    pub fn valid_marker(&self, env_key: &str) -> Option<String> {
        let path = self.entry_path(env_key);
        let mut file = File::open(&path).ok()?;
        let meta = file.metadata().ok();
        let cap = meta
            .as_ref()
            .and_then(|m| usize::try_from(m.len()).ok())
            .unwrap_or(0);
        let mut bytes = Vec::with_capacity(cap);
        file.read_to_end(&mut bytes).ok()?;
        let header = serde_json::from_slice::<CachedEnvHeader>(&bytes).ok()?;
        if header.version != CACHE_SCHEMA_VERSION || header.env_key != env_key {
            return None;
        }
        if header
            .gc_roots
            .iter()
            .any(|root| fs::metadata(root).is_err())
        {
            return None;
        }
        if !watch_digests_match(&header.watch_digests) {
            return None;
        }
        maybe_touch_mtime(&path, meta.as_ref());
        if header.patch_hash.is_empty() {
            Some(header.env_key)
        } else {
            Some(header.patch_hash)
        }
    }

    /// Fast check for no-op prompts: verifies schema, key, GC roots, and watched files without
    /// deserializing `EnvPatch` or `EnvSource`.
    pub fn is_valid(&self, env_key: &str) -> bool {
        self.valid_marker(env_key).is_some()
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
        if !watch_digests_match(&cached.watch_digests) {
            return None;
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

                match evaluate_env_entry(&path, &stem, &mut stale_cache, opts) {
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
            &cached.watch_digests,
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
    watch_digests: &[(PathBuf, String)],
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
    if opts.stale
        && (!watch_digests_match(watch_digests)
            || is_project_stale(stale_cache, config_paths, env_key))
    {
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
