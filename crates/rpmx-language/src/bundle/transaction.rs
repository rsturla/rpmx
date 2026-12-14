//! Serialize recipe readers with the short commit phase of a bump. A durable
//! undo log makes a split update recoverable until the last rename is synced.
use std::collections::BTreeMap;
use std::fs::{self, File, Permissions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use rpmx_base::error::{codes, Error, Result};
use rpmx_base::hash::sha512_hex;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::{load_unlocked, recipe_root, RecipeBundle};

const PENDING: &str = ".rpmx-bump.pending";
const PREFIX: &str = ".rpmx-bump-";

fn error(message: impl std::fmt::Display) -> Error {
    Error::new(codes::IO_001, format!("recipe transaction: {message}"))
}

// Lock the directory inode, which survives replacement of the root recipe.
// No lock file is needed, even for readers of a read-only source tree.
fn lock(root: &Path, operation: i32) -> Result<File> {
    let directory = File::open(root.parent().expect("canonical recipe path")).map_err(error)?;
    // SAFETY: directory owns the open descriptor throughout this call.
    if unsafe { libc::flock(directory.as_raw_fd(), operation) } != 0 {
        return Err(error(io::Error::last_os_error()));
    }
    Ok(directory)
}

fn check_clean(root: &Path) -> Result<()> {
    let journal = root.with_file_name(PENDING);
    match journal.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(error(e)),
        Ok(_) => Err(error(format!(
            "unfinished update at {}. Run rpmx bump --recover FILE with the original root recipe",
            journal.display()
        ))),
    }
}

pub(super) fn read_lock(root: &Path) -> Result<File> {
    let guard = lock(root, libc::LOCK_SH)?;
    check_clean(root)?;
    Ok(guard)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Undo {
    original: String,
    original_digest: String,
    staged_name: String,
    replacement_digest: String,
    mode: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    root: String,
    files: BTreeMap<String, Undo>,
}

fn stage(path: &Path, bytes: &[u8], mode: u32) -> io::Result<NamedTempFile> {
    let mut file = tempfile::Builder::new()
        .prefix(PREFIX)
        .suffix(".tmp")
        .tempfile_in(path.parent().expect("canonical target"))?;
    file.write_all(bytes)?;
    file.as_file()
        .set_permissions(Permissions::from_mode(mode & 0o777))?;
    file.as_file().sync_all()?;
    Ok(file)
}

fn install(file: NamedTempFile, path: &Path) -> io::Result<()> {
    file.persist(path).map_err(|e| e.error)?;
    File::open(path.parent().expect("canonical target"))?.sync_all()
}

fn finish(root: &Path, directory: &File) -> Result<()> {
    fs::remove_file(root.with_file_name(PENDING)).map_err(error)?;
    directory.sync_all().map_err(error)
}

/// Replace a validated candidate only if its entire input bundle is current.
pub fn commit(bundle: &RecipeBundle, texts: &BTreeMap<PathBuf, String>) -> Result<()> {
    commit_with(bundle, texts, |_| Ok(()))
}

fn commit_with(
    bundle: &RecipeBundle,
    texts: &BTreeMap<PathBuf, String>,
    after: impl Fn(usize) -> io::Result<()>,
) -> Result<()> {
    let directory = lock(&bundle.root, libc::LOCK_EX)?;
    check_clean(&bundle.root)?;
    let current = load_unlocked(bundle.root.clone())?;
    if current.digest() != bundle.digest() {
        return Err(error(
            "recipe changed during the update. Retry from the current files",
        ));
    }
    let mut journal = Journal {
        root: bundle.root_file().name.clone(),
        files: BTreeMap::new(),
    };
    let mut staged = Vec::new();
    for (path, text) in texts {
        let input = current
            .file(path)
            .ok_or_else(|| error("unknown recipe input"))?;
        if input.bytes == text.as_bytes() {
            continue;
        }
        if !is_owner(&current, path) || input.mode & 0o7000 != 0 {
            return Err(error("expected an ordinary package or sources file"));
        }
        let file = stage(path, text.as_bytes(), input.mode).map_err(error)?;
        let staged_name = file
            .path()
            .file_name()
            .expect("temporary file")
            .to_string_lossy()
            .into_owned();
        staged.push((file, path));
        journal.files.insert(
            input.name.clone(),
            Undo {
                original: String::from_utf8(input.bytes.clone()).map_err(error)?,
                original_digest: input.digest.clone(),
                staged_name,
                replacement_digest: sha512_hex(text.as_bytes()),
                mode: input.mode,
            },
        );
    }
    if staged.len() < 2 {
        if let Some((file, path)) = staged.pop() {
            install(file, path).map_err(error)?;
        }
        return Ok(());
    }

    // Publish the synced journal before changing any target. A missing
    // journal after recovery or commit always means a complete generation.
    let pending = bundle.root.with_file_name(PENDING);
    stage(
        &pending,
        &serde_json::to_vec(&journal).map_err(error)?,
        0o600,
    )
    .map_err(error)?
    .persist_noclobber(&pending)
    .map_err(error)?;
    directory.sync_all().map_err(error)?;
    for (index, (file, path)) in staged.into_iter().enumerate() {
        if let Err(cause) = install(file, path).and_then(|()| after(index)) {
            rollback(&current, &journal, &directory)
                .map_err(|e| error(format!("{cause}. Rollback failed: {e}")))?;
            return Err(error(format!("{cause}. Restored original files")));
        }
    }
    finish(&bundle.root, &directory)
}

fn is_owner(bundle: &RecipeBundle, path: &Path) -> bool {
    ["package", "sources"]
        .iter()
        .any(|key| bundle.owner(key) == Some(path))
}

/// Roll back a pending split bump. Never interpret a journal entry as a
/// filesystem path. Resolve each name through the checked include graph.
pub fn recover(path: &Path) -> Result<()> {
    let root = recipe_root(path)?;
    let directory = lock(&root, libc::LOCK_EX)?;
    let pending = root.with_file_name(PENDING);
    let metadata = pending.symlink_metadata().map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            error(format!("no pending update found for {}", root.display()))
        } else {
            error(e)
        }
    })?;
    if !metadata.is_file() {
        return Err(error("expected a regular recovery journal"));
    }
    let journal: Journal =
        serde_json::from_slice(&fs::read(&pending).map_err(error)?).map_err(error)?;
    let bundle = load_unlocked(root).map_err(|e| {
        error(format!("cannot load interrupted recipe for recovery. Preserve {} and resolve the recipe error first. {e}", pending.display()))
    })?;
    rollback(&bundle, &journal, &directory)
}

fn rollback(bundle: &RecipeBundle, journal: &Journal, directory: &File) -> Result<()> {
    if journal.root != bundle.root_file().name || journal.files.len() != 2 {
        return Err(error("journal does not match the requested split recipe"));
    }
    let mut restore = Vec::new();
    let mut leftovers = Vec::new();
    for (name, undo) in &journal.files {
        let input = bundle
            .files
            .iter()
            .find(|file| &file.name == name && is_owner(bundle, &file.path))
            .ok_or_else(|| error("journal does not match the recipe owners"))?;
        if sha512_hex(undo.original.as_bytes()) != undo.original_digest {
            return Err(error(format!("damaged recovery data for {name}")));
        }
        // A killed process cannot drop the remaining NamedTempFiles. Only
        // unlink a sibling with our random name and the staged content.
        if !undo.staged_name.starts_with(PREFIX)
            || !undo.staged_name.ends_with(".tmp")
            || undo.staged_name.contains('/')
        {
            return Err(error("invalid staging name"));
        }
        leftovers.push((input.path.with_file_name(&undo.staged_name), undo));
        let bytes = fs::read(&input.path).map_err(error)?;
        if super::file_mode(&input.path)? != undo.mode || undo.mode & 0o7000 != 0 {
            return Err(error(format!("permissions changed on {name}")));
        }
        if bytes != undo.original.as_bytes() {
            if sha512_hex(&bytes) != undo.replacement_digest {
                return Err(error(format!(
                    "{name} changed after interruption. Refusing to overwrite edits"
                )));
            }
            restore.push((
                stage(&input.path, undo.original.as_bytes(), undo.mode).map_err(error)?,
                &input.path,
            ));
        }
    }
    for (file, path) in restore {
        install(file, path).map_err(error)?;
    }
    // Staging files are disposable. A missing, inaccessible or changed
    // temporary file must not prevent recovery of the recipe itself.
    for (path, undo) in leftovers {
        if path.symlink_metadata().is_ok_and(|meta| meta.is_file())
            && rpmx_base::hash::sha512_file(&path).is_ok_and(|hash| hash == undo.replacement_digest)
        {
            let _ = fs::remove_file(path);
        }
    }
    // Also sync already-restored directories when resuming a rollback
    // interrupted after rename but before the directory sync.
    for section in ["package", "sources"] {
        let parent = bundle
            .owner(section)
            .and_then(Path::parent)
            .ok_or_else(|| error("missing owner"))?;
        File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(error)?;
    }
    finish(&bundle.root, directory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::load_recipe_bundle;

    fn fixture(dir: &Path) -> PathBuf {
        let file = dir.join("package.yaml");
        fs::write(&file, "schema: 2\ninclude: [sub/sources.yaml, outputs.yaml]\npackage:\n  name: test\n  version: '1.0'\n  release: 1\n  summary: test\n  license: MIT\n").unwrap();
        // A third owner participates in bundle validation but never in the undo log.
        fs::write(
            dir.join("outputs.yaml"),
            "outputs:\n  - name: test\n    metapackage: true\n",
        )
        .unwrap();
        fs::create_dir(dir.join("sub")).unwrap();
        let sources = dir.join("sub/sources.yaml");
        fs::write(
            &sources,
            format!(
                "sources:\n  - name: data\n    kind: archive\n    digest: sha512:{}\n",
                "0".repeat(128)
            ),
        )
        .unwrap();
        fs::set_permissions(&sources, Permissions::from_mode(0o640)).unwrap();
        file
    }

    fn changes(bundle: &RecipeBundle) -> BTreeMap<PathBuf, String> {
        bundle
            .files
            .iter()
            .map(|input| {
                let text = std::str::from_utf8(&input.bytes).unwrap();
                (
                    input.path.clone(),
                    text.replace("'1.0'", "'1.1'")
                        .replace(&"0".repeat(128), &"1".repeat(128)),
                )
            })
            .collect()
    }

    #[test]
    fn interrupted_commit_blocks_readers_until_recovery() {
        // Exit without unwinding so the writer cannot run rollback or cleanup.
        const CHILD: &str = "RPMX_TEST_INTERRUPT_BUNDLE";
        if let Some(file) = std::env::var_os(CHILD) {
            let bundle = load_recipe_bundle(file).unwrap();
            let stop_after: usize = std::env::var("RPMX_TEST_INTERRUPT_AFTER")
                .unwrap()
                .parse()
                .unwrap();
            commit_with(&bundle, &changes(&bundle), |index| {
                if index == stop_after {
                    std::process::exit(87);
                }
                Ok(())
            })
            .unwrap();
            panic!("did not interrupt the writer");
        }
        for index in [0, 1] {
            check_interrupted_commit(CHILD, index);
        }
    }

    fn check_interrupted_commit(child: &str, index: usize) {
        let dir = tempfile::tempdir().unwrap();
        let root = fixture(dir.path());
        let before = load_recipe_bundle(&root).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "bundle::transaction::tests::interrupted_commit_blocks_readers_until_recovery",
            ])
            .env(child, &root)
            .env("RPMX_TEST_INTERRUPT_AFTER", index.to_string())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(87));
        assert!(fs::read_to_string(&root).unwrap().contains("'1.1'"));
        assert!(load_recipe_bundle(&root)
            .unwrap_err()
            .message
            .contains("--recover"));
        assert!(commit(&before, &changes(&before)).is_err());
        let fragment = dir.path().join("sub/sources.yaml");
        let original = fs::read_to_string(&fragment).unwrap();
        let expected = if index == 0 { "0" } else { "1" };
        assert!(original.contains(&expected.repeat(128)));
        let other = dir.path().join("other.yaml");
        fs::copy(&root, &other).unwrap();
        assert!(load_recipe_bundle(&other)
            .unwrap_err()
            .message
            .contains("--recover"));
        fs::write(&fragment, "sources: [").unwrap();
        assert!(recover(&root).unwrap_err().message.contains(PENDING));
        assert!(root.with_file_name(PENDING).exists());
        fs::write(&fragment, format!("{original}# manual change\n")).unwrap();
        assert!(recover(&root).unwrap_err().message.contains("Refusing"));
        assert!(fs::read_to_string(&root).unwrap().contains("'1.1'"));
        fs::write(&fragment, original).unwrap();
        // A replaced staging path must neither be followed nor block recovery.
        let journal: Journal =
            serde_json::from_slice(&fs::read(dir.path().join(PENDING)).unwrap()).unwrap();
        let staged = root.with_file_name(&journal.files["package.yaml"].staged_name);
        std::os::unix::fs::symlink(&staged, &staged).unwrap();
        recover(&root).unwrap();
        assert!(staged.is_symlink());
        assert_eq!(fs::read_dir(fragment.parent().unwrap()).unwrap().count(), 1);
        assert_eq!(load_recipe_bundle(&root).unwrap().digest(), before.digest());
        commit(&before, &changes(&before)).unwrap();
        let updated = load_recipe_bundle(&root).unwrap();
        assert_eq!(updated.recipe.package.version, "1.1");
        assert!(updated.recipe.sources[0].digest.ends_with(&"1".repeat(128)));
        assert_eq!(super::super::file_mode(&fragment).unwrap(), 0o640);
        assert!(commit(&before, &changes(&before))
            .unwrap_err()
            .message
            .contains("changed during"));
    }

    #[test]
    fn write_failure_rolls_back_every_completed_rename() {
        let dir = tempfile::tempdir().unwrap();
        let root = fixture(dir.path());
        let before = load_recipe_bundle(&root).unwrap();
        for fail_at in [0, 1] {
            let result = commit_with(&before, &changes(&before), |i| {
                if i == fail_at {
                    Err(io::Error::other("simulated disk error"))
                } else {
                    Ok(())
                }
            });
            assert!(result.unwrap_err().message.contains("Restored"));
            assert_eq!(load_recipe_bundle(&root).unwrap().digest(), before.digest());
            assert!(!dir.path().join(PENDING).exists());
        }
    }
}
