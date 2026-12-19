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
    fn preflight_probe_has_rows_checks_rows_and_totals() {
        assert!(preflight::preflight_probe_has_rows(1, None));
        assert!(preflight::preflight_probe_has_rows(0, Some(1)));
        assert!(!preflight::preflight_probe_has_rows(0, None));
        assert!(!preflight::preflight_probe_has_rows(0, Some(0)));
    }
}
