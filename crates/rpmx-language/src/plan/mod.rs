use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;

use serde::Serialize;
use serde_json::Value;

use crate::matrix::{self, Cell};
use crate::model::{Recipe, SourceAssembly, Step};
use crate::steps;
use crate::template;
use rpmx_base::error::{codes, Error, Result};

mod expand;
mod test_command;
mod timeout;

use expand::{
    base_scope, base_scope_without_cell, expand_dependencies, expand_outputs, expand_pipeline,
    expand_steps, expand_tests, ExpandedOutputs,
};

mod validate;

pub(crate) use validate::validate_sources;
use validate::{
    validate_cpe, validate_outputs, validate_rpm_component, validate_schema, validate_step,
    validate_steps, validate_tool,
};

/// Distribution policy supplied to the planner.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlanPolicy<'a> {
    pub dist_tag: Option<&'a str>,
    pub build_release: Option<u32>,
}

pub const SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub schema: u32,
    pub arch: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dist_tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_release: Option<u32>,
    pub source_assembly: Option<PlannedSourceAssembly>,
    pub cells: Vec<PlannedCell>,
}

/// Build-root and target-sysroot requirements, excluding all test-only tools.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildRequirements {
    pub packages: BTreeSet<String>,
    pub sysroot: BTreeSet<String>,
}

pub fn build_requirements(plan: &Plan) -> BuildRequirements {
    fn add_step(requirements: &mut BuildRequirements, step: &PlannedStep) {
        if step.needs_packages.is_empty() && step.needs_sysroot.is_empty() {
            requirements.packages.extend(step.needs.iter().cloned());
        } else {
            requirements
                .packages
                .extend(step.needs_packages.iter().cloned());
            requirements
                .sysroot
                .extend(step.needs_sysroot.iter().cloned());
        }
    }
    let mut requirements = BuildRequirements::default();
    if let Some(assembly) = &plan.source_assembly {
        for step in &assembly.steps {
            add_step(&mut requirements, step);
        }
    }
    for cell in &plan.cells {
        requirements.packages.extend(cell.packages.iter().cloned());
        requirements.sysroot.extend(cell.sysroot.iter().cloned());
        for step in &cell.pipeline {
            add_step(&mut requirements, step);
        }
    }
    requirements
}

#[derive(Debug, Clone, Serialize)]
pub struct PlannedSourceAssembly {
    pub steps: Vec<PlannedStep>,
    pub tools: Vec<PlannedTool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlannedTool {
    pub name: String,
    pub version: String,
    pub digest: String,
    pub image: Option<String>,
    pub entrypoint: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlannedCell {
    pub id: String,
    pub slug: String,
    pub version: String,
    pub release: String,
    pub package: String,
    /// Packages installed into the build root.
    pub packages: Vec<String>,
    /// Packages installed into the target sysroot.
    pub sysroot: Vec<String>,
    pub pipeline: Vec<PlannedStep>,
    pub build_tests: Vec<PlannedTest>,
    pub outputs: Vec<PlannedOutput>,
    pub tests: Vec<PlannedTest>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlannedStep {
    pub files: Option<String>,
    pub artifacts: Vec<String>,
    /// Stable display identity. Explicit `name`, then `uses`, then a stable
    /// ordinal such as `runs#2`; never derived from script content.
    pub label: String,
    pub uses: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    /// Per-step wall-clock deadline in seconds; None inherits the runner default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<NonZeroU64>,
    pub env: BTreeMap<String, String>,
    /// Union of `needs_packages` and `needs_sysroot`, for native builds.
    pub needs: Vec<String>,
    /// Packages the build root needs: the compiler, generators, `make`.
    pub needs_packages: Vec<String>,
    /// Packages the target sysroot needs: headers and libraries.
    pub needs_sysroot: Vec<String>,
    pub tool_digest: Option<String>,
    pub step_digest: Option<String>,
    pub builtin: bool,
    pub inputs: BTreeMap<String, Value>,
    pub input: Option<String>,
    pub input_file: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlannedOutput {
    pub name: String,
    pub summary: Option<String>,
    pub description: Option<String>,
    pub arch: Option<String>,
    pub metapackage: bool,
    pub files: Vec<String>,
    pub exclude: Vec<String>,
    pub license: Vec<String>,
    pub doc: Vec<String>,
    pub config: Vec<String>,
    pub noreplace: Vec<String>,
    pub directories: Vec<crate::model::Directory>,
    pub attributes: Vec<crate::model::Attribute>,
    #[serde(flatten)]
    pub dependencies: crate::model::DependencySet,
    pub bundled: Vec<crate::model::BundledDeclaration>,
    pub generators: crate::model::OutputGenerators,
    pub lint: crate::model::OutputLint,
    pub scriptlets: crate::model::Scriptlets,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlannedTest {
    pub name: String,
    pub optional: bool,
    /// Canonical matrix identity; empty for a recipe without a matrix.
    pub cell_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<String>,
    pub artifacts: Vec<String>,
    pub skip: Option<String>,
    /// Output that owns this test. `None` is a recipe-level test, which sees
    /// every output; `Some` is an output-level test, which sees that output
    /// and its runtime dependencies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    pub mode: crate::model::TestMode,
    pub network: bool,
    /// Whole-case deadline; individual steps cannot extend it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<NonZeroU64>,
    pub argv: Option<Vec<String>>,
    pub pipeline: Vec<PlannedStep>,
    /// Additional packages for this acceptance test's isolated root.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<String>,
    /// Variables applied to every step of this test.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub environment: BTreeMap<String, String>,
}

impl PlannedTest {
    /// The name users type for `--test`. An output-level test keeps its bare
    /// name usable when it is unique, and can always be selected as
    /// `<output>/<name>`.
    pub fn qualified_name(&self) -> String {
        match &self.output {
            Some(output) => format!("{output}/{}", self.name),
            None => self.name.clone(),
        }
    }

    /// Match either the bare test name or `<output>/<name>`.
    pub fn matches_selector(&self, selector: &str) -> bool {
        if selector == self.name {
            return true;
        }
        let Some(output) = &self.output else {
            return false;
        };
        selector
            .strip_prefix(output.as_str())
            .and_then(|rest| rest.strip_prefix('/'))
            == Some(self.name.as_str())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PlanOptions<'a> {
    pub arch: &'a str,
    pub step_root: Option<&'a std::path::Path>,
    pub allow_builtin_override: bool,
    /// Distribution suffix appended to every release, such as `.fc44`.
    pub dist_tag: Option<&'a str>,
    /// Build-system counter rendered as `+build<N>` after the dist tag.
    pub build_release: Option<u32>,
}

pub fn plan(recipe: &Recipe, arch: &str) -> Result<Plan> {
    plan_with_options(
        recipe,
        PlanOptions {
            arch,
            step_root: None,
            allow_builtin_override: false,
            dist_tag: None,
            build_release: None,
        },
    )
}

/// Normalize a human-supplied dist tag to the canonical `.fc44` form.
///
/// The leading dot is required in the release field but optional on input.
/// `+` is rejected because `+build<N>` is a separate build-system counter.
pub fn normalize_dist_tag(raw: &str) -> Result<String> {
    if raw.is_empty() || raw.trim() != raw {
        return Err(invalid_dist_tag(raw));
    }
    let tag = raw.strip_prefix('.').unwrap_or(raw);
    let valid = tag
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphanumeric())
        && tag
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '.' || ch == '_')
        && !tag.contains("..")
        && !tag.ends_with('.');
    if !valid {
        return Err(invalid_dist_tag(raw));
    }
    Ok(format!(".{tag}"))
}

fn invalid_dist_tag(raw: &str) -> Error {
    Error::new(
        codes::PLAN_012,
        format!(
            "dist tag '{raw}' is invalid; expected a value like 'fc44' or '.el9_2' \
             (letters, digits, dots and underscores)"
        ),
    )
    .at("dist-tag")
}

pub fn plan_with_options(recipe: &Recipe, options: PlanOptions<'_>) -> Result<Plan> {
    let arch = options.arch;
    let step_root = options.step_root;
    let allow_builtin_override = options.allow_builtin_override;
    let dist_tag = options.dist_tag.map(normalize_dist_tag).transpose()?;
    let build_release = options.build_release;
    validate_schema(recipe)?;
    validate_cpe(recipe)?;
    validate_steps(recipe)?;
    validate_sources(recipe)?;
    validate_outputs(recipe)?;

    let source_assembly = plan_source_assembly(
        &recipe.source_assembly,
        recipe,
        arch,
        dist_tag.as_deref(),
        step_root,
        allow_builtin_override,
    )?;

    let cells = matrix::expand(recipe.matrix.as_ref())?;
    let release_suffix = recipe
        .matrix
        .as_ref()
        .and_then(|matrix| matrix.release_suffix)
        .unwrap_or(true);

    let mut planned = Vec::with_capacity(cells.len());
    for cell in &cells {
        planned.push(plan_cell(
            recipe,
            cell,
            arch,
            CellPlanOptions {
                release_suffix,
                dist_tag: dist_tag.as_deref(),
                build_release,
                step_root,
                allow_builtin_override,
            },
        )?);
    }

    let mut output_owner: BTreeMap<String, String> = BTreeMap::new();
    let mut srpm_owner: BTreeMap<String, String> = BTreeMap::new();
    for cell in &planned {
        let srpm = format!("{}-{}", cell.package, cell.release);
        if let Some(previous) = srpm_owner.insert(srpm.clone(), cell.id.clone()) {
            return Err(Error::new(
                codes::PLAN_001,
                format!(
                    "cells '{}' and '{}' both produce source package '{}'",
                    previous, cell.id, srpm
                ),
            ));
        }
        for output in &cell.outputs {
            if let Some(previous) = output_owner.insert(output.name.clone(), cell.id.clone()) {
                return Err(Error::new(
                    codes::PLAN_002,
                    format!(
                        "output '{}' is produced by both '{}' and '{}'",
                        output.name, previous, cell.id
                    ),
                ));
            }
        }
    }

    Ok(Plan {
        schema: SCHEMA_VERSION,
        arch: arch.to_string(),
        dist_tag,
        build_release,
        source_assembly,
        cells: planned,
    })
}

fn plan_source_assembly(
    source: &SourceAssembly,
    recipe: &Recipe,
    arch: &str,
    dist_tag: Option<&str>,
    step_root: Option<&std::path::Path>,
    allow_builtin_override: bool,
) -> Result<Option<PlannedSourceAssembly>> {
    if source.pipeline.is_empty() && source.tools.is_empty() {
        return Ok(None);
    }

    let mut scope = base_scope_without_cell(recipe, arch, dist_tag);
    let steps = if source.pipeline.is_empty() {
        Vec::new()
    } else {
        let vars = template::expand_vars(&recipe.vars, &scope)?;
        for (name, value) in &vars {
            scope.insert(format!("vars.{name}"), Value::String(value.clone()));
        }
        expand_steps(&source.pipeline, &scope, "source-assembly.pipeline")?
    };
    for (index, step) in steps.iter().enumerate() {
        validate_step(step, format!("source-assembly.pipeline[{index}]"))?;
    }

    let mut tools = Vec::with_capacity(source.tools.len());
    let mut tool_names = BTreeSet::new();
    for (index, tool) in source.tools.iter().enumerate() {
        validate_tool(tool, index)?;
        if !tool_names.insert(tool.name.clone()) {
            return Err(Error::new(
                codes::TOOL_003,
                format!("tool '{}' is declared twice", tool.name),
            )
            .at(format!("source-assembly.tools[{index}]")));
        }
        let image = tool
            .locators
            .iter()
            .find(|locator| locator.kind == "oci")
            .and_then(|locator| locator.reference.clone());
        tools.push(PlannedTool {
            name: tool.name.clone(),
            version: tool.version.clone(),
            digest: tool.digest.clone(),
            image,
            entrypoint: tool.entrypoint.clone(),
        });
    }

    let planned_steps = plan_steps(
        &steps,
        step_root,
        "source-assembly.pipeline",
        allow_builtin_override,
        "source",
    )?;

    let last_bump = steps
        .iter()
        .rposition(|step| step.uses.as_deref() == Some("go/bump"));
    let last_vendor = steps
        .iter()
        .rposition(|step| step.uses.as_deref() == Some("go/vendor"));
    if let Some(bump) = last_bump {
        if last_vendor.is_none_or(|vendor| vendor < bump) {
            return Err(Error::new(
                codes::ASSEMBLY_016,
                "go/bump must be followed by a go/vendor step so the SRPM builds offline",
            )
            .at(format!("source-assembly.pipeline[{bump}]")));
        }
    }

    Ok(Some(PlannedSourceAssembly {
        steps: planned_steps,
        tools,
    }))
}

/// Assign a stable, unique display label to every step in one pipeline.
///
/// An explicit `name` wins, then `uses`, then the first `argv` word. An
/// anonymous `runs:` step is numbered by its position among anonymous steps,
/// never by its script text, so two identical scripts still get distinct
/// labels.
fn step_labels(steps: &[Step], scope: &str) -> Vec<String> {
    let mut used = BTreeSet::new();
    let mut runs = 0usize;
    steps
        .iter()
        .map(|step| {
            let base = if let Some(name) = &step.name {
                name.clone()
            } else if let Some(uses) = &step.uses {
                uses.clone()
            } else if let Some(argv) = &step.argv {
                argv.first().cloned().unwrap_or_else(|| "argv".to_string())
            } else {
                runs += 1;
                format!("{scope}:runs#{runs}")
            };
            let mut label = base.clone();
            let mut suffix = 1usize;
            while !used.insert(label.clone()) {
                suffix += 1;
                label = format!("{base}#{suffix}");
            }
            label
        })
        .collect()
}

pub(crate) fn plan_steps(
    steps: &[Step],
    step_root: Option<&std::path::Path>,
    context: &str,
    allow_builtin_override: bool,
    scope: &str,
) -> Result<Vec<PlannedStep>> {
    let labels = step_labels(steps, scope);
    let mut planned = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        let at = |field: &str| format!("{context}[{index}].{field}");
        validate_step(step, format!("{context}[{index}]"))?;
        let label = labels[index].clone();
        let timeout_seconds = step
            .timeout
            .as_deref()
            .map(timeout::parse)
            .transpose()
            .map_err(|error| error.at(at("timeout")))?;

        if let Some(uses) = &step.uses {
            let resolved =
                steps::resolve(uses, step_root, step.with.as_ref(), allow_builtin_override)?;
            let mut env = resolved.env;
            env.extend(step.env.clone().unwrap_or_default());
            planned.push(PlannedStep {
                files: step.files.clone(),
                artifacts: step.artifacts.clone(),
                label,
                uses: uses.clone(),
                command: Some(resolved.command),
                args: resolved.args,
                cwd: step.cwd.clone().or(resolved.cwd),
                timeout_seconds,
                env,
                needs: resolved.needs,
                needs_packages: resolved.needs_packages,
                needs_sysroot: resolved.needs_sysroot,
                tool_digest: None,
                step_digest: Some(resolved.digest),
                builtin: resolved.builtin,
                inputs: step.with.clone().unwrap_or_default(),
                input: resolved.input,
                input_file: resolved.input_file,
            });
            continue;
        }

        if let Some(argv) = &step.argv {
            let (command, args) = argv.split_first().ok_or_else(|| {
                Error::new(codes::STEP_002, "argv must not be empty").at(at("argv"))
            })?;
            planned.push(PlannedStep {
                files: step.files.clone(),
                artifacts: step.artifacts.clone(),
                label,
                uses: step.label(),
                command: Some(command.clone()),
                args: args.to_vec(),
                cwd: step.cwd.clone(),
                timeout_seconds,
                env: step.env.clone().unwrap_or_default(),
                needs: Vec::new(),
                needs_packages: Vec::new(),
                needs_sysroot: Vec::new(),
                tool_digest: None,
                step_digest: None,
                builtin: false,
                inputs: BTreeMap::new(),
                input: None,
                input_file: None,
            });
            continue;
        }

        let runs = step
            .runs
            .as_ref()
            .ok_or_else(|| Error::new(codes::STEP_001, "step has no command").at(at("runs")))?;
        planned.push(PlannedStep {
            files: step.files.clone(),
            artifacts: step.artifacts.clone(),
            label,
            uses: step.label(),
            command: Some("sh".to_string()),
            args: vec!["-c".to_string(), runs.clone()],
            cwd: step.cwd.clone(),
            timeout_seconds,
            env: step.env.clone().unwrap_or_default(),
            needs: Vec::new(),
            needs_packages: Vec::new(),
            needs_sysroot: Vec::new(),
            tool_digest: None,
            step_digest: None,
            builtin: false,
            inputs: BTreeMap::new(),
            input: None,
            input_file: None,
        });
    }
    Ok(planned)
}

#[derive(Clone, Copy)]
struct CellPlanOptions<'a> {
    release_suffix: bool,
    dist_tag: Option<&'a str>,
    build_release: Option<u32>,
    step_root: Option<&'a std::path::Path>,
    allow_builtin_override: bool,
}

fn plan_cell(
    recipe: &Recipe,
    cell: &Cell,
    arch: &str,
    options: CellPlanOptions<'_>,
) -> Result<PlannedCell> {
    let mut scope = base_scope(recipe, cell, arch, options.dist_tag);
    let vars = template::expand_vars(&recipe.vars, &scope)?;
    for (name, value) in &vars {
        scope.insert(format!("vars.{name}"), Value::String(value.clone()));
    }

    let package = template::expand_string(&recipe.package.name, &scope)
        .map_err(|error| error.at("package.name"))?;
    let version = template::expand_string(&recipe.package.version, &scope)
        .map_err(|error| error.at("package.version"))?;
    if package.trim().is_empty() {
        return Err(
            Error::new(codes::PLAN_003, "package.name expanded to an empty string")
                .at("package.name"),
        );
    }
    validate_rpm_component("package.name", &package)?;

    let mut release = template::expand_string(&recipe.package.release, &scope)
        .map_err(|error| error.at("package.release"))?;
    // A recipe may spell the policy suffixes out through templates. Strip them
    // before the matrix suffix and add them back in canonical order, so the
    // final release never contains a suffix twice or in the wrong position.
    // Remove at most one copy of each policy suffix, accepting either order
    // (`tag+build` or `build+tag`). Stripping repeatedly would eat a base
    // release that legitimately ends with the same text, such as tag `1` on
    // release `2.1.1`.
    let build_suffix = options
        .build_release
        .map(|number| format!("+build{number}"));
    match (options.dist_tag, build_suffix.as_deref()) {
        (Some(tag), Some(build)) => {
            let both = [format!("{tag}{build}"), format!("{build}{tag}")];
            if let Some(stripped) = both.iter().find_map(|suffix| release.strip_suffix(suffix)) {
                release = stripped.to_string();
            } else if let Some(stripped) = release
                .strip_suffix(tag)
                .or_else(|| release.strip_suffix(build))
            {
                release = stripped.to_string();
            }
        }
        (Some(tag), None) => {
            if let Some(stripped) = release.strip_suffix(tag) {
                release = stripped.to_string();
            }
        }
        (None, Some(build)) => {
            if let Some(stripped) = release.strip_suffix(build) {
                release = stripped.to_string();
            }
        }
        (None, None) => {}
    }
    if release.trim().is_empty() {
        return Err(Error::new(
            codes::PLAN_004,
            "package.release expanded to an empty string",
        )
        .at("package.release"));
    }

    let release_already_has_slug = recipe.package.release.contains("${cell.slug}");
    if options.release_suffix && !cell.slug.is_empty() && !release_already_has_slug {
        release = format!("{release}.{}", cell.slug);
    }
    if let Some(tag) = options.dist_tag {
        release.push_str(tag);
    }
    if let Some(number) = options.build_release {
        release.push_str(&format!("+build{number}"));
    }
    validate_rpm_component("package.version", &version)?;
    validate_rpm_component("package.release", &release)?;

    scope.insert("package.name".to_string(), Value::String(package.clone()));
    scope.insert(
        "package.version".to_string(),
        Value::String(version.clone()),
    );
    scope.insert(
        "package.release".to_string(),
        Value::String(release.clone()),
    );

    let packages = expand_dependencies(&recipe.build.packages, &scope, "packages")?;
    let sysroot = expand_dependencies(&recipe.build.sysroot, &scope, "sysroot")?;
    let inherited_run = expand_dependencies(&recipe.dependencies.run, &scope, "dependencies.run")?;

    let pipeline = expand_pipeline(&recipe.build.pipeline, &scope)?;
    let mut pipeline = plan_steps(
        &pipeline,
        options.step_root,
        "build.pipeline",
        options.allow_builtin_override,
        "build",
    )?;
    for step in &mut pipeline {
        for (key, value) in &recipe.build.environment {
            let value = template::expand_string(value, &scope)?;
            step.env.entry(key.clone()).or_insert(value);
        }
    }
    let mut build_tests = expand_tests(
        &recipe.build.tests,
        &scope,
        options.step_root,
        options.allow_builtin_override,
        None,
        "build.tests",
    )?;
    for test in &mut build_tests {
        test.cell_id = cell.id.clone();
        for (key, value) in &recipe.build.environment {
            test.environment
                .entry(key.clone())
                .or_insert(template::expand_string(value, &scope)?);
        }
    }
    let ExpandedOutputs {
        outputs,
        tests: output_tests,
    } = expand_outputs(
        &recipe.outputs,
        &inherited_run,
        &scope,
        options.step_root,
        options.allow_builtin_override,
    )?;
    let mut tests = expand_tests(
        &recipe.tests,
        &scope,
        options.step_root,
        options.allow_builtin_override,
        None,
        "tests",
    )?;
    tests.extend(output_tests);
    for test in &mut tests {
        test.cell_id = cell.id.clone();
    }

    Ok(PlannedCell {
        id: cell.id.clone(),
        slug: cell.slug.clone(),
        version,
        release,
        package,
        packages,
        sysroot,
        pipeline,
        build_tests,
        outputs,
        tests,
    })
}

#[cfg(test)]
mod tests {
    use super::{plan, step_labels};
    use crate::model::Step;

    const TEST_RECIPE: &str = r#"
schema: 2
package:
  name: probe
  version: "1.0"
  release: 1
  summary: probe
  license: MIT
build:
  pipeline:
    - runs: "true"
outputs:
  - name: probe
    metapackage: true
tests:
  - name: installed
    mode: installed
    packages: [python3, "${package.name}-test"]
    environment:
      HOME: /tmp
    pipeline:
      - runs: "true"
"#;

    const OUTPUT_TEST_RECIPE: &str = r#"
schema: 2
package:
  name: probe
  version: "1.0"
  release: 1
  summary: probe
  license: MIT
build:
  pipeline:
    - runs: "true"
outputs:
  - name: one
    metapackage: true
    tests:
      - name: smoke
        mode: installed
        argv: ["true"]
  - name: two
    metapackage: true
    tests:
      - name: smoke
        mode: installed
        argv: ["true"]
tests:
  - name: integration
    mode: installed
    argv: ["true"]
"#;

    fn runs(text: &str) -> Step {
        Step {
            runs: Some(text.to_string()),
            ..Step::default()
        }
    }

    #[test]
    fn git_commit_templates_select_a_unique_named_pin() {
        let source = |name: &str, pin: &str| -> crate::model::Source {
            serde_json::from_value(serde_json::json!({
                "name": name, "kind": "git", "digest": format!("sha512:{}", "a".repeat(128)),
                "locators": [{"kind": "git", "url": "https://example.org/repo", "commit": pin}]
            }))
            .unwrap()
        };
        let mut recipe = crate::parse_recipe(TEST_RECIPE).unwrap();
        recipe.build.pipeline = vec![runs("echo ${sources.lib.v2.commit} ${sources.app.commit}")];
        let app = source("app", &"a".repeat(40));
        let mut lib = source("lib.v2", &"B".repeat(64));
        lib.locators.push(lib.locators[0].clone());
        recipe.sources = vec![app.clone(), lib.clone()];
        for _ in 0..2 {
            let result = plan(&recipe, "x86_64").unwrap();
            assert_eq!(
                result.cells[0].pipeline[0].args[1],
                format!("echo {} {}", "b".repeat(64), "a".repeat(40))
            );
            recipe.sources.reverse();
        }

        let unknown = |recipe: &crate::Recipe| {
            assert_eq!(
                plan(recipe, "x86_64").unwrap_err().code,
                rpmx_base::error::codes::TEMPLATE_005
            );
        };
        recipe.sources.pop();
        unknown(&recipe);
        recipe.sources.push(lib.clone());
        recipe.sources.push(lib);
        unknown(&recipe);
        recipe.sources.pop();
        recipe.sources[1].locators[1].commit = Some("c".repeat(64));
        unknown(&recipe);
        recipe.sources[1].kind = "archive".into();
        recipe.sources[1].locators.clear();
        unknown(&recipe);
    }

    #[test]
    fn recipe_and_output_tests_keep_their_matrix_cell_identity() {
        let recipe = crate::parse_recipe(&OUTPUT_TEST_RECIPE
            .replace(
                "build:\n",
                "matrix:\n  axes:\n    flavor: [first, second]\n  release-suffix: true\nbuild:\n",
            )
            .replace("name: one\n", "name: one-${matrix.flavor}\n")
            .replace("name: two\n", "name: two-${matrix.flavor}\n"))
        .unwrap();
        let planned = plan(&recipe, "x86_64").unwrap();
        assert_eq!(planned.cells.len(), 2);
        for (cell, expected) in planned.cells.iter().zip(["flavor=first", "flavor=second"]) {
            assert_eq!(cell.id, expected);
            assert_eq!(cell.tests.len(), 3);
            for test in &cell.tests {
                assert_eq!(test.cell_id, cell.id);
            }
            let flavor = expected.strip_prefix("flavor=").unwrap();
            assert_eq!(
                cell.tests
                    .iter()
                    .map(|test| test.qualified_name())
                    .collect::<Vec<_>>(),
                [
                    "integration".to_string(),
                    format!("one-{flavor}/smoke"),
                    format!("two-{flavor}/smoke")
                ]
            );
        }
        let singleton = plan(&crate::parse_recipe(OUTPUT_TEST_RECIPE).unwrap(), "x86_64").unwrap();
        assert!(singleton.cells[0]
            .tests
            .iter()
            .all(|test| test.cell_id.is_empty()));
    }

    #[test]
    fn the_first_output_may_use_the_main_package_fallback() {
        let recipe = crate::parse_recipe(
            r#"
schema: 2
package:
  name: probe
  version: "1.0"
  release: 1
  summary: probe
  license: MIT
outputs:
  - name: probe
"#,
        )
        .expect("recipe");
        let plan = plan(&recipe, "x86_64").expect("main output needs no selectors");
        assert!(plan.cells[0].outputs[0].files.is_empty());
    }

    #[test]
    fn file_presets_expand_to_globs() {
        let recipe = crate::parse_recipe(
            r#"
schema: 2
package:
  name: probe
  version: "1.0"
  release: 1
  summary: probe
  license: MIT
outputs:
  - name: probe
    metapackage: true
  - name: probe-dev
    files:
      include: ["@headers", "/usr/lib64/libprobe.so"]
"#,
        )
        .expect("recipe");
        let plan = plan(&recipe, "x86_64").expect("plan");
        assert_eq!(
            plan.cells[0].outputs[1].files,
            ["/usr/include/**", "/usr/lib64/libprobe.so"]
        );
    }

    #[test]
    fn an_unknown_file_preset_is_actionable() {
        let recipe = crate::parse_recipe(
            r#"
schema: 2
package:
  name: probe
  version: "1.0"
  release: 1
  summary: probe
  license: MIT
outputs:
  - name: probe
    files:
      include: ["@nope"]
"#,
        )
        .expect("recipe");
        let error = plan(&recipe, "x86_64").expect_err("unknown preset");
        assert_eq!(error.code, "RPMX-OUTPUT-019");
        assert!(error.message.contains("@nope"), "{}", error.message);
    }

    #[test]
    fn anonymous_steps_are_numbered_not_named_after_their_script() {
        let labels = step_labels(
            &[
                runs("cat > hello.c <<'SOURCE'"),
                runs("cat > hello.c <<'SOURCE'"),
            ],
            "build",
        );
        assert_eq!(labels, ["build:runs#1", "build:runs#2"]);
    }

    #[test]
    fn repeated_step_names_and_uses_get_distinct_suffixes() {
        let make = Step {
            uses: Some("make".to_string()),
            ..Step::default()
        };
        let named = Step {
            name: Some("make".to_string()),
            runs: Some("echo hi".to_string()),
            ..Step::default()
        };
        assert_eq!(
            step_labels(&[make.clone(), make, named], "build"),
            ["make", "make#2", "make#3"]
        );
    }

    #[test]
    fn test_environments_expand_packages_and_variables() {
        let recipe = crate::parse_recipe(TEST_RECIPE).expect("recipe");
        let plan = plan(&recipe, "x86_64").expect("plan");
        let test = &plan.cells[0].tests[0];
        assert_eq!(
            test.packages,
            ["python3", "probe-test", "bash", "coreutils"]
        );
        assert_eq!(
            test.environment.get("HOME").map(String::as_str),
            Some("/tmp")
        );
    }

    #[test]
    fn build_and_output_tests_share_commands_without_leaking_build_dependencies() {
        let text = TEST_RECIPE.replacen(
            "    - runs: \"true\"",
            r#"    - runs: "true"
  tests:
    - name: upstream
      packages: [dejagnu]
      files: tests
      artifacts: ["reports/${arch}"]
      timeout: 4h
      environment:
        USER: test-user
      pipeline:
        - uses: make/check
"#,
            1,
        );
        let recipe = crate::parse_recipe(&text).unwrap();
        let plan = plan(&recipe, "aarch64").unwrap();
        let cell = &plan.cells[0];
        assert_eq!(cell.pipeline.len(), 1);
        assert_eq!(cell.build_tests.len(), 1);
        assert_eq!(cell.tests.len(), 1);
        assert!(cell.packages.is_empty());
        let test = &cell.build_tests[0];
        assert_eq!(test.name, "upstream");
        assert_eq!(test.files.as_deref(), Some("tests"));
        assert_eq!(test.artifacts, ["reports/aarch64"]);
        assert_eq!(test.timeout_seconds.unwrap().get(), 14400);
        assert!(test.packages.iter().any(|package| package == "dejagnu"));
        assert!(test.packages.iter().any(|package| package == "make"));
        assert_eq!(
            test.environment.get("USER").map(String::as_str),
            Some("test-user")
        );
        assert_eq!(test.pipeline[0].command.as_deref(), Some("bash"));
        assert!(!test.network);
        assert!(!cell.tests[0].network);
        assert_eq!(cell.tests[0].mode, crate::model::TestMode::Installed);
    }

    #[test]
    fn build_requirements_separate_host_target_and_test_tools() {
        let recipe = crate::parse_recipe(TEST_RECIPE).unwrap();
        use super::{build_requirements, PlannedSourceAssembly};
        use std::collections::BTreeSet;
        let mut plan = plan(&recipe, "aarch64").unwrap();
        let cell = &mut plan.cells[0];
        cell.packages = vec!["build-tool".into()];
        cell.sysroot = vec!["target-headers".into()];
        cell.pipeline[0].needs = vec!["fallback-tool".into()];
        cell.pipeline[0].needs_packages.clear();
        cell.pipeline[0].needs_sysroot.clear();
        let mut source_step = cell.pipeline[0].clone();
        source_step.needs = vec!["unused-union".into()];
        source_step.needs_packages = vec!["assembly-tool".into()];
        source_step.needs_sysroot = vec!["assembly-headers".into()];
        cell.tests[0].packages = vec!["acceptance-only".into()];
        cell.build_tests = cell.tests.clone();
        cell.build_tests[0].packages = vec!["source-test-only".into()];
        plan.source_assembly = Some(PlannedSourceAssembly {
            steps: vec![source_step],
            tools: vec![],
        });
        let requirements = build_requirements(&plan);
        assert_eq!(
            requirements.packages,
            BTreeSet::from([
                "build-tool".into(),
                "fallback-tool".into(),
                "assembly-tool".into()
            ])
        );
        assert_eq!(
            requirements.sysroot,
            BTreeSet::from(["target-headers".into(), "assembly-headers".into()])
        );
    }

    #[test]
    fn build_tests_reject_network_and_transactions_before_execution() {
        for field in ["network: true", "mode: transaction"] {
            let text = TEST_RECIPE.replacen("    - runs: \"true\"", &format!("    - runs: \"true\"\n  tests:\n    - name: upstream\n      script: echo okay\n      {field}"), 1);
            let recipe = crate::parse_recipe(&text).unwrap();
            let error = plan(&recipe, "x86_64").unwrap_err();
            assert!(error.to_string().contains("build.tests[0]"), "{error}");
        }
        let recipe =
            crate::parse_recipe(&TEST_RECIPE.replace("mode: installed", "network: true")).unwrap();
        assert!(plan(&recipe, "x86_64").unwrap().cells[0].tests[0].network);
        assert!(crate::parse_recipe(&TEST_RECIPE.replacen(
            "  pipeline:",
            "  check: []\n  pipeline:",
            1
        ))
        .is_err());
    }

    #[test]
    fn generic_step_fixture_and_artifact_paths_cannot_escape_the_workspace() {
        for field in ["files", "artifacts"] {
            for value in ["../outside", "/host", ".", "logs/*.txt", "logs/../private"] {
                let value = if field == "artifacts" {
                    format!("[\"{value}\"]")
                } else {
                    format!("\"{value}\"")
                };
                let text = TEST_RECIPE.replacen(
                    "    - runs: \"true\"",
                    &format!("    - runs: \"true\"\n      {field}: {value}"),
                    1,
                );
                let recipe = crate::parse_recipe(&text).unwrap();
                assert!(plan(&recipe, "x86_64").is_err(), "{field}: {value}");
            }
        }
        let legacy =
            crate::parse_recipe(&TEST_RECIPE.replacen("schema: 2", "schema: 1", 1)).unwrap();
        assert!(plan(&legacy, "x86_64").is_err());
    }

    #[test]
    fn legacy_build_test_stages_are_rejected() {
        let error = crate::parse_recipe(&TEST_RECIPE.replace("mode: installed", "stage: build"))
            .expect_err("source checks are not acceptance tests");
        assert!(error.to_string().contains("stage"), "{error}");
    }

    #[test]
    fn installed_pipeline_tools_join_the_test_packages() {
        let recipe =
            crate::parse_recipe(&TEST_RECIPE.replace("runs: \"true\"", "uses: make/check"))
                .expect("recipe");
        let plan = plan(&recipe, "x86_64").expect("plan");
        assert!(plan.cells[0].tests[0]
            .packages
            .contains(&"make".to_string()));
    }

    #[test]
    fn output_tests_keep_their_owner_and_can_repeat_names() {
        let recipe = crate::parse_recipe(OUTPUT_TEST_RECIPE).expect("recipe");
        let plan = plan(&recipe, "x86_64").expect("plan");
        let tests = &plan.cells[0].tests;
        assert_eq!(tests.len(), 3);
        assert_eq!(tests[0].qualified_name(), "integration");
        assert_eq!(tests[1].qualified_name(), "one/smoke");
        assert_eq!(tests[2].qualified_name(), "two/smoke");
        assert!(tests[1].matches_selector("one/smoke"));
        assert!(tests[1].matches_selector("smoke"));
        assert!(!tests[1].matches_selector("two/smoke"));
    }

    #[test]
    fn a_test_name_cannot_use_the_output_separator() {
        let recipe = crate::parse_recipe(&TEST_RECIPE.replace("name: installed", "name: bad/name"))
            .expect("recipe");
        let error = plan(&recipe, "x86_64").expect_err("separator");
        assert_eq!(error.code, rpmx_base::error::codes::TEST_001);
        assert!(
            error.message.contains("cannot contain '/'"),
            "{}",
            error.message
        );
    }

    #[test]
    fn explicit_names_win_over_uses_and_run_text() {
        let step = Step {
            name: Some("compile".to_string()),
            uses: Some("make".to_string()),
            runs: Some("echo hi".to_string()),
            ..Step::default()
        };
        assert_eq!(step_labels(&[step], "build"), ["compile"]);
    }
}
