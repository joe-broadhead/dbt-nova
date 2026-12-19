//! `nova.deploy/v1` deployment contract loader.
//!
//! The deployment file is an operator-owned overlay on top of the process
//! environment. It declares manifest scopes and surfaces; it does not accept
//! warehouse credentials. Per-scope credentials remain an environment concern
//! until the A2/A4 workstream lands.
//!
//! Legacy mode (no deployment file) stays a single `default` scope.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::config::DbtNovaConfig;
use crate::error::{DbtNovaError, Result};
use crate::tools::catalog::MCP_TOOL_PROFILE_NAMES;

pub const DEPLOY_SCHEMA: &str = "nova.deploy/v1";

/// Loaded deployment plan: scopes plus the surfaces that may address them.
#[derive(Debug, Clone)]
pub struct DeployPlan {
    pub deploy_file: PathBuf,
    pub default_scope: String,
    pub default_surface: String,
    pub scopes: BTreeMap<String, ScopePlan>,
    pub surfaces: Vec<SurfacePolicy>,
    pub scope_max_resident: usize,
    pub scope_idle_ttl_secs: u64,
}

/// One configured manifest scope.
#[derive(Debug, Clone)]
pub struct ScopePlan {
    pub manifest_id: String,
    pub config: DbtNovaConfig,
    pub explicit_storage_alias: bool,
    pub source_kind: &'static str,
    pub source_hint: String,
    pub source_raw: String,
    pub validation_error: Option<String>,
}

/// Which manifest ids a surface may address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurfaceScopes {
    All,
    Ids(Vec<String>),
}

/// A surface is a scope-grant + tool-profile boundary.
///
/// Authentication stays process-level in v1. Surfaces are tool and scope
/// exposure boundaries, not authorization: a hosted operator must apply a
/// proxy ACL to each surface path.
#[derive(Debug, Clone)]
pub struct SurfacePolicy {
    pub name: String,
    pub scopes: SurfaceScopes,
    pub default_manifest_id: String,
    pub tool_profile: Option<String>,
}

impl SurfacePolicy {
    /// Legacy stdio/CLI surface: one `default` scope, process tool profile.
    #[must_use]
    pub fn legacy() -> Self {
        Self {
            name: "local".to_string(),
            scopes: SurfaceScopes::Ids(vec!["default".to_string()]),
            default_manifest_id: "default".to_string(),
            tool_profile: None,
        }
    }

    /// Whether this surface may address `manifest_id`.
    #[must_use]
    pub fn allows(&self, manifest_id: &str) -> bool {
        match &self.scopes {
            SurfaceScopes::All => true,
            SurfaceScopes::Ids(ids) => ids.iter().any(|id| id == manifest_id),
        }
    }

    /// Allowed manifest ids in stable order.
    #[must_use]
    pub fn allowed_manifest_ids(&self, all_ids: &[String]) -> Vec<String> {
        match &self.scopes {
            SurfaceScopes::All => all_ids.to_vec(),
            SurfaceScopes::Ids(ids) => ids.clone(),
        }
    }
}

/// Load the deployment plan from `config.deploy_file`, if configured.
///
/// # Errors
/// Returns an error when the deployment file is configured together with an
/// explicit manifest source, or when the file fails validation.
pub fn load_deploy_plan(config: &DbtNovaConfig) -> Result<Option<DeployPlan>> {
    let deploy_file = config.deploy_file.trim();
    if deploy_file.is_empty() {
        let id = config.manifest_id.trim();
        if !id.is_empty() && id != "default" {
            return Err(DbtNovaError::InvalidParams(format!(
                "manifest_id '{id}' requires DBT_NOVA_DEPLOY_FILE"
            )));
        }
        return Ok(None);
    }
    if config.manifest_path_explicit || !config.manifest_uri.trim().is_empty() {
        return Err(DbtNovaError::InvalidParams(
            "DBT_NOVA_DEPLOY_FILE cannot be combined with an explicit manifest path or URI; declare the source in the deployment file"
                .to_string(),
        ));
    }
    let active = config.manifest_id.trim();
    let active_override = if active.is_empty() || active == "default" {
        None
    } else {
        Some(active)
    };
    let plan = DeployPlan::load(Path::new(deploy_file), config, active_override)?;
    if plan.scopes.len() > 1 {
        let inherited = [
            ("DBT_NOVA_BOOTSTRAP_URI", &config.bootstrap_uri),
            (
                "DBT_NOVA_STORAGE_ARTIFACT_URI",
                &config.storage_artifact_uri,
            ),
            (
                "DBT_NOVA_METADATA_ARTIFACT_URI",
                &config.metadata_artifact_uri,
            ),
            ("DBT_NOVA_MODELS_ARTIFACT_URI", &config.models_artifact_uri),
        ];
        if let Some((name, _)) = inherited.iter().find(|(_, value)| !value.trim().is_empty()) {
            return Err(DbtNovaError::InvalidParams(format!(
                "{name} is process-level and cannot be applied to multiple deployment scopes; use one scope or remove the artifact setting"
            )));
        }
    }
    Ok(Some(plan))
}

/// Load the deployment plan for validation of an active runtime config.
///
/// Scope configs resolved from a deployment file carry the source path/URI
/// that the file declared. Re-running the process-level explicit-source guard
/// against those values would reject a valid plan, so scope-derived configs
/// are normalized first. The deployment plan validation itself, including
/// multi-scope artifact restrictions, still runs through [`load_deploy_plan`].
///
/// # Errors
/// Same as [`load_deploy_plan`].
pub fn load_deploy_plan_for_runtime_config(config: &DbtNovaConfig) -> Result<Option<DeployPlan>> {
    let mut validation_config = config.clone();
    if validation_config.deploy_scope_managed {
        validation_config.deploy_scope_managed = false;
        validation_config.manifest_path_explicit = false;
        validation_config.manifest_uri.clear();
    }
    load_deploy_plan(&validation_config)
}

/// Resolve the active scope config for one-shot CLI commands.
///
/// # Errors
/// Same as [`load_deploy_plan`], plus a missing active scope.
pub fn resolve_deploy_config(config: DbtNovaConfig) -> Result<DbtNovaConfig> {
    let Some(plan) = load_deploy_plan(&config)? else {
        return Ok(config);
    };
    let active = plan.scopes.get(&plan.default_scope).ok_or_else(|| {
        DbtNovaError::InvalidParams(format!(
            "active scope '{}' is not present in the deployment plan",
            plan.default_scope
        ))
    })?;
    Ok(active.config.clone())
}

impl DeployPlan {
    /// Load and validate a `nova.deploy.yaml` file.
    ///
    /// # Errors
    /// Returns [`DbtNovaError::InvalidParams`] when the file is unreadable,
    /// malformed, uses an unsupported schema, or fails cross-scope validation.
    pub fn load(path: &Path, base: &DbtNovaConfig, active_override: Option<&str>) -> Result<Self> {
        let raw = std::fs::read_to_string(path).map_err(|error| {
            DbtNovaError::InvalidParams(format!(
                "failed to read deployment file {}: {error}",
                path.display()
            ))
        })?;
        let file: DeployFile = serde_yaml::from_str(&raw).map_err(|error| {
            DbtNovaError::InvalidParams(format!(
                "invalid deployment file {}: {error}",
                path.display()
            ))
        })?;

        if file.schema != DEPLOY_SCHEMA {
            return Err(DbtNovaError::InvalidParams(format!(
                "unsupported deployment schema '{}'; expected {DEPLOY_SCHEMA}",
                file.schema
            )));
        }
        if file.scopes.is_empty() {
            return Err(DbtNovaError::InvalidParams(
                "nova.deploy.yaml must declare at least one scope".to_string(),
            ));
        }

        let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
        let mut scopes = BTreeMap::new();
        for scope in &file.scopes {
            validate_manifest_id(&scope.manifest_id)?;
            if scopes.contains_key(&scope.manifest_id) {
                return Err(DbtNovaError::InvalidParams(format!(
                    "duplicate manifest_id '{}' in deployment file",
                    scope.manifest_id
                )));
            }
            let plan = build_scope_plan(path, base_dir, base, &file.defaults, scope)?;
            scopes.insert(scope.manifest_id.clone(), plan);
        }

        let default_scope =
            resolve_default_scope(&file, &scopes, active_override, base.manifest_id.trim())?;
        validate_storage_uniqueness(&scopes)?;

        let (surfaces, default_surface) = build_surfaces(&file, &scopes, &default_scope)?;

        let mut pinned = BTreeSet::from([default_scope.clone()]);
        for surface in &surfaces {
            pinned.insert(surface.default_manifest_id.clone());
        }
        let scope_max_resident = if scopes.len() > 1 && base.scope_max_resident != 0 {
            base.scope_max_resident.max(pinned.len() + 1)
        } else {
            base.scope_max_resident
        };
        let mut plan = Self {
            deploy_file: path.to_path_buf(),
            default_scope,
            default_surface,
            scopes,
            surfaces,
            scope_max_resident,
            scope_idle_ttl_secs: base.scope_idle_ttl_secs,
        };

        if let Some(scope) = plan.scopes.get(&plan.default_scope)
            && let Some(error) = &scope.validation_error
        {
            return Err(DbtNovaError::InvalidParams(format!(
                "default scope '{}' is invalid: {error}",
                plan.default_scope
            )));
        }
        plan.apply_active_scope_config(base);
        Ok(plan)
    }

    /// Surface policy with the requested name, or the default surface.
    #[must_use]
    pub fn surface(&self, name: Option<&str>) -> Option<&SurfacePolicy> {
        let requested = name.unwrap_or(&self.default_surface);
        self.surfaces
            .iter()
            .find(|surface| surface.name == requested)
    }

    /// Manifest ids in stable order.
    #[must_use]
    pub fn manifest_ids(&self) -> Vec<String> {
        self.scopes.keys().cloned().collect()
    }

    fn apply_active_scope_config(&mut self, base: &DbtNovaConfig) {
        if let Some(active) = self.scopes.get_mut(&self.default_scope) {
            // The process-level residency knobs are not per-scope.
            active.config.scope_max_resident = base.scope_max_resident;
            active.config.scope_idle_ttl_secs = base.scope_idle_ttl_secs;
        }
    }
}

fn resolve_default_scope(
    file: &DeployFile,
    scopes: &BTreeMap<String, ScopePlan>,
    active_override: Option<&str>,
    base_manifest_id: &str,
) -> Result<String> {
    let explicit = active_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            let value = base_manifest_id.trim();
            if value.is_empty() || value == "default" {
                None
            } else {
                Some(value)
            }
        });

    if let Some(requested) = explicit {
        if scopes.contains_key(requested) {
            return Ok(requested.to_string());
        }
        return Err(DbtNovaError::InvalidParams(format!(
            "manifest_id '{requested}' is not declared in {}; available: {}",
            file_path_hint(file),
            scopes.keys().cloned().collect::<Vec<_>>().join(", ")
        )));
    }

    if let Some(default_scope) = file
        .default_scope
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if scopes.contains_key(default_scope) {
            return Ok(default_scope.to_string());
        }
        return Err(DbtNovaError::InvalidParams(format!(
            "default_scope '{default_scope}' is not declared in the deployment file"
        )));
    }

    if scopes.len() == 1
        && let Some((only, _)) = scopes.iter().next()
    {
        return Ok(only.clone());
    }

    Err(DbtNovaError::InvalidParams(
        "default_scope is required when a deployment file declares multiple scopes".to_string(),
    ))
}

fn file_path_hint(_file: &DeployFile) -> &'static str {
    "the deployment file"
}

fn validate_storage_uniqueness(scopes: &BTreeMap<String, ScopePlan>) -> Result<()> {
    let mut by_instance: HashMap<&str, Vec<&ScopePlan>> = HashMap::new();
    for scope in scopes.values() {
        by_instance
            .entry(scope.config.storage_instance_id.as_str())
            .or_default()
            .push(scope);
    }
    for (instance_id, group) in by_instance {
        if group.len() < 2 {
            continue;
        }
        if group.iter().all(|scope| scope.explicit_storage_alias) {
            continue;
        }
        let ids = group
            .iter()
            .map(|scope| scope.manifest_id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(DbtNovaError::InvalidParams(format!(
            "scopes {ids} resolve to the same storage_instance_id '{instance_id}'; set storage.instance_id explicitly on every colliding scope to alias them"
        )));
    }
    Ok(())
}

fn build_surfaces(
    file: &DeployFile,
    scopes: &BTreeMap<String, ScopePlan>,
    default_scope: &str,
) -> Result<(Vec<SurfacePolicy>, String)> {
    if file.surfaces.is_empty() {
        return Ok((
            vec![SurfacePolicy {
                name: "local".to_string(),
                scopes: SurfaceScopes::All,
                default_manifest_id: default_scope.to_string(),
                tool_profile: None,
            }],
            "local".to_string(),
        ));
    }

    let all_ids = scopes.keys().cloned().collect::<Vec<_>>();
    let mut surfaces = Vec::with_capacity(file.surfaces.len());
    let mut seen = BTreeSet::new();
    for surface in &file.surfaces {
        let name = surface.name.trim();
        validate_surface_name(name)?;
        if !seen.insert(name.to_string()) {
            return Err(DbtNovaError::InvalidParams(format!(
                "duplicate surface name '{name}' in deployment file"
            )));
        }
        if surface.scopes.is_empty() {
            return Err(DbtNovaError::InvalidParams(format!(
                "surface '{name}' must declare at least one scope"
            )));
        }
        let scopes_policy = parse_surface_scopes(name, &surface.scopes, scopes)?;
        let default_manifest_id = resolve_surface_default(
            name,
            surface.default_scope.as_deref(),
            &scopes_policy,
            &all_ids,
            default_scope,
        )?;
        if let Some(profile) = &surface.tool_profile
            && !MCP_TOOL_PROFILE_NAMES.contains(&profile.as_str())
        {
            return Err(DbtNovaError::InvalidParams(format!(
                "surface '{name}' has unknown tool_profile '{profile}'; available: {}",
                MCP_TOOL_PROFILE_NAMES.join(", ")
            )));
        }
        surfaces.push(SurfacePolicy {
            name: name.to_string(),
            scopes: scopes_policy,
            default_manifest_id,
            tool_profile: surface.tool_profile.clone(),
        });
    }

    let default_surface = file
        .default_surface
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .or_else(|| {
            if surfaces.len() == 1 {
                surfaces.first().map(|surface| surface.name.clone())
            } else {
                None
            }
        })
        .ok_or_else(|| {
            DbtNovaError::InvalidParams(
                "default_surface is required when a deployment file declares multiple surfaces"
                    .to_string(),
            )
        })?;

    if !surfaces
        .iter()
        .any(|surface| surface.name == default_surface)
    {
        return Err(DbtNovaError::InvalidParams(format!(
            "default_surface '{default_surface}' is not declared in the deployment file"
        )));
    }

    Ok((surfaces, default_surface))
}

fn validate_surface_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 64 {
        return Err(DbtNovaError::InvalidParams(format!(
            "invalid surface name '{name}': use 1-64 lowercase letters, digits, '-' or '_'"
        )));
    }
    let mut chars = name.chars();
    let first_ok = chars
        .next()
        .is_some_and(|value| value.is_ascii_lowercase() || value.is_ascii_digit());
    let rest_ok = chars.all(|value| {
        value.is_ascii_lowercase() || value.is_ascii_digit() || value == '-' || value == '_'
    });
    if !first_ok || !rest_ok {
        return Err(DbtNovaError::InvalidParams(format!(
            "invalid surface name '{name}': use 1-64 lowercase letters, digits, '-' or '_' and start alphanumeric"
        )));
    }
    if matches!(name, "healthz" | "readyz" | "metrics") {
        return Err(DbtNovaError::InvalidParams(format!(
            "surface name '{name}' is reserved for a probe endpoint"
        )));
    }
    Ok(())
}

fn parse_surface_scopes(
    surface: &str,
    declared: &[String],
    scopes: &BTreeMap<String, ScopePlan>,
) -> Result<SurfaceScopes> {
    if declared.iter().any(|scope| scope == "*") {
        if declared.len() != 1 {
            return Err(DbtNovaError::InvalidParams(format!(
                "surface '{surface}' may use \"*\" only as its sole scope entry"
            )));
        }
        return Ok(SurfaceScopes::All);
    }
    let mut ids = Vec::with_capacity(declared.len());
    for id in declared {
        if !scopes.contains_key(id) {
            return Err(DbtNovaError::InvalidParams(format!(
                "surface '{surface}' references unknown manifest_id '{id}'"
            )));
        }
        ids.push(id.clone());
    }
    Ok(SurfaceScopes::Ids(ids))
}

fn resolve_surface_default(
    surface: &str,
    declared: Option<&str>,
    scopes: &SurfaceScopes,
    all_ids: &[String],
    global_default: &str,
) -> Result<String> {
    let allows = |id: &str| match scopes {
        SurfaceScopes::All => true,
        SurfaceScopes::Ids(ids) => ids.iter().any(|candidate| candidate == id),
    };
    if let Some(declared) = declared.map(str::trim).filter(|value| !value.is_empty()) {
        if !allows(declared) {
            return Err(DbtNovaError::InvalidParams(format!(
                "surface '{surface}' default_scope '{declared}' is not allowed by its scopes"
            )));
        }
        return Ok(declared.to_string());
    }
    if allows(global_default) {
        return Ok(global_default.to_string());
    }
    all_ids
        .iter()
        .find(|id| allows(id))
        .cloned()
        .ok_or_else(|| {
            DbtNovaError::InvalidParams(format!("surface '{surface}' has no allowed manifest ids"))
        })
}

fn build_scope_plan(
    deploy_file: &Path,
    base_dir: &Path,
    base: &DbtNovaConfig,
    defaults: &DeployDefaults,
    scope: &DeployScope,
) -> Result<ScopePlan> {
    let mut config = base.clone();
    apply_sql_overrides(&mut config, &defaults.sql);
    apply_sql_overrides(&mut config, &scope.sql);

    let source_hint = match (&scope.manifest.path, &scope.manifest.uri) {
        (Some(path), None) => {
            let resolved = resolve_relative(base_dir, path);
            config.manifest_path.clone_from(&resolved);
            config.manifest_path_explicit = true;
            config.manifest_uri.clear();
            resolved
        }
        (None, Some(uri)) => {
            let trimmed = uri.trim();
            if trimmed.is_empty() {
                return Err(DbtNovaError::InvalidParams(format!(
                    "scope '{}' manifest.uri cannot be empty",
                    scope.manifest_id
                )));
            }
            config.manifest_uri = trimmed.to_string();
            config.manifest_path.clear();
            config.manifest_path_explicit = false;
            trimmed.to_string()
        }
        _ => {
            return Err(DbtNovaError::InvalidParams(format!(
                "scope '{}' must declare exactly one of manifest.path or manifest.uri",
                scope.manifest_id
            )));
        }
    };

    if let Some(catalog) = &scope.catalog {
        match (&catalog.path, &catalog.uri) {
            (Some(path), None) => config.catalog_path = resolve_relative(base_dir, path),
            (None, Some(uri)) => config.catalog_path = uri.trim().to_string(),
            _ => {
                return Err(DbtNovaError::InvalidParams(format!(
                    "scope '{}' catalog must declare exactly one of path or uri",
                    scope.manifest_id
                )));
            }
        }
    }

    let explicit_storage_alias = scope
        .storage
        .instance_id
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty());
    if let Some(instance_id) = scope.storage.instance_id.as_deref() {
        let trimmed = instance_id.trim();
        if trimmed.is_empty() {
            return Err(DbtNovaError::InvalidParams(format!(
                "scope '{}' storage.instance_id cannot be empty",
                scope.manifest_id
            )));
        }
        config.storage_instance_id = trimmed.to_string();
    }
    if let Some(dir) = scope.storage.dir.as_deref() {
        config.storage_dir = resolve_relative(base_dir, dir);
    }
    if let Some(recipes_dir) = scope.recipes_dir.as_deref() {
        config.recipes_dir = resolve_relative(base_dir, recipes_dir);
    }

    config.manifest_id.clone_from(&scope.manifest_id);
    config.deploy_file = deploy_file.display().to_string();
    config.deploy_scope_managed = true;
    config.ensure_storage_instance_id();

    let validation_error = config.validate().err().map(|error| error.to_string());

    Ok(ScopePlan {
        manifest_id: scope.manifest_id.clone(),
        config,
        explicit_storage_alias,
        source_kind: manifest_source_kind(&source_hint),
        source_hint: crate::utils::sanitize_uri(&source_hint),
        source_raw: source_hint,
        validation_error,
    })
}

fn apply_sql_overrides(config: &mut DbtNovaConfig, sql: &DeploySql) {
    if let Some(provider) = sql
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        config.sql_provider = provider.to_string();
    }
    // Scope caps may only tighten the process cap; a scope cannot raise an
    // operator's limit. A scope value of `0` means "inherit the process
    // value", so it can never turn a cap into unlimited.
    // `min_poll_interval_ms` is a floor, so a stricter scope may only raise it.
    if let Some(value) = sql.max_row_limit {
        config.sql_max_row_limit = tighten_cap(config.sql_max_row_limit, value);
    }
    if let Some(value) = sql.max_byte_limit {
        config.sql_max_byte_limit = tighten_cap(config.sql_max_byte_limit, value);
    }
    if let Some(value) = sql.max_chunks {
        config.sql_max_chunks = tighten_cap(config.sql_max_chunks, value);
    }
    if let Some(value) = sql.max_poll_seconds {
        config.sql_max_poll_seconds = tighten_cap(config.sql_max_poll_seconds, value);
    }
    if let Some(value) = sql.min_poll_interval_ms {
        config.sql_min_poll_interval_ms = config.sql_min_poll_interval_ms.max(value);
    }
}

/// Tighten a process cap with a scope value.
///
/// `0` is the "not set" value in both layers. A scope value of `0` inherits the
/// process value and never widens it; a process value of `0` means the operator
/// left the cap unlimited, so the scope value applies.
fn tighten_cap<T>(current: T, scope: T) -> T
where
    T: Copy + Ord + From<u8>,
{
    let unset = T::from(0_u8);
    if scope == unset {
        current
    } else if current == unset {
        scope
    } else {
        current.min(scope)
    }
}

fn resolve_relative(base_dir: &Path, value: &str) -> String {
    let trimmed = value.trim();
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return trimmed.to_string();
    }
    let joined = base_dir.join(path);
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        if component == std::path::Component::CurDir {
            continue;
        }
        normalized.push(component.as_os_str());
    }
    normalized.to_string_lossy().to_string()
}

pub(crate) fn manifest_source_kind(source: &str) -> &'static str {
    let lower = source.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        "http"
    } else if lower.starts_with("s3://") {
        "s3"
    } else if lower.starts_with("gs://") {
        "gcs"
    } else if lower.starts_with("dbfs://") {
        "dbfs"
    } else {
        "file"
    }
}

fn validate_manifest_id(id: &str) -> Result<()> {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(DbtNovaError::InvalidParams(format!(
            "invalid manifest_id '{id}': use 1-64 lowercase letters, digits, '-' or '_'"
        )));
    }
    let mut chars = trimmed.chars();
    let first_ok = chars
        .next()
        .is_some_and(|value| value.is_ascii_lowercase() || value.is_ascii_digit());
    let rest_ok = chars.all(|value| {
        value.is_ascii_lowercase() || value.is_ascii_digit() || value == '-' || value == '_'
    });
    if !first_ok || !rest_ok || trimmed != id {
        return Err(DbtNovaError::InvalidParams(format!(
            "invalid manifest_id '{id}': use 1-64 lowercase letters, digits, '-' or '_' and start alphanumeric"
        )));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeployFile {
    schema: String,
    #[serde(default)]
    default_scope: Option<String>,
    #[serde(default)]
    default_surface: Option<String>,
    #[serde(default)]
    defaults: DeployDefaults,
    scopes: Vec<DeployScope>,
    #[serde(default)]
    surfaces: Vec<DeploySurface>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeployDefaults {
    #[serde(default)]
    sql: DeploySql,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeployScope {
    manifest_id: String,
    manifest: DeployManifest,
    #[serde(default)]
    catalog: Option<DeployCatalog>,
    #[serde(default)]
    storage: DeployStorage,
    #[serde(default)]
    sql: DeploySql,
    #[serde(default)]
    recipes_dir: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeployManifest {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    uri: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeployCatalog {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    uri: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeployStorage {
    #[serde(default)]
    instance_id: Option<String>,
    #[serde(default)]
    dir: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeploySql {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    max_row_limit: Option<u64>,
    #[serde(default)]
    max_byte_limit: Option<u64>,
    #[serde(default)]
    max_chunks: Option<usize>,
    #[serde(default)]
    max_poll_seconds: Option<u64>,
    #[serde(default)]
    min_poll_interval_ms: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeploySurface {
    name: String,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    default_scope: Option<String>,
    #[serde(default)]
    tool_profile: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_config() -> DbtNovaConfig {
        DbtNovaConfig {
            manifest_path: "master-manifest.json".to_string(),
            ..DbtNovaConfig::default()
        }
    }

    fn write_deploy(content: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let path = dir.path().join("nova.deploy.yaml");
        std::fs::write(&path, content).expect("write deploy file");
        (dir, path)
    }

    #[test]
    fn loads_two_scopes_and_resolves_relative_paths() {
        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
default_scope: analytics_dev
scopes:
  - manifest_id: analytics_dev
    manifest:
      path: ./target/dev/manifest.json
    storage:
      instance_id: analytics-dev
  - manifest_id: analytics_prod
    manifest:
      uri: s3://analytics-prod/manifest.json
    storage:
      instance_id: analytics-prod
",
        );

        let plan = DeployPlan::load(&path, &base_config(), None).expect("plan");
        assert_eq!(plan.default_scope, "analytics_dev");
        assert_eq!(plan.surfaces.len(), 1);
        assert_eq!(plan.surfaces[0].name, "local");
        assert_eq!(
            plan.scopes["analytics_dev"].config.manifest_path,
            path.parent()
                .expect("parent")
                .join("target/dev/manifest.json")
                .to_string_lossy()
                .to_string()
        );
        assert_eq!(plan.scopes["analytics_dev"].source_kind, "file");
        assert_eq!(plan.scopes["analytics_prod"].source_kind, "s3");
    }

    #[test]
    fn rejects_unknown_schema_and_unknown_fields() {
        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v2
scopes:
  - manifest_id: dev
    manifest:
      path: ./manifest.json
",
        );
        let error = DeployPlan::load(&path, &base_config(), None).expect_err("schema");
        assert!(error.to_string().contains("unsupported deployment schema"));

        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
scopes:
  - manifest_id: dev
    manifest:
      path: ./manifest.json
    warehouse:
      password: secret
",
        );
        let error = DeployPlan::load(&path, &base_config(), None).expect_err("unknown field");
        assert!(error.to_string().contains("invalid deployment file"));
    }

    #[test]
    fn rejects_invalid_and_duplicate_manifest_ids() {
        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
scopes:
  - manifest_id: Dev Scope
    manifest:
      path: ./manifest.json
",
        );
        let error = DeployPlan::load(&path, &base_config(), None).expect_err("id");
        assert!(error.to_string().contains("invalid manifest_id"));

        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
scopes:
  - manifest_id: dev
    manifest:
      path: ./a.json
  - manifest_id: dev
    manifest:
      path: ./b.json
",
        );
        let error = DeployPlan::load(&path, &base_config(), None).expect_err("duplicate");
        assert!(error.to_string().contains("duplicate manifest_id"));
    }

    #[test]
    fn requires_exactly_one_manifest_source() {
        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
scopes:
  - manifest_id: dev
    manifest:
      path: ./a.json
      uri: s3://bucket/manifest.json
",
        );
        let error = DeployPlan::load(&path, &base_config(), None).expect_err("source");
        assert!(
            error
                .to_string()
                .contains("exactly one of manifest.path or manifest.uri")
        );
    }

    #[test]
    fn rejects_storage_collisions_without_explicit_alias() {
        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
default_scope: dev
scopes:
  - manifest_id: dev
    manifest:
      path: ./manifest.json
  - manifest_id: prod
    manifest:
      path: ./manifest.json
",
        );
        let error = DeployPlan::load(&path, &base_config(), None).expect_err("collision");
        assert!(error.to_string().contains("same storage_instance_id"));

        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
default_scope: dev
scopes:
  - manifest_id: dev
    manifest:
      path: ./manifest.json
    storage:
      instance_id: shared-dev
  - manifest_id: prod
    manifest:
      path: ./manifest.json
    storage:
      instance_id: shared-dev
",
        );
        let plan = DeployPlan::load(&path, &base_config(), None).expect("explicit alias");
        assert_eq!(plan.scopes["dev"].config.storage_instance_id, "shared-dev");
    }

    #[test]
    fn requires_default_scope_for_multiple_scopes() {
        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
scopes:
  - manifest_id: dev
    manifest:
      path: ./a.json
  - manifest_id: prod
    manifest:
      path: ./b.json
",
        );
        let error = DeployPlan::load(&path, &base_config(), None).expect_err("default");
        assert!(error.to_string().contains("default_scope is required"));
    }

    #[test]
    fn selects_active_scope_from_override() {
        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
default_scope: dev
scopes:
  - manifest_id: dev
    manifest:
      path: ./a.json
  - manifest_id: prod
    manifest:
      path: ./b.json
",
        );
        let plan = DeployPlan::load(&path, &base_config(), Some("prod")).expect("plan");
        assert_eq!(plan.default_scope, "prod");
    }

    #[test]
    fn resolves_surface_grants_and_tool_profiles() {
        let (_dir, path) = write_deploy(
            r#"
schema: nova.deploy/v1
default_scope: dev
default_surface: local
scopes:
  - manifest_id: dev
    manifest:
      path: ./a.json
    storage:
      instance_id: dev
  - manifest_id: prod
    manifest:
      path: ./b.json
    storage:
      instance_id: prod
surfaces:
  - name: local
    scopes: ["*"]
    tool_profile: all
  - name: hosted
    scopes: [prod]
    default_scope: prod
    tool_profile: agent
"#,
        );
        let plan = DeployPlan::load(&path, &base_config(), None).expect("plan");
        let hosted = plan.surface(Some("hosted")).expect("hosted");
        assert!(hosted.allows("prod"));
        assert!(!hosted.allows("dev"));
        assert_eq!(hosted.default_manifest_id, "prod");
        assert_eq!(hosted.tool_profile.as_deref(), Some("agent"));
    }

    #[test]
    fn resolve_deploy_config_selects_the_requested_scope_from_the_base() {
        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
default_scope: analytics_dev
scopes:
  - manifest_id: analytics_dev
    manifest:
      path: ./dev.json
    storage:
      instance_id: analytics-dev
    sql:
      provider: duckdb
  - manifest_id: analytics_prod
    manifest:
      path: ./prod.json
    storage:
      instance_id: analytics-prod
    sql:
      provider: snowflake
",
        );
        let mut base = base_config();
        base.deploy_file = path.display().to_string();
        base.manifest_id = "analytics_prod".to_string();
        // Simulate a caller that already resolved the default scope: the
        // selected scope must not inherit its storage identity or provider.
        base.storage_instance_id = "analytics-dev".to_string();
        base.sql_provider = "duckdb".to_string();

        let resolved = resolve_deploy_config(base).expect("resolved scope");
        assert_eq!(resolved.manifest_id, "analytics_prod");
        assert_eq!(resolved.storage_instance_id, "analytics-prod");
        assert_eq!(resolved.sql_provider, "snowflake");
    }

    #[test]
    fn scope_caps_only_tighten_process_caps() {
        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
default_scope: dev
scopes:
  - manifest_id: dev
    manifest:
      path: ./a.json
    sql:
      max_row_limit: 10000
      max_byte_limit: 900000000
      max_chunks: 50
      min_poll_interval_ms: 100
",
        );
        let base = DbtNovaConfig {
            sql_max_row_limit: 100,
            sql_max_byte_limit: 1_000_000,
            sql_max_chunks: 5,
            sql_min_poll_interval_ms: 500,
            deploy_file: path.display().to_string(),
            ..base_config()
        };
        let resolved = resolve_deploy_config(base).expect("resolved");
        assert_eq!(resolved.sql_max_row_limit, 100);
        assert_eq!(resolved.sql_max_byte_limit, 1_000_000);
        assert_eq!(resolved.sql_max_chunks, 5);
        assert_eq!(resolved.sql_min_poll_interval_ms, 500);

        let base = DbtNovaConfig {
            sql_max_row_limit: 0,
            deploy_file: path.display().to_string(),
            ..base_config()
        };
        let resolved = resolve_deploy_config(base).expect("resolved");
        assert_eq!(resolved.sql_max_row_limit, 10_000);
    }

    #[test]
    fn zero_scope_caps_inherit_the_process_cap() {
        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
default_scope: dev
scopes:
  - manifest_id: dev
    manifest:
      path: ./a.json
    sql:
      max_row_limit: 0
      max_byte_limit: 0
      max_chunks: 0
      max_poll_seconds: 0
",
        );
        let base = DbtNovaConfig {
            sql_max_row_limit: 250,
            sql_max_byte_limit: 4_000_000,
            sql_max_chunks: 7,
            sql_max_poll_seconds: 120,
            deploy_file: path.display().to_string(),
            ..base_config()
        };
        let resolved = resolve_deploy_config(base).expect("resolved");
        // A scope value of 0 inherits the process cap; it must not turn a
        // configured cap into an unlimited one.
        assert_eq!(resolved.sql_max_row_limit, 250);
        assert_eq!(resolved.sql_max_byte_limit, 4_000_000);
        assert_eq!(resolved.sql_max_chunks, 7);
        assert_eq!(resolved.sql_max_poll_seconds, 120);
    }

    #[test]
    fn preserves_unlimited_residency_for_multi_scope_plans() {
        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
default_scope: dev
scopes:
  - manifest_id: dev
    manifest:
      path: ./a.json
  - manifest_id: prod
    manifest:
      path: ./b.json
",
        );
        let base = DbtNovaConfig {
            scope_max_resident: 0,
            ..base_config()
        };
        let plan = DeployPlan::load(&path, &base, None).expect("plan");
        assert_eq!(plan.scope_max_resident, 0);
    }

    #[test]
    fn rejects_invalid_surface_names_and_per_scope_concurrency_fields() {
        let (_dir, path) = write_deploy(
            r#"
schema: nova.deploy/v1
scopes:
  - manifest_id: dev
    manifest:
      path: ./a.json
surfaces:
  - name: hosted/eu
    scopes: ["*"]
"#,
        );
        let error = DeployPlan::load(&path, &base_config(), None).expect_err("surface name");
        assert!(error.to_string().contains("invalid surface name"));

        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
scopes:
  - manifest_id: dev
    manifest:
      path: ./a.json
    sql:
      max_concurrent: 5
",
        );
        let error = DeployPlan::load(&path, &base_config(), None).expect_err("concurrency field");
        assert!(error.to_string().contains("invalid deployment file"));
    }

    #[test]
    fn rejects_surface_scopes_that_do_not_exist() {
        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
scopes:
  - manifest_id: dev
    manifest:
      path: ./a.json
surfaces:
  - name: local
    scopes: [missing]
",
        );
        let error = DeployPlan::load(&path, &base_config(), None).expect_err("surface");
        assert!(error.to_string().contains("unknown manifest_id"));
    }

    #[test]
    fn validates_scope_sql_provider_against_provider_registry() {
        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
default_scope: dev
scopes:
  - manifest_id: dev
    manifest:
      path: ./a.json
    storage:
      instance_id: dev-instance
    sql:
      provider: postgres
  - manifest_id: prod
    manifest:
      path: ./b.json
    storage:
      instance_id: prod-instance
    sql:
      provider: oracle
",
        );
        let plan = DeployPlan::load(&path, &base_config(), None).expect("valid default scope plan");
        assert_eq!(plan.scopes["dev"].config.sql_provider, "postgres");
        let error = plan.scopes["prod"]
            .validation_error
            .as_deref()
            .expect("invalid non-default scope error");
        assert!(error.contains("Unknown SQL provider: oracle"), "{error}");
        for provider in crate::warehouse::available_sql_provider_names() {
            assert!(
                error.contains(provider),
                "missing provider '{provider}': {error}"
            );
        }
        assert!(error.contains("postgres"));

        let (_dir, path) = write_deploy(
            r"
schema: nova.deploy/v1
default_scope: dev
scopes:
  - manifest_id: dev
    manifest:
      path: ./a.json
    sql:
      provider: oracle
",
        );
        let error = DeployPlan::load(&path, &base_config(), None)
            .expect_err("invalid default scope provider must fail plan load");
        let message = error.to_string();
        assert!(
            message.contains("default scope 'dev' is invalid"),
            "{message}"
        );
        assert!(
            message.contains("Unknown SQL provider: oracle"),
            "{message}"
        );
        assert!(message.contains("postgres"), "{message}");
    }
}
