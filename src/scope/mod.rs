//! Lazy manifest-scope residency and scope-grant resolution.
//!
//! One process may configure several manifest scopes. Only a bounded number are
//! resident at a time. A request resolves to exactly one scope, loads it on
//! demand, and never sees another scope's metadata.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::json;
use tokio::sync::{Mutex, RwLock};

use crate::deploy::{DeployPlan, ScopePlan, SurfacePolicy};
use crate::error::DbtNovaError;
use crate::manifest::search::{ManifestSearch, ManifestSearchHandle, ManifestStatus};

const LEGACY_MANIFEST_ID: &str = "default";
const FAILURE_BACKOFF: Duration = Duration::from_secs(30);

/// Read-only view of one configured scope, used by `list_manifests` and health.
#[derive(Debug, Clone, Serialize)]
pub struct ScopeView {
    pub manifest_id: String,
    pub status: &'static str,
    pub resident: bool,
    pub storage_instance_id: String,
    pub sql_provider: String,
    pub source_kind: String,
    pub source_hint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_age_ms: Option<u128>,
}

/// Summary of the residency pool.
#[derive(Debug, Clone, Serialize)]
pub struct ScopeStats {
    pub resident_count: usize,
    pub loading_count: usize,
    pub max_resident: usize,
    pub idle_ttl_secs: u64,
}

/// Resolves manifest ids to loaded search handles.
pub struct ScopeManager {
    backend: Backend,
    max_resident: usize,
    idle_ttl: Duration,
    idle_ttl_secs: u64,
    deploy_file: Option<String>,
    default_manifest_id: String,
}

enum Backend {
    Legacy(ManifestSearchHandle),
    Registry(Box<RegistryState>),
}

struct RegistryState {
    scopes: BTreeMap<String, ScopePlan>,
    resident: RwLock<HashMap<String, Resident>>,
    loading: Mutex<HashMap<String, ManifestSearchHandle>>,
    failed: RwLock<HashMap<String, Failure>>,
    load_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

struct Resident {
    handle: ManifestSearchHandle,
    last_used: Instant,
}

struct Failure {
    message: String,
    attempted_at: Instant,
}

impl ScopeManager {
    /// Single-scope legacy manager used by tests and env-only deployments.
    #[must_use]
    pub fn legacy(handle: ManifestSearchHandle) -> Self {
        Self {
            backend: Backend::Legacy(handle),
            max_resident: 1,
            idle_ttl: Duration::ZERO,
            idle_ttl_secs: 0,
            deploy_file: None,
            default_manifest_id: LEGACY_MANIFEST_ID.to_string(),
        }
    }

    /// Build a lazy multi-resident manager from a deployment plan.
    #[must_use]
    pub fn from_plan(plan: DeployPlan) -> Self {
        let idle_ttl_secs = plan.scope_idle_ttl_secs;
        Self {
            backend: Backend::Registry(Box::new(RegistryState {
                scopes: plan.scopes,
                resident: RwLock::new(HashMap::new()),
                loading: Mutex::new(HashMap::new()),
                failed: RwLock::new(HashMap::new()),
                load_locks: Mutex::new(HashMap::new()),
            })),
            max_resident: plan.scope_max_resident,
            idle_ttl: Duration::from_secs(idle_ttl_secs),
            idle_ttl_secs,
            deploy_file: Some(plan.deploy_file.display().to_string()),
            default_manifest_id: plan.default_scope,
        }
    }

    /// Configured manifest ids in stable order.
    #[must_use]
    pub fn manifest_ids(&self) -> Vec<String> {
        match &self.backend {
            Backend::Legacy(_) => vec![LEGACY_MANIFEST_ID.to_string()],
            Backend::Registry(state) => state.scopes.keys().cloned().collect(),
        }
    }

    /// Process default manifest id.
    #[must_use]
    pub fn default_manifest_id(&self) -> &str {
        &self.default_manifest_id
    }

    /// Deployment file backing this manager, when present.
    #[must_use]
    pub fn deploy_file(&self) -> Option<&str> {
        self.deploy_file.as_deref()
    }

    /// Whether the deployment contract controls manifest sources.
    #[must_use]
    pub fn is_deploy_controlled(&self) -> bool {
        self.deploy_file.is_some()
    }

    /// Residency pool summary.
    pub async fn stats(&self) -> ScopeStats {
        let (resident_count, loading_count) = match &self.backend {
            Backend::Legacy(_) => (1, 0),
            Backend::Registry(state) => (
                state.resident.read().await.len(),
                state.loading.lock().await.len(),
            ),
        };
        ScopeStats {
            resident_count,
            loading_count,
            max_resident: self.max_resident,
            idle_ttl_secs: self.idle_ttl_secs,
        }
    }

    /// Resolve a manifest id for a surface.
    ///
    /// # Errors
    /// Returns a structured `INVALID_PARAMS` error when the id is unknown, the
    /// surface does not grant it, or the scope cannot be loaded.
    pub async fn acquire_for_surface(
        &self,
        surface: &SurfacePolicy,
        manifest_id: Option<&str>,
    ) -> std::result::Result<Arc<ManifestSearch>, DbtNovaError> {
        let requested = manifest_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&surface.default_manifest_id);
        if !surface.allows(requested) {
            return Err(manifest_not_allowed_for_surface(
                requested,
                &surface.name,
                &surface.allowed_manifest_ids(&self.manifest_ids()),
            ));
        }
        self.acquire(requested).await
    }

    /// Resolve a handle for a surface without requiring a loaded searcher.
    ///
    /// # Errors
    /// Same as [`ScopeManager::acquire_for_surface`].
    pub async fn handle_for_surface(
        &self,
        surface: &SurfacePolicy,
        manifest_id: Option<&str>,
    ) -> std::result::Result<ManifestSearchHandle, DbtNovaError> {
        let requested = manifest_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&surface.default_manifest_id);
        if !surface.allows(requested) {
            return Err(manifest_not_allowed_for_surface(
                requested,
                &surface.name,
                &surface.allowed_manifest_ids(&self.manifest_ids()),
            ));
        }
        self.handle(requested).await
    }

    async fn acquire(
        &self,
        manifest_id: &str,
    ) -> std::result::Result<Arc<ManifestSearch>, DbtNovaError> {
        self.handle(manifest_id).await?.get().await
    }

    async fn handle(
        &self,
        manifest_id: &str,
    ) -> std::result::Result<ManifestSearchHandle, DbtNovaError> {
        match &self.backend {
            Backend::Legacy(handle) => {
                if manifest_id != LEGACY_MANIFEST_ID {
                    return Err(manifest_not_found(
                        manifest_id,
                        &[LEGACY_MANIFEST_ID.to_string()],
                    ));
                }
                Ok(handle.clone())
            }
            Backend::Registry(state) => self.registry_handle(state, manifest_id).await,
        }
    }

    async fn registry_handle(
        &self,
        state: &RegistryState,
        manifest_id: &str,
    ) -> std::result::Result<ManifestSearchHandle, DbtNovaError> {
        let scope = state.scopes.get(manifest_id).ok_or_else(|| {
            manifest_not_found(
                manifest_id,
                &state.scopes.keys().cloned().collect::<Vec<_>>(),
            )
        })?;
        if let Some(error) = &scope.validation_error {
            return Err(manifest_invalid(manifest_id, error));
        }

        self.evict_idle(state, manifest_id).await;

        if let Some(handle) = self.touch_resident(state, manifest_id).await {
            return Ok(handle);
        }
        if let Some(message) = self.cached_failure(state, manifest_id).await {
            return Err(manifest_load_failed(manifest_id, &message));
        }
        if let Some(handle) = self.loading_handle(state, manifest_id).await {
            return self.finish_load(state, manifest_id, handle).await;
        }

        let load_lock = self.load_lock(state, manifest_id).await;
        let guard = load_lock.lock().await;

        if let Some(handle) = self.touch_resident(state, manifest_id).await {
            return Ok(handle);
        }
        if let Some(handle) = self.loading_handle(state, manifest_id).await {
            drop(guard);
            return self.finish_load(state, manifest_id, handle).await;
        }
        if let Some(message) = self.cached_failure(state, manifest_id).await {
            return Err(manifest_load_failed(manifest_id, &message));
        }

        let handle = ManifestSearchHandle::spawn(scope.config.clone());
        state
            .loading
            .lock()
            .await
            .insert(manifest_id.to_string(), handle.clone());
        drop(guard);
        self.finish_load(state, manifest_id, handle).await
    }

    async fn loading_handle(
        &self,
        state: &RegistryState,
        manifest_id: &str,
    ) -> Option<ManifestSearchHandle> {
        state.loading.lock().await.get(manifest_id).cloned()
    }

    async fn cached_failure(&self, state: &RegistryState, manifest_id: &str) -> Option<String> {
        let failed = state.failed.read().await;
        let failure = failed.get(manifest_id)?;
        if failure.attempted_at.elapsed() < FAILURE_BACKOFF {
            return Some(failure.message.clone());
        }
        drop(failed);
        state.failed.write().await.remove(manifest_id);
        None
    }

    async fn finish_load(
        &self,
        state: &RegistryState,
        manifest_id: &str,
        handle: ManifestSearchHandle,
    ) -> std::result::Result<ManifestSearchHandle, DbtNovaError> {
        let load_lock = self.load_lock(state, manifest_id).await;
        let _guard = load_lock.lock().await;

        let is_current = state
            .loading
            .lock()
            .await
            .get(manifest_id)
            .is_some_and(|current| current.same_handle(&handle));

        match handle.wait_ready().await {
            Ok(_) => {
                if is_current {
                    let previous = state.resident.write().await.insert(
                        manifest_id.to_string(),
                        Resident {
                            handle: handle.clone(),
                            last_used: Instant::now(),
                        },
                    );
                    state.loading.lock().await.remove(manifest_id);
                    state.failed.write().await.remove(manifest_id);
                    if let Some(previous) = previous
                        && !previous.handle.same_handle(&handle)
                    {
                        previous.handle.shutdown();
                    }
                    self.evict_over_capacity(state, manifest_id).await;
                } else {
                    // A newer load owns this scope. Keep the searcher usable
                    // for the waiting request but stop the extra refresh loop.
                    handle.shutdown();
                }
                Ok(handle)
            }
            Err(error) => {
                if is_current {
                    state.loading.lock().await.remove(manifest_id);
                    handle.shutdown();
                    let raw_source = state
                        .scopes
                        .get(manifest_id)
                        .map_or("", |scope| scope.source_raw.as_str());
                    let message = sanitize_scope_error(&error.to_string(), raw_source);
                    state.failed.write().await.insert(
                        manifest_id.to_string(),
                        Failure {
                            message: message.clone(),
                            attempted_at: Instant::now(),
                        },
                    );
                    return Err(manifest_load_failed(manifest_id, &message));
                }
                handle.shutdown();
                let raw_source = state
                    .scopes
                    .get(manifest_id)
                    .map_or("", |scope| scope.source_raw.as_str());
                let message = sanitize_scope_error(&error.to_string(), raw_source);
                Err(manifest_load_failed(manifest_id, &message))
            }
        }
    }

    /// Start loading a scope without waiting for readiness.
    ///
    /// # Errors
    /// Returns an error when the scope is unknown, invalid, or not granted.
    pub async fn preload_for_surface(
        self: &Arc<Self>,
        surface: &SurfacePolicy,
        manifest_id: Option<&str>,
    ) -> std::result::Result<ManifestSearchHandle, DbtNovaError> {
        let requested = manifest_id
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&surface.default_manifest_id);
        if !surface.allows(requested) {
            return Err(manifest_not_allowed_for_surface(
                requested,
                &surface.name,
                &surface.allowed_manifest_ids(&self.manifest_ids()),
            ));
        }
        match &self.backend {
            Backend::Legacy(handle) => Ok(handle.clone()),
            Backend::Registry(state) => {
                let scope = state.scopes.get(requested).ok_or_else(|| {
                    manifest_not_found(requested, &state.scopes.keys().cloned().collect::<Vec<_>>())
                })?;
                if let Some(error) = &scope.validation_error {
                    return Err(manifest_invalid(requested, error));
                }
                if let Some(handle) = self.touch_resident(state, requested).await {
                    return Ok(handle);
                }
                if let Some(message) = self.cached_failure(state, requested).await {
                    return Err(manifest_load_failed(requested, &message));
                }
                let load_lock = self.load_lock(state, requested).await;
                let guard = load_lock.lock().await;
                if let Some(handle) = self.loading_handle(state, requested).await {
                    return Ok(handle);
                }
                if let Some(message) = self.cached_failure(state, requested).await {
                    return Err(manifest_load_failed(requested, &message));
                }
                let handle = ManifestSearchHandle::spawn(scope.config.clone());
                state
                    .loading
                    .lock()
                    .await
                    .insert(requested.to_string(), handle.clone());
                drop(guard);
                let manager = Arc::clone(self);
                let requested = requested.to_string();
                let completion = handle.clone();
                tokio::spawn(async move {
                    let _ = manager.complete_load(&requested, completion).await;
                });
                Ok(handle)
            }
        }
    }

    /// Return the resident or loading handle without starting a load.
    pub async fn existing_handle(&self, manifest_id: &str) -> Option<ManifestSearchHandle> {
        match &self.backend {
            Backend::Legacy(handle) => (manifest_id == LEGACY_MANIFEST_ID).then(|| handle.clone()),
            Backend::Registry(state) => {
                if let Some(entry) = state.resident.read().await.get(manifest_id) {
                    return Some(entry.handle.clone());
                }
                state.loading.lock().await.get(manifest_id).cloned()
            }
        }
    }

    async fn complete_load(
        &self,
        manifest_id: &str,
        handle: ManifestSearchHandle,
    ) -> std::result::Result<(), DbtNovaError> {
        match &self.backend {
            Backend::Registry(state) => {
                let _ = self.finish_load(state, manifest_id, handle).await;
                Ok(())
            }
            Backend::Legacy(_) => Ok(()),
        }
    }

    async fn touch_resident(
        &self,
        state: &RegistryState,
        manifest_id: &str,
    ) -> Option<ManifestSearchHandle> {
        let mut resident = state.resident.write().await;
        let entry = resident.get_mut(manifest_id)?;
        entry.last_used = Instant::now();
        Some(entry.handle.clone())
    }

    async fn load_lock(&self, state: &RegistryState, manifest_id: &str) -> Arc<Mutex<()>> {
        let mut locks = state.load_locks.lock().await;
        Arc::clone(
            locks
                .entry(manifest_id.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    async fn evict_idle(&self, state: &RegistryState, keep: &str) {
        if self.idle_ttl.is_zero() {
            return;
        }
        let now = Instant::now();
        let expired = {
            let resident = state.resident.read().await;
            resident
                .iter()
                .filter(|(manifest_id, entry)| {
                    manifest_id.as_str() != keep
                        && now.duration_since(entry.last_used) >= self.idle_ttl
                })
                .map(|(manifest_id, _)| manifest_id.clone())
                .collect::<Vec<_>>()
        };
        if expired.is_empty() {
            return;
        }
        let mut resident = state.resident.write().await;
        for manifest_id in expired {
            if let Some(entry) = resident.remove(&manifest_id) {
                entry.handle.shutdown();
            }
        }
    }

    async fn evict_over_capacity(&self, state: &RegistryState, keep: &str) {
        if self.max_resident == 0 {
            return;
        }
        let mut resident = state.resident.write().await;
        if resident.len() <= self.max_resident {
            return;
        }
        let mut candidates = resident
            .iter()
            .filter(|(manifest_id, _)| manifest_id.as_str() != keep)
            .map(|(manifest_id, entry)| (manifest_id.clone(), entry.last_used))
            .collect::<Vec<_>>();
        candidates.sort_by_key(|(_, last_used)| *last_used);
        for (manifest_id, _) in candidates {
            if resident.len() <= self.max_resident {
                break;
            }
            if let Some(entry) = resident.remove(&manifest_id) {
                entry.handle.shutdown();
            }
        }
    }

    /// Snapshot every configured scope for discovery and health.
    pub async fn views(&self) -> Vec<ScopeView> {
        match &self.backend {
            Backend::Legacy(handle) => {
                let status = handle.status().await;
                let (status_label, last_error) = match status {
                    ManifestStatus::Ready { .. } | ManifestStatus::Refreshing { .. } => {
                        ("resident", None)
                    }
                    ManifestStatus::Loading { .. } => ("loading", None),
                    ManifestStatus::Failed { error } => ("failed", Some(error)),
                };
                vec![ScopeView {
                    manifest_id: LEGACY_MANIFEST_ID.to_string(),
                    status: status_label,
                    resident: status_label == "resident",
                    storage_instance_id: String::new(),
                    sql_provider: String::new(),
                    source_kind: "legacy".to_string(),
                    source_hint: "<process environment>".to_string(),
                    last_error,
                    last_used_age_ms: None,
                }]
            }
            Backend::Registry(state) => {
                let resident = state.resident.read().await;
                let loading = state.loading.lock().await;
                let failed = state.failed.read().await;
                let now = Instant::now();
                state
                    .scopes
                    .values()
                    .map(|scope| {
                        let resident_entry = resident.get(&scope.manifest_id);
                        let failure = failed.get(&scope.manifest_id);
                        let status = if scope.validation_error.is_some() {
                            "invalid"
                        } else if resident_entry.is_some() {
                            "resident"
                        } else if loading.contains_key(&scope.manifest_id) {
                            "loading"
                        } else if failure.is_some() {
                            "failed"
                        } else {
                            "configured"
                        };
                        ScopeView {
                            manifest_id: scope.manifest_id.clone(),
                            status,
                            resident: resident_entry.is_some(),
                            storage_instance_id: scope.config.storage_instance_id.clone(),
                            sql_provider: scope.config.sql_provider.clone(),
                            source_kind: scope.source_kind.to_string(),
                            source_hint: scope.source_hint.clone(),
                            last_error: scope
                                .validation_error
                                .clone()
                                .or_else(|| failure.map(|entry| entry.message.clone())),
                            last_used_age_ms: resident_entry
                                .map(|entry| now.duration_since(entry.last_used).as_millis()),
                        }
                    })
                    .collect()
            }
        }
    }
}

fn sanitize_scope_error(message: &str, raw_source: &str) -> String {
    let mut sanitized = if raw_source.is_empty() {
        message.to_string()
    } else {
        message.replace(raw_source, "<manifest>")
    };
    if sanitized.len() > 300 {
        let mut end = 300;
        while !sanitized.is_char_boundary(end) {
            end -= 1;
        }
        sanitized.truncate(end);
        sanitized.push_str("...");
    }
    sanitized
}

/// Structured unknown-scope error.
#[must_use]
pub fn manifest_not_found(requested: &str, available: &[String]) -> DbtNovaError {
    DbtNovaError::InvalidParamsDetailed {
        message: format!(
            "Manifest scope '{requested}' is not configured; available: {}",
            available.join(", ")
        ),
        details: json!({
            "reason": "manifest_not_found",
            "requested_manifest_id": requested,
            "available_manifest_ids": available,
        }),
    }
}

/// Structured surface-grant error.
#[must_use]
pub fn manifest_not_allowed_for_surface(
    requested: &str,
    surface: &str,
    allowed: &[String],
) -> DbtNovaError {
    DbtNovaError::InvalidParamsDetailed {
        message: format!(
            "Manifest scope '{requested}' is not allowed on surface '{surface}'; allowed: {}",
            allowed.join(", ")
        ),
        details: json!({
            "reason": "manifest_not_allowed_for_surface",
            "requested_manifest_id": requested,
            "surface": surface,
            "allowed_manifest_ids": allowed,
        }),
    }
}

fn manifest_invalid(requested: &str, error: &str) -> DbtNovaError {
    DbtNovaError::InvalidParamsDetailed {
        message: format!("Manifest scope '{requested}' is invalid: {error}"),
        details: json!({
            "reason": "manifest_invalid",
            "requested_manifest_id": requested,
        }),
    }
}

fn manifest_load_failed(requested: &str, error: &str) -> DbtNovaError {
    DbtNovaError::InvalidParamsDetailed {
        message: format!("Manifest scope '{requested}' failed to load: {error}"),
        details: json!({
            "reason": "manifest_load_failed",
            "requested_manifest_id": requested,
        }),
    }
}

impl Drop for ScopeManager {
    fn drop(&mut self) {
        match &self.backend {
            Backend::Legacy(handle) => handle.shutdown(),
            Backend::Registry(state) => {
                if let Ok(resident) = state.resident.try_read() {
                    for entry in resident.values() {
                        entry.handle.shutdown();
                    }
                }
                if let Ok(loading) = state.loading.try_lock() {
                    for handle in loading.values() {
                        handle.shutdown();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope_plan(id: &str, path: &str, storage: &str) -> ScopePlan {
        let config = crate::config::DbtNovaConfig {
            manifest_id: id.to_string(),
            manifest_path: path.to_string(),
            storage_instance_id: storage.to_string(),
            ..crate::config::DbtNovaConfig::default()
        };
        config.validate().expect("valid test config");
        ScopePlan {
            manifest_id: id.to_string(),
            config,
            explicit_storage_alias: true,
            source_kind: "file",
            source_hint: path.to_string(),
            source_raw: path.to_string(),
            validation_error: None,
        }
    }

    fn plan_with(scopes: Vec<ScopePlan>, max_resident: usize) -> DeployPlan {
        let mut map = BTreeMap::new();
        for scope in scopes {
            map.insert(scope.manifest_id.clone(), scope);
        }
        DeployPlan {
            deploy_file: std::path::PathBuf::from("/tmp/nova.deploy.yaml"),
            default_scope: "dev".to_string(),
            default_surface: "local".to_string(),
            scopes: map,
            surfaces: vec![SurfacePolicy::legacy()],
            scope_max_resident: max_resident,
            scope_idle_ttl_secs: 60,
        }
    }

    #[test]
    fn views_report_configured_scopes_without_loading_them() {
        let plan = plan_with(
            vec![
                scope_plan("dev", "/tmp/dev.json", "dev"),
                scope_plan("prod", "/tmp/prod.json", "prod"),
            ],
            1,
        );
        let manager = ScopeManager::from_plan(plan);
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let views = runtime.block_on(manager.views());
        assert_eq!(views.len(), 2);
        assert!(views.iter().all(|view| view.status == "configured"));
        assert!(views.iter().all(|view| !view.resident));
    }

    #[test]
    fn lazy_loads_and_evicts_scopes() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/minimal.json");
        let manifest = manifest.to_string_lossy().to_string();

        let mut dev = scope_plan("dev", &manifest, "dev");
        dev.config.storage_dir = temp
            .path()
            .join("dev-storage")
            .to_string_lossy()
            .to_string();
        dev.config.manifest_refresh_secs = 0;
        dev.config.search.enable_vector_search = false;
        dev.config.search.enable_sparse_search = false;
        dev.config.search.enable_reranker = false;
        let mut prod = scope_plan("prod", &manifest, "prod");
        prod.config.storage_dir = temp
            .path()
            .join("prod-storage")
            .to_string_lossy()
            .to_string();
        prod.config.manifest_refresh_secs = 0;
        prod.config.search.enable_vector_search = false;
        prod.config.search.enable_sparse_search = false;
        prod.config.search.enable_reranker = false;

        let manager = ScopeManager::from_plan(plan_with(vec![dev, prod], 1));
        let surface = SurfacePolicy {
            name: "local".to_string(),
            scopes: crate::deploy::SurfaceScopes::All,
            default_manifest_id: "dev".to_string(),
            tool_profile: None,
        };
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            manager
                .acquire_for_surface(&surface, Some("dev"))
                .await
                .expect("dev loads");
            let views = manager.views().await;
            assert_eq!(
                views
                    .iter()
                    .find(|view| view.manifest_id == "dev")
                    .unwrap()
                    .status,
                "resident"
            );

            manager
                .acquire_for_surface(&surface, Some("prod"))
                .await
                .expect("prod loads");
            let views = manager.views().await;
            let dev_view = views.iter().find(|view| view.manifest_id == "dev").unwrap();
            let prod_view = views
                .iter()
                .find(|view| view.manifest_id == "prod")
                .unwrap();
            assert!(!dev_view.resident, "max_resident=1 should evict dev");
            assert!(prod_view.resident);

            manager
                .acquire_for_surface(&surface, Some("dev"))
                .await
                .expect("dev reloads");
            let views = manager.views().await;
            assert!(
                views
                    .iter()
                    .find(|view| view.manifest_id == "dev")
                    .unwrap()
                    .resident,
                "dev should reload on demand"
            );
            assert!(
                !views
                    .iter()
                    .find(|view| view.manifest_id == "prod")
                    .unwrap()
                    .resident,
                "prod should be evicted again"
            );
        });
    }

    #[test]
    fn preload_completes_residency_and_eviction_cancels_the_old_handle() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/minimal.json");
        let manifest = manifest.to_string_lossy().to_string();

        let mut dev = scope_plan("dev", &manifest, "dev");
        dev.config.storage_dir = temp
            .path()
            .join("dev-storage")
            .to_string_lossy()
            .to_string();
        dev.config.manifest_refresh_secs = 0;
        dev.config.search.enable_vector_search = false;
        dev.config.search.enable_sparse_search = false;
        dev.config.search.enable_reranker = false;
        let mut prod = scope_plan("prod", &manifest, "prod");
        prod.config.storage_dir = temp
            .path()
            .join("prod-storage")
            .to_string_lossy()
            .to_string();
        prod.config.manifest_refresh_secs = 0;
        prod.config.search.enable_vector_search = false;
        prod.config.search.enable_sparse_search = false;
        prod.config.search.enable_reranker = false;

        let manager = Arc::new(ScopeManager::from_plan(plan_with(vec![dev, prod], 1)));
        let surface = SurfacePolicy {
            name: "local".to_string(),
            scopes: crate::deploy::SurfaceScopes::All,
            default_manifest_id: "dev".to_string(),
            tool_profile: None,
        };
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let dev_handle = manager
                .preload_for_surface(&surface, Some("dev"))
                .await
                .expect("dev preload");
            dev_handle.wait_ready().await.expect("dev ready");
            tokio::time::sleep(Duration::from_millis(50)).await;
            let views = manager.views().await;
            assert_eq!(
                views
                    .iter()
                    .find(|view| view.manifest_id == "dev")
                    .unwrap()
                    .status,
                "resident"
            );
            let stats = manager.stats().await;
            assert_eq!(stats.resident_count, 1);
            assert_eq!(stats.loading_count, 0);

            let prod_handle = manager
                .preload_for_surface(&surface, Some("prod"))
                .await
                .expect("prod preload");
            prod_handle.wait_ready().await.expect("prod ready");
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(
                dev_handle.is_shutdown(),
                "eviction must cancel the old refresh loop"
            );
            let views = manager.views().await;
            assert_eq!(
                views
                    .iter()
                    .find(|view| view.manifest_id == "prod")
                    .unwrap()
                    .status,
                "resident"
            );
        });
    }

    #[test]
    fn existing_handle_does_not_start_a_load() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/minimal.json");
        let manifest = manifest.to_string_lossy().to_string();

        let mut dev = scope_plan("dev", &manifest, "dev");
        dev.config.storage_dir = temp
            .path()
            .join("dev-storage")
            .to_string_lossy()
            .to_string();
        dev.config.manifest_refresh_secs = 0;
        dev.config.search.enable_vector_search = false;
        dev.config.search.enable_sparse_search = false;
        dev.config.search.enable_reranker = false;
        let mut prod = scope_plan("prod", &manifest, "prod");
        prod.config.storage_dir = temp
            .path()
            .join("prod-storage")
            .to_string_lossy()
            .to_string();
        prod.config.manifest_refresh_secs = 0;
        prod.config.search.enable_vector_search = false;
        prod.config.search.enable_sparse_search = false;
        prod.config.search.enable_reranker = false;

        let manager = Arc::new(ScopeManager::from_plan(plan_with(vec![dev, prod], 1)));
        let surface = SurfacePolicy {
            name: "local".to_string(),
            scopes: crate::deploy::SurfaceScopes::All,
            default_manifest_id: "dev".to_string(),
            tool_profile: None,
        };
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let dev_handle = manager
                .preload_for_surface(&surface, Some("dev"))
                .await
                .expect("dev preload");
            dev_handle.wait_ready().await.expect("dev ready");
            tokio::time::sleep(Duration::from_millis(50)).await;

            let prod_handle = manager
                .preload_for_surface(&surface, Some("prod"))
                .await
                .expect("prod preload");
            prod_handle.wait_ready().await.expect("prod ready");
            tokio::time::sleep(Duration::from_millis(50)).await;

            // Probe-style lookups must not reload the evicted dev scope.
            for _ in 0..5 {
                assert!(manager.existing_handle("dev").await.is_none());
            }
            let stats = manager.stats().await;
            assert_eq!(stats.loading_count, 0);
            assert_eq!(stats.resident_count, 1);
            let views = manager.views().await;
            assert!(
                views
                    .iter()
                    .find(|view| view.manifest_id == "prod")
                    .unwrap()
                    .resident
            );
        });
    }

    #[test]
    fn surface_grants_reject_unlisted_scopes() {
        let surface = SurfacePolicy {
            name: "hosted".to_string(),
            scopes: crate::deploy::SurfaceScopes::Ids(vec!["prod".to_string()]),
            default_manifest_id: "prod".to_string(),
            tool_profile: None,
        };
        assert!(surface.allows("prod"));
        assert!(!surface.allows("dev"));
    }
}
