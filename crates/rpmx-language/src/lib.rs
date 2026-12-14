pub mod bootstrap;
pub mod bundle;
pub mod matrix;
pub mod model;
pub mod plan;
pub mod steps;
pub mod template;
pub mod test_files;

use std::path::Path;

use rpmx_base::error::{codes, Result};

pub use bootstrap::{
    load_manifest, parse_manifest, plan_manifest, plan_with_base, BootstrapManifest, BootstrapPlan,
    PlannedStage, Stage,
};
pub use bundle::{load_recipe_bundle, BundleFile, RecipeBundle};
pub use model::{Recipe, TestMode};
pub use plan::{
    normalize_dist_tag, plan, plan_with_options, Plan, PlanOptions, PlannedCell, PlannedOutput,
    PlannedStep, PlannedTest,
};

pub fn parse_recipe(text: &str) -> Result<Recipe> {
    let mut recipe: Recipe = rpmx_base::yaml::parse_strict(text, codes::YAML_001)?;
    // Acquisition precedes matrix expansion. Keep the scope independent of
    // the target, executor and downstream metadata.
    let version = &recipe.package.version;
    let scope = std::collections::BTreeMap::from([(
        "package.version".into(),
        serde_json::Value::from(version.as_str()),
    )]);
    let mut expanded = false;
    for source in &mut recipe.sources {
        let urls = source.locators.iter_mut().filter_map(|l| l.url.as_mut());
        for field in std::iter::once(&mut source.name).chain(urls) {
            if !field.contains("${") {
                continue;
            }
            validate_source_version(version)?;
            *field = template::expand_string(field, &scope)?;
            expanded = true;
        }
    }
    if expanded {
        plan::validate_sources(&recipe)?;
        let mut names = std::collections::BTreeSet::new();
        for source in &recipe.sources {
            if !names.insert(&source.name) {
                return Err(rpmx_base::error::Error::new(
                    codes::SOURCE_002,
                    format!("duplicate expanded source name '{}'", source.name),
                ));
            }
        }
    }
    Ok(recipe)
}

/// A version substituted in a URL must stay within a single path segment.
pub fn validate_source_version(version: &str) -> Result<()> {
    if version.is_empty()
        || version == "."
        || version.contains("..")
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+~^".contains(&b))
    {
        return Err(rpmx_base::error::Error::new(
            codes::SOURCE_002,
            "invalid version for source expansion",
        )
        .at("package.version"));
    }
    Ok(())
}

/// Load a recipe, following `include:` entries.
pub fn load_recipe(path: impl AsRef<Path>) -> Result<Recipe> {
    load_recipe_bundle(path).map(|bundle| bundle.recipe)
}
