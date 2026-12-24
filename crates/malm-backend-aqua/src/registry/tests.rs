use super::{AquaPackage, render_asset};

fn parse_package(yaml: &str) -> AquaPackage {
    serde_yaml_ng::from_str(yaml).unwrap()
}

#[test]
fn renders_github_release_with_platform_override_and_checksum_templates() {
    let pkg = parse_package(
        r#"
type: github_release
repo_owner: BurntSushi
repo_name: ripgrep
description: fast grep
version_constraint: "false"
version_overrides:
  - version_constraint: semver("<= 0.1.1")
    no_asset: true
  - version_constraint: "true"
    asset: ripgrep-{{.Version}}-{{.Arch}}-{{.OS}}.{{.Format}}
    format: tar.gz
    files:
      - name: rg
        src: ripgrep-{{.Version}}-{{.Arch}}-{{.OS}}/rg
    replacements:
      amd64: x86_64
      arm64: aarch64
      darwin: apple-darwin
      windows: pc-windows-msvc
    checksum:
      type: github_release
      asset: "{{.Asset}}.sha256"
      algorithm: sha256
    overrides:
      - goos: linux
        goarch: amd64
        replacements:
          linux: unknown-linux-musl
      - goos: windows
        format: zip
        checksum:
          enabled: false
"#,
    );

    let rendered = render_asset(&pkg, "14.1.0", "linux", "amd64").unwrap();
    assert_eq!(
        rendered.url,
        "https://github.com/BurntSushi/ripgrep/releases/download/14.1.0/ripgrep-14.1.0-x86_64-unknown-linux-musl.tar.gz"
    );
    assert_eq!(
        rendered.checksum_url.as_deref(),
        Some(
            "https://github.com/BurntSushi/ripgrep/releases/download/14.1.0/ripgrep-14.1.0-x86_64-unknown-linux-musl.tar.gz.sha256"
        )
    );
    assert_eq!(
        rendered.files,
        vec![(
            "rg".to_owned(),
            Some("ripgrep-14.1.0-x86_64-unknown-linux-musl/rg".to_owned())
        )]
    );

    let windows = render_asset(&pkg, "14.1.0", "windows", "amd64").unwrap();
    assert_eq!(windows.format, "zip");
    assert!(windows.checksum_url.is_none());
}

#[test]
fn evaluates_semver_and_version_constraints_and_templates() {
    let pkg = parse_package(
        r#"
type: github_release
repo_owner: jqlang
repo_name: jq
version_prefix: jq-
version_constraint: "false"
version_overrides:
  - version_constraint: semver("<= 1.2")
    no_asset: true
  - version_constraint: Version == "jq-1.5rc1"
    asset: jq-{{.OS}}-{{.Arch}}-static
    format: raw
    replacements:
      amd64: x86_64
  - version_constraint: "true"
    asset: jq-{{.OS}}-{{.Arch}}
    format: raw
    replacements:
      darwin: macos
    checksum:
      type: github_release
      asset: sha256sum.txt
      algorithm: sha256
"#,
    );

    assert!(matches!(
        render_asset(&pkg, "jq-1.2", "linux", "amd64"),
        Err(malm_backend::BackendError::UnsupportedPlatform { .. })
    ));

    let rc = render_asset(&pkg, "jq-1.5rc1", "linux", "amd64").unwrap();
    assert_eq!(rc.format, "raw");
    assert!(rc.asset_name.ends_with("-static"));

    let latest = render_asset(&pkg, "jq-1.8.2", "darwin", "arm64").unwrap();
    assert_eq!(latest.asset_name, "jq-macos-arm64");
    assert_eq!(
        latest.checksum_url.as_deref(),
        Some("https://github.com/jqlang/jq/releases/download/jq-1.8.2/sha256sum.txt")
    );
}

#[test]
fn renders_filename_in_file_sources_and_templates_with_functions() {
    let pkg = parse_package(
        r#"
type: github_release
repo_owner: example
repo_name: demo
asset: demo_{{trimV .Version}}_{{title .OS}}.tar.gz
format: tar.gz
files:
  - name: demo
    src: "bin/{{.FileName}}"
"#,
    );
    let rendered = render_asset(&pkg, "v1.2.3", "linux", "amd64").unwrap();
    assert_eq!(rendered.asset_name, "demo_1.2.3_Linux.tar.gz");
    assert_eq!(
        rendered.files,
        vec![("demo".to_owned(), Some("bin/demo".to_owned()))]
    );
}

#[test]
fn rejects_unknown_template_expressions() {
    let pkg = parse_package(
        r"
type: github_release
repo_owner: example
repo_name: demo
asset: demo_{{unknownFunc .Version}}.tar.gz
format: tar.gz
",
    );
    assert!(render_asset(&pkg, "1.0.0", "linux", "amd64").is_err());
}
