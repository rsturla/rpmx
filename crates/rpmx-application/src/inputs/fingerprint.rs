//! Compare resolved inputs without confusing repository state with installed packages.
mod provider;
use super::*;
use crate::domain::{hash::sha512_hex, source::context_root, tree::context_digest};
use std::path::{Path, PathBuf};

#[derive(Serialize)]
pub(super) struct Fingerprints {
    document: &'static str,
    version: u32,
    build: String,
    exact_build: String,
    tests: String,
    components: BTreeMap<&'static str, String>,
}

fn invalid(error: impl std::fmt::Display) -> Error {
    Error::new(codes::SRPM_006, format!("input fingerprint: {error}"))
}

fn digest(value: impl Serialize) -> Result<String, Error> {
    Ok(sha512_hex(&serde_json::to_vec(&value).map_err(invalid)?))
}

// A repository can advance or move without changing any installed RPM.
// Keep the exact RPM checksum and EVR because both are visible in provenance.
fn environment(root: &RootLock) -> Result<String, Error> {
    root_key(root, &provider::Providers::new())
}

fn root_key(root: &RootLock, providers: &provider::Providers) -> Result<String, Error> {
    let mut packages = Vec::new();
    for (arch, entries) in &root.packages {
        for p in entries {
            let influence = providers.get(&p.checksum);
            let exact = influence
                .is_none()
                .then_some((&p.evr, &p.checksum, &p.srpm));
            packages.push(((arch, &p.name, &p.module), exact, influence));
        }
    }
    packages.sort();
    digest((
        &root.archs,
        &root.releasever,
        &root.dist_tag,
        &root.options,
        &root.prefix,
        &root.libdir,
        root.sbom,
        &root.builder,
        packages,
    ))
}

pub(super) struct Evidence<'a> {
    pub cache: &'a Path,
    pub consumers: &'a [PathBuf],
}

pub(super) fn compute(
    bundle: &RecipeBundle,
    plan: &Plan,
    inputs: &PreparedInputs,
    policy_id: &str,
    epoch: Option<u32>,
    optional: bool,
    evidence: Evidence<'_>,
) -> Result<Fingerprints, Error> {
    if policy_id.trim().is_empty() {
        return Err(invalid("expected a nonempty policy ID"));
    }
    let root = inputs
        .root
        .as_ref()
        .ok_or_else(|| invalid("missing build root"))?;
    let mut recipe = bundle.recipe.clone();
    recipe.metadata.clear();
    recipe.tests.clear();
    recipe.build.tests.clear();
    for output in &mut recipe.outputs {
        output.tests.clear();
    }
    let mut build_plan = plan.clone();
    for cell in &mut build_plan.cells {
        cell.tests.clear();
        cell.build_tests.clear();
    }

    // Use captured bytes, including permissions. Test fixtures enter the build
    // key only when a build or source step also consumes them.
    let mut files = BTreeMap::new();
    for file in &bundle.files {
        let path = Path::new(&file.name);
        if recipe.patches.iter().any(|p| Path::new(&p.file) == path)
            || recipe
                .build
                .pipeline
                .iter()
                .chain(&recipe.source_assembly.pipeline)
                .filter_map(|step| step.files.as_deref())
                .any(|dir| path.starts_with(dir))
        {
            files.insert(&file.name, (&file.digest, file.mode));
        }
    }
    let context = recipe
        .context
        .as_deref()
        .map(|path| {
            let dir = bundle.root.parent().unwrap_or_else(|| Path::new("."));
            context_digest(&context_root(dir, path)?)
        })
        .transpose()?;
    let mut components = BTreeMap::from([
        (
            "policy",
            digest((policy_id, epoch, bundle.source_date_epoch_default))?,
        ),
        ("recipe", digest(recipe)?),
        ("plan", digest(build_plan)?),
        ("files", digest((files, context))?),
        ("root", environment(root)?),
        (
            "sysroot",
            digest((
                inputs.sysroot.as_ref().map(environment).transpose()?,
                &inputs.cross,
            ))?,
        ),
    ]);
    let required = provider::requirements(
        plan,
        bundle.recipe.package.epoch.unwrap_or(0),
        evidence.consumers,
    )?;
    let host = if inputs.cross.is_some() {
        None
    } else {
        required.as_ref()
    };
    let exact_build = digest(("rpmx-build-v1", &components))?;
    components.insert(
        "root",
        root_key(root, &provider::read(root, evidence.cache, host)?)?,
    );
    if let Some(sysroot) = &inputs.sysroot {
        let key = root_key(
            sysroot,
            &provider::read(sysroot, evidence.cache, required.as_ref())?,
        )?;
        components.insert("sysroot", digest((Some(key), &inputs.cross))?);
    }
    if let Some(required) = required {
        components.insert("consumer_abi", digest(required)?);
    }
    let build = digest(("rpmx-build-v1", &components))?;
    let roots = inputs
        .tests
        .iter()
        .flat_map(|cases| cases.iter())
        .map(|(key, root)| Ok((key, environment(root)?)))
        .collect::<Result<BTreeMap<_, _>, Error>>()?;
    let tests = digest((
        "rpmx-tests-v1",
        &exact_build,
        bundle.digest(),
        plan,
        optional,
        roots,
    ))?;
    Ok(Fingerprints {
        document: "rpmx-fingerprints",
        version: 1,
        build,
        exact_build,
        tests,
        components,
    })
}

impl Fingerprints {
    pub(super) fn write(&self, output: &Path, arch: &str) -> Result<PathBuf, Error> {
        let dir = output.join("fingerprints");
        std::fs::create_dir_all(&dir).map_err(invalid)?;
        let path = dir.join(format!("{arch}.json"));
        std::fs::write(&path, serde_json::to_vec_pretty(self).map_err(invalid)?)
            .map_err(invalid)?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpmx_root::root::{DOCUMENT, VERSION};

    fn root() -> RootLock {
        let mut lock: RootLock = serde_json::from_value(serde_json::json!({
            "document": DOCUMENT, "version": VERSION, "profile": "base",
            "archs": ["x86_64"], "releasever": "44", "repositories": [], "closure_digest": "",
            "packages": {"noarch": (["gcc", "make"].map(|name| serde_json::json!({
                "name": name, "evr": "1-1", "origin": {"kind": "candidate"},
                "checksum": format!("sha512:{}", "0".repeat(128)), "size": 0
            })))}
        }))
        .unwrap();
        lock.closure_digest = rpmx_root::root::closure_digest(
            &lock.releasever,
            &lock.archs,
            &lock.repositories,
            &lock.packages,
        );
        lock
    }

    #[test]
    fn environment_tracks_rpms_not_repository_turnover() {
        let mut lock = root();
        let key = environment(&lock).unwrap();
        lock.generation = Some("next".into());
        lock.closure_digest = "new snapshot".into();
        lock.root_digest = Some("local receipt".into());
        lock.packages.get_mut("noarch").unwrap().reverse();
        assert_eq!(key, environment(&lock).unwrap());
        let mut release = lock.clone();
        release.packages.get_mut("noarch").unwrap()[0].evr = "1-2".into();
        assert_ne!(key, environment(&release).unwrap());
        lock.packages.get_mut("noarch").unwrap()[0].checksum = sha512_hex(b"changed");
        assert_ne!(key, environment(&lock).unwrap());
    }

    #[test]
    fn separate_build_and_test_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("package.yaml");
        let file = dir.path().join("fix.patch");
        std::fs::write(&file, "original").unwrap();
        let context = dir.path().join("files");
        std::fs::create_dir(&context).unwrap();
        std::fs::write(context.join("data"), "original").unwrap();
        let inputs = PreparedInputs {
            root: Some(root()),
            ..Default::default()
        };
        let keys = |inputs: &PreparedInputs, script: &str, policy: &str| {
            std::fs::write(
                &path,
                format!(
                    r#"schema: 2
package:
  name: probe
  version: "1"
  release: 1
  summary: probe
  license: MIT
context: files
patches:
  - file: fix.patch
build:
  pipeline:
    - runs: echo hello
  tests:
    - name: check
      script: {script}
outputs:
  - name: probe
    metapackage: true
"#
                ),
            )
            .unwrap();
            let bundle = rpmx_language::load_recipe_bundle(&path).unwrap();
            let plan = rpmx_language::plan::plan(&bundle.recipe, "x86_64").unwrap();
            compute(
                &bundle,
                &plan,
                inputs,
                policy,
                None,
                false,
                Evidence {
                    cache: dir.path(),
                    consumers: &[],
                },
            )
            .unwrap()
        };
        let base = keys(&inputs, "echo ok", "v1");
        let bundle = rpmx_language::load_recipe_bundle(&path).unwrap();
        let mut plan = rpmx_language::plan::plan(&bundle.recipe, "x86_64").unwrap();
        let compare = |plan: &Plan, optional| {
            compute(
                &bundle,
                plan,
                &inputs,
                "v1",
                None,
                optional,
                Evidence {
                    cache: dir.path(),
                    consumers: &[],
                },
            )
            .unwrap()
        };
        assert_eq!(base.tests, compare(&plan, false).tests);
        assert_eq!(base.build, compare(&plan, true).build);
        assert_ne!(base.tests, compare(&plan, true).tests);
        plan.cells[0].pipeline[0].args.push("changed".into());
        assert_ne!(base.build, compare(&plan, false).build);
        let changed = keys(&inputs, "echo new", "v1");
        assert_eq!(base.build, changed.build);
        assert_ne!(base.tests, changed.tests);
        let mut extended = inputs.clone();
        extended.tests = Some(BTreeMap::from([("case".into(), root())]));
        let tests = keys(&extended, "echo ok", "v1");
        assert_eq!(base.build, tests.build);
        assert_ne!(base.tests, tests.tests);
        extended.sysroot = Some(root());
        assert_ne!(base.build, keys(&extended, "echo ok", "v1").build);
        assert_ne!(base.build, keys(&inputs, "echo ok", "v2").build);
        std::fs::write(&file, "changed").unwrap();
        let patched = keys(&inputs, "echo ok", "v1");
        assert_ne!(base.build, patched.build);
        std::fs::write(context.join("data"), "changed").unwrap();
        assert_ne!(patched.build, keys(&inputs, "echo ok", "v1").build);
    }
}
