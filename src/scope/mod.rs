//! Lazy manifest-scope residency and scope-grant resolution.
//!
//! One process may configure several manifest scopes. Only a bounded number are
//! resident at a time. A request resolves to exactly one scope, loads it on
//! demand, and never sees another scope's metadata.

use std::collections::{BTreeMap, BTreeSet, HashMap};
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only_posture: Option<&'static str>,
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

impl ScopeView {
    /// Build a legacy single-scope view from the active runtime config.
    #[must_use]
    pub fn legacy_from_config(
        config: &crate::config::DbtNovaConfig,
        status: &'static str,
        last_error: Option<String>,
    ) -> Self {
        let source = manifest_source(config);
        Self {
            manifest_id: LEGACY_MANIFEST_ID.to_string(),
            status,
            resident: status == "resident",
            storage_instance_id: config.storage_instance_id.clone(),
            sql_provider: config.sql_provider.clone(),
            read_only_posture: read_only_posture(config),
            source_kind: crate::deploy::manifest_source_kind(source).to_string(),
            source_hint: crate::utils::sanitize_uri(source),
            last_error: last_error.map(|error| sanitize_scope_error(&error, source)),
            last_used_age_ms: (status == "resident").then_some(0),
        }
    }

    /// Restrict a view for a surface whose scope grants are not `["*"]`.
    pub fn redact_for_restricted_surface(&mut self) {
        let source_hint = self.source_hint.clone();
        if let Some(error) = self.last_error.take() {
            let mut sanitized = error;
            if !source_hint.is_empty() && source_hint != "<manifest>" {
                sanitized = sanitized.replace(&source_hint, "<manifest>");
            }
            sanitized = redact_path_tokens(&sanitized);
            self.last_error = Some(sanitize_scope_error(&sanitized, ""));
        }
        self.source_hint.clone_from(&self.source_kind);
    }
}

fn redact_path_tokens(message: &str) -> String {
    fn push_token(output: &mut String, token: &mut String) {
        if token.is_empty() {
            return;
        }
        let trimmed = token.trim_end_matches(':').trim_end_matches('.');
        let looks_like_path = trimmed.starts_with('/')
            || trimmed.starts_with("./")
            || trimmed.starts_with("../")
            || trimmed.contains("://")
            || trimmed.contains('\\')
            || (trimmed.contains('/') && trimmed.contains(".json"));
        if looks_like_path {
            output.push_str("<manifest>");
        } else {
            output.push_str(token);
        }
        token.clear();
    }

    let mut output = String::with_capacity(message.len());
    let mut token = String::new();
    for ch in message.chars() {
        if ch.is_whitespace()
            || matches!(
                ch,
                '\'' | '"' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '=' | '<' | '>'
            )
        {
            push_token(&mut output, &mut token);
            output.push(ch);
        } else {
            token.push(ch);
        }
    }
    push_token(&mut output, &mut token);
    output
}

fn manifest_source(config: &crate::config::DbtNovaConfig) -> &str {
    if config.manifest_uri.trim().is_empty() {
        config.manifest_path.as_str()
    } else {
        config.manifest_uri.as_str()
    }
}

fn read_only_posture(config: &crate::config::DbtNovaConfig) -> Option<&'static str> {
    crate::warehouse::resolve_sql_provider(config)
        .ok()
        .map(|provider| provider.read_only_capability(config).posture.as_str())
}

fn scope_view_from_plan(
    scope: &ScopePlan,
    status: &'static str,
    resident: bool,
    last_error: Option<String>,
    last_used_age_ms: Option<u128>,
) -> ScopeView {
    ScopeView {
        manifest_id: scope.manifest_id.clone(),
        status,
        resident,
        storage_instance_id: scope.config.storage_instance_id.clone(),
        sql_provider: scope.config.sql_provider.clone(),
        read_only_posture: read_only_posture(&scope.config),
        source_kind: scope.source_kind.to_string(),
        source_hint: scope.source_hint.clone(),
        last_error,
        last_used_age_ms,
    }
}

/// Build configured scope views for a one-shot CLI `list_manifests` call.
///
/// Only the active scope has been loaded by the one-shot process, so it is the
/// sole resident scope; invalid scopes keep their sanitized validation error.
#[must_use]
pub fn configured_scope_views(plan: &DeployPlan, active_manifest_id: &str) -> Vec<ScopeView> {
    plan.scopes
        .values()
        .map(|scope| {
            let (status, resident, last_error) = if let Some(error) = &scope.validation_error {
                (
                    "invalid",
                    false,
                    Some(sanitize_scope_error(error, &scope.source_raw)),
                )
            } else if scope.manifest_id == active_manifest_id {
                ("resident", true, None)
            } else {
                ("configured", false, None)
            };
            let last_used_age_ms = resident.then_some(0);
            scope_view_from_plan(scope, status, resident, last_error, last_used_age_ms)
        })
        .collect()
}

/// Shared payload shape for MCP and CLI `list_manifests`.
#[must_use]
pub fn list_manifests_payload(
    surface: &str,
    deployment_contract: bool,
    default_manifest_id: &str,
    process_default_manifest_id: Option<&str>,
    stats: &ScopeStats,
    scopes: &[ScopeView],
) -> serde_json::Value {
    json!({
        "surface": surface,
        "deployment_contract": deployment_contract,
        "default_manifest_id": default_manifest_id,
        "process_default_manifest_id": process_default_manifest_id,
        "scope_stats": stats,
        "scopes": scopes,
    })
}

/// Resolves manifest ids to loaded search handles.
pub struct ScopeManager {
    backend: Backend,
    max_resident: usize,
    idle_ttl: Duration,
    idle_ttl_secs: u64,
    deploy_file: Option<String>,
    default_manifest_id: String,
    pinned: BTreeSet<String>,
    failure_backoff: Duration,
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
            pinned: BTreeSet::from([LEGACY_MANIFEST_ID.to_string()]),
            failure_backoff: FAILURE_BACKOFF,
        }
    }

    /// Build a lazy multi-resident manager from a deployment plan.
    #[must_use]
    pub fn from_plan(plan: DeployPlan) -> Self {
        Self::from_plan_with_backoff(plan, FAILURE_BACKOFF)
    }

    /// Build a manager with an explicit failure backoff (tests).
    pub(crate) fn from_plan_with_backoff(plan: DeployPlan, failure_backoff: Duration) -> Self {
        let idle_ttl_secs = plan.scope_idle_ttl_secs;
        let mut pinned = BTreeSet::from([plan.default_scope.clone()]);
        for surface in &plan.surfaces {
            pinned.insert(surface.default_manifest_id.clone());
        }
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
            pinned,
            failure_backoff,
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

    /// Active runtime configuration without loading any manifest.
    ///
    /// # Errors
    /// Returns an error when a registry-backed manager has no default scope.
    pub async fn process_config(
        &self,
    ) -> std::result::Result<crate::config::DbtNovaConfig, DbtNovaError> {
        match &self.backend {
            Backend::Legacy(handle) => Ok(handle.config_snapshot().await),
            Backend::Registry(state) => state
                .scopes
                .get(&self.default_manifest_id)
                .map(|scope| scope.config.clone())
                .ok_or_else(|| {
                    DbtNovaError::ServerError(format!(
                        "default manifest scope '{}' is not configured",
                        self.default_manifest_id
                    ))
                }),
        }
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
        if failure.attempted_at.elapsed() < self.failure_backoff {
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
        // Wait without the load lock so concurrent waiters can share the
        // handle instead of serializing behind a completed load.
        let result = handle.wait_ready().await;

        let load_lock = self.load_lock(state, manifest_id).await;
        let _guard = load_lock.lock().await;

        let in_loading = state
            .loading
            .lock()
            .await
            .get(manifest_id)
            .is_some_and(|current| current.same_handle(&handle));
        let in_resident = state
            .resident
            .read()
            .await
            .get(manifest_id)
            .is_some_and(|resident| resident.handle.same_handle(&handle));

        match result {
            Ok(_) => {
                if in_resident {
                    return Ok(handle);
                }
                if !in_loading {
                    // A newer handle owns this scope. Keep this searcher usable
                    // for the waiting request but stop its refresh loop.
                    handle.shutdown();
                    return Ok(handle);
                }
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
                Ok(handle)
            }
            Err(error) => {
                let raw_source = state
                    .scopes
                    .get(manifest_id)
                    .map_or("", |scope| scope.source_raw.as_str());
                let message = sanitize_scope_error(&error.to_string(), raw_source);
                if in_resident {
                    // The resident handle is newer; do not disturb it.
                    return Err(manifest_load_failed(manifest_id, &message));
                }
                handle.shutdown();
                if in_loading {
                    state.loading.lock().await.remove(manifest_id);
                    state.failed.write().await.insert(
                        manifest_id.to_string(),
                        Failure {
                            message: message.clone(),
                            attempted_at: Instant::now(),
                        },
                    );
                }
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
                        && !self.pinned.contains(manifest_id.as_str())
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
            .filter(|(manifest_id, _)| {
                manifest_id.as_str() != keep && !self.pinned.contains(manifest_id.as_str())
            })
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
                let config = handle.config_snapshot().await;
                let status = handle.status().await;
                let (status_label, last_error) = match status {
                    ManifestStatus::Ready { .. } | ManifestStatus::Refreshing { .. } => {
                        ("resident", None)
                    }
                    ManifestStatus::Loading { .. } => ("loading", None),
                    ManifestStatus::Failed { error } => ("failed", Some(error)),
                };
                vec![ScopeView::legacy_from_config(
                    &config,
                    status_label,
                    last_error,
                )]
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
                        let last_error = scope
                            .validation_error
                            .as_ref()
                            .map(|error| sanitize_scope_error(error, &scope.source_raw))
                            .or_else(|| {
                                failure.map(|entry| {
                                    sanitize_scope_error(&entry.message, &scope.source_raw)
                                })
                            });
                        scope_view_from_plan(
                            scope,
                            status,
                            resident_entry.is_some(),
                            last_error,
                            resident_entry
                                .map(|entry| now.duration_since(entry.last_used).as_millis()),
                        )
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
    if !raw_source.is_empty() {
        let sanitized_source = crate::utils::sanitize_uri(raw_source);
        if !sanitized_source.is_empty()
            && sanitized_source != raw_source
            && sanitized_source != "<manifest>"
        {
            sanitized = sanitized.replace(&sanitized_source, "<manifest>");
        }
    }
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

    fn configure_scope(scope: &mut ScopePlan, temp: &tempfile::TempDir, name: &str) {
        scope.config.storage_dir = temp
            .path()
            .join(format!("{name}-storage"))
            .to_string_lossy()
            .to_string();
        scope.config.manifest_refresh_secs = 0;
        scope.config.search.enable_vector_search = false;
        scope.config.search.enable_sparse_search = false;
        scope.config.search.enable_reranker = false;
    }

    fn three_scope_plan(temp: &tempfile::TempDir) -> DeployPlan {
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/minimal.json");
        let manifest = manifest.to_string_lossy().to_string();
        let mut dev = scope_plan("dev", &manifest, "dev");
        configure_scope(&mut dev, temp, "dev");
        let mut prod = scope_plan("prod", &manifest, "prod");
        configure_scope(&mut prod, temp, "prod");
        let mut staging = scope_plan("staging", &manifest, "staging");
        configure_scope(&mut staging, temp, "staging");
        plan_with(vec![dev, prod, staging], 1)
    }

    fn three_scope_manager(temp: &tempfile::TempDir) -> (Arc<ScopeManager>, SurfacePolicy) {
        let manager = Arc::new(ScopeManager::from_plan(three_scope_plan(temp)));
        let surface = SurfacePolicy {
            name: "local".to_string(),
            scopes: crate::deploy::SurfaceScopes::All,
            default_manifest_id: "dev".to_string(),
            tool_profile: None,
        };
        (manager, surface)
    }

    fn resident_ids(views: &[ScopeView]) -> Vec<String> {
        views
            .iter()
            .filter(|view| view.resident)
            .map(|view| view.manifest_id.clone())
            .collect()
    }

    #[test]
    fn lazy_loads_and_evicts_scopes() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let (manager, surface) = three_scope_manager(&temp);
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            manager
                .acquire_for_surface(&surface, Some("dev"))
                .await
                .expect("dev loads");
            manager
                .acquire_for_surface(&surface, Some("prod"))
                .await
                .expect("prod loads");
            assert_eq!(resident_ids(&manager.views().await).len(), 2);

            manager
                .acquire_for_surface(&surface, Some("staging"))
                .await
                .expect("staging loads");
            let resident = resident_ids(&manager.views().await);
            assert!(resident.contains(&"dev".to_string()), "default is pinned");
            assert!(resident.contains(&"staging".to_string()));
            assert!(
                !resident.contains(&"prod".to_string()),
                "the LRU non-default scope is evicted"
            );

            manager
                .acquire_for_surface(&surface, Some("prod"))
                .await
                .expect("prod reloads");
            let resident = resident_ids(&manager.views().await);
            assert!(resident.contains(&"dev".to_string()));
            assert!(resident.contains(&"prod".to_string()));
            assert!(!resident.contains(&"staging".to_string()));
        });
    }

    #[test]
    fn preload_completes_residency_and_eviction_cancels_the_old_handle() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let (manager, surface) = three_scope_manager(&temp);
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

            let staging_handle = manager
                .preload_for_surface(&surface, Some("staging"))
                .await
                .expect("staging preload");
            staging_handle.wait_ready().await.expect("staging ready");
            tokio::time::sleep(Duration::from_millis(50)).await;

            assert!(!dev_handle.is_shutdown(), "the default scope is pinned");
            assert!(
                prod_handle.is_shutdown(),
                "eviction must cancel the old refresh loop"
            );
            let views = manager.views().await;
            let views_resident = resident_ids(&views);
            assert!(views_resident.contains(&"dev".to_string()));
            assert!(views_resident.contains(&"staging".to_string()));
        });
    }

    #[test]
    fn existing_handle_does_not_start_a_load() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let (manager, surface) = three_scope_manager(&temp);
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

            for _ in 0..5 {
                assert!(manager.existing_handle("staging").await.is_none());
            }
            let stats = manager.stats().await;
            assert_eq!(stats.loading_count, 0);
            assert_eq!(stats.resident_count, 2);
        });
    }

    #[test]
    fn concurrent_cold_loads_keep_the_resident_handle_refreshing() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let (manager, surface) = three_scope_manager(&temp);
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            manager
                .acquire_for_surface(&surface, Some("dev"))
                .await
                .expect("dev loads");
            let (first, second) = tokio::join!(
                manager.acquire_for_surface(&surface, Some("prod")),
                manager.acquire_for_surface(&surface, Some("prod")),
            );
            first.expect("first prod request");
            second.expect("second prod request");
            tokio::time::sleep(Duration::from_millis(50)).await;

            let handle = manager
                .existing_handle("prod")
                .await
                .expect("prod is resident");
            assert!(
                !handle.is_shutdown(),
                "a concurrent waiter must not stop the resident refresh loop"
            );
            assert_eq!(manager.stats().await.loading_count, 0);
        });
    }

    #[test]
    fn pins_the_plan_default_and_every_surface_default() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let mut plan = three_scope_plan(&temp);
        plan.surfaces = vec![SurfacePolicy {
            name: "local".to_string(),
            scopes: crate::deploy::SurfaceScopes::All,
            default_manifest_id: "prod".to_string(),
            tool_profile: None,
        }];
        let manager = Arc::new(ScopeManager::from_plan(plan));
        let surface = SurfacePolicy {
            name: "local".to_string(),
            scopes: crate::deploy::SurfaceScopes::All,
            default_manifest_id: "prod".to_string(),
            tool_profile: None,
        };
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            for id in ["dev", "prod", "staging"] {
                manager
                    .acquire_for_surface(&surface, Some(id))
                    .await
                    .expect("scope loads");
            }
            let resident = resident_ids(&manager.views().await);
            assert!(resident.contains(&"dev".to_string()), "plan default pinned");
            assert!(
                resident.contains(&"prod".to_string()),
                "surface default pinned"
            );
        });
    }

    #[test]
    fn preload_retries_a_failed_scope_after_backoff() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let missing = temp.path().join("missing-manifest.json");
        let mut broken = scope_plan("broken", &missing.to_string_lossy(), "broken");
        configure_scope(&mut broken, &temp, "broken");
        let mut plan = plan_with(vec![broken], 1);
        plan.surfaces = vec![SurfacePolicy {
            name: "local".to_string(),
            scopes: crate::deploy::SurfaceScopes::All,
            default_manifest_id: "broken".to_string(),
            tool_profile: None,
        }];
        let manager = Arc::new(ScopeManager::from_plan_with_backoff(plan, Duration::ZERO));
        let surface = SurfacePolicy {
            name: "local".to_string(),
            scopes: crate::deploy::SurfaceScopes::All,
            default_manifest_id: "broken".to_string(),
            tool_profile: None,
        };
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let first = manager
                .preload_for_surface(&surface, None)
                .await
                .expect("first preload");
            assert!(first.wait_ready().await.is_err(), "missing manifest fails");
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(
                manager
                    .views()
                    .await
                    .iter()
                    .find(|view| view.manifest_id == "broken")
                    .unwrap()
                    .status,
                "failed"
            );

            let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/minimal.json");
            std::fs::copy(fixture, &missing).expect("materialize manifest");

            let second = manager
                .preload_for_surface(&surface, None)
                .await
                .expect("retry preload");
            second.wait_ready().await.expect("retry succeeds");
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(
                manager
                    .views()
                    .await
                    .iter()
                    .find(|view| view.manifest_id == "broken")
                    .unwrap()
                    .status,
                "resident"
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

    #[test]
    fn legacy_views_populate_fields_from_active_config() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/minimal.json");
        let config = crate::config::DbtNovaConfig {
            manifest_path: manifest.display().to_string(),
            manifest_refresh_secs: 0,
            storage_dir: temp.path().join("storage").display().to_string(),
            storage_instance_id: "legacy-instance".to_string(),
            sql_provider: "postgres".to_string(),
            search: crate::config::SearchConfig {
                enable_vector_search: false,
                enable_sparse_search: false,
                enable_reranker: false,
                ..crate::config::SearchConfig::default()
            },
            ..crate::config::DbtNovaConfig::default()
        };
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        runtime.block_on(async {
            let handle = ManifestSearchHandle::spawn(config.clone());
            handle.wait_ready().await.expect("manifest loads");
            let manager = ScopeManager::legacy(handle);
            let views = manager.views().await;
            assert_eq!(views.len(), 1);
            let view = &views[0];
            assert_eq!(view.status, "resident");
            assert!(view.resident);
            assert_eq!(view.storage_instance_id, "legacy-instance");
            assert_eq!(view.sql_provider, "postgres");
            assert_eq!(view.read_only_posture, Some("enforced"));
            assert_eq!(view.source_kind, "file");
            assert_eq!(view.last_used_age_ms, Some(0));
            assert_eq!(
                view.source_hint,
                crate::utils::sanitize_uri(&config.manifest_path)
            );
        });
    }

    #[test]
    fn restricted_surface_view_redacts_source_hint_and_last_error_paths() {
        let mut view = ScopeView {
            manifest_id: "prod".to_string(),
            status: "failed",
            resident: false,
            storage_instance_id: "prod-storage".to_string(),
            sql_provider: "databricks".to_string(),
            read_only_posture: Some("declared"),
            source_kind: "file".to_string(),
            source_hint: "/srv/secret/manifests/prod.json".to_string(),
            last_error: Some(
                "failed to read /srv/secret/manifests/prod.json: permission denied".to_string(),
            ),
            last_used_age_ms: None,
        };
        view.redact_for_restricted_surface();
        assert_eq!(view.source_hint, "file");
        let error = view.last_error.as_deref().expect("last_error retained");
        assert!(!error.contains("/srv/secret"), "leaked path: {error}");
        assert!(error.contains("<manifest>"), "unexpected error: {error}");
    }
}
