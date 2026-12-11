use std::future::Future;
use std::pin::Pin;

use serde_json::Value as JsonValue;

use crate::config::DbtNovaConfig;
use crate::config::warehouse::DEFAULT_SQL_PROVIDER;
use crate::error::{DbtNovaError, Result};
use crate::params::ExecuteSqlParams;

pub mod bigquery;
pub mod databricks;
pub mod duckdb;
pub mod postgres;
pub(crate) mod preflight;
pub mod snowflake;

/// What Nova can prove about a provider's read-only behaviour.
///
/// `Declared` means Nova only checks the statement shape; the warehouse
/// credential decides whether writes are possible. `Enforced` means Nova
/// controls the execution surface itself (for example a read-only `DuckDB`
/// connection) and the statement policy is an additional layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadOnlyPosture {
    Declared,
    Enforced,
}

impl ReadOnlyPosture {
    /// Stable lower-case label used in health payloads.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Declared => "declared",
            Self::Enforced => "enforced",
        }
    }
}

/// External-access state reported for a provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalAccess {
    Disabled,
    Enabled,
    OperatorManaged,
}

impl ExternalAccess {
    /// Stable lower-case label used in health payloads.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Enabled => "enabled",
            Self::OperatorManaged => "operator_managed",
        }
    }
}

/// Provider read-only capability snapshot.
#[derive(Debug, Clone)]
pub struct ReadOnlyCapability {
    pub posture: ReadOnlyPosture,
    pub basis: Vec<&'static str>,
    pub external_access: ExternalAccess,
}

impl ReadOnlyCapability {
    /// Conservative default for warehouse providers.
    #[must_use]
    pub fn declared() -> Self {
        Self {
            posture: ReadOnlyPosture::Declared,
            basis: vec!["statement_policy_only", "credential_scope_operator_managed"],
            external_access: ExternalAccess::OperatorManaged,
        }
    }
}

pub trait SqlProvider: Send + Sync {
    fn name(&self) -> &'static str;
    /// Validate runtime conditions that are not part of provider selection.
    ///
    /// # Errors
    /// Returns an error when the provider configuration is unsafe or unsupported
    /// for the resolved server runtime.
    fn validate_runtime(&self, _config: &DbtNovaConfig) -> Result<()> {
        Ok(())
    }
    /// Describe the read-only guarantee this provider can establish.
    ///
    /// The default is deliberately conservative: Nova checks the statement
    /// shape, but the warehouse credential remains authoritative.
    fn read_only_capability(&self, _config: &DbtNovaConfig) -> ReadOnlyCapability {
        ReadOnlyCapability::declared()
    }
    fn execute<'a>(
        &'a self,
        params: &'a ExecuteSqlParams,
    ) -> Pin<Box<dyn Future<Output = Result<JsonValue>> + Send + 'a>>;
    fn preflight<'a>(
        &'a self,
        _params: &'a ExecuteSqlParams,
    ) -> Pin<Box<dyn Future<Output = Result<JsonValue>> + Send + 'a>> {
        Box::pin(async move {
            Err(DbtNovaError::InvalidParams(format!(
                "SQL preflight not supported for provider '{}'",
                self.name()
            )))
        })
    }
}

struct SqlProviderRegistry {
    providers: Vec<&'static dyn SqlProvider>,
}

impl SqlProviderRegistry {
    fn default() -> Self {
        Self {
            providers: vec![
                &databricks::DATABRICKS_PROVIDER,
                &bigquery::BIGQUERY_PROVIDER,
                &duckdb::DUCKDB_PROVIDER,
                &snowflake::SNOWFLAKE_PROVIDER,
                &postgres::POSTGRES_PROVIDER,
            ],
        }
    }

    fn by_name(&self, name: &str) -> Option<&'static dyn SqlProvider> {
        self.providers
            .iter()
            .copied()
            .find(|provider| provider.name().eq_ignore_ascii_case(name))
    }

    fn names(&self) -> Vec<&'static str> {
        self.providers.iter().map(|p| p.name()).collect()
    }
}

/// Return the registered SQL provider names in provider selection order.
#[must_use]
pub fn available_sql_provider_names() -> Vec<&'static str> {
    SqlProviderRegistry::default().names()
}

/// Resolve the configured SQL provider.
///
/// # Errors
/// Returns an error if the configured provider name is unknown.
pub fn resolve_sql_provider(config: &DbtNovaConfig) -> Result<&'static dyn SqlProvider> {
    let name = config.sql_provider.trim();
    let name = if name.is_empty() {
        DEFAULT_SQL_PROVIDER
    } else {
        name
    };

    let registry = SqlProviderRegistry::default();
    if let Some(provider) = registry.by_name(name) {
        return Ok(provider);
    }

    Err(DbtNovaError::InvalidParams(format!(
        "Unknown SQL provider: {} (available: {})",
        name,
        registry.names().join(", ")
    )))
}

/// Build the additive `health.sql` block for the configured provider.
///
/// Returns `None` when the configured provider cannot be resolved; health must
/// never fail because of a diagnostics probe.
#[must_use]
pub fn sql_read_only_snapshot(config: &DbtNovaConfig) -> Option<JsonValue> {
    let provider = resolve_sql_provider(config).ok()?;
    let capability = provider.read_only_capability(config);
    Some(serde_json::json!({
        "provider": provider.name(),
        "manifest_id": config.manifest_id,
        "read_only": {
            "posture": capability.posture.as_str(),
            "statement_policy": crate::sql_policy::STATEMENT_POLICY_VERSION,
            "basis": capability.basis,
            "external_access": capability.external_access.as_str(),
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DbtNovaConfig;

    #[test]
    fn default_sql_provider_is_databricks() {
        let cfg = DbtNovaConfig::default();
        let provider = match resolve_sql_provider(&cfg) {
            Ok(provider) => provider,
            Err(err) => panic!("provider resolved: {err}"),
        };
        assert_eq!(provider.name(), "databricks");
    }

    #[test]
    fn unknown_sql_provider_returns_error() {
        let cfg = DbtNovaConfig {
            sql_provider: "unknown".to_string(),
            ..Default::default()
        };
        let Err(err) = resolve_sql_provider(&cfg) else {
            panic!("expected error");
        };
        assert!(err.to_string().contains("Unknown SQL provider"));
    }

    #[test]
    fn bigquery_sql_provider_resolves() {
        let cfg = DbtNovaConfig {
            sql_provider: "bigquery".to_string(),
            ..Default::default()
        };
        let provider = match resolve_sql_provider(&cfg) {
            Ok(provider) => provider,
            Err(err) => panic!("provider resolved: {err}"),
        };
        assert_eq!(provider.name(), "bigquery");
    }

    #[test]
    fn duckdb_sql_provider_resolves() {
        let cfg = DbtNovaConfig {
            sql_provider: "duckdb".to_string(),
            ..Default::default()
        };
        let provider = match resolve_sql_provider(&cfg) {
            Ok(provider) => provider,
            Err(err) => panic!("provider resolved: {err}"),
        };
        assert_eq!(provider.name(), "duckdb");
    }

    #[test]
    fn snowflake_sql_provider_resolves() {
        let cfg = DbtNovaConfig {
            sql_provider: "snowflake".to_string(),
            ..Default::default()
        };
        let provider = match resolve_sql_provider(&cfg) {
            Ok(provider) => provider,
            Err(err) => panic!("provider resolved: {err}"),
        };
        assert_eq!(provider.name(), "snowflake");
    }

    #[test]
    fn postgres_sql_provider_resolves() {
        let cfg = DbtNovaConfig {
            sql_provider: "postgres".to_string(),
            ..Default::default()
        };
        let provider = match resolve_sql_provider(&cfg) {
            Ok(provider) => provider,
            Err(err) => panic!("provider resolved: {err}"),
        };
        assert_eq!(provider.name(), "postgres");
    }

    #[test]
    fn warehouse_providers_report_declared_posture() {
        for name in ["databricks", "bigquery", "snowflake"] {
            let cfg = DbtNovaConfig {
                sql_provider: name.to_string(),
                ..DbtNovaConfig::default()
            };
            let provider = match resolve_sql_provider(&cfg) {
                Ok(provider) => provider,
                Err(err) => panic!("provider resolved: {err}"),
            };
            let capability = provider.read_only_capability(&cfg);
            assert_eq!(capability.posture, ReadOnlyPosture::Declared);
            assert_eq!(capability.external_access, ExternalAccess::OperatorManaged);
            assert!(capability.basis.contains(&"statement_policy_only"));
        }
    }

    #[test]
    fn postgres_reports_enforced_transaction_read_only_posture() {
        let cfg = DbtNovaConfig {
            sql_provider: "postgres".to_string(),
            ..DbtNovaConfig::default()
        };
        let snapshot = sql_read_only_snapshot(&cfg).expect("snapshot");
        assert_eq!(snapshot["provider"], serde_json::json!("postgres"));
        assert_eq!(
            snapshot["read_only"]["posture"],
            serde_json::json!("enforced")
        );
        assert_eq!(
            snapshot["read_only"]["external_access"],
            serde_json::json!("operator_managed")
        );
        assert!(
            snapshot["read_only"]["basis"]
                .as_array()
                .is_some_and(|basis| basis.iter().any(|entry| entry == "transaction_read_only"))
        );
    }

    #[test]
    fn sql_read_only_snapshot_reports_provider_and_policy_version() {
        let cfg = DbtNovaConfig {
            sql_provider: "databricks".to_string(),
            ..DbtNovaConfig::default()
        };
        let Some(snapshot) = sql_read_only_snapshot(&cfg) else {
            panic!("snapshot");
        };
        assert_eq!(snapshot["provider"], serde_json::json!("databricks"));
        assert_eq!(
            snapshot["read_only"]["posture"],
            serde_json::json!("declared")
        );
        assert_eq!(
            snapshot["read_only"]["statement_policy"],
            serde_json::json!(crate::sql_policy::STATEMENT_POLICY_VERSION)
        );
    }

    #[test]
    fn preflight_probe_has_rows_checks_rows_and_totals() {
        assert!(preflight::preflight_probe_has_rows(1, None));
        assert!(preflight::preflight_probe_has_rows(0, Some(1)));
        assert!(!preflight::preflight_probe_has_rows(0, None));
        assert!(!preflight::preflight_probe_has_rows(0, Some(0)));
    }
}
