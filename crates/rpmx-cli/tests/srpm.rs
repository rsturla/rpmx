use std::process::{Command, Output};

fn rpmx(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rpmx"))
        .args(args)
        .output()
        .expect("run rpmx")
}

const RECIPE: &str = r#"
schema: 2
package:
  name: probe
  version: "1.0"
  release: 1
  summary: A probe package
  license: MIT
  source-date-epoch: 1704067200
  maintainers:
    - name: A Maintainer
      email: a@example.org
source-assembly:
  pipeline:
    - runs: "echo assembled > README"
build:
  pipeline:
    - runs: "true"
outputs:
  - name: probe
    metapackage: true
"#;

#[test]
fn srpm_assembles_its_own_source_snapshot() {
    if Command::new("bwrap").arg("--version").output().is_err() {
        eprintln!("bubblewrap is not installed; skipping");
        return;
    }
    let directory = tempfile::tempdir().expect("tempdir");
    let recipe = directory.path().join("package.yaml");
    std::fs::write(&recipe, RECIPE).expect("recipe");
    let out = directory.path().join("out");
    let output = rpmx(&[
        "srpm",
        recipe.to_str().unwrap(),
        "--unsafe-host-root",
        "--output",
        out.to_str().unwrap(),
    ]);
    assert!(output.status.success(), "{output:?}");
    let found = std::fs::read_dir(&out)
        .expect("output directory")
        .filter_map(Result::ok)
        .any(|entry| entry.file_name().to_string_lossy().ends_with(".src.rpm"));
    assert!(found, "no source RPM written to {}", out.display());
}

#[test]
fn versioned_source_survives_lock_and_srpm_round_trip() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let file = root.join("package.yaml");
    let sources = root.join("inputs");
    std::fs::create_dir(&sources).unwrap();
    let digest = rpmx_core::srpm::sha512_hex(b"contents");
    std::fs::write(sources.join("probe-1.0"), b"contents").unwrap();
    let text = format!("{RECIPE}\nsources:\n  - name: probe-${{package.version}}\n    kind: archive\n    digest: {digest}\n    locators:\n      - kind: https\n        url: https://example.invalid/v${{package.version}}/probe-${{package.version}}\n    extract:\n      format: none\n");
    std::fs::write(&file, &text).unwrap();
    let path = file.to_str().unwrap();
    let output = rpmx(&["lock", path]);
    assert!(output.status.success(), "{output:?}");
    let lock = std::fs::read_to_string(root.join("package.lock.json")).unwrap();
    assert!(lock.contains("probe-1.0"), "{lock}");
    let out = root.join("out");
    let output = rpmx(&[
        "srpm",
        path,
        "--sources",
        sources.to_str().unwrap(),
        "--output",
        out.to_str().unwrap(),
    ]);
    assert!(output.status.success(), "{output:?}");
    let srpm = std::fs::read_dir(out)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.to_string_lossy().ends_with(".src.rpm"))
        .unwrap();
    let extracted = root.join("extracted");
    rpmx_rpm::extract::extract_srpm(&srpm, &extracted).unwrap();
    let restored = extracted.join("package.yaml");
    assert_eq!(std::fs::read_to_string(&restored).unwrap(), text);
    let loaded = rpmx_core::load_recipe(restored).unwrap();
    assert_eq!(loaded.sources[0].name, "probe-1.0");
    assert_eq!(
        loaded.sources[0].locators[0].url.as_deref(),
        Some("https://example.invalid/v1.0/probe-1.0")
    );
}
