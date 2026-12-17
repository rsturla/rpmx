use std::path::Path;

use rpmx_base::error::{codes, Error, Result};
use rpmx_language::model::{GitHistory, Locator, Source};

mod history;

pub(crate) fn git_archive(
    source: &Source,
    locator: &Locator,
    cache: &Path,
    temp_dir: &Path,
) -> Result<tempfile::TempPath> {
    let url = locator.url.as_deref().ok_or_else(|| {
        Error::new(
            codes::FETCH_002,
            format!("git locator for '{}' has no url", source.name),
        )
    })?;
    let commit = locator.commit.as_deref().ok_or_else(|| {
        Error::new(
            codes::FETCH_002,
            format!("git locator for '{}' has no commit", source.name),
        )
    })?;
    let scratch_parent = cache.join("tmp");
    std::fs::create_dir_all(&scratch_parent).map_err(|error| {
        Error::new(
            codes::FETCH_003,
            format!("cannot create {}: {error}", scratch_parent.display()),
        )
    })?;
    let scratch = tempfile::Builder::new()
        .prefix(&format!("git-{}-", source.name))
        .tempdir_in(&scratch_parent)
        .map_err(|error| {
            Error::new(
                codes::FETCH_003,
                format!("cannot create a git scratch directory: {error}"),
            )
        })?;
    let scratch = scratch.path();
    let result = (|| {
        // Match the pinned object format even when the user's Git default differs.
        let format = if commit.len() == 64 {
            "--object-format=sha256"
        } else {
            "--object-format=sha1"
        };
        run_git(scratch, &["init", "-q", "--template=", format])?;
        run_git(scratch, &["remote", "add", "origin", url])?;
        let mut fetch = vec!["fetch", "-q", "--no-tags"];
        if source.history != Some(GitHistory::Full) {
            fetch.push("--depth=1");
        }
        fetch.push("origin");
        let fetch_pin = |pin| {
            let mut args = fetch.clone();
            args.push(pin);
            run_git(scratch, &args)
        };
        if fetch_pin(commit).is_err() {
            fetch_pin(locator.reference.as_deref().unwrap_or("HEAD"))?;
        }
        run_git(scratch, &["checkout", "-q", "--detach", commit])?;
        let head = git_output(scratch, &["rev-parse", "HEAD"])?;
        if !head.trim().eq_ignore_ascii_case(commit) {
            return Err(Error::new(
                codes::FETCH_004,
                format!(
                    "git source '{}' checked out {} but the recipe pins {}",
                    source.name,
                    head.trim(),
                    commit
                ),
            ));
        }
        let timestamp = git_output(scratch, &["show", "-s", "--format=%ct", "HEAD"])?;
        let timestamp: u64 = timestamp.trim().parse().map_err(|_| {
            Error::new(
                codes::FETCH_004,
                format!(
                    "git source '{}' has a non-numeric commit timestamp '{}'",
                    source.name,
                    timestamp.trim()
                ),
            )
        })?;
        let timestamp = u32::try_from(timestamp).map_err(|_| {
            Error::new(
                codes::FETCH_004,
                format!(
                    "git source '{}' commit timestamp {timestamp} is outside the u32 range",
                    source.name
                ),
            )
        })?;
        if let Some(mode) = source.history {
            history::prepare(scratch, mode, head.trim(), &source.extra_commits)?;
        }
        build_git_tar(
            scratch,
            &source.name,
            temp_dir,
            timestamp,
            source.history.is_some(),
        )
    })();
    result
}

fn run_git(directory: &Path, args: &[&str]) -> Result<()> {
    git_output(directory, args).map(|_| ())
}

fn git_output(directory: &Path, args: &[&str]) -> Result<String> {
    let mut git = std::process::Command::new("git");
    // Fetch may need the user's credential helper. Do not let other local
    // preferences alter checkout bytes, object traversal or the saved index.
    if args.first() != Some(&"fetch") {
        git.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_COUNT", "0");
    }
    let output = git
        .arg("-C")
        .arg(directory)
        .args(args)
        .output()
        .map_err(|error| Error::new(codes::FETCH_003, format!("cannot run git: {error}")))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(Error::new(
            codes::FETCH_003,
            format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ))
    }
}

fn build_git_tar(
    root: &Path,
    prefix: &str,
    temp_dir: &Path,
    timestamp: u32,
    history: bool,
) -> Result<tempfile::TempPath> {
    use std::os::unix::fs::PermissionsExt;
    if prefix.is_empty() || prefix.contains('/') || prefix == "." || prefix == ".." {
        return Err(Error::new(
            codes::FETCH_002,
            format!("git source name '{prefix}' cannot be used as a directory prefix"),
        ));
    }
    let mut entries = Vec::new();
    collect_git_entries(root, root, &mut entries, history)?;
    entries.sort();

    let output = tempfile::NamedTempFile::new_in(temp_dir).map_err(|error| {
        Error::new(
            codes::FETCH_003,
            format!("cannot create a staging file for git source '{prefix}': {error}"),
        )
    })?;
    let encoder = flate2::GzBuilder::new()
        .mtime(timestamp)
        .write(output, flate2::Compression::default());
    let mut tar = tar::Builder::new(encoder);
    for relative in entries {
        let path = root.join(&relative);
        let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
            Error::new(
                codes::FETCH_003,
                format!("cannot stat {}: {error}", path.display()),
            )
        })?;
        let name = format!("{prefix}/{relative}");
        let mut header = tar::Header::new_gnu();
        header.set_mtime(u64::from(timestamp));
        header.set_uid(0);
        header.set_gid(0);
        let mode = metadata.permissions().mode();
        header.set_mode(if !history {
            mode & 0o777
        } else if metadata.file_type().is_symlink() {
            0o777
        } else if metadata.is_dir() || mode & 0o111 != 0 {
            0o755
        } else {
            0o644
        });
        if metadata.is_dir() {
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_cksum();
            tar.append_data(&mut header, &name, std::io::empty())
                .map_err(|error| {
                    Error::new(codes::FETCH_003, format!("cannot archive {name}: {error}"))
                })?;
        } else if metadata.file_type().is_symlink() {
            let target = std::fs::read_link(&path).map_err(|error| {
                Error::new(
                    codes::FETCH_003,
                    format!("cannot read symlink {}: {error}", path.display()),
                )
            })?;
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_link_name(&target).map_err(|error| {
                Error::new(codes::FETCH_003, format!("invalid symlink target: {error}"))
            })?;
            header.set_cksum();
            tar.append_data(&mut header, &name, std::io::empty())
                .map_err(|error| {
                    Error::new(codes::FETCH_003, format!("cannot archive {name}: {error}"))
                })?;
        } else if metadata.is_file() {
            let mut file = std::fs::File::open(&path).map_err(|error| {
                Error::new(
                    codes::FETCH_003,
                    format!("cannot read {}: {error}", path.display()),
                )
            })?;
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(metadata.len());
            header.set_cksum();
            tar.append_data(&mut header, &name, &mut file)
                .map_err(|error| {
                    Error::new(codes::FETCH_003, format!("cannot archive {name}: {error}"))
                })?;
        }
    }
    let encoder = tar
        .into_inner()
        .map_err(|error| Error::new(codes::FETCH_003, format!("cannot finish tar: {error}")))?;
    let output = encoder
        .finish()
        .map_err(|error| Error::new(codes::FETCH_003, format!("cannot finish gzip: {error}")))?;
    Ok(output.into_temp_path())
}

fn collect_git_entries(
    root: &Path,
    directory: &Path,
    entries: &mut Vec<String>,
    history: bool,
) -> Result<()> {
    let children = rpmx_base::io::sorted_entries(directory, codes::FETCH_003)?;
    for child in children {
        let path = child.path();
        if child.file_name() == ".git" && !(history && directory == root) {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|error| Error::new(codes::FETCH_003, format!("cannot relativize: {error}")))?;
        let relative = relative.to_string_lossy().replace('\\', "/");
        entries.push(relative);
        let file_type = child.file_type().map_err(|error| {
            Error::new(
                codes::FETCH_003,
                format!("cannot stat {}: {error}", path.display()),
            )
        })?;
        if file_type.is_dir() {
            collect_git_entries(root, &path, entries, history)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn history_round_trips_only_pinned_objects_and_gitlinks() {
        for format in ["sha1", "sha256"] {
            let tmp = tempfile::tempdir().unwrap();
            let repo = tmp.path().join("origin");
            fs::create_dir(&repo).unwrap();
            let git = |args: &[&str]| git_output(&repo, args).unwrap().trim().to_owned();
            git(&[
                "init",
                "-q",
                "--template=",
                &format!("--object-format={format}"),
            ]);
            let commit = |text: &str| {
                fs::write(repo.join("file"), text).unwrap();
                git(&["add", "file"]);
                git(&[
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "user.name=test",
                    "-c",
                    "user.email=test@example.org",
                    "commit",
                    "-qm",
                    text,
                ]);
                git(&["rev-parse", "HEAD"])
            };
            let parent = commit("parent");
            git(&[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{parent},gnulib"),
            ]);
            let head = commit("tip");
            let unrelated = commit("unrelated");
            git(&["checkout", "-q", "--detach", &parent]);
            let extra = commit("side");
            let archive = |history: Option<GitHistory>, pins: &[&str]| {
                let source: Source = serde_json::from_value(serde_json::json!({
                    "name":"src", "kind":"git", "digest":"unused", "history":history,
                    "extra-commits":pins, "locators":[{"kind":"git","url":format!("file://{}", repo.display()), "commit":head}]
                })).unwrap();
                let file =
                    git_archive(&source, &source.locators[0], tmp.path(), tmp.path()).unwrap();
                fs::read(file).unwrap()
            };
            let extract = |data: &[u8], name: &str| {
                let dest = tmp.path().join(name);
                tar::Archive::new(flate2::read::GzDecoder::new(data))
                    .unpack(&dest)
                    .unwrap();
                dest.join("src")
            };
            let snapshot = extract(&archive(None, &[]), "default");
            assert!(!snapshot.join(".git").exists());
            let shallow = extract(&archive(Some(GitHistory::Shallow), &[]), "shallow");
            assert_eq!(
                git_output(&shallow, &["rev-parse", ":gnulib"])
                    .unwrap()
                    .trim(),
                parent
            );
            assert_eq!(
                git_output(&shallow, &["rev-list", "--count", "HEAD"])
                    .unwrap()
                    .trim(),
                "1"
            );
            assert!(git_output(&shallow, &["cat-file", "-e", &parent]).is_err());

            let full = archive(Some(GitHistory::Full), &[&extra]);
            git(&["repack", "-ad"]);
            assert_eq!(full, archive(Some(GitHistory::Full), &[&extra]));
            let checkout = extract(&full, "full");
            fs::remove_dir_all(&repo).unwrap();
            run_git(&checkout, &["fsck", "--strict"]).unwrap();
            assert!(git_output(&checkout, &["remote"]).unwrap().is_empty());
            assert!(!checkout.join(".git/logs").exists());
            assert!(git_output(&checkout, &["cat-file", "-e", &unrelated]).is_err());
            for (rev, content) in [("HEAD", "tip"), ("HEAD^", "parent"), (&extra, "side")] {
                assert_eq!(
                    git_output(&checkout, &["show", &format!("{rev}:file")]).unwrap(),
                    content
                );
            }
        }
    }
}
