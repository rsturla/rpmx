//! Compose one recipe from a root file and included fragments.
//!
//! Composition is deliberately structural and strict: every top-level section
//! has exactly one owner. There is no overlay merge, so a section cannot be
//! silently shadowed and every value has one file to point at.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rpmx_base::error::{codes, Error, Result};
use rpmx_base::hash::sha512_hex;

use crate::model::{Build, Maintainer, Package, RecipeDependencies, RecipeFragment};
use crate::{parse_recipe, Recipe};

pub mod transaction;

const DEFAULTS_FILE: &str = "rpmx-defaults.yaml";

/// One file in a recipe bundle.
#[derive(Debug, Clone)]
pub struct BundleFile {
    /// Canonical path on disk.
    pub path: PathBuf,
    /// Path relative to the root recipe's directory, using `/`.
    pub name: String,
    pub digest: String,
    pub bytes: Vec<u8>,
    /// Permission bits captured with the file contents, without ownership or timestamps.
    pub mode: u32,
}

fn file_mode(path: &Path) -> Result<u32> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        Error::new(
            codes::INCLUDE_001,
            format!("cannot read permissions for {}: {error}", path.display()),
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Ok(metadata.permissions().mode() & 0o7777)
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        Ok(0o644)
    }
}

/// The merged recipe plus the files it came from.
#[derive(Debug, Clone)]
pub struct RecipeBundle {
    pub recipe: Recipe,
    /// Repository-wide fallback for packages without a derivable source date.
    pub source_date_epoch_default: Option<u32>,
    /// Canonical path of the root recipe.
    pub root: PathBuf,
    /// Root first, then included fragments in discovery order.
    pub files: Vec<BundleFile>,
    digest: String,
    owners: BTreeMap<String, PathBuf>,
}

impl RecipeBundle {
    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// The file that owns a top-level section, such as `build`.
    pub fn owner(&self, section: &str) -> Option<&Path> {
        self.owners.get(section).map(PathBuf::as_path)
    }

    pub fn root_file(&self) -> &BundleFile {
        self.files.first().expect("a bundle always has a root file")
    }

    pub fn included_files(&self) -> impl Iterator<Item = &BundleFile> {
        self.files.iter().skip(1)
    }

    pub fn file(&self, path: &Path) -> Option<&BundleFile> {
        self.files.iter().find(|file| file.path == path)
    }
}

#[derive(Default)]
struct Merged {
    package: Option<crate::model::Package>,
    metadata: Option<BTreeMap<String, serde_json::Value>>,
    context: Option<String>,
    vars: Option<BTreeMap<String, serde_json::Value>>,
    build: Option<crate::model::Build>,
    sources: Option<Vec<crate::model::Source>>,
    patches: Option<Vec<crate::model::Patch>>,
    source_assembly: Option<crate::model::SourceAssembly>,
    matrix: Option<crate::model::Matrix>,
    outputs: Option<Vec<crate::model::Output>>,
    tests: Option<Vec<crate::model::Test>>,
    dependencies: Option<RecipeDependencies>,
}

/// Load a recipe, following `include:` entries relative to each file.
pub fn load_recipe_bundle(path: impl AsRef<Path>) -> Result<RecipeBundle> {
    let root = recipe_root(path.as_ref())?;
    let _lock = transaction::read_lock(&root)?;
    load_unlocked(root)
}

fn recipe_root(requested: &Path) -> Result<PathBuf> {
    let root = std::fs::canonicalize(requested).map_err(|error| {
        Error::new(
            codes::INCLUDE_001,
            format!("cannot read {}: {error}", requested.display()),
        )
        .at(requested.display().to_string())
    })?;
    if !root.is_file() {
        return Err(Error::new(
            codes::INCLUDE_001,
            format!("{} is not a file", root.display()),
        )
        .at(root.display().to_string()));
    }
    Ok(root)
}

fn load_unlocked(root: PathBuf) -> Result<RecipeBundle> {
    let root_dir = root
        .parent()
        .ok_or_else(|| Error::new(codes::INCLUDE_001, "the recipe has no parent directory"))?
        .to_path_buf();

    let mut files = Vec::new();
    let mut owners = BTreeMap::new();
    let mut merged = Merged::default();
    let mut stack = Vec::new();
    let mut visited = BTreeSet::new();
    let schema = visit(
        &root,
        true,
        &root_dir,
        &mut stack,
        &mut visited,
        &mut files,
        &mut owners,
        &mut merged,
    )?;
    let Some(schema) = schema else {
        return Err(
            Error::new(codes::INCLUDE_003, "the root recipe must declare `schema`")
                .at(root.display().to_string()),
        );
    };
    let mut package = merged.package.ok_or_else(|| {
        Error::new(
            codes::INCLUDE_003,
            "the recipe bundle defines no `package` section",
        )
        .at(root.display().to_string())
    })?;
    let mut build = merged.build.unwrap_or_default();
    let mut dependencies = merged.dependencies.unwrap_or_default();
    let source_date_epoch_default = apply_repo_defaults(
        &root_dir,
        &mut package,
        &mut build,
        &mut dependencies,
        &mut files,
    )?;

    let mut recipe = Recipe {
        schema,
        package,
        metadata: merged.metadata.unwrap_or_default(),
        context: merged.context,
        vars: merged.vars.unwrap_or_default(),
        build,
        sources: merged.sources.unwrap_or_default(),
        patches: merged.patches.unwrap_or_default(),
        source_assembly: merged.source_assembly.unwrap_or_default(),
        matrix: merged.matrix,
        outputs: merged.outputs.unwrap_or_default(),
        tests: merged.tests.unwrap_or_default(),
        dependencies,
    };
    // The merged document must satisfy the same strict schema as a single
    // file. This catches a fragment that is missing a required field.
    let canonical = serde_yaml_ng::to_string(&recipe)
        .map_err(|error| Error::new(codes::INCLUDE_003, error.to_string()))?;
    // Only source fields need the expanded values. Keep the original merged
    // representation for all other fields, including opaque metadata.
    recipe.sources = parse_recipe(&canonical)?.sources;

    let tests: Vec<_> = recipe
        .tests
        .iter()
        .chain(&recipe.build.tests)
        .chain(recipe.outputs.iter().flat_map(|output| &output.tests))
        .collect();
    let directories = tests
        .iter()
        .filter_map(|test| test.files.as_deref())
        .chain(
            recipe
                .build
                .pipeline
                .iter()
                .chain(&recipe.source_assembly.pipeline)
                .filter_map(|step| step.files.as_deref()),
        )
        .chain(
            tests
                .iter()
                .flat_map(|test| test.pipeline.iter().flatten())
                .filter_map(|step| step.files.as_deref()),
        );
    let mut local_inputs = Vec::new();
    for directory in directories {
        local_inputs.extend(crate::test_files::entries(&root_dir, directory)?);
    }
    for patch in &recipe.patches {
        if patch.file.is_empty()
            || Path::new(&patch.file)
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return Err(Error::new(
                codes::SOURCE_031,
                format!(
                    "patch '{}' must be a relative path inside the recipe directory",
                    patch.file
                ),
            ));
        }
        local_inputs.push(root_dir.join(&patch.file));
    }
    for input in local_inputs {
        let name = input
            .strip_prefix(&root_dir)
            .expect("local input in recipe")
            .to_string_lossy()
            .replace('\\', "/");
        if files.iter().any(|file| file.name == name) {
            continue;
        }
        let path = std::fs::canonicalize(&input).map_err(|error| {
            Error::new(
                codes::INCLUDE_001,
                format!("cannot resolve local input {}: {error}", input.display()),
            )
        })?;
        if !path.starts_with(&root_dir) {
            return Err(Error::new(
                codes::INCLUDE_004,
                format!("local input '{}' escapes the recipe directory", name),
            ));
        }
        let bytes = std::fs::read(&path).map_err(|error| {
            Error::new(
                codes::INCLUDE_001,
                format!("cannot read local input {}: {error}", input.display()),
            )
        })?;
        files.push(BundleFile {
            name,
            digest: sha512_hex(&bytes),
            mode: file_mode(&path)?,
            bytes,
            path,
        });
    }

    let mut entries: Vec<(String, String, u32)> = files
        .iter()
        .map(|file| (file.name.clone(), file.digest.clone(), file.mode))
        .collect();
    entries.sort();
    let encoded = serde_json::to_vec(&entries)
        .map_err(|error| Error::new(codes::INCLUDE_003, error.to_string()))?;
    let digest = sha512_hex(&encoded);

    Ok(RecipeBundle {
        recipe,
        source_date_epoch_default,
        root,
        files,
        digest,
        owners,
    })
}

/// Repo-wide package metadata. Keep this narrow: a defaults file may only
/// supply fields that are identical for every package in the repository.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DefaultsDocument {
    #[serde(default)]
    schema: Option<u32>,
    package: PackageDefaults,
    /// Repository policy metadata, preserved in the bundle for other tools.
    #[serde(default)]
    metadata: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    build: BuildDefaults,
    #[serde(default)]
    dependencies: RecipeDependencies,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct BuildDefaults {
    #[serde(default)]
    environment: BTreeMap<String, String>,
}

#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct PackageDefaults {
    #[serde(default)]
    maintainers: Vec<Maintainer>,
    #[serde(default, rename = "source-date-epoch", alias = "source_date_epoch")]
    source_date_epoch: Option<u32>,
}

struct DefaultsFile {
    path: PathBuf,
    bytes: Vec<u8>,
    digest: String,
    maintainers: Vec<Maintainer>,
    source_date_epoch: Option<u32>,
    build_environment: BTreeMap<String, String>,
    has_metadata: bool,
    dependencies: RecipeDependencies,
}

/// Apply `rpmx-defaults.yaml` when the recipe does not name maintainers.
///
/// The file is looked up in the recipe directory first (so an SRPM that embeds
/// it stays self-contained), then in each ancestor up to the repository root.
/// The defaults file joins the bundle so `rpmx lock` and the SRPM record it.
fn apply_repo_defaults(
    root_dir: &Path,
    package: &mut Package,
    build: &mut Build,
    dependencies: &mut RecipeDependencies,
    files: &mut Vec<BundleFile>,
) -> Result<Option<u32>> {
    let Some(defaults) = find_defaults(root_dir)? else {
        return Ok(None);
    };
    let use_maintainers = package.maintainers.is_empty();
    if use_maintainers {
        package.maintainers = defaults.maintainers;
    }
    let source_date_epoch = (package.source_date_epoch.is_none()
        && defaults.source_date_epoch.is_some())
    .then_some(defaults.source_date_epoch)
    .flatten();
    let use_build_environment = !defaults.build_environment.is_empty();
    for (key, value) in defaults.build_environment {
        build.environment.entry(key).or_insert(value);
    }
    // Repository-wide runtime dependencies come first: a recipe adds to the
    // base a distribution gives every output, it does not replace it.
    let use_dependencies = !defaults.dependencies.run.is_empty();
    if use_dependencies {
        let mut run = defaults.dependencies.run;
        for entry in std::mem::take(&mut dependencies.run) {
            if !run.contains(&entry) {
                run.push(entry);
            }
        }
        dependencies.run = run;
    }
    if use_maintainers
        || source_date_epoch.is_some()
        || use_build_environment
        || use_dependencies
        || defaults.has_metadata
    {
        files.push(BundleFile {
            mode: file_mode(&defaults.path)?,
            path: defaults.path,
            name: DEFAULTS_FILE.to_string(),
            digest: defaults.digest,
            bytes: defaults.bytes,
        });
    }
    Ok(source_date_epoch)
}

fn find_defaults(root_dir: &Path) -> Result<Option<DefaultsFile>> {
    let local = root_dir.join(DEFAULTS_FILE);
    if local.is_file() {
        return read_defaults(&local).map(Some);
    }
    let mut directory = root_dir.parent();
    while let Some(current) = directory {
        let candidate = current.join(DEFAULTS_FILE);
        if candidate.is_file() {
            return read_defaults(&candidate).map(Some);
        }
        if current.join(".git").exists() {
            break;
        }
        directory = current.parent();
    }
    Ok(None)
}

fn read_defaults(path: &Path) -> Result<DefaultsFile> {
    let path = std::fs::canonicalize(path).map_err(|error| {
        Error::new(
            codes::INCLUDE_001,
            format!("cannot read {}: {error}", path.display()),
        )
        .at(path.display().to_string())
    })?;
    let bytes = std::fs::read(&path).map_err(|error| {
        Error::new(
            codes::INCLUDE_001,
            format!("cannot read {}: {error}", path.display()),
        )
        .at(path.display().to_string())
    })?;
    let text = std::str::from_utf8(&bytes).map_err(|error| {
        Error::new(
            codes::INCLUDE_001,
            format!("{} is not UTF-8: {error}", path.display()),
        )
        .at(path.display().to_string())
    })?;
    let document: DefaultsDocument = rpmx_base::yaml::parse_strict(text, codes::YAML_001)?;
    if document.schema.unwrap_or(1) != 1 {
        return Err(Error::new(
            codes::INCLUDE_003,
            format!(
                "{} declares schema {}; rpmx-defaults supports schema 1",
                path.display(),
                document.schema.unwrap_or_default()
            ),
        )
        .at(path.display().to_string()));
    }
    if document.package.maintainers.is_empty()
        && document.package.source_date_epoch.is_none()
        && document.dependencies.run.is_empty()
        && document.build.environment.is_empty()
        && document.metadata.is_empty()
    {
        return Err(Error::new(
            codes::INCLUDE_003,
            format!(
                "{} defines no package.maintainers; remove the file or list a maintainer",
                path.display()
            ),
        )
        .at(path.display().to_string()));
    }
    Ok(DefaultsFile {
        digest: sha512_hex(&bytes),
        bytes,
        path,
        maintainers: document.package.maintainers,
        source_date_epoch: document.package.source_date_epoch,
        build_environment: document.build.environment,
        has_metadata: !document.metadata.is_empty(),
        dependencies: document.dependencies,
    })
}

#[allow(clippy::too_many_arguments)]
fn visit(
    path: &Path,
    is_root: bool,
    root_dir: &Path,
    stack: &mut Vec<PathBuf>,
    visited: &mut BTreeSet<PathBuf>,
    files: &mut Vec<BundleFile>,
    owners: &mut BTreeMap<String, PathBuf>,
    merged: &mut Merged,
) -> Result<Option<u32>> {
    let canonical = std::fs::canonicalize(path).map_err(|error| {
        Error::new(
            codes::INCLUDE_001,
            format!("cannot read included recipe {}: {error}", path.display()),
        )
        .at(path.display().to_string())
    })?;
    if !canonical.starts_with(root_dir) {
        return Err(Error::new(
            codes::INCLUDE_004,
            format!(
                "included file {} escapes the recipe directory {}",
                canonical.display(),
                root_dir.display()
            ),
        )
        .at(path.display().to_string()));
    }
    if stack.contains(&canonical) {
        let mut chain: Vec<_> = stack.iter().map(|item| display(root_dir, item)).collect();
        chain.push(display(root_dir, &canonical));
        return Err(Error::new(
            codes::INCLUDE_005,
            format!("include cycle: {}", chain.join(" -> ")),
        ));
    }
    if !is_root && !visited.insert(canonical.clone()) {
        return Ok(None);
    }
    let bytes = std::fs::read(&canonical).map_err(|error| {
        Error::new(
            codes::INCLUDE_001,
            format!("cannot read {}: {error}", canonical.display()),
        )
        .at(canonical.display().to_string())
    })?;
    let text = std::str::from_utf8(&bytes).map_err(|error| {
        Error::new(
            codes::INCLUDE_001,
            format!("{} is not UTF-8: {error}", canonical.display()),
        )
        .at(canonical.display().to_string())
    })?;
    let fragment: RecipeFragment = rpmx_base::yaml::parse_strict(text, codes::YAML_001)?;
    if !is_root && fragment.schema.is_some() {
        return Err(Error::new(
            codes::INCLUDE_006,
            format!(
                "included fragment {} must not declare `schema`; only the root recipe does",
                canonical.display()
            ),
        )
        .at(canonical.display().to_string()));
    }
    let name = display(root_dir, &canonical);
    let digest = sha512_hex(&bytes);
    files.push(BundleFile {
        path: canonical.clone(),
        mode: file_mode(&canonical)?,
        name,
        digest,
        bytes,
    });
    stack.push(canonical.clone());

    let mut schema = None;
    if is_root {
        schema = fragment.schema;
    }
    for include in &fragment.include {
        let include = include.trim();
        if include.is_empty() {
            return Err(Error::new(
                codes::INCLUDE_001,
                format!("{} contains an empty include path", canonical.display()),
            )
            .at(canonical.display().to_string()));
        }
        let parent = canonical.parent().unwrap_or(root_dir);
        let child = parent.join(include);
        let child_schema = visit(
            &child, false, root_dir, stack, visited, files, owners, merged,
        )?;
        debug_assert!(child_schema.is_none());
    }

    merge(fragment, &canonical, owners, merged)?;
    stack.pop();
    Ok(schema)
}

fn merge(
    fragment: RecipeFragment,
    path: &Path,
    owners: &mut BTreeMap<String, PathBuf>,
    merged: &mut Merged,
) -> Result<()> {
    macro_rules! set {
        ($field:ident, $key:literal, $value:expr) => {
            if let Some(value) = $value {
                if let Some(existing) = owners.get($key) {
                    return Err(Error::new(
                        codes::INCLUDE_002,
                        format!(
                            "section `{}` is defined in both {} and {}; each top-level section must have exactly one owner",
                            $key,
                            existing.display(),
                            path.display()
                        ),
                    )
                    .at("include"));
                }
                merged.$field = Some(value);
                owners.insert($key.to_string(), path.to_path_buf());
            }
        };
    }
    set!(package, "package", fragment.package);
    set!(metadata, "metadata", fragment.metadata);
    set!(context, "context", fragment.context);
    set!(vars, "vars", fragment.vars);
    set!(build, "build", fragment.build);
    set!(sources, "sources", fragment.sources);
    set!(patches, "patches", fragment.patches);
    set!(source_assembly, "source-assembly", fragment.source_assembly);
    set!(matrix, "matrix", fragment.matrix);
    set!(outputs, "outputs", fragment.outputs);
    set!(tests, "tests", fragment.tests);
    set!(dependencies, "dependencies", fragment.dependencies);
    Ok(())
}

fn display(root_dir: &Path, path: &Path) -> String {
    path.strip_prefix(root_dir)
        .map(|relative| relative.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::load_recipe_bundle;
    use rpmx_base::error::codes;

    fn write(path: &std::path::Path, text: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("parent");
        }
        std::fs::write(path, text).expect("write");
    }

    const PACKAGE: &str = "schema: 2\npackage:\n  name: probe\n  version: \"1.0\"\n  release: 1\n  summary: probe\n  license: MIT\n";

    #[test]
    fn native_patch_paths_are_literal_and_errors_name_the_file() {
        let directory = tempfile::tempdir().expect("recipe");
        let path = directory.path().join("package.yaml");
        write(&directory.path().join("literal[1].patch"), "patch bytes");
        write(
            &path,
            &format!("{PACKAGE}patches:\n  - file: literal[1].patch\n"),
        );
        assert!(load_recipe_bundle(&path)
            .expect("literal filename")
            .files
            .iter()
            .any(|file| file.name == "literal[1].patch"));
        for name in ["../outside.patch", "/absolute.patch", "missing.patch"] {
            write(&path, &format!("{PACKAGE}patches:\n  - file: {name}\n"));
            let error = load_recipe_bundle(&path).expect_err("invalid or missing patch");
            assert!(error.message.contains(name), "{error:?}");
        }
    }

    #[test]
    fn native_patches_cannot_read_a_symlink_outside_the_recipe() {
        let directory = tempfile::tempdir().expect("recipe");
        let outside = tempfile::tempdir().expect("outside");
        write(&outside.path().join("private.patch"), "outside bytes");
        std::os::unix::fs::symlink(
            outside.path().join("private.patch"),
            directory.path().join("fix.patch"),
        )
        .expect("symlink");
        let path = directory.path().join("package.yaml");
        write(&path, &format!("{PACKAGE}patches:\n  - file: fix.patch\n"));
        let error = load_recipe_bundle(&path).expect_err("escaping patch must fail");
        assert_eq!(error.code, codes::INCLUDE_004);
    }

    #[test]
    fn a_single_file_is_a_bundle() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("package.yaml");
        write(&path, PACKAGE);
        let bundle = load_recipe_bundle(&path).expect("bundle");
        assert_eq!(bundle.recipe.package.name, "probe");
        assert_eq!(bundle.files.len(), 1);
        assert_eq!(
            bundle.owner("package"),
            Some(path.canonicalize().unwrap().as_path())
        );
    }

    #[test]
    fn build_and_output_test_fixtures_join_the_immutable_bundle() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("package.yaml");
        write(&root, &format!("{PACKAGE}build:\n  tests:\n    - name: upstream\n      script: bash \"$TEST_FILES/upstream.sh\"\n      files: checks\ntests:\n  - name: installed\n    pipeline:\n      - argv: [true]\n        files: vectors\n"));
        write(&directory.path().join("checks/upstream.sh"), "set -eu\n");
        write(
            &directory.path().join("vectors/nested/input.c"),
            "int main(void) { return 0; }\n",
        );
        let bundle = load_recipe_bundle(&root).unwrap();
        assert!(bundle
            .files
            .iter()
            .any(|file| file.name == "checks/upstream.sh"));
        assert!(bundle
            .files
            .iter()
            .any(|file| file.name == "vectors/nested/input.c"));
        let before = bundle.digest().to_owned();
        write(
            &directory.path().join("vectors/nested/input.c"),
            "invalid C\n",
        );
        assert_ne!(load_recipe_bundle(&root).unwrap().digest(), before);
    }

    #[cfg(unix)]
    #[test]
    fn fixture_permissions_are_snapshotted_and_change_bundle_identity() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("package.yaml");
        write(&root, &format!("{PACKAGE}tests:\n  - name: executable\n    script: \"$TEST_FILES/probe.sh\"\n    files: tests\n"));
        let fixture = directory.path().join("tests/probe.sh");
        write(&fixture, "#!/bin/bash\nexit 0\n");
        std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o644)).unwrap();
        let original = load_recipe_bundle(&root).unwrap();
        let saved = original
            .files
            .iter()
            .find(|file| file.name == "tests/probe.sh")
            .unwrap();
        assert_eq!(saved.mode, 0o644);
        std::fs::set_permissions(&fixture, std::fs::Permissions::from_mode(0o755)).unwrap();
        let executable = load_recipe_bundle(&root).unwrap();
        let changed = executable
            .files
            .iter()
            .find(|file| file.name == "tests/probe.sh")
            .unwrap();
        assert_eq!(changed.mode, 0o755);
        assert_eq!(saved.digest, changed.digest);
        assert_ne!(original.digest(), executable.digest());
        write(&fixture, "exit 42\n");
        assert_eq!(saved.bytes, b"#!/bin/bash\nexit 0\n");
        assert_eq!(saved.mode, 0o644);
    }

    #[test]
    fn sections_can_live_in_their_own_files() {
        let directory = tempfile::tempdir().expect("tempdir");
        let root = directory.path().join("package.yaml");
        write(
            &root,
            "schema: 2\ninclude: [build.yaml, outputs.yaml]\npackage:\n  name: probe\n  version: \"1.0\"\n  release: 1\n  summary: probe\n  license: MIT\n",
        );
        write(
            &directory.path().join("build.yaml"),
            "build:\n  pipeline:\n    - runs: \"true\"\n",
        );
        write(
            &directory.path().join("outputs.yaml"),
            "outputs:\n  - name: probe\n    metapackage: true\n",
        );
        let bundle = load_recipe_bundle(&root).expect("bundle");
        assert_eq!(bundle.recipe.build.pipeline.len(), 1);
        assert_eq!(bundle.recipe.outputs.len(), 1);
        assert_eq!(bundle.files.len(), 3);
        assert!(bundle.digest().starts_with("sha512:"));
    }

    #[test]
    fn a_duplicate_section_names_both_files() {
        let directory = tempfile::tempdir().expect("tempdir");
        let root = directory.path().join("package.yaml");
        write(
            &root,
            &format!("{PACKAGE}include: [build.yaml]\nbuild:\n  pipeline: []\n"),
        );
        write(
            &directory.path().join("build.yaml"),
            "build:\n  pipeline:\n    - runs: \"true\"\n",
        );
        let error = load_recipe_bundle(&root).expect_err("duplicate");
        assert_eq!(error.code, codes::INCLUDE_002);
        assert!(error.message.contains("package.yaml"), "{}", error.message);
        assert!(error.message.contains("build.yaml"), "{}", error.message);
    }

    #[test]
    fn missing_cycles_and_escapes_are_diagnosed() {
        let directory = tempfile::tempdir().expect("tempdir");
        let root = directory.path().join("package.yaml");
        write(&root, &format!("{PACKAGE}include: [missing.yaml]\n"));
        let error = load_recipe_bundle(&root).expect_err("missing");
        assert_eq!(error.code, codes::INCLUDE_001);

        write(&root, &format!("{PACKAGE}include: [a.yaml]\n"));
        write(
            &directory.path().join("a.yaml"),
            "include: [package.yaml]\n",
        );
        let error = load_recipe_bundle(&root).expect_err("cycle");
        assert_eq!(error.code, codes::INCLUDE_005);

        let outer = tempfile::tempdir().expect("outer");
        let recipe_dir = outer.path().join("pkg");
        let root = recipe_dir.join("package.yaml");
        write(&root, &format!("{PACKAGE}include: [../outside.yaml]\n"));
        let outside = outer.path().join("outside.yaml");
        write(&outside, "build:\n  pipeline: []\n");
        let error = load_recipe_bundle(&root).expect_err("escape");
        assert_eq!(error.code, codes::INCLUDE_004);
    }

    const DEFAULTS: &str = "schema: 1\npackage:\n  maintainers:\n    - name: Repo Maintainers\n      email: repo@example.org\n";

    fn repo() -> (tempfile::TempDir, std::path::PathBuf) {
        let directory = tempfile::tempdir().expect("tempdir");
        write(&directory.path().join(".git/config"), "");
        write(&directory.path().join("rpmx-defaults.yaml"), DEFAULTS);
        let recipe = directory.path().join("packages/probe/package.yaml");
        write(&recipe, PACKAGE);
        (directory, recipe)
    }

    #[test]
    fn repo_defaults_supply_missing_maintainers_and_join_the_bundle() {
        let (directory, recipe) = repo();
        let bundle = load_recipe_bundle(&recipe).expect("bundle");
        assert_eq!(bundle.recipe.package.maintainers.len(), 1);
        assert_eq!(
            bundle.recipe.package.maintainers[0].email,
            "repo@example.org"
        );
        assert_eq!(
            bundle
                .files
                .iter()
                .map(|file| file.name.as_str())
                .collect::<Vec<_>>(),
            vec!["package.yaml", "rpmx-defaults.yaml"]
        );
        assert!(bundle.digest().starts_with("sha512:"));
        assert!(directory.path().join("rpmx-defaults.yaml").is_file());
    }

    #[test]
    fn recipe_maintainers_override_repo_defaults() {
        let (_directory, recipe) = repo();
        write(
            &recipe,
            &format!(
                "{PACKAGE}  maintainers:\n    - name: Package Owner\n      email: owner@example.org\n"
            ),
        );
        let bundle = load_recipe_bundle(&recipe).expect("bundle");
        assert_eq!(bundle.recipe.package.maintainers.len(), 1);
        assert_eq!(
            bundle.recipe.package.maintainers[0].email,
            "owner@example.org"
        );
        assert_eq!(bundle.files.len(), 1);
    }

    #[test]
    fn repo_defaults_supply_a_source_date_epoch_fallback() {
        let (directory, recipe) = repo();
        write(
            &directory.path().join("rpmx-defaults.yaml"),
            "schema: 1\npackage:\n  source-date-epoch: 1704067200\n",
        );
        let bundle = load_recipe_bundle(&recipe).expect("bundle");
        assert_eq!(bundle.source_date_epoch_default, Some(1_704_067_200));
        assert_eq!(bundle.recipe.package.source_date_epoch, None);
        assert!(bundle
            .files
            .iter()
            .any(|file| file.name == "rpmx-defaults.yaml"));
    }

    #[test]
    fn repo_defaults_supply_build_environment_and_recipe_overrides_it() {
        let (directory, recipe) = repo();
        write(
            &directory.path().join("rpmx-defaults.yaml"),
            "schema: 1\npackage:\n  maintainers:\n    - name: Repo Maintainers\n      email: repo@example.org\nbuild:\n  environment:\n    PATH: /repo/bin\n    CC: repo-cc\n",
        );
        write(
            &recipe,
            &format!("{PACKAGE}build:\n  environment:\n    CC: recipe-cc\n"),
        );
        let bundle = load_recipe_bundle(&recipe).expect("bundle");
        assert_eq!(
            bundle
                .recipe
                .build
                .environment
                .get("PATH")
                .map(String::as_str),
            Some("/repo/bin")
        );
        assert_eq!(
            bundle
                .recipe
                .build
                .environment
                .get("CC")
                .map(String::as_str),
            Some("recipe-cc")
        );
    }

    #[test]
    fn repo_defaults_supply_runtime_dependencies_for_every_output() {
        let (directory, recipe) = repo();
        write(
            &directory.path().join("rpmx-defaults.yaml"),
            "schema: 1\npackage:\n  maintainers:\n    - name: Repo Maintainers\n      email: repo@example.org\ndependencies:\n  run: [filesystem]\n",
        );
        write(
            &recipe,
            &format!("{PACKAGE}dependencies:\n  run: [glibc]\n"),
        );
        let bundle = load_recipe_bundle(&recipe).expect("bundle");
        assert_eq!(bundle.recipe.dependencies.run, ["filesystem", "glibc"]);
        assert!(bundle
            .files
            .iter()
            .any(|file| file.name == "rpmx-defaults.yaml"));
    }

    #[test]
    fn repository_policy_metadata_is_embedded_without_creating_recipe_variables() {
        let (directory, recipe) = repo();
        write(
            &directory.path().join("rpmx-defaults.yaml"),
            "schema: 1\npackage: {}\nmetadata:\n  python:\n    default-stream: '3.14'\n",
        );
        let bundle = load_recipe_bundle(&recipe).expect("bundle");
        assert!(bundle.recipe.vars.is_empty());
        let file = bundle
            .files
            .iter()
            .find(|file| file.name == "rpmx-defaults.yaml")
            .expect("bundled policy");
        let metadata: serde_json::Value = serde_yaml_ng::from_slice(&file.bytes).unwrap();
        assert_eq!(metadata["metadata"]["python"]["default-stream"], "3.14");
    }

    #[test]
    fn a_defaults_file_without_maintainers_is_actionable() {
        let (directory, recipe) = repo();
        write(
            &directory.path().join("rpmx-defaults.yaml"),
            "schema: 1\npackage:\n  maintainers: []\n",
        );
        let error = load_recipe_bundle(&recipe).expect_err("empty defaults");
        assert_eq!(error.code, codes::INCLUDE_003);
        assert!(
            error.message.contains("rpmx-defaults.yaml"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("package.maintainers"),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_fragment_must_not_declare_a_schema() {
        let directory = tempfile::tempdir().expect("tempdir");
        let root = directory.path().join("package.yaml");
        write(&root, &format!("{PACKAGE}include: [build.yaml]\n"));
        write(
            &directory.path().join("build.yaml"),
            "schema: 2\nbuild:\n  pipeline: []\n",
        );
        let error = load_recipe_bundle(&root).expect_err("fragment schema");
        assert_eq!(error.code, codes::INCLUDE_006);
    }
}
