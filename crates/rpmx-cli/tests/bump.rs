use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};

const RECIPE: &str = r#"
schema: 2
package:
  name: probe
  version: "1.0"
  release: '7' # packaging change
  summary: A probe package
  license: MIT
build:
  pipeline:
    - runs: "true"
sources:
  - name: probe.tar.gz
    kind: archive
    digest: "sha512:00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000"
    locators:
      - kind: https
        url: https://example.invalid/probe-1.0.tar.gz
outputs:
  - name: probe
    metapackage: true
"#;

fn rpmx(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rpmx"))
        .args(args)
        .output()
        .expect("run rpmx")
}

#[test]
fn bump_updates_the_version_and_source_urls() {
    let directory = tempfile::tempdir().expect("tempdir");
    let recipe = directory.path().join("package.yaml");
    std::fs::write(&recipe, RECIPE).expect("recipe");
    let output = rpmx(&["bump", "1.1", recipe.to_str().unwrap(), "--no-fetch"]);
    assert!(output.status.success(), "{output:?}");
    let text = std::fs::read_to_string(&recipe).expect("read");
    assert!(text.contains("version: \"1.1\""), "{text}");
    assert!(text.contains("probe-1.1.tar.gz"), "{text}");
    assert!(text.contains("release: '1' # packaging change"), "{text}");
}

#[test]
fn bump_dry_run_does_not_write() {
    let directory = tempfile::tempdir().expect("tempdir");
    let recipe = directory.path().join("package.yaml");
    std::fs::write(&recipe, RECIPE).expect("recipe");
    let output = rpmx(&[
        "bump",
        "1.1",
        recipe.to_str().unwrap(),
        "--no-fetch",
        "--dry-run",
    ]);
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("+  version: \"1.1\""), "{text}");
    assert!(
        text.contains("+  release: '1' # packaging change"),
        "{text}"
    );
    assert!(std::fs::read_to_string(&recipe).unwrap().contains("1.0"));
}

/// Serve distinct bytes for the old and new URLs, then return the request.
fn release_server(status: &str) -> (String, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listener");
    let address = listener.local_addr().expect("address");
    let status = status.to_string();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .expect("timeout");
        let mut request = Vec::new();
        let mut buffer = [0; 1024];
        while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            let count = stream.read(&mut buffer).expect("request");
            assert_ne!(count, 0, "incomplete request");
            request.extend_from_slice(&buffer[..count]);
        }
        let request = String::from_utf8(request).expect("HTTP request");
        let body = if request.starts_with("GET /probe-1.1.tar.gz ") {
            "new release bytes"
        } else {
            "old release bytes"
        };
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("response");
        request
    });
    (format!("http://{address}"), server)
}

fn network_recipe(base: &str) -> String {
    RECIPE.replace("https://example.invalid", base)
}

#[test]
fn bump_hashes_the_new_release_bytes() {
    let directory = tempfile::tempdir().expect("tempdir");
    let recipe = directory.path().join("package.yaml");
    let (base, server) = release_server("200 OK");
    std::fs::write(&recipe, network_recipe(&base)).expect("recipe");
    let output = rpmx(&["bump", "1.1", recipe.to_str().unwrap()]);
    let request = server.join().expect("server");
    assert!(output.status.success(), "{output:?}");
    assert!(request.starts_with("GET /probe-1.1.tar.gz "), "{request}");
    let updated = rpmx_core::load_recipe_bundle(&recipe).expect("updated recipe");
    assert_eq!(updated.recipe.package.release, "1");
    assert_eq!(
        updated.recipe.sources[0].digest,
        rpmx_core::srpm::sha512_hex(b"new release bytes")
    );
}

#[test]
fn fetching_during_dry_run_does_not_write_the_recipe() {
    let directory = tempfile::tempdir().expect("tempdir");
    let recipe = directory.path().join("package.yaml");
    let (base, server) = release_server("200 OK");
    let original = network_recipe(&base);
    std::fs::write(&recipe, &original).expect("recipe");
    let output = rpmx(&["bump", "1.1", recipe.to_str().unwrap(), "--dry-run"]);
    server.join().expect("server");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::fs::read_to_string(recipe).unwrap(), original);
    let diff = String::from_utf8_lossy(&output.stdout);
    assert!(
        diff.contains(&rpmx_core::srpm::sha512_hex(b"new release bytes")),
        "{diff}"
    );
}

#[test]
fn a_missing_new_release_leaves_the_recipe_unchanged() {
    let directory = tempfile::tempdir().expect("tempdir");
    let recipe = directory.path().join("package.yaml");
    let (base, server) = release_server("404 Not Found");
    let original = network_recipe(&base);
    std::fs::write(&recipe, &original).expect("recipe");
    let output = rpmx(&["bump", "1.1", recipe.to_str().unwrap()]);
    let request = server.join().expect("server");
    assert!(!output.status.success(), "{output:?}");
    assert!(request.starts_with("GET /probe-1.1.tar.gz "), "{request}");
    assert_eq!(std::fs::read_to_string(recipe).unwrap(), original);
}

#[test]
fn bump_refreshes_a_split_source_file_and_keeps_relative_file_sources() {
    let directory = tempfile::tempdir().expect("tempdir");
    let recipe = directory.path().join("package.yaml");
    let (base, server) = release_server("200 OK");
    let original = network_recipe(&base);
    let (package, rest) = original.split_once("sources:\n").unwrap();
    let (sources, outputs) = rest.split_once("outputs:\n").unwrap();
    std::fs::write(
        &recipe,
        format!("{package}include: [sources.yaml]\noutputs:\n{outputs}"),
    )
    .expect("recipe");
    let source_path = directory.path().join("sources.yaml");
    std::fs::write(directory.path().join("extra.txt"), "extra source bytes").expect("file source");
    std::fs::write(&source_path, format!("sources:\n{sources}  - name: extra\n    kind: archive\n    digest: sha512:{}\n    locators:\n      - kind: file\n        path: extra.txt\n", "0".repeat(128))).expect("sources");
    let output = rpmx(&["bump", "1.1", recipe.to_str().unwrap()]);
    server.join().expect("server");
    assert!(output.status.success(), "{output:?}");
    let updated = rpmx_core::load_recipe_bundle(&recipe).expect("updated recipe");
    assert_eq!(updated.recipe.package.version, "1.1");
    assert_eq!(updated.recipe.package.release, "1");
    assert_eq!(
        updated.recipe.sources[0].digest,
        rpmx_core::srpm::sha512_hex(b"new release bytes")
    );
    assert_eq!(
        updated.recipe.sources[1].digest,
        rpmx_core::srpm::sha512_hex(b"extra source bytes")
    );
}

#[test]
fn bump_preserves_binary_test_fixtures() {
    let directory = tempfile::tempdir().unwrap();
    let recipe = directory.path().join("package.yaml");
    std::fs::create_dir(directory.path().join("fixtures")).unwrap();
    let bytes = [0xff, 0x00, 0xfe, 0xed];
    let fixture = directory.path().join("fixtures/previous.rpm");
    std::fs::write(&fixture, bytes).unwrap();
    std::fs::write(&recipe, format!("{RECIPE}tests:\n  - name: previous\n    mode: transaction\n    files: fixtures\n    script: 'true'\n")).unwrap();
    let output = rpmx(&["bump", "1.1", recipe.to_str().unwrap(), "--no-fetch"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::fs::read(fixture).unwrap(), bytes);
    assert!(std::fs::read_to_string(recipe)
        .unwrap()
        .contains("version: \"1.1\""));
}

#[test]
fn templates_use_the_candidate_version_and_survive_bump() {
    let directory = tempfile::tempdir().unwrap();
    let recipe = directory.path().join("package.yaml");
    let (base, server) = release_server("200 OK");
    let original = network_recipe(&base)
        .replace("probe-1.0.tar.gz", "probe-${package.version}.tar.gz")
        .replace(
            "name: probe.tar.gz",
            "name: probe-${package.version}.tar.gz",
        );
    let (package, rest) = original.split_once("sources:\n").unwrap();
    let (sources, outputs) = rest.split_once("outputs:\n").unwrap();
    std::fs::write(
        &recipe,
        format!("{package}include: [sources.yaml]\noutputs:\n{outputs}"),
    )
    .unwrap();
    let fragment = directory.path().join("sources.yaml");
    std::fs::write(&fragment, format!("sources:\n{sources}")).unwrap();
    let output = rpmx(&["bump", "1.1", recipe.to_str().unwrap()]);
    assert!(output.status.success(), "{output:?}");
    assert!(server.join().unwrap().starts_with("GET /probe-1.1.tar.gz "));
    let loaded = rpmx_core::load_recipe(&recipe).unwrap();
    assert_eq!(loaded.sources[0].name, "probe-1.1.tar.gz");
    assert_eq!(
        loaded.sources[0].digest,
        rpmx_core::srpm::sha512_hex(b"new release bytes")
    );
    assert_eq!(
        std::fs::read_to_string(fragment)
            .unwrap()
            .matches("${package.version}")
            .count(),
        2
    );
}

#[test]
fn source_expansion_has_no_matrix_or_executor_scope() {
    for token in ["matrix.arch", "stage", "unknown"] {
        let recipe = RECIPE.replace("probe.tar.gz", &format!("probe-${{{token}}}"));
        assert!(rpmx_language::parse_recipe(&recipe).is_err());
    }
    let recipe = RECIPE.replace("probe.tar.gz", "probe-${package.version}");
    for version in ["", ".", "..", "../bad", "1.0/other", "1.0?query", "1.0-rc1"] {
        assert!(rpmx_language::parse_recipe(&recipe.replace("1.0", version)).is_err());
    }
    for version in ["1.2~rc1", "1.2^git", "2026f", "1.2+extra_1"] {
        rpmx_language::parse_recipe(&recipe.replace("1.0", version)).unwrap();
    }
    let collision = recipe.replace(
        "outputs:",
        &format!(
            "  - name: probe-1.0\n    kind: archive\n    digest: sha512:{}\noutputs:",
            "0".repeat(128)
        ),
    );
    assert!(rpmx_language::parse_recipe(&collision)
        .unwrap_err()
        .message
        .contains("duplicate expanded source name"));
}

#[test]
fn git_bump_requires_new_commit_and_rehashes_the_pinned_tree() {
    check_git_bump("--object-format=sha1", false);
    check_git_bump("--object-format=sha256", true);
}

fn check_git_bump(format: &str, split: bool) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q", format]);
    let snapshot = |msg: &str| {
        std::fs::write(root.join("file"), msg).unwrap();
        git(&["add", "file"]);
        git(&[
            "-c",
            "user.name=rpmx",
            "-c",
            "user.email=test@example.org",
            "commit",
            "-qm",
            msg,
        ]);
        git(&["rev-parse", "HEAD"])
    };
    let first = snapshot("release");
    let second = snapshot("refresh").to_ascii_uppercase();
    let original = RECIPE
        .replace("kind: archive", "kind: git")
        .replace("name: probe.tar.gz", "name: probe-${package.version}")
        .replace("kind: https", "kind: git")
        .replace(
            "https://example.invalid/probe-1.0.tar.gz",
            &format!(
                "file://{}\n        commit: '{}' # verified",
                root.display(),
                "a".repeat(40)
            ),
        );
    let recipe = root.join("package.yaml");
    let mut owner = recipe.clone();
    let original = if split {
        owner = root.join("sources.yaml");
        let (head, rest) = original.split_once("sources:\n").unwrap();
        let (sources, outputs) = rest.split_once("outputs:\n").unwrap();
        std::fs::write(
            &owner,
            format!("sources:\n{sources}metadata:\n  commit: untouched\n  digest: unchanged\n"),
        )
        .unwrap();
        format!("{head}include: [sources.yaml]\noutputs:\n{outputs}")
    } else {
        original
    };
    let path = recipe.to_str().unwrap();
    std::fs::write(&recipe, &original).unwrap();
    for extra in [
        vec![],
        vec!["--git-commit", "main"],
        vec!["--git-commit", &first, "--no-fetch"],
    ] {
        let mut args = vec!["bump", "1.1", path];
        args.extend(extra);
        assert!(!rpmx(&args).status.success());
        assert_eq!(std::fs::read_to_string(&recipe).unwrap(), original);
    }
    let non_numeric = original.replace("release: '7'", "release: '7.custom'");
    std::fs::write(&recipe, &non_numeric).unwrap();
    let refresh = rpmx(&["bump", "1.0", path, "--git-commit", &first]);
    assert!(!refresh.status.success());
    assert_eq!(std::fs::read_to_string(&recipe).unwrap(), non_numeric);
    std::fs::write(&recipe, &original).unwrap();
    let dry = rpmx(&["bump", "1.1", path, "--git-commit", &first, "--dry-run"]);
    assert!(dry.status.success(), "{dry:?}");
    assert_eq!(std::fs::read_to_string(&recipe).unwrap(), original);
    for (commit, release) in [(&first, "1"), (&second, "2")] {
        let output = rpmx(&["bump", "1.1", path, "--git-commit", commit]);
        assert!(output.status.success(), "{output:?}");
        let loaded = rpmx_core::load_recipe(&recipe).unwrap();
        assert_eq!(loaded.package.release, release);
        if split {
            assert_eq!(loaded.metadata["commit"], "untouched");
            assert_eq!(loaded.metadata["digest"], "unchanged");
        }
        assert_eq!(loaded.sources[0].name, "probe-1.1");
        assert!(std::fs::read_to_string(&owner)
            .unwrap()
            .contains(&format!("commit: '{commit}' # verified")));
        let fetch = rpmx(&[
            "fetch",
            path,
            "--cache",
            root.join(release).to_str().unwrap(),
        ]);
        assert!(fetch.status.success(), "{fetch:?}");
    }
    assert!(!rpmx(&["bump", "1.2", path, "--git-commit", &second])
        .status
        .success());
}

#[test]
fn bump_ignores_version_fields_inside_a_description() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("package.yaml");
    let description = "  description: |\n    version: fixed\n    release: fixed\n";
    std::fs::write(
        &file,
        RECIPE.replace("  license:", &format!("{description}  license:")),
    )
    .unwrap();
    let output = rpmx(&["bump", "1.1", file.to_str().unwrap(), "--no-fetch"]);
    assert!(output.status.success(), "{output:?}");
    assert!(std::fs::read_to_string(file).unwrap().contains(description));
}

#[test]
fn refuses_to_write_a_digest_to_metadata_instead_of_the_source() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("package.yaml");
    let original = RECIPE.replace("    digest:", "    'digest':").replace(
        "kind: https\n        url: https://example.invalid/probe-1.0.tar.gz",
        "kind: file\n        path: input",
    ) + "metadata:\n  digest: untouched\n";
    std::fs::write(directory.path().join("input"), "new input").unwrap();
    std::fs::write(&file, &original).unwrap();
    let output = rpmx(&["bump", "1.1", file.to_str().unwrap()]);
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(std::fs::read_to_string(file).unwrap(), original);
}

#[test]
fn partial_source_templates_fail_before_fetch_or_write() {
    let directory = tempfile::tempdir().unwrap();
    let recipe = directory.path().join("package.yaml");
    let path = recipe.to_str().unwrap();
    for original in [
        RECIPE.replace("probe.tar.gz", "probe-${package.version}-1.0.tar.gz"),
        RECIPE.replace("/probe-1.0", "/${package.version}/probe-1.0"),
    ] {
        std::fs::write(&recipe, &original).unwrap();
        for mode in ["--dry-run", "--no-fetch"] {
            let output = rpmx(&["bump", "1.1", path, mode]);
            assert!(!output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("also contains the old version"),
                "{output:?}"
            );
            assert_eq!(std::fs::read_to_string(&recipe).unwrap(), original);
        }
    }
    let complete = RECIPE.replace("/probe-1.0", "/${package.version}/probe-${package.version}");
    std::fs::write(&recipe, &complete).unwrap();
    assert!(!rpmx(&["bump", "1..2", path, "--no-fetch"]).status.success());
    assert_eq!(std::fs::read_to_string(&recipe).unwrap(), complete);
    let output = rpmx(&["bump", "1.0.1", path, "--no-fetch"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        rpmx_core::load_recipe(&recipe).unwrap().sources[0].locators[0]
            .url
            .as_deref(),
        Some("https://example.invalid/1.0.1/probe-1.0.1.tar.gz")
    );
}

#[test]
fn git_bump_rejects_ambiguous_and_unsupported_sources_before_fetch() {
    let directory = tempfile::tempdir().unwrap();
    let recipe = directory.path().join("package.yaml");
    let old = "a".repeat(40);
    let new = "b".repeat(40);
    let locator =
        format!("      - kind: git\n        url: file:///unused\n        commit: {old}\n");
    let git = RECIPE.replace("kind: archive", "kind: git").replace(
        "      - kind: https\n        url: https://example.invalid/probe-1.0.tar.gz\n",
        &locator,
    );
    let extra = format!(
        "  - name: other\n    kind: archive\n    digest: sha512:{}\n",
        "0".repeat(128)
    );
    for (original, commit, message) in [
        (git.clone(), old.to_uppercase(), "different replacement"),
        (
            git.replace(
                &locator,
                &format!("{locator}{}", locator.replace(&old, &"c".repeat(40))),
            ),
            new.clone(),
            "same Git commit",
        ),
        (
            git.replace("outputs:", &format!("{extra}outputs:")),
            new.clone(),
            "one source",
        ),
        (
            git.replace(
                &locator,
                &format!("      - {{kind: git, url: 'file:///unused', commit: '{old}'}}\n"),
            ),
            new,
            "block-style Git commit",
        ),
    ] {
        std::fs::write(&recipe, &original).unwrap();
        let output = rpmx(&[
            "bump",
            "1.1",
            recipe.to_str().unwrap(),
            "--git-commit",
            &commit,
        ]);
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{output:?}"
        );
        assert_eq!(std::fs::read_to_string(&recipe).unwrap(), original);
    }
}

#[test]
fn recover_reports_a_clean_recipe_directory() {
    let directory = tempfile::tempdir().unwrap();
    let recipe = directory.path().join("package.yaml");
    std::fs::write(&recipe, RECIPE).unwrap();
    let path = recipe.to_str().unwrap();
    let clean = rpmx(&["bump", "--recover", path]);
    assert!(!clean.status.success());
    assert!(String::from_utf8_lossy(&clean.stderr).contains("no pending update found"));
    assert_eq!(std::fs::read_to_string(recipe).unwrap(), RECIPE);
}

#[test]
fn named_git_updates_preserve_independent_sources_and_refresh_mirrors() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let repo = root.join("upstream");
    std::fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]);
    let snapshot = |text: &str| {
        std::fs::write(repo.join("input"), text).unwrap();
        git(&["add", "input"]);
        git(&[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            text,
        ]);
        git(&["rev-parse", "HEAD"])
    };
    let old = snapshot("initial");
    let first = snapshot("first");
    let second = snapshot("second");
    let pin = format!(
        "      - kind: git\n        url: file://{}\n        commit: '{old}' # pin\n",
        repo.display()
    );
    let placeholder = format!("sha512:{}", "0".repeat(128));
    let source = |name: &str, count: usize| {
        format!(
            "  - name: {name}\n    kind: git\n    digest: {placeholder}\n    locators:\n{}",
            pin.repeat(count)
        )
    };
    // The unselected archive is deliberately unavailable.
    let archive = format!("  - name: extra-1.0.tar.gz\n    kind: archive\n    digest: {placeholder}\n    locators:\n      - kind: file\n        path: absent\n");
    let (head, rest) = RECIPE.split_once("sources:\n").unwrap();
    let (_, outputs) = rest.split_once("outputs:\n").unwrap();
    let recipe = root.join("package.yaml");
    let fragment = root.join("sources.yaml");
    let path = recipe.to_str().unwrap();
    let original = format!("{head}include: [sources.yaml]\noutputs:\n{outputs}");
    let sources = format!(
        "sources:\n{}{archive}{}",
        source("app-${package.version}", 2),
        source("vendor", 1)
    );
    std::fs::write(&recipe, &original).unwrap();
    std::fs::write(&fragment, &sources).unwrap();
    let app = format!("app-1.0={first}");
    let vendor = format!("vendor={second}");
    for spec in [
        format!("missing={first}"),
        format!("extra-1.0.tar.gz={first}"),
        vendor.clone(),
    ] {
        let output = rpmx(&["bump", "1.1", path, "--git-commit", &spec]);
        assert!(!output.status.success(), "{output:?}");
    }
    for bad in [app.clone(), format!("vendor={}", "f".repeat(40))] {
        let output = rpmx(&[
            "bump",
            "1.1",
            path,
            "--git-commit",
            &app,
            "--git-commit",
            &bad,
        ]);
        assert!(!output.status.success(), "{output:?}");
        assert_eq!(std::fs::read_to_string(&recipe).unwrap(), original);
        assert_eq!(std::fs::read_to_string(&fragment).unwrap(), sources);
    }
    let args = [
        "bump",
        "1.1",
        path,
        "--git-commit",
        &vendor,
        "--git-commit",
        &app,
    ];
    let mut dry = args.to_vec();
    dry.push("--dry-run");
    let output = rpmx(&dry);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(std::fs::read_to_string(&fragment).unwrap(), sources);
    let output = rpmx(&args);
    assert!(output.status.success(), "{output:?}");
    let updated = rpmx_core::load_recipe(&recipe).unwrap();
    assert_eq!(updated.package.release, "1");
    assert_eq!(updated.sources[0].name, "app-1.1");
    assert!(updated.sources[0]
        .locators
        .iter()
        .all(|l| l.commit.as_ref() == Some(&first)));
    assert_eq!(
        updated.sources[2].locators[0].commit.as_ref(),
        Some(&second)
    );
    let rewritten = std::fs::read_to_string(&fragment).unwrap();
    assert!(rewritten.contains(&archive));
    assert_eq!(
        rewritten
            .matches(&format!("commit: '{first}' # pin"))
            .count(),
        2
    );
    assert!(rewritten.contains(&format!("commit: '{second}' # pin")));
    for i in [0, 2] {
        let source = &updated.sources[i];
        assert_eq!(
            source.digest,
            rpmx_core::fetch::fetch_digest(source, root, &root.join("cache")).unwrap()
        );
    }
    let output = rpmx(&[
        "bump",
        "1.1",
        path,
        "--git-commit",
        &format!("vendor={first}"),
    ]);
    assert!(output.status.success(), "{output:?}");
    let refreshed = rpmx_core::load_recipe(&recipe).unwrap();
    assert_eq!(refreshed.package.release, "2");
    assert_eq!(refreshed.sources[0].digest, updated.sources[0].digest);
    assert_ne!(refreshed.sources[2].digest, updated.sources[2].digest);
    assert_eq!(refreshed.sources[1].digest, placeholder);
}
