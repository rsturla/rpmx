//! Export a minimal, offline checkout. Never archive the fetcher's config,
//! URLs, reflogs, hooks, stat cache, unrelated refs or server-supplied packs.
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use rpmx_base::error::{codes, Error, Result};
use rpmx_language::model::GitHistory;

use super::{git_output, run_git};

fn io_error(error: std::io::Error) -> Error {
    Error::new(
        codes::FETCH_003,
        format!("cannot export Git history: {error}"),
    )
}

pub(super) fn prepare(root: &Path, mode: GitHistory, head: &str, extra: &[String]) -> Result<()> {
    let mut pins = BTreeSet::new();
    for pin in extra {
        if mode != GitHistory::Full
            || pin.len() != head.len()
            || !pin.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(Error::new(
                codes::FETCH_002,
                "invalid extra Git history pin",
            ));
        }
        pins.insert(pin.to_ascii_lowercase());
    }
    pins.remove(head);
    for pin in &pins {
        run_git(root, &["fetch", "--no-tags", "-q", "origin", pin])?;
        if git_output(root, &["cat-file", "-t", pin])?.trim() != "commit" {
            return Err(Error::new(
                codes::FETCH_004,
                format!("{pin} is not a commit"),
            ));
        }
    }
    if mode == GitHistory::Full
        && git_output(root, &["rev-parse", "--is-shallow-repository"])?.trim() != "false"
    {
        return Err(Error::new(
            codes::FETCH_004,
            "full Git history requires a complete upstream",
        ));
    }

    let mut args = vec!["rev-list", "--objects", head];
    args.extend(pins.iter().map(String::as_str));
    let objects = git_output(root, &args)?;
    let metadata = tempfile::tempdir_in(root).map_err(io_error)?;
    let git = metadata.path();
    let pack = git.join("objects/pack");
    fs::create_dir_all(&pack).map_err(io_error)?;
    pack_objects(
        root,
        &objects,
        &pack.canonicalize().map_err(io_error)?.join("pack"),
    )?;

    fs::create_dir_all(git.join("refs/heads")).map_err(io_error)?;
    fs::write(git.join("HEAD"), "ref: refs/heads/main\n").map_err(io_error)?;
    fs::write(git.join("refs/heads/main"), format!("{head}\n")).map_err(io_error)?;
    for pin in pins {
        fs::write(
            git.join(format!("refs/heads/pin-{pin}")),
            format!("{pin}\n"),
        )
        .map_err(io_error)?;
    }
    if mode == GitHistory::Shallow {
        fs::write(git.join("shallow"), format!("{head}\n")).map_err(io_error)?;
    }
    if head.len() == 64 {
        fs::write(
            git.join("config"),
            "[core]\nrepositoryformatversion = 1\n[extensions]\nobjectformat = sha256\n",
        )
        .map_err(io_error)?;
    }
    fs::remove_dir_all(root.join(".git")).map_err(io_error)?;
    fs::rename(git, root.join(".git")).map_err(io_error)?;
    // read-tree preserves gitlinks but does not record checkout timestamps.
    run_git(root, &["-c", "index.version=2", "read-tree", "HEAD"])
}

// Fixed groups keep the archive independent of the available CPU count.
// Recompute deltas instead of inheriting a mirror's packing and leave
// compression to the outer tar.gz so the host's zlib level is irrelevant.
fn pack_objects(root: &Path, objects: &str, prefix: &Path) -> Result<()> {
    const GROUP_SIZE: usize = 16_384;
    let lines: Vec<_> = objects.split_inclusive('\n').collect();
    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(8);
    for batch in lines.chunks(GROUP_SIZE * workers) {
        std::thread::scope(|scope| {
            let jobs: Vec<_> = batch
                .chunks(GROUP_SIZE)
                .map(|group| scope.spawn(move || pack_group(root, &group.concat(), prefix)))
                .collect();
            for job in jobs {
                job.join().expect("Git pack worker panicked")?;
            }
            Ok::<_, Error>(())
        })?;
    }
    Ok(())
}

fn pack_group(root: &Path, objects: &str, prefix: &Path) -> Result<()> {
    let mut child = Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_COUNT", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "pack.writeReverseIndex=false",
            "pack-objects",
            "--threads=1",
            "--no-reuse-object",
            "--no-reuse-delta",
            "--window=2",
            "--depth=50",
            "--compression=0",
            "--index-version=2",
            "--delta-base-offset",
            "--no-write-bitmap-index",
            "--quiet",
        ])
        .arg(prefix)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .map_err(io_error)?;
    let write = child.stdin.take().unwrap().write_all(objects.as_bytes());
    let status = child.wait().map_err(io_error)?;
    if !status.success() {
        return Err(Error::new(
            codes::FETCH_003,
            format!("git pack-objects failed: {status}"),
        ));
    }
    write.map_err(io_error)
}
