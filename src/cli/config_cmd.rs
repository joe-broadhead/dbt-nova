use std::time::Instant;

use serde::Serialize;
use serde_json::Value as JsonValue;

use crate::cli::args::{ConfigShowArgs, ConfigValidateArgs};
use crate::cli::output::{CliEnvelope, error_envelope};
use crate::config::{
    ArtifactFetchPolicy, DbtNovaConfig, HostedAuthMode, RuntimePreset, ServerTransport,
};
use crate::error::{DbtNovaError, Result};
use crate::manifest::bootstrap::prepare_runtime_config;
use crate::params::{ConfigShowParams, ConfigValidateParams};
use crate::responses::SuccessResponse;
use crate::utils::sanitize_uri;

use super::{DispatchError, DispatchResult};

#[derive(Debug, Serialize)]
pub struct ConfigValidateData {
    pub valid: bool,
    pub runtime_preset: String,
    pub storage_instance_id: String,
    pub embedding_cache_dir: String,
    pub checklist: ConfigValidationChecklist,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deploy: Option<DeployValidation>,
}

#[derive(Debug, Serialize)]
pub struct DeployValidation {
    pub configured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub default_scope: String,
    pub default_surface: String,
    pub pinned_scopes: Vec<String>,
    pub scope_max_resident: usize,
    pub scopes: Vec<DeployScopeValidation>,
    pub surfaces: Vec<DeploySurfaceValidation>,
}

#[derive(Debug, Serialize)]
pub struct DeployScopeValidation {
    pub manifest_id: String,
    pub storage_instance_id: String,
    pub sql_provider: String,
    pub sql_max_row_limit: u64,
    pub sql_max_byte_limit: u64,
    pub sql_max_chunks: usize,
    pub source_kind: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DeploySurfaceValidation {
    pub name: String,
    pub default_manifest_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_profile: Option<String>,
    pub allowed_manifest_ids: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ConfigValidationChecklist {
    pub tool_profile: String,
    pub tool_allowlist: Vec<String>,
    pub tool_denylist: Vec<String>,
    pub exposed_tool_count: usize,
    pub tool_exposure: ToolExposureChecklist,
    pub logging: LoggingPosture,
    pub hosted_http: HostedHttpChecklist,
    pub hosted_auth: HostedAuthPosture,
    pub metrics: MetricsPosture,
    pub storage: StoragePosture,
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ToolExposureChecklist {
    pub execution: ExecutionToolExposure,
    pub operations: OperationalToolExposure,
}

#[derive(Debug, Serialize)]
pub struct ExecutionToolExposure {
    pub sql_execution_exposed: bool,
    pub recipe_execution_exposed: bool,
}

#[derive(Debug, Serialize)]
pub struct OperationalToolExposure {
    pub admin_tools_exposed: bool,
    pub write_tools_exposed: bool,
}

#[derive(Debug, Serialize)]
pub struct LoggingPosture {
    pub format: String,
    pub json_enabled: bool,
}

#[derive(Debug, Serialize)]
pub struct HostedHttpChecklist {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub non_loopback: bool,
    pub auth_proxy_acknowledged: bool,
}

#[derive(Debug, Serialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct HostedAuthPosture {
    pub mode: String,
    pub effective_mode: String,
    pub required: bool,
    pub non_off_modes_implemented: bool,
    pub proxy_identity_header_configured: bool,
    pub proxy_signature_header_configured: bool,
    pub proxy_secret_file_configured: bool,
    pub jwt_issuer_configured: bool,
    pub jwt_audience_configured: bool,
    pub jwt_jwks_url_configured: bool,
    pub jwt_algorithms_configured: bool,
}

#[derive(Debug, Serialize)]
pub struct MetricsPosture {
    pub health_tool_exposed: bool,
    pub prometheus_http_enabled: bool,
    pub prometheus_path: String,
    pub posture: String,
}

#[derive(Debug, Serialize)]
pub struct StoragePosture {
    pub access: StorageAccessPosture,
    pub artifacts: StorageArtifactPosture,
}

#[derive(Debug, Serialize)]
pub struct StorageAccessPosture {
    pub read_only: bool,
    pub local_writes_allowed: bool,
}

#[derive(Debug, Serialize)]
pub struct StorageArtifactPosture {
    pub remote_artifact_mode: bool,
    pub bootstrap_configured: bool,
    pub artifact_fetch_policy: ArtifactFetchPolicy,
}

/// Builds the shared MCP/CLI-tool response for config inspection.
///
/// # Errors
/// Returns an error when response serialization fails.
pub fn build_config_show_tool_response(
    active_config: &DbtNovaConfig,
    params: &ConfigShowParams,
) -> Result<JsonValue> {
    let config = if params.defaults {
        DbtNovaConfig::default()
    } else {
        active_config.clone()
    };
    let config = redacted_config_show_value(&config)?;
    serde_json::to_value(SuccessResponse::new(config, 1))
        .map_err(|error| DbtNovaError::ServerError(error.to_string()))
}

/// Builds the shared MCP/CLI-tool response for runtime config validation.
///
/// # Errors
/// Returns an error when configuration validation or response serialization fails.
pub fn build_config_validate_tool_response(
    active_config: &DbtNovaConfig,
    _params: &ConfigValidateParams,
) -> Result<JsonValue> {
    let deploy = build_deploy_validation(active_config);
    let config = validate_runtime_config(active_config.clone())?;
    let payload = build_config_validate_payload_with_deploy(&config, deploy);
    serde_json::to_value(SuccessResponse::new(payload, 1))
        .map_err(|error| DbtNovaError::ServerError(error.to_string()))
}

/// Runs the `config show` CLI command.
///
/// # Errors
/// Returns an error when rendering output fails.
pub fn run_show_command(args: &ConfigShowArgs) -> DispatchResult {
    let started = Instant::now();
    let config = config_for_show(args);
    let config = redacted_config_show_value(&config).map_err(|error| DispatchError {
        error,
        rendered: false,
    })?;

    if args.json {
        let envelope = CliEnvelope::success("config show", &config, started.elapsed().as_millis());
        let out = serde_json::to_string_pretty(&envelope).map_err(|error| DispatchError {
            error: DbtNovaError::ServerError(error.to_string()),
            rendered: false,
        })?;
        println!("{out}");
    } else {
        let out = serde_json::to_string_pretty(&config).map_err(|error| DispatchError {
            error: DbtNovaError::ServerError(error.to_string()),
            rendered: false,
        })?;
        println!("{out}");
    }

    Ok(())
}

/// Runs the `config validate` CLI command.
///
/// # Errors
/// Returns an error when configuration validation fails or output serialization fails.
pub fn run_validate_command(args: &ConfigValidateArgs) -> DispatchResult {
    let started = Instant::now();
    run_validate_command_with_config(args, DbtNovaConfig::from_env(), started)
}

fn run_validate_command_with_config(
    args: &ConfigValidateArgs,
    config: DbtNovaConfig,
    started: Instant,
) -> DispatchResult {
    let deploy = build_deploy_validation(&config);
    let config = validate_runtime_config(config)
        .map_err(|error| render_or_propagate_error(args, error, started.elapsed().as_millis()))?;
    let payload = build_config_validate_payload_with_deploy(&config, deploy);

    if args.json {
        let envelope =
            CliEnvelope::success("config validate", &payload, started.elapsed().as_millis());
        let out = serde_json::to_string_pretty(&envelope).map_err(|error| DispatchError {
            error: DbtNovaError::ServerError(error.to_string()),
            rendered: false,
        })?;
        println!("{out}");
    } else {
        if payload.valid {
            println!("config is valid");
        } else {
            println!("config is invalid");
        }
        println!("  runtime_preset: {}", payload.runtime_preset);
        println!("  storage_instance_id: {}", payload.storage_instance_id);
        println!("  embedding_cache_dir: {}", payload.embedding_cache_dir);
        println!("  tool_profile: {}", payload.checklist.tool_profile);
        println!(
            "  exposed_tool_count: {}",
            payload.checklist.exposed_tool_count
        );
        println!(
            "  sql_execution_exposed: {}",
            payload
                .checklist
                .tool_exposure
                .execution
                .sql_execution_exposed
        );
        println!(
            "  recipe_execution_exposed: {}",
            payload
                .checklist
                .tool_exposure
                .execution
                .recipe_execution_exposed
        );
        println!(
            "  admin_tools_exposed: {}",
            payload
                .checklist
                .tool_exposure
                .operations
                .admin_tools_exposed
        );
        println!(
            "  write_tools_exposed: {}",
            payload
                .checklist
                .tool_exposure
                .operations
                .write_tools_exposed
        );
        if payload.checklist.warnings.is_empty() {
            println!("  warnings: none");
        } else {
            println!("  warnings:");
            for warning in &payload.checklist.warnings {
                println!("    - {warning}");
            }
        }
        if let Some(deploy) = &payload.deploy {
            if let Some(error) = &deploy.error {
                println!("  deploy_error: {error}");
            }
            for scope in &deploy.scopes {
                if let Some(error) = &scope.error {
                    println!("  scope_error[{}]: {error}", scope.manifest_id);
                }
            }
        }
    }

    if !payload.valid {
        return Err(DispatchError {
            error: DbtNovaError::InvalidParams("configuration is invalid".to_string()),
            rendered: true,
        });
    }

    Ok(())
}

fn render_or_propagate_error(
    args: &ConfigValidateArgs,
    error: DbtNovaError,
    elapsed_ms: u128,
) -> DispatchError {
    if args.json {
        let envelope = error_envelope("config validate", &error, elapsed_ms);
        if let Ok(json) = serde_json::to_string_pretty(&envelope) {
            println!("{json}");
            return DispatchError {
                error,
                rendered: true,
            };
        }
    }
    DispatchError {
        error,
        rendered: false,
    }
}

fn config_for_show(args: &ConfigShowArgs) -> DbtNovaConfig {
    if args.defaults {
        DbtNovaConfig::default()
    } else {
        DbtNovaConfig::from_env()
    }
}

fn redacted_config_show_value(config: &DbtNovaConfig) -> Result<JsonValue> {
    let mut value = serde_json::to_value(config)
        .map_err(|error| DbtNovaError::ServerError(error.to_string()))?;
    redact_config_value(&mut value, None);
    Ok(value)
}

#[cfg(test)]
fn build_config_validate_payload(config: &DbtNovaConfig) -> ConfigValidateData {
    let deploy = build_deploy_validation(config);
    build_config_validate_payload_with_deploy(config, deploy)
}

fn build_config_validate_payload_with_deploy(
    config: &DbtNovaConfig,
    deploy: Option<DeployValidation>,
) -> ConfigValidateData {
    let valid = deploy.as_ref().is_none_or(|deploy| {
        deploy.error.is_none() && deploy.scopes.iter().all(|scope| scope.status == "ok")
    });
    ConfigValidateData {
        valid,
        runtime_preset: config.runtime_preset.as_str().to_string(),
        storage_instance_id: config.storage_instance_id.clone(),
        embedding_cache_dir: config.search.embedding_cache_dir.clone(),
        checklist: build_validation_checklist(config),
        deploy,
    }
}

fn build_deploy_validation(config: &DbtNovaConfig) -> Option<DeployValidation> {
    let configured = !config.deploy_file.trim().is_empty();
    match crate::deploy::load_deploy_plan_for_runtime_config(config) {
        Ok(Some(plan)) => {
            let all_ids = plan.manifest_ids();
            let mut pinned = std::collections::BTreeSet::from([plan.default_scope.clone()]);
            for surface in &plan.surfaces {
                pinned.insert(surface.default_manifest_id.clone());
            }
            let scopes: Vec<DeployScopeValidation> = plan
                .scopes
                .values()
                .map(|scope| {
                    let error = scope.validation_error.clone();
                    DeployScopeValidation {
                        manifest_id: scope.manifest_id.clone(),
                        storage_instance_id: scope.config.storage_instance_id.clone(),
                        sql_provider: scope.config.sql_provider.clone(),
                        sql_max_row_limit: scope.config.sql_max_row_limit,
                        sql_max_byte_limit: scope.config.sql_max_byte_limit,
                        sql_max_chunks: scope.config.sql_max_chunks,
                        source_kind: scope.source_kind.to_string(),
                        status: if error.is_some() {
                            "invalid".to_string()
                        } else {
                            "ok".to_string()
                        },
                        error,
                    }
                })
                .collect();
            let scope_errors: Vec<String> = scopes
                .iter()
                .filter_map(|scope| {
                    scope
                        .error
                        .as_ref()
                        .map(|error| format!("scope '{}': {error}", scope.manifest_id))
                })
                .collect();
            let error = (!scope_errors.is_empty())
                .then(|| format!("invalid deployment scope(s): {}", scope_errors.join("; ")));
            Some(DeployValidation {
                configured: true,
                error,
                default_scope: plan.default_scope.clone(),
                default_surface: plan.default_surface.clone(),
                pinned_scopes: pinned.into_iter().collect(),
                scope_max_resident: plan.scope_max_resident,
                scopes,
                surfaces: plan
                    .surfaces
                    .iter()
                    .map(|surface| DeploySurfaceValidation {
                        name: surface.name.clone(),
                        default_manifest_id: surface.default_manifest_id.clone(),
                        tool_profile: surface.tool_profile.clone(),
                        allowed_manifest_ids: surface.allowed_manifest_ids(&all_ids),
                    })
                    .collect(),
            })
        }
        Ok(None) => None,
        Err(error) => Some(DeployValidation {
            configured,
            error: Some(error.to_string()),
            default_scope: String::new(),
            default_surface: String::new(),
            pinned_scopes: Vec::new(),
            scope_max_resident: config.scope_max_resident,
            scopes: Vec::new(),
            surfaces: Vec::new(),
        }),
    }
}

fn build_validation_checklist(config: &DbtNovaConfig) -> ConfigValidationChecklist {
    let exposed_tools = config.resolved_mcp_tool_names();
    let tool_allowlist = config.parsed_tool_allowlist().unwrap_or_default();
    let tool_denylist = config.parsed_tool_denylist();
    let hosted_http = HostedHttpChecklist {
        enabled: config.server_transport == ServerTransport::StreamableHttp,
        host: config.http_host.clone(),
        port: config.http_port,
        path: config.http_path.clone(),
        non_loopback: config.http_transport_binds_non_loopback(),
        auth_proxy_acknowledged: config.http_expect_auth_proxy,
    };
    let hosted_auth = build_hosted_auth_posture(config);
    let prometheus_http_enabled =
        config.server_transport == ServerTransport::StreamableHttp && config.metrics_enabled;
    let metrics = MetricsPosture {
        health_tool_exposed: exposed_tools.contains("health"),
        prometheus_http_enabled,
        prometheus_path: "/metrics".to_string(),
        posture: metrics_posture_label(exposed_tools.contains("health"), prometheus_http_enabled),
    };
    let storage = StoragePosture {
        access: StorageAccessPosture {
            read_only: config.storage_read_only,
            local_writes_allowed: !config.storage_read_only,
        },
        artifacts: StorageArtifactPosture {
            remote_artifact_mode: config.remote_artifact_mode_enabled(),
            bootstrap_configured: !config.bootstrap_uri.trim().is_empty(),
            artifact_fetch_policy: config.artifact_fetch_policy,
        },
    };
    let warnings = validation_checklist_warnings(
        config.runtime_preset,
        &tool_denylist,
        hosted_http.non_loopback,
        &exposed_tools,
    );

    ConfigValidationChecklist {
        tool_profile: config.tool_profile.clone(),
        tool_allowlist,
        tool_denylist,
        exposed_tool_count: exposed_tools.len(),
        tool_exposure: ToolExposureChecklist {
            execution: ExecutionToolExposure {
                sql_execution_exposed: exposed_tools.contains("execute_sql"),
                recipe_execution_exposed: exposed_tools.contains("run_recipe"),
            },
            operations: OperationalToolExposure {
                admin_tools_exposed: contains_any(
                    &exposed_tools,
                    &[
                        "reload_manifest",
                        "warm_manifest",
                        "show_config",
                        "validate_config",
                        "inspect_storage",
                        "prune_storage",
                        "cleanup_storage",
                    ],
                ),
                write_tools_exposed: contains_any(
                    &exposed_tools,
                    &[
                        "run_recipe",
                        "reload_manifest",
                        "warm_manifest",
                        "init_eval_suite",
                        "run_eval",
                        "run_agent_eval",
                        "summarize_tool_trace",
                        "redact_tool_trace",
                        "replay_tool_trace",
                        "prune_storage",
                        "cleanup_storage",
                    ],
                ),
            },
        },
        logging: LoggingPosture {
            format: config.log_format.as_str().to_string(),
            json_enabled: config.log_format == crate::logging::LogFormat::Json,
        },
        hosted_http,
        hosted_auth,
        metrics,
        storage,
        warnings,
    }
}

fn build_hosted_auth_posture(config: &DbtNovaConfig) -> HostedAuthPosture {
    let non_off_mode_implemented = matches!(
        config.hosted_auth.mode,
        HostedAuthMode::ProxySignedHeaders | HostedAuthMode::Jwt
    );
    let effective_mode = if non_off_mode_implemented {
        config.hosted_auth.mode.as_str()
    } else {
        HostedAuthMode::Off.as_str()
    };
    HostedAuthPosture {
        mode: config.hosted_auth.mode.as_str().to_string(),
        effective_mode: effective_mode.to_string(),
        required: config.hosted_auth.required,
        non_off_modes_implemented: non_off_mode_implemented,
        proxy_identity_header_configured: !config
            .hosted_auth
            .proxy_identity_header
            .trim()
            .is_empty(),
        proxy_signature_header_configured: !config
            .hosted_auth
            .proxy_signature_header
            .trim()
            .is_empty(),
        proxy_secret_file_configured: !config
            .hosted_auth
            .proxy_identity_secret_file
            .trim()
            .is_empty(),
        jwt_issuer_configured: !config.hosted_auth.jwt_issuer.trim().is_empty(),
        jwt_audience_configured: !config.hosted_auth.jwt_audience.trim().is_empty(),
        jwt_jwks_url_configured: !config.hosted_auth.jwt_jwks_url.trim().is_empty(),
        jwt_algorithms_configured: !config.hosted_auth.jwt_algorithms.is_empty(),
    }
}

fn validation_checklist_warnings(
    runtime_preset: RuntimePreset,
    tool_denylist: &[String],
    non_loopback_http: bool,
    exposed_tools: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    let mut warnings = Vec::new();
    if matches!(
        runtime_preset,
        RuntimePreset::HostedDiscovery | RuntimePreset::HostedSqlTrusted
    ) && non_loopback_http
        && tool_denylist.is_empty()
    {
        warnings.push(
            "hosted preset is bound to a non-loopback address with an empty tool denylist; confirm an outer policy intentionally exposes execution/admin surfaces"
                .to_string(),
        );
    }
    if runtime_preset == RuntimePreset::HostedDiscovery && exposed_tools.contains("execute_sql") {
        warnings.push(
            "hosted-discovery currently exposes execute_sql after overrides; keep SQL hidden unless this deployment is intentionally trusted"
                .to_string(),
        );
    }
    if runtime_preset == RuntimePreset::HostedSqlTrusted && !exposed_tools.contains("execute_sql") {
        warnings.push(
            "hosted-sql-trusted does not expose execute_sql after overrides; agents will have discovery-only SQL posture"
                .to_string(),
        );
    }
    warnings
}

fn contains_any(values: &std::collections::BTreeSet<String>, needles: &[&str]) -> bool {
    needles.iter().any(|needle| values.contains(*needle))
}

fn metrics_posture_label(health_tool_exposed: bool, prometheus_http_enabled: bool) -> String {
    match (health_tool_exposed, prometheus_http_enabled) {
        (true, true) => "health_tool_and_prometheus_http".to_string(),
        (true, false) => "health_tool_only".to_string(),
        (false, true) => "prometheus_http_only".to_string(),
        (false, false) => "not_exposed".to_string(),
    }
}

fn redact_config_value(value: &mut JsonValue, key: Option<&str>) {
    match value {
        JsonValue::String(raw) => {
            if key.is_some_and(is_sensitive_config_key) && !raw.trim().is_empty() {
                *raw = "[REDACTED]".to_string();
            } else if key.is_some_and(is_location_config_key) {
                *raw = sanitize_uri(raw);
            }
        }
        JsonValue::Array(values) => {
            for value in values {
                redact_config_value(value, key);
            }
        }
        JsonValue::Object(map) => {
            for (child_key, child_value) in map {
                redact_config_value(child_value, Some(child_key));
            }
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) => {}
    }
}

fn is_sensitive_config_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "token",
        "secret",
        "password",
        "passwd",
        "pwd",
        "credential",
        "authorization",
        "private_key",
        "api_key",
        "apikey",
    ]
    .iter()
    .any(|sensitive| key.contains(sensitive))
}

fn is_location_config_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key.contains("uri")
        || key.contains("path")
        || key.contains("dir")
        || key.contains("url")
        || key == "source"
        || key.ends_with("_source")
}

fn validate_runtime_config(mut config: DbtNovaConfig) -> crate::error::Result<DbtNovaConfig> {
    let _bootstrap_resolution = prepare_runtime_config(&mut config)?;
    // Mirror runtime storage-path safety checks used by manifest-loading paths so
    // `config validate` cannot report success for values that would fail later.
    let _ = config.manifest_cache_dir()?;
    let _ = config.storage_base_dir()?;
    let _ = config.storage_instance_root_dir()?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{
        build_config_show_tool_response, build_config_validate_payload,
        build_config_validate_tool_response, config_for_show, run_validate_command_with_config,
        validate_runtime_config,
    };
    use crate::cli::args::{ConfigShowArgs, ConfigValidateArgs};
    use crate::config::{
        DbtNovaConfig, HostedAuthConfig, HostedAuthMode, RuntimePreset, ServerTransport,
    };
    use crate::params::{ConfigShowParams, ConfigValidateParams};
    use tempfile::TempDir;

    #[test]
    fn config_show_defaults_matches_struct_default() {
        let args = ConfigShowArgs {
            defaults: true,
            json: false,
        };
        let config = config_for_show(&args);
        assert_eq!(config.manifest_path, DbtNovaConfig::default().manifest_path);
        assert_eq!(
            config.search.embedding_model,
            DbtNovaConfig::default().search.embedding_model
        );
    }

    #[test]
    fn validate_runtime_config_populates_runtime_fields() {
        let config =
            validate_runtime_config(DbtNovaConfig::default()).expect("validation should pass");
        assert_ne!(config.storage_instance_id, "");
        assert_ne!(config.search.embedding_cache_dir, "");
    }

    #[test]
    fn config_show_tool_response_defaults_match_cli_defaults() {
        let active_config = DbtNovaConfig {
            manifest_path: "custom-manifest.json".to_string(),
            ..DbtNovaConfig::default()
        };
        let response =
            build_config_show_tool_response(&active_config, &ConfigShowParams { defaults: true })
                .expect("config show response");

        assert_eq!(response["success"], serde_json::json!(true));
        assert_eq!(
            response["data"]["manifest_path"],
            serde_json::json!(DbtNovaConfig::default().manifest_path)
        );
    }

    #[test]
    fn config_show_response_redacts_secret_bearing_locations() {
        let active_config = DbtNovaConfig {
            manifest_path: "/tmp/token/raw-manifest/manifest.json".to_string(),
            manifest_uri: "https://user:pass@example.com/manifest.json?token=raw-token".to_string(),
            storage_artifact_uri:
                "s3://bucket/path/secret/raw-storage/storage.tar.gz?X-Amz-Signature=raw-signature"
                    .to_string(),
            metadata_artifact_uri:
                "https://example.com/metadata.json?access_token=raw-access-token".to_string(),
            models_artifact_uri: "gs://bucket/password/raw-models/models.tar.gz".to_string(),
            bootstrap_uri: "https://example.com/bootstrap.json?api_key=raw-api-key".to_string(),
            search: crate::config::SearchConfig {
                embedding_cache_dir: "/tmp/password/raw-cache/models".to_string(),
                ..crate::config::SearchConfig::default()
            },
            ..DbtNovaConfig::default()
        };

        let response =
            build_config_show_tool_response(&active_config, &ConfigShowParams { defaults: false })
                .expect("config show response");
        let serialized = response.to_string();

        assert!(!serialized.contains("raw-token"));
        assert!(!serialized.contains("raw-signature"));
        assert!(!serialized.contains("raw-access-token"));
        assert!(!serialized.contains("raw-api-key"));
        assert!(!serialized.contains("raw-cache"));
        assert!(!serialized.contains("user:pass"));
        assert!(serialized.contains("[REDACTED]"));
        assert_eq!(
            response["data"]["manifest_uri"],
            serde_json::json!("https://[REDACTED]@example.com/manifest.json?[REDACTED]")
        );
    }

    #[test]
    fn config_redaction_masks_future_sensitive_keys() {
        let mut value = serde_json::json!({
            "credentials": {
                "api_token": "raw-token",
                "safe": "orders"
            },
            "artifact_uri": "https://example.com/artifact.tar.gz?sig=raw-signature"
        });

        super::redact_config_value(&mut value, None);

        assert_eq!(
            value["credentials"]["api_token"],
            serde_json::json!("[REDACTED]")
        );
        assert_eq!(value["credentials"]["safe"], serde_json::json!("orders"));
        assert_eq!(
            value["artifact_uri"],
            serde_json::json!("https://example.com/artifact.tar.gz?[REDACTED]")
        );
        assert!(!value.to_string().contains("raw-token"));
        assert!(!value.to_string().contains("raw-signature"));
    }

    #[test]
    fn config_redaction_preserves_empty_sensitive_values() {
        let mut value = serde_json::json!({
            "proxy_identity_secret_file": "",
            "api_token": "raw-token"
        });

        super::redact_config_value(&mut value, None);

        assert_eq!(value["proxy_identity_secret_file"], serde_json::json!(""));
        assert_eq!(value["api_token"], serde_json::json!("[REDACTED]"));
    }

    #[test]
    fn config_show_response_redacts_hosted_auth_secrets_and_urls() {
        let active_config = DbtNovaConfig {
            hosted_auth: HostedAuthConfig {
                mode: HostedAuthMode::Jwt,
                required: true,
                proxy_identity_secret_file: "/run/secrets/raw-proxy-secret".to_string(),
                jwt_jwks_url:
                    "https://user:pass@issuer.example/.well-known/jwks.json?token=raw-token"
                        .to_string(),
                jwt_algorithms: vec!["RS256".to_string()],
                ..HostedAuthConfig::default()
            },
            ..DbtNovaConfig::default()
        };

        let response =
            build_config_show_tool_response(&active_config, &ConfigShowParams { defaults: false })
                .expect("config show response");
        let serialized = response.to_string();

        assert!(!serialized.contains("raw-proxy-secret"));
        assert!(!serialized.contains("raw-token"));
        assert!(!serialized.contains("user:pass"));
        assert_eq!(
            response["data"]["hosted_auth"]["proxy_identity_secret_file"],
            serde_json::json!("[REDACTED]")
        );
        assert_eq!(
            response["data"]["hosted_auth"]["jwt_jwks_url"],
            serde_json::json!("https://[REDACTED]@issuer.example/.well-known/jwks.json?[REDACTED]")
        );
    }

    #[test]
    fn config_validate_tool_response_matches_cli_payload() {
        let response = build_config_validate_tool_response(
            &DbtNovaConfig::default(),
            &ConfigValidateParams::default(),
        )
        .expect("config validate response");

        assert_eq!(response["success"], serde_json::json!(true));
        assert_eq!(response["data"]["valid"], serde_json::json!(true));
        assert_eq!(
            response["data"]["runtime_preset"],
            serde_json::json!("local-dev")
        );
        assert!(response["data"]["storage_instance_id"].is_string());
        assert!(response["data"]["embedding_cache_dir"].is_string());
        assert_eq!(
            response["data"]["checklist"]["tool_profile"],
            serde_json::json!("agent")
        );
        assert!(response["data"]["checklist"]["tool_denylist"].is_array());
        assert!(response["data"]["checklist"]["hosted_http"]["enabled"].is_boolean());
        assert_eq!(
            response["data"]["checklist"]["logging"]["format"],
            serde_json::json!("human")
        );
        assert_eq!(
            response["data"]["checklist"]["logging"]["json_enabled"],
            serde_json::json!(false)
        );
        assert_eq!(
            response["data"]["checklist"]["hosted_auth"]["mode"],
            serde_json::json!("off")
        );
        assert_eq!(
            response["data"]["checklist"]["hosted_auth"]["effective_mode"],
            serde_json::json!("off")
        );
        assert_eq!(
            response["data"]["checklist"]["hosted_auth"]["non_off_modes_implemented"],
            serde_json::json!(false)
        );
        assert_eq!(
            response["data"]["checklist"]["hosted_auth"]["proxy_secret_file_configured"],
            serde_json::json!(false)
        );
        assert!(response["data"]["checklist"]["metrics"]["posture"].is_string());
        assert_eq!(
            response["data"]["checklist"]["metrics"]["prometheus_http_enabled"],
            serde_json::json!(false)
        );
        assert_eq!(
            response["data"]["checklist"]["metrics"]["prometheus_path"],
            serde_json::json!("/metrics")
        );
        assert!(
            response["data"]["checklist"]["storage"]["access"]["local_writes_allowed"].is_boolean()
        );
    }

    #[test]
    fn config_validate_reports_proxy_signed_headers_as_effective_auth_mode() {
        let config = DbtNovaConfig {
            hosted_auth: HostedAuthConfig {
                mode: HostedAuthMode::ProxySignedHeaders,
                required: true,
                proxy_identity_header: "X-Nova-Identity".to_string(),
                proxy_signature_header: "X-Nova-Signature".to_string(),
                proxy_identity_secret_file: "/run/secrets/nova-proxy-key".to_string(),
                ..HostedAuthConfig::default()
            },
            ..DbtNovaConfig::default()
        };

        let response =
            build_config_validate_tool_response(&config, &ConfigValidateParams::default())
                .expect("config validate response");

        assert_eq!(
            response["data"]["checklist"]["hosted_auth"]["mode"],
            serde_json::json!("proxy_signed_headers")
        );
        assert_eq!(
            response["data"]["checklist"]["hosted_auth"]["effective_mode"],
            serde_json::json!("proxy_signed_headers")
        );
        assert_eq!(
            response["data"]["checklist"]["hosted_auth"]["non_off_modes_implemented"],
            serde_json::json!(true)
        );
        assert_eq!(
            response["data"]["checklist"]["hosted_auth"]["proxy_secret_file_configured"],
            serde_json::json!(true)
        );
    }

    #[test]
    fn config_validate_reports_jwt_as_effective_auth_mode() {
        let config = DbtNovaConfig {
            hosted_auth: HostedAuthConfig {
                mode: HostedAuthMode::Jwt,
                required: true,
                jwt_issuer: "https://issuer.example".to_string(),
                jwt_audience: "dbt-nova".to_string(),
                jwt_jwks_url: "https://issuer.example/.well-known/jwks.json".to_string(),
                jwt_algorithms: vec!["EdDSA".to_string()],
                ..HostedAuthConfig::default()
            },
            ..DbtNovaConfig::default()
        };

        let response =
            build_config_validate_tool_response(&config, &ConfigValidateParams::default())
                .expect("config validate response");

        assert_eq!(
            response["data"]["checklist"]["hosted_auth"]["mode"],
            serde_json::json!("jwt")
        );
        assert_eq!(
            response["data"]["checklist"]["hosted_auth"]["effective_mode"],
            serde_json::json!("jwt")
        );
        assert_eq!(
            response["data"]["checklist"]["hosted_auth"]["non_off_modes_implemented"],
            serde_json::json!(true)
        );
        assert_eq!(
            response["data"]["checklist"]["hosted_auth"]["jwt_jwks_url_configured"],
            serde_json::json!(true)
        );
    }

    #[test]
    fn config_validate_warns_for_hosted_preset_with_empty_non_loopback_denylist() {
        let config = DbtNovaConfig {
            runtime_preset: RuntimePreset::HostedDiscovery,
            server_transport: ServerTransport::StreamableHttp,
            http_host: "0.0.0.0".to_string(),
            http_expect_auth_proxy: true,
            tool_profile: "all".to_string(),
            tool_denylist: String::new(),
            ..DbtNovaConfig::default()
        };

        let response =
            build_config_validate_tool_response(&config, &ConfigValidateParams::default())
                .expect("config validate response");

        assert_eq!(response["success"], serde_json::json!(true));
        assert_eq!(
            response["data"]["checklist"]["hosted_http"]["non_loopback"],
            serde_json::json!(true)
        );
        assert_eq!(
            response["data"]["checklist"]["hosted_http"]["auth_proxy_acknowledged"],
            serde_json::json!(true)
        );
        assert_eq!(
            response["data"]["checklist"]["tool_exposure"]["execution"]["sql_execution_exposed"],
            serde_json::json!(true)
        );
        let warnings = response["data"]["checklist"]["warnings"]
            .as_array()
            .expect("warnings array");
        assert!(
            warnings.iter().any(|warning| warning
                .as_str()
                .unwrap_or_default()
                .contains("empty tool denylist")),
            "expected hosted empty-denylist warning: {warnings:#?}"
        );
    }

    #[test]
    fn validate_runtime_config_rejects_unsafe_storage_dir() {
        let config = DbtNovaConfig {
            storage_dir: "../unsafe".to_string(),
            ..DbtNovaConfig::default()
        };
        let err = validate_runtime_config(config).expect_err("unsafe storage_dir should fail");
        assert!(err.to_string().contains("storage directory"));
    }

    #[test]
    fn validate_runtime_config_rejects_unsafe_storage_instance_id() {
        let config = DbtNovaConfig {
            storage_instance_id: "unsafe/id".to_string(),
            ..DbtNovaConfig::default()
        };
        let err =
            validate_runtime_config(config).expect_err("unsafe storage_instance_id should fail");
        assert!(err.to_string().contains("storage instance id is unsafe"));
    }

    #[test]
    fn validate_runtime_config_accepts_bootstrap_only_inputs() {
        let temp_dir = TempDir::new().expect("temp dir");
        let bootstrap_path = temp_dir.path().join("nova-bootstrap.json");
        fs::write(
            &bootstrap_path,
            r#"{
  "contract_version":"v1",
  "profile":"prod",
  "storage_instance_id":"bootstrap-instance",
  "manifest_uri":"dbfs:/FileStore/manifests/prod/manifest.json",
  "storage_artifact_uri":"dbfs:/FileStore/nova/prod/storage.tar.gz",
  "metadata_artifact_uri":"dbfs:/FileStore/nova/prod/metadata.json",
  "manifest_hash":"abc123",
  "dbt_nova_version":"0.0.2",
  "build_timestamp":"2026-01-01T10:00:00Z"
}"#,
        )
        .expect("write bootstrap");

        let config = DbtNovaConfig {
            storage_dir: temp_dir
                .path()
                .join(".dbt-nova")
                .to_string_lossy()
                .to_string(),
            bootstrap_uri: format!("file://{}", bootstrap_path.display()),
            manifest_path: "manifest.json".to_string(),
            manifest_uri: String::new(),
            storage_instance_id: String::new(),
            storage_artifact_uri: String::new(),
            metadata_artifact_uri: String::new(),
            ..DbtNovaConfig::default()
        };

        let validated =
            validate_runtime_config(config).expect("bootstrap-only config should validate");
        assert_eq!(validated.storage_instance_id, "bootstrap-instance");
        assert_eq!(
            validated.storage_artifact_uri,
            "dbfs:/FileStore/nova/prod/storage.tar.gz"
        );
        assert_eq!(
            validated.metadata_artifact_uri,
            "dbfs:/FileStore/nova/prod/metadata.json"
        );
        assert_eq!(
            validated.manifest_uri,
            "dbfs:/FileStore/manifests/prod/manifest.json"
        );
    }

    #[test]
    fn config_validate_reports_deploy_scopes() {
        let temp = TempDir::new().expect("temp dir");
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/minimal.json");
        let deploy_path = temp.path().join("nova.deploy.yaml");
        fs::write(
            &deploy_path,
            format!(
                "schema: nova.deploy/v1\ndefault_scope: dev\nscopes:\n  - manifest_id: dev\n    manifest:\n      path: {}\n    storage:\n      instance_id: cfg-dev\n      dir: {}\n  - manifest_id: prod\n    manifest:\n      path: {}\n    storage:\n      instance_id: cfg-prod\n      dir: {}\nsurfaces:\n  - name: local\n    scopes: [\"*\"]\n",
                manifest.display(),
                temp.path().join("dev-storage").display(),
                manifest.display(),
                temp.path().join("prod-storage").display()
            ),
        )
        .expect("write deploy file");
        let config = DbtNovaConfig {
            deploy_file: deploy_path.display().to_string(),
            manifest_path: String::new(),
            ..DbtNovaConfig::default()
        };
        let payload = build_config_validate_payload(&config);
        let deploy = payload.deploy.expect("deploy validation");
        assert!(payload.valid);
        assert!(deploy.error.is_none());
        assert_eq!(deploy.scopes.len(), 2);
        assert_eq!(deploy.default_scope, "dev");
        assert_eq!(deploy.surfaces.len(), 1);
        assert!(
            deploy
                .scopes
                .iter()
                .all(|scope| scope.status == "ok" && scope.error.is_none())
        );
    }

    fn deploy_fixture(temp: &TempDir, scope_blocks: &str) -> String {
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/minimal.json");
        let deploy_path = temp.path().join("nova.deploy.yaml");
        let content =
            format!("schema: nova.deploy/v1\ndefault_scope: dev\nscopes:\n{scope_blocks}")
                .replace("__MANIFEST__", &manifest.display().to_string())
                .replace("__TEMP__", &temp.path().display().to_string());
        fs::write(&deploy_path, content).expect("write deploy file");
        deploy_path.display().to_string()
    }

    #[test]
    fn config_validate_rejects_invalid_non_default_scope_and_cli_exits_nonzero() {
        let temp = TempDir::new().expect("temp dir");
        let deploy_file = deploy_fixture(
            &temp,
            r#"  - manifest_id: dev
    manifest:
      path: __MANIFEST__
    storage:
      instance_id: cfg-dev
      dir: __TEMP__/dev-storage
  - manifest_id: prod
    manifest:
      path: __MANIFEST__
    storage:
      instance_id: cfg-prod
      dir: __TEMP__/prod-storage
    sql:
      provider: oracle
"#,
        );
        let config = DbtNovaConfig {
            deploy_file,
            manifest_path: String::new(),
            ..DbtNovaConfig::default()
        };

        let payload = build_config_validate_payload(&config);
        assert!(!payload.valid, "invalid scope must fail validation");
        let deploy = payload.deploy.expect("deploy validation");
        let error = deploy.error.expect("deploy error");
        assert!(error.contains("scope 'prod'"), "unexpected error: {error}");
        assert!(
            error.contains("Unknown SQL provider") && error.contains("postgres"),
            "expected provider registry error: {error}"
        );
        let prod = deploy
            .scopes
            .iter()
            .find(|scope| scope.manifest_id == "prod")
            .expect("prod scope");
        assert_eq!(prod.status, "invalid");
        assert!(
            prod.error
                .as_deref()
                .is_some_and(|error| error.contains("Unknown SQL provider"))
        );

        let args = ConfigValidateArgs { json: true };
        let error = run_validate_command_with_config(&args, config, std::time::Instant::now())
            .expect_err("invalid config validate must exit non-zero");
        assert!(error.rendered);
        assert!(error.error.to_string().contains("configuration is invalid"));
    }

    #[test]
    fn config_validate_uses_startup_deploy_loader_conflict_checks() {
        let temp = TempDir::new().expect("temp dir");
        let deploy_file = deploy_fixture(
            &temp,
            r#"  - manifest_id: dev
    manifest:
      path: __MANIFEST__
    storage:
      instance_id: cfg-dev
      dir: __TEMP__/dev-storage
  - manifest_id: prod
    manifest:
      path: __MANIFEST__
    storage:
      instance_id: cfg-prod
      dir: __TEMP__/prod-storage
"#,
        );
        let explicit_path = DbtNovaConfig {
            deploy_file: deploy_file.clone(),
            manifest_path: "explicit-manifest.json".to_string(),
            manifest_path_explicit: true,
            ..DbtNovaConfig::default()
        };
        let payload = build_config_validate_payload(&explicit_path);
        assert!(!payload.valid);
        let error = payload
            .deploy
            .and_then(|deploy| deploy.error)
            .expect("deploy conflict error");
        assert!(
            error.contains("cannot be combined with an explicit manifest path or URI"),
            "unexpected error: {error}"
        );

        let inherited_artifact = DbtNovaConfig {
            deploy_file,
            manifest_path: String::new(),
            bootstrap_uri: "s3://bucket/bootstrap.json".to_string(),
            ..DbtNovaConfig::default()
        };
        let payload = build_config_validate_payload(&inherited_artifact);
        assert!(!payload.valid);
        let error = payload
            .deploy
            .and_then(|deploy| deploy.error)
            .expect("artifact conflict error");
        assert!(
            error.contains("process-level and cannot be applied to multiple deployment scopes"),
            "unexpected error: {error}"
        );
    }
}
