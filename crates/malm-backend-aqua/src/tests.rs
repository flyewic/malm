use malm_backend::Backend as _;
use malm_backend::artifact::ChecksumAlgo;
use malm_core::lockfile::{LockedPackage, PackageKind};

use crate::AquaBackend;
use crate::platform::{
    build_platform_table, extract_platform_table, is_safe_reuse_tag, preserve_existing_platforms,
};
use crate::registry::{AquaPackage, current_go_os_arch};

const SHA256_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA256_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

#[test]
fn validates_and_extracts_multi_platform_aqua_locks() {
    let (goos, goarch) = current_go_os_arch();
    let host_sys = format!("{goos}-{goarch}");
    let other_sys = if host_sys == "linux-amd64" {
        "darwin-arm64"
    } else {
        "linux-amd64"
    };

    let mut platforms = toml::Table::new();
    platforms.insert(
        host_sys.clone(),
        toml::Value::Table(build_platform_table(
            "https://example.com/tool-host.tar.gz",
            "tool-host.tar.gz",
            "tar.gz",
            ChecksumAlgo::Sha256,
            SHA256_A,
            "upstream",
            &[("rg".to_owned(), Some("bin/rg".to_owned()))],
        )),
    );
    platforms.insert(
        other_sys.to_owned(),
        toml::Value::Table(build_platform_table(
            "https://example.com/tool-other.tar.gz",
            "tool-other.tar.gz",
            "tar.gz",
            ChecksumAlgo::Sha256,
            SHA256_B,
            "upstream",
            &[],
        )),
    );

    let mut backend_data = toml::Table::new();
    backend_data.insert(
        "package".to_owned(),
        toml::Value::String("BurntSushi/ripgrep".to_owned()),
    );
    backend_data.insert("tag".to_owned(), toml::Value::String("14.1.0".to_owned()));
    backend_data.insert("platforms".to_owned(), toml::Value::Table(platforms));

    let pkg = LockedPackage {
        name: "ripgrep".to_owned(),
        kind: PackageKind::Tool,
        backend: "aqua".to_owned(),
        requested: "14.1".to_owned(),
        resolved_version: "14.1.0".to_owned(),
        backend_data,
    };

    let tmp = tempfile::TempDir::new().unwrap();
    let backend = AquaBackend::new(tmp.path().to_path_buf());
    assert!(backend.has_host_platform(&pkg));
    assert_eq!(backend.validate_locked(&pkg), []);

    let host_tbl = extract_platform_table(&pkg, &host_sys).unwrap().unwrap();
    assert_eq!(host_tbl["checksum"].as_str(), Some(SHA256_A));
    let other_tbl = extract_platform_table(&pkg, other_sys).unwrap().unwrap();
    assert_eq!(other_tbl["checksum"].as_str(), Some(SHA256_B));

    // Preserves existing platforms for matching tag, drops on tag change.
    let preserved = preserve_existing_platforms("ripgrep", Some(&pkg), "14.1.0");
    assert!(preserved.contains_key(&host_sys));
    assert!(preserved.contains_key(other_sys));
    assert!(preserve_existing_platforms("ripgrep", Some(&pkg), "15.0.0").is_empty());

    // Drops tampered/invalid preserved entries (e.g. non-HTTPS URL).
    let mut tampered = pkg.clone();
    tampered.backend_data["platforms"]
        .as_table_mut()
        .unwrap()
        .get_mut(other_sys)
        .unwrap()
        .as_table_mut()
        .unwrap()
        .insert(
            "url".to_owned(),
            toml::Value::String("http://evil.example/bin".to_owned()),
        );
    let cleaned = preserve_existing_platforms("ripgrep", Some(&tampered), "14.1.0");
    assert!(cleaned.contains_key(&host_sys));
    assert!(!cleaned.contains_key(other_sys));
}

#[test]
fn flags_missing_host_platform_and_migrates_legacy_single_platform_lock() {
    let (goos, goarch) = current_go_os_arch();
    let host_sys = format!("{goos}-{goarch}");
    let other_sys = if host_sys == "linux-amd64" {
        "darwin-arm64"
    } else {
        "linux-amd64"
    };

    let mut legacy_data = build_platform_table(
        "https://example.com/tool-other.tar.gz",
        "tool-other.tar.gz",
        "tar.gz",
        ChecksumAlgo::Sha256,
        SHA256_B,
        "tofu",
        &[],
    );
    legacy_data.insert("tag".to_owned(), toml::Value::String("1.0.0".to_owned()));
    legacy_data.insert(
        "system".to_owned(),
        toml::Value::String(other_sys.to_owned()),
    );
    let legacy_pkg = LockedPackage {
        name: "mytool".to_owned(),
        kind: PackageKind::Tool,
        backend: "aqua".to_owned(),
        requested: "1.0".to_owned(),
        resolved_version: "1.0.0".to_owned(),
        backend_data: legacy_data,
    };

    let tmp = tempfile::TempDir::new().unwrap();
    let backend = AquaBackend::new(tmp.path().to_path_buf());
    assert!(!backend.has_host_platform(&legacy_pkg));
    let diags = backend.validate_locked(&legacy_pkg);
    assert!(diags.iter().any(|d| d.code == "wrong_platform"));

    // Migrating a legacy entry for the same tag preserves the other platform under `platforms`.
    let migrated = preserve_existing_platforms("mytool", Some(&legacy_pkg), "1.0.0");
    assert!(migrated.contains_key(other_sys));
    assert_eq!(migrated[other_sys]["checksum"].as_str(), Some(SHA256_B));

    // Non-string legacy `system` is rejected rather than silently accepted.
    let mut bad_sys = legacy_pkg;
    bad_sys
        .backend_data
        .insert("system".to_owned(), toml::Value::Integer(42));
    assert!(!backend.has_host_platform(&bad_sys));
    assert!(
        backend
            .validate_locked(&bad_sys)
            .iter()
            .any(|d| d.code == "invalid_system")
    );

    // Multi-platform entry missing host platform + unsupported format + TOFU warning.
    let mut bad_plats = toml::Table::new();
    bad_plats.insert(
        other_sys.to_owned(),
        toml::Value::Table(build_platform_table(
            "https://example.com/tool.tar.xz",
            "tool.tar.xz",
            "tar.xz",
            ChecksumAlgo::Sha256,
            SHA256_B,
            "tofu",
            &[],
        )),
    );
    let mut mp_data = toml::Table::new();
    mp_data.insert("platforms".to_owned(), toml::Value::Table(bad_plats));
    let mp_pkg = LockedPackage {
        name: "mytool".to_owned(),
        kind: PackageKind::Tool,
        backend: "aqua".to_owned(),
        requested: "1.0".to_owned(),
        resolved_version: "1.0.0".to_owned(),
        backend_data: mp_data,
    };
    assert!(!backend.has_host_platform(&mp_pkg));
    let mp_diags = backend.validate_locked(&mp_pkg);
    assert!(mp_diags.iter().any(|d| d.code == "missing_platform"));
    assert!(mp_diags.iter().any(|d| d.code == "unsupported_format"));
    assert!(mp_diags.iter().any(|d| d.code == "tofu_checksum"));

    // Safe reuse tag rejects traversal and version downgrade.
    let dummy_pkg: AquaPackage =
        serde_yaml_ng::from_str("type: github_release\nrepo_owner: a\nrepo_name: b\n").unwrap();
    assert!(is_safe_reuse_tag("v1.2.3", &dummy_pkg, "1.2.3"));
    assert!(!is_safe_reuse_tag(
        "../../../../evil/repo/releases/download/v1",
        &dummy_pkg,
        "1.2.3"
    ));
    assert!(!is_safe_reuse_tag("v0.1.0", &dummy_pkg, "1.2.3"));
    assert!(!is_safe_reuse_tag("v1.2.3?evil=1", &dummy_pkg, "1.2.3"));
    assert!(!is_safe_reuse_tag("v1.2.3%2f", &dummy_pkg, "1.2.3"));
}

#[test]
fn rejects_malformed_platforms_and_non_table_entries() {
    let (goos, goarch) = current_go_os_arch();
    let host_sys = format!("{goos}-{goarch}");
    let tmp = tempfile::TempDir::new().unwrap();
    let backend = AquaBackend::new(tmp.path().to_path_buf());

    let mut bad_plats_data = toml::Table::new();
    bad_plats_data.insert("platforms".to_owned(), toml::Value::Integer(7));
    let bad_plats_pkg = LockedPackage {
        name: "mytool".to_owned(),
        kind: PackageKind::Tool,
        backend: "aqua".to_owned(),
        requested: "1.0".to_owned(),
        resolved_version: "1.0.0".to_owned(),
        backend_data: bad_plats_data,
    };
    assert!(!backend.has_host_platform(&bad_plats_pkg));
    assert!(extract_platform_table(&bad_plats_pkg, &host_sys).is_err());
    assert!(
        backend
            .validate_locked(&bad_plats_pkg)
            .iter()
            .any(|d| d.code == "invalid_platforms")
    );

    let mut bad_entry_plats = toml::Table::new();
    bad_entry_plats.insert(host_sys.clone(), toml::Value::String("oops".to_owned()));
    let mut bad_entry_data = toml::Table::new();
    bad_entry_data.insert("platforms".to_owned(), toml::Value::Table(bad_entry_plats));
    let bad_entry_pkg = LockedPackage {
        name: "mytool".to_owned(),
        kind: PackageKind::Tool,
        backend: "aqua".to_owned(),
        requested: "1.0".to_owned(),
        resolved_version: "1.0.0".to_owned(),
        backend_data: bad_entry_data,
    };
    assert!(!backend.has_host_platform(&bad_entry_pkg));
    assert!(extract_platform_table(&bad_entry_pkg, &host_sys).is_err());
    assert!(
        backend
            .validate_locked(&bad_entry_pkg)
            .iter()
            .any(|d| d.code == "invalid_platforms")
    );
}
