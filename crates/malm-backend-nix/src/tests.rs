use malm_backend::{Backend as _, BackendError, ResolveContext, SearchResult};
use malm_core::lockfile::{Lockfile, PackageKind};
use malm_core::version::VersionReq;

use crate::flake::parse_flake_ref;
use crate::nixhub::{
    Freshness, OutputRecord, PackageRecord, PlatformRecord, ReleaseRecord, VersionIndex,
};
use crate::realize::{build_direct_env_patch, has_library_setup_hook, with_propagated_libraries};
use crate::{FlakeResolver, NixBackend, NixpkgsFallback, ResolvedFlakePkg};

const COMMIT_1: &str = "1111111111111111111111111111111111111111";
const COMMIT_2: &str = "2222222222222222222222222222222222222222";
const COMMIT_DARWIN: &str = "3333333333333333333333333333333333333333";

struct FakeIndex {
    record: PackageRecord,
}

impl VersionIndex for FakeIndex {
    fn fetch_package(
        &self,
        name: &str,
        _freshness: Freshness,
    ) -> Result<PackageRecord, BackendError> {
        if name == self.record.name {
            Ok(self.record.clone())
        } else {
            Err(BackendError::PackageNotFound {
                backend: "nix".to_owned(),
                name: name.to_owned(),
            })
        }
    }

    fn search(&self, _query: &str) -> Result<Vec<SearchResult>, BackendError> {
        Ok(vec![SearchResult {
            name: self.record.name.clone(),
            summary: self.record.summary.clone(),
        }])
    }
}

#[test]
fn libraries_bring_their_propagated_inputs() {
    let tmp = tempfile::TempDir::new().unwrap();
    let support = tmp.path().join("nix-support");
    std::fs::create_dir_all(&support).unwrap();
    let dep = "/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-dep-dev";
    std::fs::write(
        support.join("propagated-build-inputs"),
        format!("{dep} {dep} /tmp/evil\n"),
    )
    .unwrap();

    let path = tmp.path().to_str().unwrap();
    let expand = |kind| with_propagated_libraries(&[(path, kind)]);
    assert_eq!(
        expand(PackageKind::Library)[1..],
        [(dep.to_owned(), PackageKind::Library)]
    );
    assert_eq!(expand(PackageKind::Tool).len(), 1);
}

#[test]
fn resolves_minor_prefix_and_merges_cross_platform_siblings() {
    let index = FakeIndex {
        record: PackageRecord {
            name: "ripgrep".to_owned(),
            summary: "grep".to_owned(),
            releases: vec![
                ReleaseRecord {
                    version: "15.1.4".to_owned(),
                    platforms: vec![PlatformRecord {
                        system: "aarch64-darwin".to_owned(),
                        attribute_path: "ripgrep".to_owned(),
                        commit_hash: COMMIT_DARWIN.to_owned(),
                        flake_url: None,
                        outputs: vec![OutputRecord {
                            name: "out".to_owned(),
                            path: "/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-rg-darwin"
                                .to_owned(),
                            default: true,
                        }],
                    }],
                },
                ReleaseRecord {
                    version: "15.1.0".to_owned(),
                    platforms: vec![PlatformRecord {
                        system: "x86_64-linux".to_owned(),
                        attribute_path: "ripgrep".to_owned(),
                        commit_hash: COMMIT_1.to_owned(),
                        flake_url: None,
                        outputs: vec![OutputRecord {
                            name: "out".to_owned(),
                            path: "/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-rg-15.1.0"
                                .to_owned(),
                            default: true,
                        }],
                    }],
                },
                ReleaseRecord {
                    version: "15.1.4".to_owned(),
                    platforms: vec![PlatformRecord {
                        system: "x86_64-linux".to_owned(),
                        attribute_path: "ripgrep".to_owned(),
                        commit_hash: COMMIT_2.to_owned(),
                        flake_url: None,
                        outputs: vec![OutputRecord {
                            name: "out".to_owned(),
                            path: "/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-rg-15.1.4"
                                .to_owned(),
                            default: true,
                        }],
                    }],
                },
            ],
        },
    };

    let backend = NixBackend::new("x86_64-linux".to_owned(), Box::new(index));
    let locked = backend
        .resolve(
            "ripgrep",
            PackageKind::Tool,
            &VersionReq::parse("15.1").unwrap(),
            &ResolveContext {
                existing_lock: Some(&Lockfile::default()),
                refresh: false,
                flake_ref: None,
                config_dir: None,
            },
        )
        .unwrap();

    assert_eq!(locked.resolved_version, "15.1.4");
    assert_eq!(locked.backend_data["commit"].as_str(), Some(COMMIT_2));
    let plats = locked.backend_data["platforms"].as_table().unwrap();
    assert!(plats.contains_key("x86_64-linux"));
    assert!(plats.contains_key("aarch64-darwin"));
    assert_eq!(
        plats["aarch64-darwin"]["commit"].as_str(),
        Some(COMMIT_DARWIN)
    );
}

#[test]
fn detects_library_setup_hook_and_omits_ld_run_path_on_darwin() {
    let tmp = tempfile::TempDir::new().unwrap();
    let lib_dir = tmp.path().join("lib");
    let support = tmp.path().join("nix-support");
    std::fs::create_dir_all(&lib_dir).unwrap();
    std::fs::create_dir_all(&support).unwrap();

    let path = tmp.path().to_str().unwrap().to_owned();
    let items = vec![(path.clone(), PackageKind::Library)];
    assert!(has_library_setup_hook(&items).is_none());

    let linux_patch = build_direct_env_patch("x86_64-linux", &items);
    assert!(linux_patch.env_prepend.contains_key("LIBRARY_PATH"));
    assert!(linux_patch.env_prepend.contains_key("LD_RUN_PATH"));

    let darwin_patch = build_direct_env_patch("aarch64-darwin", &items);
    assert!(darwin_patch.env_prepend.contains_key("LIBRARY_PATH"));
    assert!(!darwin_patch.env_prepend.contains_key("LD_RUN_PATH"));

    std::fs::write(support.join("setup-hook"), "addEnvHooks ...").unwrap();
    assert_eq!(has_library_setup_hook(&items), Some(path.as_str()));
    // Pure tool-only env does NOT trigger mkShellNoCC.
    assert!(has_library_setup_hook(&[(path.clone(), PackageKind::Tool)]).is_none());

    // Tool with setup-hook (e.g. gcc/pkg-config) alongside a plain library DOES trigger mkShellNoCC.
    let plain_lib = tempfile::TempDir::new().unwrap();
    let plain_lib_path = plain_lib.path().to_str().unwrap().to_owned();
    assert_eq!(
        has_library_setup_hook(&[
            (path.clone(), PackageKind::Tool),
            (plain_lib_path, PackageKind::Library),
        ]),
        Some(path.as_str())
    );
}

struct FailingIndex;

impl VersionIndex for FailingIndex {
    fn fetch_package(
        &self,
        _name: &str,
        _freshness: Freshness,
    ) -> Result<PackageRecord, BackendError> {
        Err(BackendError::Index("nixhub offline".to_owned()))
    }

    fn search(&self, _query: &str) -> Result<Vec<SearchResult>, BackendError> {
        Ok(Vec::new())
    }
}

struct FakeFallback {
    record: PackageRecord,
}

impl NixpkgsFallback for FakeFallback {
    fn fetch_package(&self, _name: &str, _system: &str) -> Result<PackageRecord, BackendError> {
        Ok(self.record.clone())
    }
}

#[test]
fn falls_back_to_local_nixpkgs_when_nixhub_is_unreachable() {
    let fallback = FakeFallback {
        record: PackageRecord {
            name: "nixfmt".to_owned(),
            summary: String::new(),
            releases: vec![ReleaseRecord {
                version: "1.0.0".to_owned(),
                platforms: vec![PlatformRecord {
                    system: "x86_64-linux".to_owned(),
                    attribute_path: "nixfmt".to_owned(),
                    commit_hash: String::new(),
                    flake_url: Some(
                        "path:/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-source".to_owned(),
                    ),
                    outputs: vec![OutputRecord {
                        name: "out".to_owned(),
                        path: "/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-nixfmt-1.0.0".to_owned(),
                        default: true,
                    }],
                }],
            }],
        },
    };
    let backend = NixBackend::new("x86_64-linux".to_owned(), Box::new(FailingIndex))
        .with_fallback(Box::new(fallback));

    let locked = backend
        .resolve(
            "nixfmt",
            PackageKind::Tool,
            &VersionReq::parse("latest").unwrap(),
            &ResolveContext::default(),
        )
        .unwrap();
    assert_eq!(locked.resolved_version, "1.0.0");
    assert_eq!(backend.validate_locked(&locked), []);
    let nix_ref = crate::nix_expr::NixLockedRef::from_locked(&locked).unwrap();
    let expr = crate::nix_expr::generate_symlink_join_expr(
        "x86_64-linux",
        &[nix_ref],
        None,
        &std::collections::BTreeMap::new(),
    )
    .unwrap();
    assert!(
        expr.contains(
            "builtins.getFlake \"path:/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-source\""
        )
    );
}

struct FakeFlakeResolver {
    pkg: ResolvedFlakePkg,
}

impl FlakeResolver for FakeFlakeResolver {
    fn resolve_flake(
        &self,
        _flake_ref: &str,
        _system: &str,
        _config_dir: Option<&std::path::Path>,
    ) -> Result<ResolvedFlakePkg, BackendError> {
        Ok(self.pkg.clone())
    }
}

#[test]
fn parses_and_resolves_explicit_flake_refs() {
    let tmp = tempfile::TempDir::new().unwrap();
    let rel = parse_flake_ref(".#dev-rust", Some(tmp.path())).unwrap();
    assert!(rel.is_local);
    assert_eq!(rel.attr, "dev-rust");
    assert_eq!(rel.lock_uri, ".");
    assert!(rel.eval_uri.starts_with("path:"));

    let remote = parse_flake_ref("nixpkgs#nixfmt", None).unwrap();
    assert!(!remote.is_local);
    assert_eq!(remote.eval_uri, "nixpkgs");
    assert_eq!(remote.lock_uri, "nixpkgs");
    assert_eq!(remote.attr, "nixfmt");

    let default_attr = parse_flake_ref("github:owner/repo", None).unwrap();
    assert_eq!(default_attr.attr, "default");

    assert!(parse_flake_ref(".#dev-rust", None).is_err());
    assert!(parse_flake_ref("..#dev-rust", Some(tmp.path())).is_err());
    assert!(parse_flake_ref("../other#foo", Some(tmp.path())).is_err());
    assert!(parse_flake_ref("path:/etc#foo", Some(tmp.path())).is_err());
    assert!(parse_flake_ref("foo#bar#baz", None).is_err());
    assert!(parse_flake_ref("--impure#foo", None).is_err());

    // Non-existent relative path and `?` query on relative flake fail closed.
    assert!(parse_flake_ref("./nonexistent#foo", Some(tmp.path())).is_err());
    assert!(parse_flake_ref("./sub?foo=1#bar", Some(tmp.path())).is_err());
    assert!(
        parse_flake_ref(
            "path:/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-src?bad\"quote#foo",
            None
        )
        .is_err()
    );
}

#[test]
fn explicit_flake_merges_platforms_across_hosts() {
    let resolver = FakeFlakeResolver {
        pkg: ResolvedFlakePkg {
            flake_url: "github:oxalica/rust-overlay/1111111111111111111111111111111111111111"
                .to_owned(),
            attr: "rust-bin.stable.latest.default".to_owned(),
            attr_root: "legacyPackages".to_owned(),
            version: "1.100.0".to_owned(),
            outputs: vec![OutputRecord {
                name: "out".to_owned(),
                path: "/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-rust-default-1.100.0".to_owned(),
                default: true,
            }],
        },
    };
    let linux_backend = NixBackend::new("x86_64-linux".to_owned(), Box::new(FailingIndex))
        .with_flake_resolver(Box::new(resolver));
    let locked = linux_backend
        .resolve(
            "rust",
            PackageKind::Tool,
            &VersionReq::Latest,
            &ResolveContext {
                existing_lock: None,
                refresh: false,
                flake_ref: Some("github:oxalica/rust-overlay#rust-bin.stable.latest.default"),
                config_dir: None,
            },
        )
        .unwrap();
    assert_eq!(
        locked.requested,
        "github:oxalica/rust-overlay#rust-bin.stable.latest.default"
    );
    assert_eq!(locked.resolved_version, "1.100.0");
    assert_eq!(linux_backend.validate_locked(&locked), []);
    assert!(linux_backend.has_host_platform(&locked));

    let mut existing_lock = Lockfile::default();
    existing_lock.insert(locked);
    let darwin_resolver = FakeFlakeResolver {
        pkg: ResolvedFlakePkg {
            flake_url: "github:oxalica/rust-overlay/1111111111111111111111111111111111111111"
                .to_owned(),
            attr: "rust-bin.stable.latest.default".to_owned(),
            attr_root: "legacyPackages".to_owned(),
            version: "1.100.0".to_owned(),
            outputs: vec![OutputRecord {
                name: "out".to_owned(),
                path: "/nix/store/vli6118fdbngwy46j1w741ansmrzfszr-rust-darwin-1.100.0".to_owned(),
                default: true,
            }],
        },
    };
    let darwin_backend = NixBackend::new("aarch64-darwin".to_owned(), Box::new(FailingIndex))
        .with_flake_resolver(Box::new(darwin_resolver));
    assert!(
        !darwin_backend.has_host_platform(existing_lock.get(PackageKind::Tool, "rust").unwrap())
    );
    let merged = darwin_backend
        .resolve(
            "rust",
            PackageKind::Tool,
            &VersionReq::Latest,
            &ResolveContext {
                existing_lock: Some(&existing_lock),
                refresh: false,
                flake_ref: Some("github:oxalica/rust-overlay#rust-bin.stable.latest.default"),
                config_dir: None,
            },
        )
        .unwrap();
    let plats = merged.backend_data["platforms"].as_table().unwrap();
    assert!(plats.contains_key("x86_64-linux"));
    assert!(plats.contains_key("aarch64-darwin"));
}

#[test]
fn validate_locked_catches_invalid_attr_and_outputs() {
    let backend = NixBackend::new("x86_64-linux".to_owned(), Box::new(FailingIndex));
    let bad_ref = crate::nix_expr::NixLockedRef {
        name: "bad".to_owned(),
        kind: PackageKind::Tool,
        commit: COMMIT_1.to_owned(),
        flake_url: None,
        attr: "a..b".to_owned(),
        attr_root: None,
        explicit_flake: false,
        platforms: std::collections::BTreeMap::from([(
            "x86_64-linux".to_owned(),
            crate::nix_expr::NixPlatformRef {
                commit: COMMIT_1.to_owned(),
                flake_url: None,
                attr: "a..b".to_owned(),
                attr_root: None,
                store_paths: Vec::new(),
                outputs: vec!["bad;out".to_owned()],
            },
        )]),
    };
    let pkg = malm_core::lockfile::LockedPackage {
        name: "bad".to_owned(),
        kind: PackageKind::Tool,
        backend: "nix".to_owned(),
        requested: "latest".to_owned(),
        resolved_version: "1.0.0".to_owned(),
        backend_data: bad_ref.to_backend_data(),
    };
    let diags = backend.validate_locked(&pkg);
    assert_eq!(diags.len(), 2);
    assert!(diags.iter().all(|d| d.code == "invalid_lock_entry"));
}

struct FakeDevShellRunner {
    json: Vec<u8>,
}

impl crate::FlakeDevShellRunner for FakeDevShellRunner {
    fn print_dev_env(
        &self,
        _installable: &str,
        profile_link: &std::path::Path,
        _cwd: Option<&std::path::Path>,
    ) -> Result<Vec<u8>, BackendError> {
        std::fs::write(profile_link, "pinned").unwrap();
        Ok(self.json.clone())
    }
}

#[test]
fn realize_flake_dev_shell_captures_env_gc_root_and_optional_shell_hook() {
    let tmp = tempfile::TempDir::new().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(&proj).unwrap();

    let json = br#"{
        "variables": {
            "PATH": {"type": "exported", "value": "/nix/store/aaa-rust-1.85/bin:/nix/store/bbb-bash-5.2/bin"},
            "RUST_BACKTRACE": {"type": "exported", "value": "1"},
            "shellHook": {"type": "var", "value": "export FROM_HOOK=enabled"}
        }
    }"#;
    let backend = NixBackend::new("x86_64-linux".to_owned(), Box::new(FailingIndex))
        .with_dev_shell_runner(Box::new(FakeDevShellRunner {
            json: json.to_vec(),
        }));

    let req_no_hook = malm_backend::FlakeDevShellRequest {
        env_key: "key-no-hook",
        dev_shell: ".#default",
        cache_dir: tmp.path(),
        project_dir: Some(&proj),
        run_shell_hook: false,
    };
    let realized = backend.realize_flake_dev_shell(&req_no_hook).unwrap();
    assert_eq!(
        realized.patch.path_prepend,
        vec!["/nix/store/aaa-rust-1.85/bin"]
    );
    assert_eq!(
        realized
            .patch
            .env_set
            .get("RUST_BACKTRACE")
            .map(String::as_str),
        Some("1")
    );
    assert!(!realized.patch.env_set.contains_key("FROM_HOOK"));
    assert_eq!(realized.gc_roots.len(), 1);
    assert!(realized.gc_roots[0].exists());

    let req_with_hook = malm_backend::FlakeDevShellRequest {
        env_key: "key-with-hook",
        dev_shell: ".#default",
        cache_dir: tmp.path(),
        project_dir: Some(&proj),
        run_shell_hook: true,
    };
    let realized_hook = backend.realize_flake_dev_shell(&req_with_hook).unwrap();
    assert_eq!(
        realized_hook
            .patch
            .env_set
            .get("FROM_HOOK")
            .map(String::as_str),
        Some("enabled")
    );
}
