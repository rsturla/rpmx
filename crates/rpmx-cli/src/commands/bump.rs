//! Update a recipe to a new upstream version, including source digests.

use std::collections::BTreeMap;
use std::path::Path;

use rpmx_core::error::codes;
use rpmx_core::Error;
use rpmx_language::bundle::transaction;

use crate::commands::{fetch::default_cache, BumpArgs};

pub fn run(args: BumpArgs) -> Result<(), Error> {
    if let Some(file) = args.recover {
        transaction::recover(&file)?;
        if rpmx_core::output::json() {
            println!(
                "{}",
                crate::commands::report::success("bump", serde_json::json!({"recovered": file}))
            );
        } else {
            println!("restored {}", file.display());
        }
        return Ok(());
    }
    let version = args.version.expect("clap requires a version for bump");
    let bundle = rpmx_core::load_recipe_bundle(&args.file)?;
    let old_version = bundle.recipe.package.version.clone();
    rpmx_language::validate_source_version(&version)?;
    let git = git_updates(&bundle.recipe, &args.git_commit)?;
    let same_version = old_version == version;
    if same_version && git.is_empty() {
        return Err(Error::new(
            codes::INIT_001,
            format!("{} is already at version {}", args.file.display(), version),
        ));
    }

    let release = if same_version {
        bundle
            .recipe
            .package
            .release
            .parse::<u64>()
            .ok()
            .and_then(|n| n.checked_add(1))
            .ok_or_else(|| {
                Error::new(
                    codes::INIT_001,
                    "Git refresh requires a numeric release that can be incremented",
                )
            })?
            .to_string()
    } else {
        "1".to_string()
    };
    let package_path = bundle
        .owner("package")
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| bundle.root.clone());
    let sources_path = bundle.owner("sources").map(std::path::Path::to_path_buf);
    let mut texts: BTreeMap<std::path::PathBuf, String> = bundle
        .files
        .iter()
        .filter(|file| file.path == package_path || sources_path.as_ref() == Some(&file.path))
        .map(|file| {
            let text = std::str::from_utf8(&file.bytes)
                .map_err(|error| {
                    Error::new(
                        codes::INCLUDE_001,
                        format!("{} is not UTF-8: {error}", file.path.display()),
                    )
                })?
                .to_string();
            Ok((file.path.clone(), text))
        })
        .collect::<Result<_, Error>>()?;
    let original: BTreeMap<_, _> = texts.clone();

    let package_text = texts.get(&package_path).ok_or_else(|| {
        Error::new(
            codes::INCLUDE_001,
            format!(
                "cannot find the owner of package: {}",
                package_path.display()
            ),
        )
    })?;
    texts.insert(
        package_path.clone(),
        replace_version(package_text, &old_version, &version, &release)?,
    );

    if let Some(sources_path) = sources_path.as_deref() {
        let text = texts.get(sources_path).ok_or_else(|| {
            Error::new(
                codes::INCLUDE_001,
                format!(
                    "cannot find the owner of sources: {}",
                    sources_path.display()
                ),
            )
        })?;
        if !same_version {
            check_source_templates(text, &old_version)?;
        }
        let updated = if !git.is_empty() {
            replace_git_commits(text, &bundle.recipe, &git)?
        } else {
            replace_url_versions(text, &old_version, &version)
        };
        texts.insert(sources_path.to_path_buf(), updated);
    }

    // Validate the whole bundle before writing anything. A temporary copy
    // keeps include paths and section ownership identical to the real tree.
    let temporary = tempfile::tempdir().map_err(|error| {
        Error::new(
            codes::IO_001,
            format!("cannot create a validation directory: {error}"),
        )
    })?;
    let root_name = bundle.root_file().name.clone();
    for file in &bundle.files {
        let bytes = texts
            .get(&file.path)
            .map(|text| text.as_bytes())
            .unwrap_or(&file.bytes);
        let path = temporary.path().join(&file.name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| {
                Error::new(
                    codes::IO_001,
                    format!("cannot create {}: {error}", parent.display()),
                )
            })?;
        }
        std::fs::write(&path, bytes).map_err(|error| {
            Error::new(
                codes::IO_001,
                format!("cannot write {}: {error}", path.display()),
            )
        })?;
    }
    let candidate_path = temporary.path().join(&root_name);
    let mut parsed = rpmx_core::load_recipe_bundle(&candidate_path)?;
    if parsed.recipe.package.version != version || parsed.recipe.package.release != release {
        return Err(Error::new(
            codes::INIT_001,
            "candidate version or release does not match request",
        ));
    }
    if !git.is_empty() {
        check_git_candidate(&bundle.recipe, &parsed.recipe, &git)?;
    }
    if let Some(sources_path) = sources_path.as_deref() {
        if !args.no_fetch && !parsed.recipe.sources.is_empty() {
            // Fetch the rewritten locators, using the original directory for
            // relative file sources. No recipe files change on a fetch error.
            let base = bundle.root.parent().unwrap_or_else(|| Path::new("."));
            let cache = default_cache()?;
            let updated = update_digests(
                texts.get(sources_path).expect("source text").clone(),
                &mut parsed.recipe.sources,
                &git,
                base,
                &cache,
            )?;
            let source_file = bundle
                .files
                .iter()
                .find(|file| file.path == sources_path)
                .expect("source owner belongs to bundle");
            std::fs::write(temporary.path().join(&source_file.name), &updated).map_err(
                |error| {
                    Error::new(
                        codes::IO_001,
                        format!("cannot stage source digests: {error}"),
                    )
                },
            )?;
            texts.insert(sources_path.to_path_buf(), updated);
            // A block scalar or metadata can also contain a "digest:" line.
            // Check the actual parsed fields before committing any text edits.
            let staged = rpmx_core::load_recipe_bundle(&candidate_path)?;
            let as_value = |recipe: &rpmx_language::Recipe| {
                serde_json::to_value(recipe).map_err(|e| Error::new(codes::INIT_001, e.to_string()))
            };
            if as_value(&staged.recipe)? != as_value(&parsed.recipe)? {
                return Err(Error::new(
                    codes::INIT_001,
                    "staged source digests do not match the fetched bytes",
                ));
            }
        }
    }

    let mut changed: Vec<(std::path::PathBuf, String)> = Vec::new();
    for file in &bundle.files {
        let Some(old) = original.get(&file.path) else {
            continue;
        };
        let new = texts.get(&file.path).expect("updated text");
        if old != new {
            changed.push((file.path.clone(), file.name.clone()));
        }
    }

    if args.dry_run {
        let mut diff = String::new();
        for file in &bundle.files {
            let Some(old) = original.get(&file.path) else {
                continue;
            };
            let new = texts.get(&file.path).expect("updated text");
            if old != new {
                diff.push_str(&format!("--- {}\n+++ {}\n", file.name, file.name));
                diff.push_str(&render_diff(old, new));
            }
        }
        if rpmx_core::output::json() {
            eprintln!("{diff}");
        } else {
            print!("{diff}");
        }
    } else {
        transaction::commit(&bundle, &texts)?;
    }

    if rpmx_core::output::json() {
        let value = crate::commands::report::success(
            "bump",
            serde_json::json!({
                "file": args.file.display().to_string(),
                "from": old_version,
                "to": version,
                "dry_run": args.dry_run,
                "files": changed.iter().map(|(_, name)| name).collect::<Vec<_>>(),
            }),
        );
        println!(
            "{}",
            serde_json::to_string_pretty(&value)
                .map_err(|error| Error::new(codes::CLI_006, error.to_string()))?
        );
    } else if !args.dry_run {
        println!("{} -> {}", old_version, version);
    }
    Ok(())
}

fn update_digests(
    text: String,
    sources: &mut [rpmx_core::model::Source],
    git: &GitUpdates,
    base: &Path,
    cache: &Path,
) -> Result<String, Error> {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let digest_lines = source_fields(&lines, "digest:");
    if digest_lines.len() != sources.len() {
        return Err(Error::new(
            codes::INIT_001,
            "cannot match every source to its digest line; update the recipe by hand",
        ));
    }
    for (i, (source, index)) in sources.iter_mut().zip(digest_lines).enumerate() {
        if !git.is_empty() && !git.contains_key(&i) {
            continue;
        }
        let digest = rpmx_core::fetch::fetch_digest(source, base, cache)?;
        lines[index] = replace_scalar(&lines[index], "digest", &digest);
        source.digest = digest;
    }
    Ok(lines.join("\n") + if text.ends_with('\n') { "\n" } else { "" })
}

// Key by position only after resolving unique names against the old recipe.
// A template may change the name when the candidate version is loaded.
type GitUpdates = BTreeMap<usize, String>;

fn invalid(message: impl Into<String>) -> Error {
    Error::new(codes::INIT_001, message.into())
}

fn git_updates(recipe: &rpmx_language::Recipe, requested: &[String]) -> Result<GitUpdates, Error> {
    let mut updates = GitUpdates::new();
    let sources = &recipe.sources;
    if requested.is_empty()
        && sources
            .iter()
            .any(|s| s.kind == "git" || s.locators.iter().any(|l| l.kind == "git"))
    {
        return Err(invalid(
            "refusing to reuse the old Git pin. Supply --git-commit [SOURCE=]COMMIT",
        ));
    }
    for spec in requested {
        let (index, commit) = if let Some((name, commit)) = spec.rsplit_once('=') {
            let mut matches = sources.iter().enumerate().filter(|(_, s)| s.name == name);
            let (i, _) = matches
                .next()
                .ok_or_else(|| invalid(format!("unknown source '{name}'")))?;
            if name.is_empty() || matches.next().is_some() {
                return Err(invalid(format!("ambiguous source '{name}'")));
            }
            (i, commit)
        } else if sources.len() == 1 {
            (0, spec.as_str())
        } else {
            return Err(invalid(
                "a bare Git commit requires one source. Use --git-commit SOURCE=COMMIT",
            ));
        };
        let source = &sources[index];
        if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid(
                "--git-commit requires a full 40- or 64-digit hexadecimal commit ID",
            ));
        }
        let old = source
            .locators
            .first()
            .and_then(|l| l.commit.as_deref())
            .ok_or_else(|| invalid(format!("source '{}' has no Git pin", source.name)))?;
        if source.locators.iter().any(|l| {
            l.kind != "git"
                || l.commit
                    .as_deref()
                    .is_none_or(|pin| !old.eq_ignore_ascii_case(pin))
        }) {
            return Err(invalid(format!(
                "all locators for '{}' must pin the same Git commit",
                source.name
            )));
        }
        if old.eq_ignore_ascii_case(commit) {
            return Err(invalid("Git bump requires a different replacement commit"));
        }
        if updates.insert(index, commit.to_owned()).is_some() {
            return Err(invalid(format!("duplicate update for '{}'", source.name)));
        }
    }
    Ok(updates)
}

fn check_git_candidate(
    old: &rpmx_language::Recipe,
    candidate: &rpmx_language::Recipe,
    updates: &GitUpdates,
) -> Result<(), Error> {
    if old.sources.len() != candidate.sources.len() {
        return Err(invalid("source count changed during bump"));
    }
    for (i, (before, after)) in old.sources.iter().zip(&candidate.sources).enumerate() {
        if let Some(commit) = updates.get(&i) {
            if after.locators.len() != before.locators.len()
                || after
                    .locators
                    .iter()
                    .any(|l| l.commit.as_ref() != Some(commit))
            {
                return Err(invalid(format!(
                    "candidate does not pin the requested Git commit for '{}'",
                    before.name
                )));
            }
        } else if before.name != after.name
            || before
                .locators
                .iter()
                .map(|l| (&l.url, &l.commit))
                .ne(after.locators.iter().map(|l| (&l.url, &l.commit)))
        {
            return Err(invalid(format!("unselected source '{}' would change with the package version. Update it explicitly or pin it independently",before.name)));
        }
    }
    Ok(())
}

// Limit block-style edits to the sources section. A sequence may start
// at column zero. Other top-level keys end the section.
fn source_fields(lines: &[String], key: &str) -> Vec<usize> {
    let mut result = Vec::new();
    let mut in_sources = false;
    for (index, line) in lines.iter().enumerate() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        if !line.starts_with(' ') && !line.starts_with("- ") {
            in_sources = line.split('#').next().unwrap_or_default().trim_end() == "sources:";
        }
        if in_sources && line.trim_start().starts_with(key) {
            result.push(index);
        }
    }
    result
}

fn replace_git_commits(
    text: &str,
    recipe: &rpmx_language::Recipe,
    updates: &GitUpdates,
) -> Result<String, Error> {
    let mut lines: Vec<_> = text.lines().map(String::from).collect();
    let positions = source_fields(&lines, "commit:");
    let pins = recipe.sources.iter().enumerate().flat_map(|(i, s)| {
        s.locators
            .iter()
            .filter(|l| l.commit.is_some())
            .map(move |_| i)
    });
    if positions.len() != pins.clone().count() {
        return Err(invalid(
            "expected a block-style Git commit for each pinned locator, including unselected sources",
        ));
    }
    for (index, source) in positions.into_iter().zip(pins) {
        if let Some(commit) = updates.get(&source) {
            lines[index] = replace_scalar(&lines[index], "commit", commit);
        }
    }
    Ok(lines.join("\n") + if text.ends_with('\n') { "\n" } else { "" })
}

fn replace_version(text: &str, old: &str, new: &str, release: &str) -> Result<String, Error> {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let mut in_package = false;
    let mut replaced = false;
    let mut field_indent = None;
    for line in &mut lines {
        let trimmed = line.trim_start();
        if !line.starts_with(' ') && trimmed.ends_with(':') {
            in_package = trimmed == "package:";
            continue;
        }
        if !in_package || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - trimmed.len();
        if indent != *field_indent.get_or_insert(indent) {
            continue;
        }
        if trimmed.starts_with("version:") {
            *line = replace_scalar(line, "version", new);
            replaced = true;
        } else if trimmed.starts_with("release:") {
            *line = replace_scalar(line, "release", release);
        }
    }
    if !replaced {
        return Err(Error::new(
            codes::YAML_001,
            format!("cannot find package.version = {old}"),
        ));
    }
    Ok(lines.join("\n") + if text.ends_with('\n') { "\n" } else { "" })
}

/// Replace a scalar value, preserving indentation, quote style and a trailing
/// comment.
fn replace_scalar(line: &str, key: &str, value: &str) -> String {
    let indent = &line[..line.len() - line.trim_start().len()];
    let rest = line
        .trim_start()
        .strip_prefix(key)
        .unwrap_or("")
        .trim_start();
    let rest = rest.strip_prefix(':').unwrap_or(rest).trim_start();
    let (quoted, comment) = match rest.find('#') {
        Some(position) => (rest[..position].trim_end(), &rest[position..]),
        None => (rest, ""),
    };
    let rendered = if quoted.starts_with('"') {
        format!("\"{value}\"")
    } else if quoted.starts_with('\'') {
        format!("'{value}'")
    } else {
        value.to_string()
    };
    let suffix = if comment.is_empty() {
        String::new()
    } else {
        format!(" {comment}")
    };
    format!("{indent}{key}: {rendered}{suffix}")
}

// Inspect the unexpanded fields, including quoted and flow-style YAML.
// Checking the rendered candidate would mistake 1.0 in 1.0.1 for a stale pin.
fn check_source_templates(text: &str, old: &str) -> Result<(), Error> {
    const VERSION: &str = "${package.version}";
    #[derive(serde::Deserialize)]
    struct Document {
        sources: Vec<rpmx_core::model::Source>,
    }
    let document: Document =
        serde_yaml_ng::from_str(text).map_err(|e| Error::new(codes::YAML_001, e.to_string()))?;
    for (i, source) in document.sources.iter().enumerate() {
        let check = |value: &str, field: &str| {
            let literal = value.replace("$${package.version}", "");
            if literal.contains(VERSION) && literal.split(VERSION).any(|part| part.contains(old)) {
                return Err(Error::new(
                    codes::INIT_001,
                    format!("source template also contains the old version '{old}'. Review the literal part before bumping"),
                ).at(format!("sources[{i}].{field}")));
            }
            Ok(())
        };
        check(&source.name, "name")?;
        for (j, locator) in source.locators.iter().enumerate() {
            if let Some(url) = &locator.url {
                let path = url.split_once("://").map_or(url.as_str(), |(_, rest)| {
                    rest.split_once('/').map_or("", |(_, path)| path)
                });
                check(path, &format!("locators[{j}].url"))?;
            }
        }
    }
    Ok(())
}

fn replace_url_versions(text: &str, old: &str, new: &str) -> String {
    let mut lines: Vec<_> = text.lines().map(String::from).collect();
    for index in source_fields(&lines, "url:") {
        if !lines[index].contains("${") {
            lines[index] = lines[index].replace(old, new);
        }
    }
    lines.join("\n") + if text.ends_with('\n') { "\n" } else { "" }
}

fn render_diff(old: &str, new: &str) -> String {
    let mut diff = String::new();
    let old: Vec<_> = old.lines().collect();
    let new: Vec<_> = new.lines().collect();
    for (left, right) in old.iter().zip(new.iter()) {
        if left != right {
            diff.push_str(&format!("-{left}\n+{right}\n"));
        }
    }
    for line in old.iter().skip(new.len()) {
        diff.push_str(&format!("-{line}\n"));
    }
    for line in new.iter().skip(old.len()) {
        diff.push_str(&format!("+{line}\n"));
    }
    diff
}

#[cfg(test)]
mod tests {
    use super::{render_diff, replace_scalar, replace_url_versions, replace_version};

    const RECIPE: &str = r#"package:
  name: probe
  version: "1.0" # keep this pin
  release: 1
sources:
  - name: probe.tar.gz
    digest: "sha512:aaaa"
    locators:
      - kind: https
        url: https://example.invalid/probe-1.0.tar.gz
build:
  pipeline:
    - runs: |
        echo "url: https://service.example/api/1.0"
"#;

    #[test]
    fn the_package_version_and_urls_move_together() {
        let text = replace_version(RECIPE, "1.0", "1.10", "1").expect("version");
        let text = replace_url_versions(&text, "1.0", "1.10");
        assert!(text.contains("version: \"1.10\" # keep this pin"), "{text}");
        assert!(text.contains("probe-1.10.tar.gz"), "{text}");
        // A URL in a heredoc is not a source locator.
        assert!(text.contains("api/1.0"), "{text}");
    }

    #[test]
    fn scalar_replacement_preserves_comments_and_quotes() {
        assert_eq!(
            replace_scalar("  version: '1.0' # pin", "version", "2.0"),
            "  version: '2.0' # pin"
        );
        assert_eq!(
            replace_scalar("    digest: sha512:aa", "digest", "sha512:bb"),
            "    digest: sha512:bb"
        );
    }

    #[test]
    fn the_diff_only_shows_changed_lines() {
        let diff = render_diff("a\nb\n", "a\nc\n");
        assert_eq!(diff, "-b\n+c\n");
    }
}
