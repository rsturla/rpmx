//! Only a verified provider header can relax an exact dependency match.
use super::{invalid, Error, RootLock};
use rpmx_root::root::VerifiedInputs;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

#[derive(serde::Serialize, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Influence {
    Version(u32, String),
    Abi(BTreeSet<String>),
    Never,
}

pub(super) type Providers = BTreeMap<String, Influence>;

// Match the ELF capabilities emitted by rpmx_build::elf, including the word size.
fn elf(name: &str) -> bool {
    name.strip_suffix("(64bit)")
        .or_else(|| name.strip_suffix("(32bit)"))
        .is_some_and(|value| value.ends_with(')') && value.contains('('))
}

pub(super) fn requirements(
    plan: &super::Plan,
    epoch: u32,
    paths: &[PathBuf],
) -> Result<Option<BTreeSet<String>>, Error> {
    let mut required = BTreeSet::new();
    if paths.is_empty() {
        return Ok(None);
    }
    let mut expected = BTreeSet::new();
    for cell in &plan.cells {
        for output in &cell.outputs {
            let arch = match output.arch.as_deref() {
                None | Some("any") => &plan.arch,
                Some(value) => value,
            };
            if !expected.insert((
                output.name.clone(),
                cell.version.clone(),
                cell.release.clone(),
                arch.to_owned(),
            )) {
                return Err(invalid("ambiguous planned consumer outputs"));
            }
        }
    }
    for path in paths {
        let rpm = rpmx_payload::metadata::package_metadata(path)?;
        if rpm.epoch != epoch || !expected.remove(&(rpm.name, rpm.version, rpm.release, rpm.arch)) {
            return Err(invalid(format!(
                "unexpected or duplicate consumer RPM {}",
                path.display()
            )));
        }
        required.extend(
            rpm.requires
                .into_iter()
                .filter(|r| r.version.is_empty() && elf(&r.name))
                .map(|r| r.name),
        );
    }
    if !expected.is_empty() {
        return Err(invalid("supply all consumer outputs for this target"));
    }
    Ok(Some(required))
}

pub(super) fn read(
    root: &RootLock,
    cache: &Path,
    required: Option<&BTreeSet<String>>,
) -> Result<Providers, Error> {
    let inventory = VerifiedInputs::load(root, cache)?;
    let mut providers = Providers::new();
    for input in inventory.packages() {
        let Some(header) = input.metadata() else {
            continue;
        };
        let mut policy = None;
        let mut toolchain = false;
        for dep in &header.provides {
            toolchain |= dep.name.starts_with("rpmx(toolchain:");
            if !dep.name.starts_with("rpmx(invalidate-on:") {
                continue;
            }
            if policy.replace(dep).is_some() {
                return Err(invalid(format!(
                    "multiple invalidation policies on {}",
                    header.name
                )));
            }
        }
        let exports: BTreeSet<_> = header
            .provides
            .iter()
            .filter(|dep| dep.version.is_empty() && elf(&dep.name))
            .map(|dep| dep.name.clone())
            .collect();
        let rule = match policy {
            Some(dep) if !dep.version.is_empty() => {
                return Err(invalid("versioned invalidation policy"))
            }
            Some(dep) => dep.name.as_str(),
            None => "rpmx(invalidate-on:abi)",
        };
        let influence = match rule {
            "rpmx(invalidate-on:release)" => continue,
            "rpmx(invalidate-on:version)" => {
                Influence::Version(header.epoch, header.version.clone())
            }
            "rpmx(invalidate-on:never)" => Influence::Never,
            "rpmx(invalidate-on:abi)" => {
                // Hash the same consumer's requirements against each snapshot.
                // Losing a required export changes this set. Additions outside it do not.
                let Some(required) = required else { continue };
                Influence::Abi(exports.intersection(required).cloned().collect())
            }
            _ => {
                return Err(invalid(format!(
                    "invalid provider policy on {}",
                    header.name
                )))
            }
        };
        if !toolchain {
            providers.insert(input.locked().checksum.clone(), influence);
        }
    }
    Ok(providers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inputs::fingerprint::{environment, root_key};
    use rpm::Dependency;

    fn keys(
        version: &str,
        release: &str,
        provides: Vec<Dependency>,
    ) -> Result<(String, String), Error> {
        keys_for(version, release, provides, None)
    }

    fn keys_for(
        version: &str,
        release: &str,
        provides: Vec<Dependency>,
        required: Option<&BTreeSet<String>>,
    ) -> Result<(String, String), Error> {
        let cache = tempfile::tempdir().unwrap();
        let mut builder = rpm::PackageBuilder::new("provider", version, "MIT", "noarch", "fixture");
        builder.release(release);
        for capability in provides {
            builder.provides(capability);
        }
        let path = cache.path().join("fixture.rpm");
        builder.build().unwrap().write_file(&path).unwrap();
        let checksum = rpmx_store::cas::store(cache.path(), &std::fs::read(path).unwrap())?;
        let mut lock: RootLock = serde_json::from_value(serde_json::json!({
            "document": "rpmx-root-lock", "version": 2, "profile": "fixture",
            "archs": ["x86_64"], "releasever": "44", "repositories": [],
            "packages": {"noarch": [{"name": "provider", "evr": format!("{version}-{release}"),
                "checksum": checksum, "origin": {"kind": "candidate"}, "size": 0}]}, "closure_digest": ""
        })).unwrap();
        lock.closure_digest = rpmx_root::root::closure_digest(
            &lock.releasever,
            &lock.archs,
            &lock.repositories,
            &lock.packages,
        );
        Ok((
            root_key(&lock, &read(&lock, cache.path(), required)?)?,
            environment(&lock)?,
        ))
    }

    #[test]
    fn verified_rpms_can_relax_build_keys_but_toolchains_stay_exact() {
        let never = || Dependency::any("rpmx(invalidate-on:never)");
        let version = || Dependency::any("rpmx(invalidate-on:version)");

        let tool = || Dependency::any("rpmx(toolchain:go)");
        let a = keys("1", "1", vec![never()]).unwrap();
        let b = keys("2", "2", vec![never()]).unwrap();
        assert_eq!(a.0, b.0);
        assert_ne!(a.1, b.1);
        let v = keys("1", "1", vec![version()]).unwrap().0;
        assert_eq!(v, keys("1", "2", vec![version()]).unwrap().0);
        assert_ne!(v, keys("2", "1", vec![version()]).unwrap().0);

        for provides in [
            vec![],
            vec![tool()],
            vec![tool(), never()],
            vec![Dependency::any("rpmx(invalidate-on:release)")],
        ] {
            let (build, exact) = keys("1", "1", provides).unwrap();
            assert_eq!(build, exact);
        }
        assert!(keys("1", "1", vec![never(), version()]).is_err());
        assert!(keys(
            "1",
            "1",
            vec![Dependency::eq("rpmx(invalidate-on:abi)", "3")]
        )
        .is_err());
    }

    #[test]
    fn compare_only_elf_requirements_of_the_previous_outputs() {
        let recipe = rpmx_language::parse_recipe(
            r#"
schema: 2
package: {name: app, version: '1', release: 1, summary: app, license: MIT}
outputs:
  - {name: app, metapackage: true}
  - {name: plugin, metapackage: true}
"#,
        )
        .unwrap();
        let plan = rpmx_language::plan::plan(&recipe, "x86_64").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let soname = "libexample.so.1()(64bit)";
        let symbol = "libexample.so.1(V1)(64bit)";
        let paths = [("app", soname), ("plugin", symbol)].map(|(name, requirement)| {
            let path = dir.path().join(format!("{name}.rpm"));
            let mut builder = rpm::PackageBuilder::new(name, "1", "MIT", "x86_64", "fixture");
            builder
                .release("1")
                .requires(Dependency::any(requirement))
                .requires(Dependency::any("jq"));
            builder.build().unwrap().write_file(&path).unwrap();
            path
        });
        assert!(requirements(&plan, 0, &paths[..1]).is_err());
        assert!(requirements(&plan, 1, &paths).is_err());
        assert!(requirements(&plan, 0, &[paths[0].clone(), paths[0].clone()]).is_err());
        let required = requirements(&plan, 0, &paths).unwrap().unwrap();
        assert_eq!(
            required,
            BTreeSet::from([soname.to_owned(), symbol.to_owned()])
        );
        let key = |version: &str, exports: &[&str]| {
            keys_for(
                version,
                "1",
                exports.iter().map(|s| Dependency::any(*s)).collect(),
                Some(&required),
            )
            .unwrap()
            .0
        };
        // An executable invoked by a script exports no ELF interface.
        assert_eq!(key("1", &[]), key("2", &[]));
        let empty = BTreeSet::new();
        let helper = |version| keys_for(version, "1", vec![], Some(&empty)).unwrap();
        assert_eq!(helper("1").0, helper("2").0);
        assert_ne!(helper("1").1, helper("2").1);
        let compiler = ["rpmx(toolchain:go)", "rpmx(invalidate-on:never)"];
        assert_ne!(key("1", &compiler), key("2", &compiler));
        let old = key("1", &[soname, symbol]);
        assert_eq!(
            old,
            key("2", &[soname, symbol, "libexample.so.1(V2)(64bit)"])
        );
        assert_eq!(old, key("2", &[soname, symbol, "rpmx(invalidate-on:abi)"]));
        assert_ne!(old, key("2", &[soname]));
        assert_ne!(old, key("2", &["libexample.so.2()(64bit)"]));
        assert_ne!(old, key("2", &[soname, "libexample.so.1(V1)(32bit)"]));
        let (no_evidence, exact) = keys("1", "1", vec![Dependency::any(soname)]).unwrap();
        assert_eq!(no_evidence, exact);
    }

    #[test]
    fn output_policies_expand_to_virtual_provides() {
        for (policy, capability) in [
            ("never", "rpmx(invalidate-on:never)"),
            ("release", "rpmx(invalidate-on:release)"),
            ("version", "rpmx(invalidate-on:version)"),
            ("abi", "rpmx(invalidate-on:abi)"),
        ] {
            let recipe = rpmx_language::parse_recipe(&format!("schema: 2\npackage: {{name: probe, version: '1', release: 1, summary: probe, license: MIT}}\noutputs:\n  - name: probe\n    metapackage: true\n    invalidate-on: {policy}\n")).unwrap();
            let plan = rpmx_language::plan::plan(&recipe, "x86_64").unwrap();
            assert_eq!(plan.cells[0].outputs[0].dependencies.provides, [capability]);
        }
    }
}
