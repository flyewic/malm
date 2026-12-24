//! Shell prompt `hook-env` fast path and session state transitions.

use std::path::Path;

use log::{debug, warn};
use malm_core::config::{ConfigFile, SCRIPT_FILENAME};
use malm_core::env::{
    ENV_DIFF_VAR, ENV_HASH_VAR, EnvLookup, EnvPatch, EnvState, compute_transition,
};
use malm_core::shell::{Shell, render_mutations};

use crate::Engine;
use crate::cache::CachedEnv;
use crate::discovery::{RawDiscovered, discover_raw};
use crate::error::EngineError;
use crate::sync::{BuildOrigin, ConfigWrite, SyncMode};
use crate::types::{EMPTY_HASH_PREFIX, FAILED_HASH_PREFIX, HookOutput, MISS_HASH_PREFIX};

impl Engine {
    /// Hot-path hook invoked by the shell at every prompt.
    ///
    /// Config and build problems never fail the hook. They revert the previous environment
    /// and are reported once through [`HookOutput::notice`]. `progress` is called before a build
    /// starts, since that can block the prompt for a while.
    ///
    /// # Errors
    ///
    /// Returns [`EngineError::EnvState`] if the revert record cannot be encoded.
    pub fn hook_env<E: EnvLookup + ?Sized>(
        &self,
        cwd: &Path,
        shell: Shell,
        current_env: &E,
        progress: &dyn Fn(&str),
    ) -> Result<HookOutput, EngineError> {
        let active_val = current_env.get_var(ENV_HASH_VAR);
        let session = HookSession {
            shell,
            current_env,
            active: active_val.as_deref(),
        };

        let raw = match discover_raw(&self.paths, cwd) {
            Ok(raw) => raw,
            Err(err) => {
                let marker = format!("{FAILED_HASH_PREFIX}discovery");
                return Ok(session.deactivate(&marker, failure_notice(&err)));
            }
        };
        if raw.layers.is_empty() {
            return Ok(session.idle(None));
        }

        let marker = raw.env_key.clone();
        if let Some(valid_marker) = self.cache.valid_marker(&marker) {
            if session.active == Some(valid_marker.as_str()) && session.is_still_applied() {
                return Ok(HookOutput::default());
            }
            if let Some(env) = self.cache.read_valid(&marker) {
                debug!("hook-env cache hit: env_key={marker}");
                return session.activate(&env.patch, env.active_marker());
            }
        }

        // Already handled for exactly these files: stay quiet until they or the cache change.
        if let Some(active) = session.active
            && [MISS_HASH_PREFIX, FAILED_HASH_PREFIX, EMPTY_HASH_PREFIX]
                .iter()
                .any(|prefix| active.strip_prefix(prefix) == Some(marker.as_str()))
        {
            return Ok(HookOutput::default());
        }

        // Security: bare `flake.nix` dirs detected via global `auto_flake = true` require a
        // one-time explicit `malm install` before `hook-env` activates them on `cd`.
        if raw.layers.iter().any(|layer| layer.is_auto_flake) {
            let miss_marker = format!("{MISS_HASH_PREFIX}{marker}");
            let notice = "malm: flake env not built, run 'malm install'".to_owned();
            return Ok(session.deactivate(&miss_marker, notice));
        }

        // Security: never evaluate project `malm.luau` scripts on `cd` unless `auto_build = true`
        // is enabled in the user's global config.
        let has_project_luau = raw.layers.iter().any(|layer| {
            !layer.is_global
                && layer
                    .config_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n == SCRIPT_FILENAME)
        });
        if has_project_luau && !global_auto_build(&raw) {
            let miss_marker = format!("{MISS_HASH_PREFIX}{marker}");
            let notice = "malm: env not built, run 'malm install'".to_owned();
            return Ok(session.deactivate(&miss_marker, notice));
        }

        let discovered = match raw.parse() {
            Ok(discovered) => discovered,
            Err(err) => {
                let failed_marker = format!("{FAILED_HASH_PREFIX}{marker}");
                return Ok(session.deactivate(&failed_marker, failure_notice(&err)));
            }
        };
        if discovered.resolved.is_empty() {
            let empty_marker = format!("{EMPTY_HASH_PREFIX}{marker}");
            return Ok(session.idle(Some(&empty_marker)));
        }
        if !discovered.resolved.auto_build {
            let miss_marker = format!("{MISS_HASH_PREFIX}{marker}");
            let notice = "malm: env not built, run 'malm install'".to_owned();
            return Ok(session.deactivate(&miss_marker, notice));
        }

        progress("malm: building environment...");
        match self.auto_build(cwd) {
            Ok(env) => session.activate(&env.patch, env.active_marker()),
            Err(err) => {
                let failed_marker = format!("{FAILED_HASH_PREFIX}{marker}");
                let notice = format!(
                    "{}\nmalm: run 'malm install' to retry",
                    failure_notice(&err)
                );
                Ok(session.deactivate(&failed_marker, notice))
            }
        }
    }

    fn auto_build(&self, cwd: &Path) -> Result<CachedEnv, EngineError> {
        let target = self.nearest_config(cwd)?;
        let _lock = self.lock_config(&target)?;
        // Another shell may have finished the same build while this one waited for the lock.
        let raw = discover_raw(&self.paths, cwd)?;
        if let Some(cached) = self.cache.read_valid(&raw.env_key) {
            return Ok(cached);
        }
        let (cached, _) = self.commit(
            raw.parse()?,
            SyncMode::LockMissing,
            &[],
            ConfigWrite::Keep,
            BuildOrigin::AutoBuild,
        )?;
        Ok(cached)
    }
}

/// Checks whether the global layer in `raw` sets `settings.auto_build = true` without
/// parsing or evaluating any project `malm.luau` files.
fn global_auto_build(raw: &RawDiscovered) -> bool {
    let Some(global) = raw.layers.iter().find(|l| l.is_global) else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(&global.config_bytes) else {
        return false;
    };
    ConfigFile::from_toml_str(text)
        .ok()
        .and_then(|cfg| cfg.settings.auto_build)
        .unwrap_or(false)
}

fn failure_notice(err: &EngineError) -> String {
    format!("malm: env not active: {err}")
}

/// The shell state one `hook-env` call works against.
struct HookSession<'a, E: EnvLookup + ?Sized> {
    shell: Shell,
    current_env: &'a E,
    active: Option<&'a str>,
}

impl<E: EnvLookup + ?Sized> HookSession<'_, E> {
    /// Checks that the active env's `PATH` entries survived, e.g. a login shell resetting `PATH`.
    fn is_still_applied(&self) -> bool {
        let Some(state) = decode_prev_state(self.current_env) else {
            return true;
        };
        let Some(added) = state.prepended.get("PATH") else {
            return true;
        };
        let path = self.current_env.get_var("PATH");
        let path_str = path.as_deref().unwrap_or_default();
        added
            .iter()
            .all(|entry| path_str.split(':').any(|segment| segment == entry))
    }

    fn activate(&self, patch: &EnvPatch, marker: &str) -> Result<HookOutput, EngineError> {
        let prev_state = decode_prev_state(self.current_env);
        let (mutations, next_state) =
            compute_transition(self.current_env, prev_state.as_ref(), Some(patch));
        let diff_b64 = match next_state {
            Some(ref state) => Some(state.encode()?),
            None => None,
        };
        Ok(HookOutput {
            script: render_mutations(self.shell, &mutations, Some(marker), diff_b64.as_deref()),
            notice: None,
        })
    }

    /// Reverts any previous env and remembers `marker` as the reason nothing is active.
    fn deactivate(&self, marker: &str, notice: String) -> HookOutput {
        if self.active == Some(marker) {
            return HookOutput::default();
        }
        HookOutput {
            script: self.revert_script(Some(marker)),
            notice: Some(notice),
        }
    }

    /// Reverts any previous env when no config asks for one.
    fn idle(&self, marker: Option<&str>) -> HookOutput {
        if self.active == marker && !self.current_env.has_var(ENV_DIFF_VAR) {
            return HookOutput::default();
        }
        HookOutput {
            script: self.revert_script(marker),
            notice: None,
        }
    }

    fn revert_script(&self, marker: Option<&str>) -> String {
        let prev_state = decode_prev_state(self.current_env);
        let (mutations, _) = compute_transition(self.current_env, prev_state.as_ref(), None);
        render_mutations(self.shell, &mutations, marker, None)
    }
}

fn decode_prev_state<E: EnvLookup + ?Sized>(current_env: &E) -> Option<EnvState> {
    let encoded = current_env.get_var(ENV_DIFF_VAR)?;
    match EnvState::decode(&encoded) {
        Ok(state) => Some(state),
        Err(err) => {
            warn!("failed to decode {ENV_DIFF_VAR}, ignoring corrupted diff state: {err}");
            None
        }
    }
}
