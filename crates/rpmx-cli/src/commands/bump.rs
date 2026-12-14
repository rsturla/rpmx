//! Update a recipe to a new upstream version, including source digests.

use std::collections::BTreeMap;
use std::path::Path;

use rpmx_core::error::codes;
use rpmx_core::Error;

use crate::commands::{fetch::default_cache, BumpArgs};

pub fn run(args: BumpArgs) -> Result<(), Error> {
    let bundle = rpmx_core::load_recipe_bundle(&args.file)?;
    let old_version = bundle.recipe.package.version.clone();
    rpmx_language::validate_source_version(&args.version)?;
    let git = git_update(&bundle.recipe, args.git_commit.as_deref())?;
    let same_version = old_version == args.version;
    if same_version && git.is_none() {
        return Err(Error::new(
            codes::INIT_001,
            format!(
                "{} is already at version {}",
                args.file.display(),
                args.version
            ),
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
        replace_version(package_text, &old_version, &args.version, &release)?,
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
        let updated = if let Some(commit) = git {
            replace_git_commit(text, commit)?
        } else {
            replace_url_versions(text, &old_version, &args.version)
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
    if parsed.recipe.package.version != args.version || parsed.recipe.package.release != release {
        return Err(Error::new(
            codes::INIT_001,
            "candidate version or release does not match request",
        ));
    }
    if let Some(commit) = git {
        if parsed.recipe.sources[0].locators[0].commit.as_deref() != Some(commit) {
            return Err(Error::new(
                codes::INIT_001,
                "candidate does not pin the requested Git commit",
            ));
        }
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
        for (path, _) in &changed {
            write_atomically(path, texts.get(path).expect("updated text"))?;
        }
    }

    if rpmx_core::output::json() {
        let value = crate::commands::report::success(
            "bump",
            serde_json::json!({
                "file": args.file.display().to_string(),
                "from": old_version,
                "to": args.version,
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
        println!("{} -> {}", old_version, args.version);
    }
    Ok(())
}

fn update_digests(
    text: String,
    sources: &mut [rpmx_core::model::Source],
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
    for (source, index) in sources.iter_mut().zip(digest_lines) {
        let digest = rpmx_core::fetch::fetch_digest(source, base, cache)?;
        lines[index] = replace_scalar(&lines[index], "digest", &digest);
        source.digest = digest;
    }
    Ok(lines.join("\n") + if text.ends_with('\n') { "\n" } else { "" })
}

fn write_atomically(path: &Path, text: &str) -> Result<(), Error> {
    let temporary = path.with_extension("yaml.tmp");
    std::fs::write(&temporary, text).map_err(|error| {
        Error::new(
            codes::IO_001,
            format!("cannot write {}: {error}", temporary.display()),
        )
    })?;
    std::fs::rename(&temporary, path).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        Error::new(
            codes::IO_001,
            format!("cannot replace {}: {error}", path.display()),
        )
    })
}

fn git_update<'a>(
    recipe: &rpmx_language::Recipe,
    requested: Option<&'a str>,
) -> Result<Option<&'a str>, Error> {
    let has_git = recipe
        .sources
        .iter()
        .any(|s| s.kind == "git" || s.locators.iter().any(|l| l.kind == "git"));
    if !has_git && requested.is_none() {
        return Ok(None);
    }
    let invalid = |message: &str| Error::new(codes::INIT_001, message.to_owned());
    let [source] = recipe.sources.as_slice() else {
        return Err(invalid(&format!(
            "Git bump requires one source, found {}. Update these pins manually",
            recipe.sources.len()
        )));
    };
    let [locator] = source.locators.as_slice() else {
        return Err(invalid(&format!(
            "Git bump requires one locator for '{}', found {}",
            source.name,
            source.locators.len()
        )));
    };
    if locator.kind != "git" {
        return Err(invalid("--git-commit requires a Git locator"));
    }
    let commit = requested.ok_or_else(|| invalid("refusing to reuse the old Git pin. Supply --git-commit with the verified release commit"))?;
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid(
            "--git-commit requires a full 40- or 64-digit hexadecimal commit ID",
        ));
    }
    if locator
        .commit
        .as_deref()
        .is_none_or(|old| old.eq_ignore_ascii_case(commit))
    {
        return Err(invalid(
            "Git bump requires an existing pin and a different replacement commit",
        ));
    }
    Ok(Some(commit))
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

fn replace_git_commit(text: &str, commit: &str) -> Result<String, Error> {
    let mut lines: Vec<_> = text.lines().map(String::from).collect();
    let [index] = source_fields(&lines, "commit:")[..] else {
        return Err(Error::new(
            codes::INIT_001,
            "expected one block-style Git commit in sources",
        ));
    };
    lines[index] = replace_scalar(&lines[index], "commit", commit);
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
