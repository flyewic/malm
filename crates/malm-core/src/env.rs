//! Environment patch and reversible shell transition state machine.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Read-only view of an environment, letting callers avoid cloning every process env var.
pub trait EnvLookup {
    /// Returns the value of `key`, if present.
    fn get_var(&self, key: &str) -> Option<Cow<'_, str>>;

    /// Returns `true` if `key` is set in the environment.
    fn has_var(&self, key: &str) -> bool {
        self.get_var(key).is_some()
    }
}

impl EnvLookup for BTreeMap<String, String> {
    fn get_var(&self, key: &str) -> Option<Cow<'_, str>> {
        self.get(key).map(|v| Cow::Borrowed(v.as_str()))
    }

    fn has_var(&self, key: &str) -> bool {
        self.contains_key(key)
    }
}

/// Environment variable storing the active `blake3` environment key.
pub const ENV_HASH_VAR: &str = "__MALM_HASH";

/// Environment variable storing the base64-encoded previous [`EnvState`].
pub const ENV_DIFF_VAR: &str = "__MALM_DIFF";

/// Errors returned when encoding or decoding [`EnvState`].
#[derive(Debug, Error)]
pub enum EnvStateError {
    /// Invalid base64 in `__MALM_DIFF`.
    #[error("failed to decode env diff base64: {0}")]
    Base64(#[from] base64::DecodeError),
    /// Invalid JSON payload in `__MALM_DIFF`.
    #[error("failed to decode env diff JSON: {0}")]
    Json(#[from] serde_json::Error),
}

/// Declarative environment modifications produced by backends and `malm.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvPatch {
    /// Directories to prepend to `PATH` (in priority order).
    #[serde(default)]
    pub path_prepend: Vec<String>,
    /// Variables to set to exact values.
    #[serde(default)]
    pub env_set: BTreeMap<String, String>,
    /// Colon-separated variables (e.g. `PKG_CONFIG_PATH`, `CPATH`) to prepend entries to.
    #[serde(default)]
    pub env_prepend: BTreeMap<String, Vec<String>>,
    /// Variables to unset.
    #[serde(default)]
    pub env_unset: Vec<String>,
}

impl EnvPatch {
    /// Returns `true` if this patch performs no effective modifications.
    pub fn is_empty(&self) -> bool {
        self.path_prepend.iter().all(String::is_empty)
            && self.env_set.is_empty()
            && self
                .env_prepend
                .values()
                .all(|entries| entries.iter().all(String::is_empty))
            && self.env_unset.is_empty()
    }

    /// Merges `other` into `self` (values and prepends in `other` take precedence).
    ///
    /// Both PATH representations are normalized into `path_prepend` so precedence is
    /// consistent regardless of whether a caller used `path_prepend` or
    /// `env_prepend["PATH"]`.
    pub fn merge(&mut self, other: Self) {
        let mut other = other;
        let other_env_path = other.env_prepend.remove("PATH").unwrap_or_default();
        let self_env_path = self.env_prepend.remove("PATH").unwrap_or_default();

        // Other layer wins: all of its PATH entries precede self's entries.
        let mut path_entries = Vec::new();
        for p in other
            .path_prepend
            .into_iter()
            .chain(other_env_path)
            .chain(self.path_prepend.drain(..))
            .chain(self_env_path)
        {
            if !p.is_empty() && !path_entries.contains(&p) {
                path_entries.push(p);
            }
        }
        if !path_entries.is_empty() {
            self.env_unset.retain(|u| u != "PATH");
            self.env_set.remove("PATH");
        }
        self.path_prepend = path_entries;

        for (k, entries) in other.env_prepend {
            let non_empty: Vec<String> = entries.into_iter().filter(|e| !e.is_empty()).collect();
            if non_empty.is_empty() {
                continue;
            }
            self.env_unset.retain(|u| u != &k);
            self.env_set.remove(&k);
            let slot = self.env_prepend.entry(k).or_default();
            let mut merged = Vec::with_capacity(non_empty.len() + slot.len());
            for entry in non_empty.into_iter().chain(slot.drain(..)) {
                if !entry.is_empty() && !merged.contains(&entry) {
                    merged.push(entry);
                }
            }
            *slot = merged;
        }

        for k in other.env_unset {
            if k == "PATH" {
                self.path_prepend.clear();
            }
            self.env_prepend.remove(&k);
            self.env_set.remove(&k);
            if !self.env_unset.contains(&k) {
                self.env_unset.push(k);
            }
        }

        for (k, v) in other.env_set {
            if k == "PATH" {
                self.path_prepend.clear();
            }
            self.env_unset.retain(|u| u != &k);
            self.env_prepend.remove(&k);
            self.env_set.insert(k, v);
        }
    }
}

/// Persisted diff of changes applied by `malm` so leaving a directory reverts cleanly.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvState {
    /// Original values for variables overwritten or unset by `env_set` / `env_unset`.
    #[serde(default)]
    pub original_env: BTreeMap<String, Option<String>>,
    /// Entries prepended to colon-separated variables (including `PATH`).
    #[serde(default)]
    pub prepended: BTreeMap<String, Vec<String>>,
    /// Colon-separated variables that were unset before `malm` prepended to them.
    #[serde(default)]
    pub created_list_vars: Vec<String>,
}

impl EnvState {
    /// Encodes this state as compact unpadded base64 JSON for `__MALM_DIFF`.
    ///
    /// # Errors
    ///
    /// Returns [`EnvStateError::Json`] if serialization fails.
    pub fn encode(&self) -> Result<String, EnvStateError> {
        let json = serde_json::to_vec(self)?;
        Ok(STANDARD_NO_PAD.encode(json))
    }

    /// Decodes a base64 JSON [`EnvState`] from `__MALM_DIFF`.
    ///
    /// # Errors
    ///
    /// Returns [`EnvStateError`] if base64 or JSON decoding fails.
    pub fn decode(encoded: &str) -> Result<Self, EnvStateError> {
        let bytes = STANDARD_NO_PAD.decode(encoded)?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}

/// A single shell environment mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvMutation {
    /// Export `key=value`.
    Set {
        /// Environment variable name.
        key: String,
        /// Environment variable value.
        value: String,
    },
    /// Unset `key`.
    Unset {
        /// Environment variable name.
        key: String,
    },
}

fn collect_touched_env<E: EnvLookup + ?Sized>(
    current_env: &E,
    prev_state: Option<&EnvState>,
    active_patch: Option<&EnvPatch>,
) -> BTreeMap<String, String> {
    let mut touched = BTreeSet::new();
    if let Some(prev) = prev_state {
        for key in prev.prepended.keys() {
            touched.insert(key.as_str());
        }
        for key in prev.original_env.keys() {
            touched.insert(key.as_str());
        }
    }
    if let Some(patch) = active_patch {
        if !patch.path_prepend.is_empty() {
            touched.insert("PATH");
        }
        for key in patch.env_prepend.keys() {
            touched.insert(key.as_str());
        }
        for key in &patch.env_unset {
            touched.insert(key.as_str());
        }
        for key in patch.env_set.keys() {
            touched.insert(key.as_str());
        }
    }

    let mut slice = BTreeMap::new();
    for key in touched {
        if let Some(val) = current_env.get_var(key) {
            slice.insert(key.to_owned(), val.into_owned());
        }
    }
    slice
}

/// Computes the minimal shell mutations to transition from `prev_state` to `next_patch`.
///
/// Reverts `prev_state` against `current_env`, applies `next_patch` on top, and returns
/// only the net mutations plus the new [`EnvState`] to store in `__MALM_DIFF`.
pub fn compute_transition<E: EnvLookup + ?Sized>(
    current_env: &E,
    prev_state: Option<&EnvState>,
    next_patch: Option<&EnvPatch>,
) -> (Vec<EnvMutation>, Option<EnvState>) {
    let active_patch = next_patch.filter(|p| !p.is_empty());
    let original_slice = collect_touched_env(current_env, prev_state, active_patch);
    let mut working = original_slice.clone();

    // 1. Revert previous state.
    if let Some(prev) = prev_state {
        for (var, added) in &prev.prepended {
            if let Some(current_val) = working.get(var).cloned() {
                let remaining: Vec<&str> = remove_prepended(&current_val, added);
                if remaining.is_empty() && prev.created_list_vars.contains(var) {
                    working.remove(var);
                } else {
                    working.insert(var.clone(), remaining.join(":"));
                }
            }
        }

        for (key, orig) in &prev.original_env {
            match orig {
                Some(val) => {
                    working.insert(key.clone(), val.clone());
                }
                None => {
                    working.remove(key);
                }
            }
        }
    }

    // Snapshot clean baseline before applying `next_patch` so `original_env` never captures
    // intermediate prepends.
    let baseline = working.clone();

    // 2. Apply next patch and record the new EnvState.
    let new_state = active_patch.map(|patch| {
        let mut state = EnvState::default();

        // Combine `path_prepend` and any `env_prepend["PATH"]` into a single `PATH` prepend.
        let mut combined_path = Vec::new();
        for entry in &patch.path_prepend {
            if !entry.is_empty() && !combined_path.contains(entry) {
                combined_path.push(entry.clone());
            }
        }
        if let Some(extra_path) = patch.env_prepend.get("PATH") {
            for entry in extra_path {
                if !entry.is_empty() && !combined_path.contains(entry) {
                    combined_path.push(entry.clone());
                }
            }
        }
        if !combined_path.is_empty() {
            apply_prepend(&mut working, &mut state, "PATH", &combined_path);
        }

        // Prepend other colon-separated variables.
        for (var, entries) in &patch.env_prepend {
            if var == "PATH" {
                continue;
            }
            apply_prepend(&mut working, &mut state, var, entries);
        }

        // Unset variables.
        for key in &patch.env_unset {
            if !state.original_env.contains_key(key) {
                state
                    .original_env
                    .insert(key.clone(), baseline.get(key).cloned());
            }
            working.remove(key);
        }

        // Set exact variables.
        for (key, value) in &patch.env_set {
            if !state.original_env.contains_key(key) {
                state
                    .original_env
                    .insert(key.clone(), baseline.get(key).cloned());
            }
            working.insert(key.clone(), value.clone());
        }

        state
    });

    // 3. Diff `original_slice` -> `working` into deterministic mutations.
    let mut mutations = Vec::new();
    for (key, new_val) in &working {
        if original_slice.get(key) != Some(new_val) {
            mutations.push(EnvMutation::Set {
                key: key.clone(),
                value: new_val.clone(),
            });
        }
    }
    for key in original_slice.keys() {
        if !working.contains_key(key) {
            mutations.push(EnvMutation::Unset { key: key.clone() });
        }
    }

    (mutations, new_state)
}

fn apply_prepend(
    working: &mut BTreeMap<String, String>,
    state: &mut EnvState,
    var: &str,
    entries: &[String],
) {
    let mut added = Vec::new();
    for entry in entries {
        if !entry.is_empty() && !added.contains(entry) {
            added.push(entry.clone());
        }
    }
    if added.is_empty() {
        return;
    }

    let existed = working.contains_key(var);
    if !existed {
        state.created_list_vars.push(var.to_owned());
    }

    let existing: Vec<String> = working.get(var).map_or_default(|s| {
        if s.is_empty() {
            Vec::new()
        } else {
            s.split(':').map(ToOwned::to_owned).collect()
        }
    });

    let mut combined = added.clone();
    combined.extend(existing);

    working.insert(var.to_owned(), combined.join(":"));
    state.prepended.insert(var.to_owned(), added);
}

fn remove_prepended<'a>(current: &'a str, added: &[String]) -> Vec<&'a str> {
    if current.is_empty() {
        return Vec::new();
    }
    let mut to_remove: Vec<&str> = added.iter().map(String::as_str).collect();
    let mut out = Vec::new();
    for segment in current.split(':') {
        if let Some(pos) = to_remove.iter().position(|r| *r == segment) {
            to_remove.remove(pos);
        } else {
            out.push(segment);
        }
    }
    out
}

/// Applies `mutations` to a map (useful for testing and spawning subshells).
pub fn apply_mutations(env: &mut BTreeMap<String, String>, mutations: &[EnvMutation]) {
    for mutation in mutations {
        match mutation {
            EnvMutation::Set { key, value } => {
                env.insert(key.clone(), value.clone());
            }
            EnvMutation::Unset { key } => {
                env.remove(key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;

    use super::{EnvPatch, EnvState, apply_mutations, compute_transition};

    #[test]
    fn roundtrips_env_state_encoding() {
        let mut state = EnvState::default();
        state
            .original_env
            .insert("FOO".to_owned(), Some("bar".to_owned()));
        state.original_env.insert("NEW".to_owned(), None);
        state
            .prepended
            .insert("PATH".to_owned(), vec!["/nix/store/abc/bin".to_owned()]);
        let encoded = state.encode().unwrap();
        let decoded = EnvState::decode(&encoded).unwrap();
        assert_eq!(decoded, state);
    }

    #[test]
    fn merge_normalizes_both_path_channels_and_clears_conflicts() {
        let mut base = EnvPatch {
            path_prepend: vec!["/base/bin".to_owned()],
            env_set: BTreeMap::new(),
            env_prepend: BTreeMap::from([("PATH".to_owned(), vec!["/base/path".to_owned()])]),
            env_unset: vec!["FOO".to_owned()],
        };
        let overlay = EnvPatch {
            path_prepend: vec!["/overlay/bin".to_owned()],
            env_set: BTreeMap::new(),
            env_prepend: BTreeMap::from([
                ("PATH".to_owned(), vec!["/overlay/path".to_owned()]),
                ("FOO".to_owned(), vec!["/overlay/foo".to_owned()]),
            ]),
            env_unset: Vec::new(),
        };
        base.merge(overlay);
        assert_eq!(
            base.path_prepend,
            vec!["/overlay/bin", "/overlay/path", "/base/bin", "/base/path"]
        );
        assert!(!base.env_prepend.contains_key("PATH"));
        assert_eq!(base.env_prepend["FOO"], vec!["/overlay/foo"]);
        assert!(!base.env_unset.contains(&"FOO".to_owned()));
    }

    #[test]
    fn merge_gives_other_precedence_for_lists_and_unset() {
        let mut base = EnvPatch {
            path_prepend: vec!["/base/bin".to_owned()],
            env_set: BTreeMap::from([("A".to_owned(), "1".to_owned())]),
            env_prepend: BTreeMap::new(),
            env_unset: vec!["B".to_owned()],
        };
        let overlay = EnvPatch {
            path_prepend: vec!["/overlay/bin".to_owned()],
            env_set: BTreeMap::from([("B".to_owned(), "2".to_owned())]),
            env_prepend: BTreeMap::new(),
            env_unset: vec!["A".to_owned()],
        };
        base.merge(overlay);
        assert_eq!(base.path_prepend, vec!["/overlay/bin", "/base/bin"]);
        assert!(!base.env_set.contains_key("A"));
        assert!(base.env_unset.contains(&"A".to_owned()));
        assert_eq!(base.env_set["B"], "2");
        assert!(!base.env_unset.contains(&"B".to_owned()));
    }

    #[test]
    fn apply_then_leave_restores_exact_original_env() {
        let original = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
            ("FOO".to_owned(), "orig".to_owned()),
        ]);

        let patch = EnvPatch {
            path_prepend: vec!["/nix/store/a/bin".to_owned(), "/nix/store/b/bin".to_owned()],
            env_set: BTreeMap::from([
                ("FOO".to_owned(), "overridden".to_owned()),
                ("BAR".to_owned(), "added".to_owned()),
            ]),
            env_prepend: BTreeMap::from([
                (
                    "PKG_CONFIG_PATH".to_owned(),
                    vec!["/nix/store/ssl/lib/pkgconfig".to_owned()],
                ),
                ("PATH".to_owned(), vec!["/nix/store/c/bin".to_owned()]),
                ("EMPTY_LIST".to_owned(), vec![String::new()]),
            ]),
            env_unset: Vec::new(),
        };

        let mut env = original.clone();
        let (enter_muts, state) = compute_transition(&env, None, Some(&patch));
        apply_mutations(&mut env, &enter_muts);

        assert_eq!(
            env["PATH"],
            "/nix/store/a/bin:/nix/store/b/bin:/nix/store/c/bin:/usr/bin:/bin"
        );
        assert_eq!(env["FOO"], "overridden");
        assert_eq!(env["BAR"], "added");
        assert_eq!(env["PKG_CONFIG_PATH"], "/nix/store/ssl/lib/pkgconfig");
        assert!(!env.contains_key("EMPTY_LIST"));

        let (leave_muts, next_state) = compute_transition(&env, state.as_ref(), None);
        apply_mutations(&mut env, &leave_muts);

        assert!(next_state.is_none());
        assert_eq!(env, original);
    }

    proptest! {
        #[test]
        fn proptest_enter_then_leave_is_identity(
            orig_path in "[a-z/]{1,12}(:[a-z/]{1,12}){0,3}",
            orig_foo in proptest::option::of("[a-z0-9]{0,12}"),
            add_path in "[a-z/]{1,12}",
            set_foo in "[a-z0-9]{1,12}",
            set_bar in "[a-z0-9]{1,12}",
            pkg_cfg in "[a-z/]{1,12}",
        ) {
            let mut original = BTreeMap::new();
            original.insert("PATH".to_owned(), orig_path);
            if let Some(foo) = orig_foo {
                original.insert("FOO".to_owned(), foo);
            }

            let patch = EnvPatch {
                path_prepend: vec![add_path],
                env_set: BTreeMap::from([
                    ("FOO".to_owned(), set_foo),
                    ("BAR".to_owned(), set_bar),
                ]),
                env_prepend: BTreeMap::from([("PKG_CONFIG_PATH".to_owned(), vec![pkg_cfg])]),
                env_unset: Vec::new(),
            };

            let mut env = original.clone();
            let (m1, s1) = compute_transition(&env, None, Some(&patch));
            apply_mutations(&mut env, &m1);

            let (m2, s2) = compute_transition(&env, s1.as_ref(), None);
            apply_mutations(&mut env, &m2);

            prop_assert!(s2.is_none());
            prop_assert_eq!(env, original);
        }

        #[test]
        fn proptest_project_a_to_project_b_then_leave_is_identity(
            orig_path in "[a-z/]{1,12}(:[a-z/]{1,12}){0,2}",
            orig_foo in proptest::option::of("[a-z0-9]{1,8}"),
            path_a in "[a-z/]{1,10}",
            path_b in "[a-z/]{1,10}",
            foo_a in "[a-z0-9]{1,8}",
            foo_b in "[a-z0-9]{1,8}",
            only_a in "[a-z0-9]{1,8}",
            only_b in "[a-z0-9]{1,8}",
        ) {
            let mut original = BTreeMap::new();
            original.insert("PATH".to_owned(), orig_path);
            if let Some(foo) = orig_foo {
                original.insert("FOO".to_owned(), foo);
            }

            let patch_a = EnvPatch {
                path_prepend: vec![path_a],
                env_set: BTreeMap::from([
                    ("FOO".to_owned(), foo_a),
                    ("ONLY_A".to_owned(), only_a),
                ]),
                env_prepend: BTreeMap::new(),
                env_unset: Vec::new(),
            };
            let patch_b = EnvPatch {
                path_prepend: vec![path_b],
                env_set: BTreeMap::from([
                    ("FOO".to_owned(), foo_b),
                    ("ONLY_B".to_owned(), only_b),
                ]),
                env_prepend: BTreeMap::new(),
                env_unset: Vec::new(),
            };

            let mut env = original.clone();
            let (m1, s1) = compute_transition(&env, None, Some(&patch_a));
            apply_mutations(&mut env, &m1);
            let (m2, s2) = compute_transition(&env, s1.as_ref(), Some(&patch_b));
            apply_mutations(&mut env, &m2);
            prop_assert!(!env.contains_key("ONLY_A"));
            prop_assert!(env.contains_key("ONLY_B"));
            let (m3, s3) = compute_transition(&env, s2.as_ref(), None);
            apply_mutations(&mut env, &m3);

            prop_assert!(s3.is_none());
            prop_assert_eq!(env, original);
        }
    }
}
