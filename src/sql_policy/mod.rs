//! Typed read-only statement policy for SQL execution.
//!
//! This module is the statement-shape layer of Nova's query control plane. It
//! answers one question: may this exact SQL text reach a warehouse provider
//! under Nova's read-only contract?
//!
//! The policy is deliberately conservative:
//!
//! - a parse failure is a denial (fail closed);
//! - unknown statement types are denied;
//! - provider-specific rules only apply to the provider they belong to;
//! - every denial carries a typed reason so future policy layers can audit it
//!   without re-parsing the statement.
//!
//! It is not a data-access policy. Table and column authorization belongs to a
//! later layer; warehouse ACLs remain authoritative.

mod denial;

use std::ops::ControlFlow;

use sqlparser::ast::{
    Expr, ObjectName, Query, SetExpr, Statement, TableFactor, UtilityOption, Value, Visit, Visitor,
};
use sqlparser::dialect::{GenericDialect, SnowflakeDialect};
use sqlparser::parser::Parser;

use crate::error::{DbtNovaError, Result};

/// Version marker for the read-only statement policy.
///
/// Bump this when the accepted statement surface or denial rules change.
pub(crate) const STATEMENT_POLICY_VERSION: &str = "nova.sql.read_only/v1";

use denial::ReadOnlyDenial;

/// Provider families that carry distinct read-only rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderKind {
    Databricks,
    BigQuery,
    DuckDb,
    Snowflake,
    Generic,
}

impl ProviderKind {
    /// Map a configured provider name to its policy family.
    ///
    /// Unknown names resolve to [`ProviderKind::Generic`] here. The execution
    /// path resolves the provider before validation, so an unknown provider is
    /// rejected there with a configuration error.
    pub(crate) fn from_provider_name(name: &str) -> Self {
        if name.eq_ignore_ascii_case("databricks") {
            Self::Databricks
        } else if name.eq_ignore_ascii_case("bigquery") {
            Self::BigQuery
        } else if name.eq_ignore_ascii_case("duckdb") {
            Self::DuckDb
        } else if name.eq_ignore_ascii_case("snowflake") {
            Self::Snowflake
        } else {
            Self::Generic
        }
    }

    /// Human-readable provider label used in denial messages.
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Databricks => "Databricks",
            Self::BigQuery => "BigQuery",
            Self::DuckDb => "DuckDB",
            Self::Snowflake => "Snowflake",
            Self::Generic => "SQL",
        }
    }

    fn parse(
        self,
        statement: &str,
    ) -> std::result::Result<Vec<Statement>, sqlparser::parser::ParserError> {
        match self {
            Self::Snowflake => Parser::parse_sql(&SnowflakeDialect {}, statement),
            Self::Databricks | Self::BigQuery | Self::DuckDb | Self::Generic => {
                Parser::parse_sql(&GenericDialect {}, statement)
            }
        }
    }

    fn rules(self) -> ProviderRules {
        match self {
            Self::DuckDb | Self::Generic => ProviderRules {
                external_functions: DUCKDB_EXTERNAL_ACCESS_FUNCTIONS,
                system_function_prefixes: &[],
                deny_stage_relations: false,
            },
            Self::Databricks => ProviderRules {
                external_functions: DATABRICKS_EXTERNAL_ACCESS_FUNCTIONS,
                system_function_prefixes: DATABRICKS_SYSTEM_FUNCTION_PREFIXES,
                deny_stage_relations: false,
            },
            Self::BigQuery => ProviderRules {
                external_functions: BIGQUERY_EXTERNAL_ACCESS_FUNCTIONS,
                system_function_prefixes: &[],
                deny_stage_relations: false,
            },
            Self::Snowflake => ProviderRules {
                external_functions: SNOWFLAKE_EXTERNAL_ACCESS_FUNCTIONS,
                system_function_prefixes: SNOWFLAKE_SYSTEM_FUNCTION_PREFIXES,
                deny_stage_relations: true,
            },
        }
    }
}

/// Validate `statement` for `provider` under the read-only contract.
///
/// # Errors
/// Returns [`DbtNovaError::InvalidParams`] when the statement is empty, cannot
/// be parsed, or matches a read-only denial rule.
pub(crate) fn validate_sql(statement: &str, provider: &str) -> Result<()> {
    if statement.trim().is_empty() {
        return Err(DbtNovaError::InvalidParams(
            "statement cannot be empty".to_string(),
        ));
    }

    let kind = ProviderKind::from_provider_name(provider);
    let ast = match kind.parse(statement) {
        Ok(ast) => ast,
        Err(error) => {
            // Snowflake stage syntax does not parse in sqlparser. A parse
            // failure is already a denial; report the stage rule when the text
            // carries a stage reference so operators see the real reason.
            if kind == ProviderKind::Snowflake && statement.contains('@') {
                return Err(ReadOnlyDenial::ExternalSourceRelation {
                    provider: "Snowflake",
                    relation: "<stage>".to_string(),
                }
                .into_error());
            }
            tracing::debug!(error = %error, "SQL statement parse failed");
            return Err(DbtNovaError::InvalidParams(
                "Invalid SQL syntax".to_string(),
            ));
        }
    };

    if ast.len() != 1 {
        return Err(ReadOnlyDenial::MultiStatement.into_error());
    }

    let statement_ast = &ast[0];
    validate_statement(statement_ast)?;
    validate_tree(statement_ast, kind)
}

fn validate_statement(statement: &Statement) -> Result<()> {
    match statement {
        Statement::Query(query) => validate_query_body_is_read_only(query),
        Statement::Explain {
            analyze,
            estimate,
            statement,
            options,
            ..
        } => {
            if *analyze {
                return Err(ReadOnlyDenial::ExplainAnalyze.into_error());
            }
            if *estimate {
                return Err(ReadOnlyDenial::ExplainEstimate.into_error());
            }
            if explain_options_request_execution(options.as_deref()) {
                return Err(ReadOnlyDenial::ExplainAnalyze.into_error());
            }
            match statement.as_ref() {
                Statement::Query(query) => validate_query_body_is_read_only(query),
                _ => Err(ReadOnlyDenial::ExplainNonQuery.into_error()),
            }
        }
        Statement::Drop { .. } => Err(deny_statement("DROP")),
        Statement::Delete { .. } => Err(deny_statement("DELETE")),
        Statement::Truncate { .. } => Err(deny_statement("TRUNCATE")),
        Statement::Insert { .. } => Err(deny_statement("INSERT")),
        Statement::Update { .. } => Err(deny_statement("UPDATE")),
        Statement::CreateTable { .. } | Statement::CreateView { .. } => {
            Err(deny_statement("CREATE"))
        }
        Statement::AlterTable { .. } => Err(deny_statement("ALTER")),
        _ => Err(deny_statement("UNKNOWN")),
    }
}

fn deny_statement(statement: &'static str) -> DbtNovaError {
    ReadOnlyDenial::StatementNotAllowed { statement }.into_error()
}

fn explain_options_request_execution(options: Option<&[UtilityOption]>) -> bool {
    let Some(options) = options else {
        return false;
    };
    options.iter().any(|option| {
        let name = option.name.value.to_ascii_lowercase();
        (name == "analyze" || name == "analyse" || name == "estimate")
            && !explain_option_is_disabled(option.arg.as_ref())
    })
}

fn explain_option_is_disabled(arg: Option<&Expr>) -> bool {
    let Some(Expr::Value(value)) = arg else {
        return false;
    };
    match &value.value {
        Value::Boolean(enabled) => !enabled,
        Value::SingleQuotedString(text) => text.eq_ignore_ascii_case("false"),
        _ => false,
    }
}

fn validate_query_body_is_read_only(query: &Query) -> Result<()> {
    if let Some(with) = &query.with {
        for cte in &with.cte_tables {
            validate_query_body_is_read_only(&cte.query)?;
        }
    }

    validate_set_expr_is_read_only(&query.body)
}

fn validate_set_expr_is_read_only(set_expr: &SetExpr) -> Result<()> {
    match set_expr {
        SetExpr::Select(select) => {
            if select.into.is_some() {
                return Err(ReadOnlyDenial::SelectInto.into_error());
            }
            Ok(())
        }
        SetExpr::Query(query) => validate_query_body_is_read_only(query),
        SetExpr::SetOperation { left, right, .. } => {
            validate_set_expr_is_read_only(left)?;
            validate_set_expr_is_read_only(right)
        }
        SetExpr::Values(_) | SetExpr::Table(_) => Ok(()),
        SetExpr::Insert(_) | SetExpr::Update(_) | SetExpr::Delete(_) | SetExpr::Merge(_) => {
            Err(ReadOnlyDenial::StatementNotAllowed {
                statement: "UNKNOWN",
            }
            .into_error())
        }
    }
}

fn validate_tree(statement: &Statement, kind: ProviderKind) -> Result<()> {
    let mut visitor = PolicyVisitor {
        kind,
        rules: kind.rules(),
    };
    match statement.visit(&mut visitor) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(denial) => Err((*denial).into_error()),
    }
}

struct PolicyVisitor {
    kind: ProviderKind,
    rules: ProviderRules,
}

impl Visitor for PolicyVisitor {
    type Break = Box<ReadOnlyDenial>;

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
        if let SetExpr::Select(select) = query.body.as_ref()
            && select.into.is_some()
        {
            return ControlFlow::Break(Box::new(ReadOnlyDenial::SelectInto));
        }
        if let Some(lock) = query.locks.first() {
            return ControlFlow::Break(Box::new(ReadOnlyDenial::LockingRead {
                clause: lock.lock_type.to_string(),
            }));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        if let Expr::Function(function) = expr
            && let Some(denial) = self.rules.function_denial(self.kind, &function.name)
        {
            return ControlFlow::Break(Box::new(denial));
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, table_factor: &TableFactor) -> ControlFlow<Self::Break> {
        match table_factor {
            TableFactor::Table { name, args, .. } => {
                if args.is_some()
                    && let Some(denial) = self.rules.function_denial(self.kind, name)
                {
                    return ControlFlow::Break(Box::new(denial));
                }
                if self.kind == ProviderKind::Databricks
                    && object_name_is_databricks_external_path(name)
                {
                    return ControlFlow::Break(Box::new(ReadOnlyDenial::ExternalSourceRelation {
                        provider: self.kind.label(),
                        relation: name.to_string(),
                    }));
                }
                if self.rules.deny_stage_relations && object_name_is_stage(name) {
                    return ControlFlow::Break(Box::new(ReadOnlyDenial::ExternalSourceRelation {
                        provider: self.kind.label(),
                        relation: name.to_string(),
                    }));
                }
            }
            TableFactor::Function { name, .. } => {
                if let Some(denial) = self.rules.function_denial(self.kind, name) {
                    return ControlFlow::Break(Box::new(denial));
                }
            }
            TableFactor::TableFunction { expr, .. } => {
                if let Expr::Function(function) = expr
                    && let Some(denial) = self.rules.function_denial(self.kind, &function.name)
                {
                    return ControlFlow::Break(Box::new(denial));
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }
}

#[derive(Debug, Clone, Copy)]
struct ProviderRules {
    external_functions: &'static [&'static str],
    system_function_prefixes: &'static [&'static str],
    deny_stage_relations: bool,
}

impl ProviderRules {
    fn function_denial(&self, provider: ProviderKind, name: &ObjectName) -> Option<ReadOnlyDenial> {
        let function = leaf_ident(name)?;
        if self
            .external_functions
            .iter()
            .any(|blocked| blocked.eq_ignore_ascii_case(function))
        {
            return Some(ReadOnlyDenial::ExternalAccessFunction {
                provider: provider.label(),
                function: function.to_string(),
            });
        }
        let lower = function.to_ascii_lowercase();
        if self
            .system_function_prefixes
            .iter()
            .any(|prefix| lower.starts_with(prefix))
        {
            return Some(ReadOnlyDenial::SystemFunction {
                provider: provider.label(),
                function: function.to_string(),
            });
        }
        None
    }
}

fn leaf_ident(name: &ObjectName) -> Option<&str> {
    name.0
        .iter()
        .rev()
        .find_map(|part| part.as_ident())
        .map(|ident| ident.value.as_str())
}

fn object_name_is_databricks_external_path(name: &ObjectName) -> bool {
    let parts = name
        .0
        .iter()
        .filter_map(|part| part.as_ident())
        .map(|ident| ident.value.as_str())
        .collect::<Vec<_>>();
    if parts.len() < 2 {
        return false;
    }
    let format = parts[0].to_ascii_lowercase();
    let path = parts[1];
    matches!(
        format.as_str(),
        "csv" | "json" | "parquet" | "delta" | "orc" | "avro" | "text" | "binaryfile"
    ) && (path.contains("://") || path.starts_with('/'))
}

fn object_name_is_stage(name: &ObjectName) -> bool {
    name.0
        .first()
        .and_then(|part| part.as_ident())
        .is_some_and(|ident| ident.value.starts_with('@'))
}

const DUCKDB_EXTERNAL_ACCESS_FUNCTIONS: &[&str] = &[
    "csv_scan",
    "delta_scan",
    "glob",
    "iceberg_scan",
    "parquet_scan",
    "read_blob",
    "read_csv",
    "read_csv_auto",
    "read_file",
    "read_json",
    "read_json_auto",
    "read_json_objects",
    "read_json_objects_auto",
    "read_ndjson",
    "read_ndjson_auto",
    "read_ndjson_objects",
    "read_ndjson_objects_auto",
    "read_parquet",
    "read_text",
    "query",
];

const DATABRICKS_EXTERNAL_ACCESS_FUNCTIONS: &[&str] =
    &["read_files", "http_request", "read_kafka", "ai_query"];

const DATABRICKS_SYSTEM_FUNCTION_PREFIXES: &[&str] = &["secret"];

const BIGQUERY_EXTERNAL_ACCESS_FUNCTIONS: &[&str] = &["external_query"];

const SNOWFLAKE_EXTERNAL_ACCESS_FUNCTIONS: &[&str] = &["infer_schema", "get_presigned_url"];

const SNOWFLAKE_SYSTEM_FUNCTION_PREFIXES: &[&str] = &["system$"];

#[cfg(test)]
mod tests {
    use super::*;

    const PROVIDERS: [&str; 5] = ["generic", "duckdb", "databricks", "bigquery", "snowflake"];

    fn assert_allowed(sql: &str, provider: &str) {
        validate_sql(sql, provider)
            .unwrap_or_else(|error| panic!("expected {provider} to allow {sql}: {error}"));
    }

    fn assert_denied(sql: &str, provider: &str, expected: &str) {
        let error =
            validate_sql(sql, provider).expect_err(&format!("expected {provider} to deny {sql}"));
        let message = error.to_string();
        assert!(
            message.contains(expected),
            "expected denial containing {expected:?} for {provider}: {message}"
        );
    }

    #[test]
    fn allows_read_only_query_matrix_for_every_provider() {
        let cases = [
            "select * from orders",
            "explain select * from orders",
            "with recent as (select * from orders where order_date >= current_date - interval '7 days') select * from recent",
            "select * from orders o join customers c on o.customer_id = c.customer_id",
            "select * from (select customer_id, count(*) as order_count from orders group by customer_id) counts where order_count > 1",
            "values (1), (2)",
            "select 1 as ok",
        ];

        for provider in PROVIDERS {
            for sql in cases {
                assert_allowed(sql, provider);
            }
        }
    }

    #[test]
    fn allows_non_duckdb_read_csv_function_names() {
        assert_allowed("select read_csv(order_id) from orders", "databricks");
        assert_allowed("select read_csv(order_id) from orders", "bigquery");
        assert_allowed("select read_csv(order_id) from orders", "snowflake");
    }

    #[test]
    fn allows_provider_names_as_literals_and_identifiers() {
        assert_allowed("select 'system$cancel_all_queries' as label", "snowflake");
        assert_allowed("select external_query as alias from orders", "bigquery");
        assert_allowed("select read_files as alias from orders", "databricks");
    }

    #[test]
    fn denies_multi_statement_requests_for_every_provider() {
        for provider in PROVIDERS {
            assert_denied("select 1; select 2", provider, "multi-statement");
        }
    }

    #[test]
    fn denies_destructive_statements_for_every_provider() {
        let cases = [
            "insert into orders values (1)",
            "update orders set amount = 1",
            "delete from orders",
            "drop table orders",
            "truncate table orders",
            "alter table orders add column x int",
            "create table backup as select * from orders",
            "copy orders to '/tmp/orders.csv'",
            "pragma version",
            "set enable_external_access = true",
            "/* hidden */ delete from orders",
        ];

        for provider in PROVIDERS {
            for sql in cases {
                let error = validate_sql(sql, provider)
                    .expect_err(&format!("expected {provider} to deny {sql}"));
                assert!(
                    error.to_string().contains("not allowed")
                        || error.to_string().contains("only SELECT"),
                    "unexpected denial for {provider}: {sql}: {error}"
                );
            }
        }
    }

    #[test]
    fn denies_explain_analyze_before_inner_rules() {
        for provider in PROVIDERS {
            assert_denied(
                "explain analyze select * from orders",
                provider,
                "EXPLAIN ANALYZE",
            );
        }
        assert_denied(
            "explain analyze select * from read_csv('/tmp/orders.csv')",
            "duckdb",
            "EXPLAIN ANALYZE",
        );
    }

    #[test]
    fn denies_explain_estimate_and_postgres_options() {
        for provider in PROVIDERS {
            let error = validate_sql("explain estimate select * from orders", provider)
                .expect_err("EXPLAIN ESTIMATE should be denied");
            assert!(
                error.to_string().contains("not allowed")
                    || error.to_string().contains("Invalid SQL syntax"),
                "unexpected denial for {provider}: {error}"
            );
        }
        let error = validate_sql("explain (analyze) select * from orders", "generic")
            .expect_err("EXPLAIN (ANALYZE) should be denied");
        assert!(
            error.to_string().contains("EXPLAIN ANALYZE")
                || error.to_string().contains("Invalid SQL syntax"),
            "unexpected denial: {error}"
        );
    }

    #[test]
    fn denies_select_into() {
        assert_denied(
            "select * into backup_orders from orders",
            "generic",
            "SELECT INTO",
        );
    }

    #[test]
    fn denies_locking_reads() {
        let cases = [
            "select * from orders for update",
            "select * from orders for share",
            "select * from orders for no key update",
            "select * from orders for key share",
            "with locked as (select * from orders for update) select * from locked",
        ];

        for sql in cases {
            let error = validate_sql(sql, "generic")
                .expect_err(&format!("expected locking read to be denied: {sql}"));
            assert!(
                error.to_string().contains("Locking reads")
                    || error.to_string().contains("Invalid SQL syntax"),
                "unexpected denial for {sql}: {error}"
            );
        }
    }

    #[test]
    fn denies_duckdb_external_scan_functions() {
        let cases = [
            "select * from read_csv_auto('/tmp/orders.csv')",
            "select * from parquet_scan('/tmp/orders.parquet')",
            "select read_text('/tmp/secret.txt')",
            "select * from read_csv('http://169.254.169.254/latest/meta-data/')",
            "select * from read_json_objects_auto('/tmp/orders.json')",
            "select * from read_ndjson_auto('/tmp/orders.ndjson')",
            "explain select * from read_json_auto('/tmp/orders.json')",
        ];

        for sql in cases {
            assert_denied(sql, "duckdb", "external access");
        }
    }

    #[test]
    fn denies_databricks_read_files_only_on_databricks() {
        assert_denied(
            "select * from read_files('/tmp/orders.csv')",
            "databricks",
            "external access",
        );
        assert_allowed("select * from read_files('/tmp/orders.csv')", "generic");
        assert_allowed("select * from read_files('/tmp/orders.csv')", "duckdb");
    }

    #[test]
    fn denies_bigquery_external_query_only_on_bigquery() {
        assert_denied(
            "select * from external_query('connection', 'select 1')",
            "bigquery",
            "external access",
        );
        assert_allowed(
            "select * from external_query('connection', 'select 1')",
            "databricks",
        );
    }

    #[test]
    fn denies_snowflake_system_functions() {
        let cases = [
            "select system$cancel_all_queries('query-id')",
            "select SYSTEM$ABORT_SESSION(1)",
            "select sys.system$cancel_all_queries('query-id')",
        ];

        for sql in cases {
            let error = validate_sql(sql, "snowflake")
                .expect_err(&format!("expected Snowflake system function denial: {sql}"));
            assert!(
                error.to_string().contains("system function")
                    || error.to_string().contains("Invalid SQL syntax"),
                "unexpected denial for {sql}: {error}"
            );
        }

        assert_allowed("select system$cancel_all_queries('query-id')", "databricks");
    }

    #[test]
    fn denies_snowflake_stage_relations() {
        let error = validate_sql("select $1 from @my_stage", "snowflake")
            .expect_err("Snowflake stage reads should be denied");
        assert!(
            error.to_string().contains("external source relation"),
            "expected the stage rule, got: {error}"
        );
    }

    #[test]
    fn preserves_generic_duckdb_scan_denials() {
        assert_denied(
            "select * from read_csv_auto('/tmp/orders.csv')",
            "generic",
            "external access",
        );
    }

    #[test]
    fn denies_duckdb_query_table_function() {
        assert_denied(
            "select * from query('select 1')",
            "duckdb",
            "external access",
        );
    }

    #[test]
    fn denies_databricks_external_path_relations() {
        let error = validate_sql(
            "select * from parquet.`s3://bucket/orders.parquet`",
            "databricks",
        )
        .expect_err("path-based relation should be denied");
        assert!(
            error.to_string().contains("external source relation")
                || error.to_string().contains("Invalid SQL syntax"),
            "unexpected denial: {error}"
        );
    }

    #[test]
    fn denies_databricks_network_and_secret_functions() {
        for sql in [
            "select http_request('https://example.com', 'POST')",
            "select * from read_kafka('kafka://broker/topic')",
            "select secret('scope', 'key')",
            "select ai_query('endpoint', 'prompt')",
        ] {
            let error = validate_sql(sql, "databricks")
                .expect_err(&format!("expected Databricks denial: {sql}"));
            assert!(
                error.to_string().contains("external access")
                    || error.to_string().contains("system function")
                    || error.to_string().contains("Invalid SQL syntax"),
                "unexpected denial for {sql}: {error}"
            );
        }
    }

    #[test]
    fn denies_snowflake_infer_schema_and_presigned_urls() {
        for sql in [
            "select * from table(infer_schema(location => '@stage'))",
            "select get_presigned_url(@stage, 'file.csv')",
        ] {
            let error = validate_sql(sql, "snowflake")
                .expect_err(&format!("expected Snowflake denial: {sql}"));
            assert!(
                error.to_string().contains("external access")
                    || error.to_string().contains("external source relation")
                    || error.to_string().contains("Invalid SQL syntax"),
                "unexpected denial for {sql}: {error}"
            );
        }
    }

    #[test]
    fn denies_explain_analyse_and_nested_select_into() {
        let error = validate_sql("explain (analyse) select 1", "generic")
            .expect_err("Postgres ANALYSE option should be denied");
        assert!(
            error.to_string().contains("EXPLAIN ANALYZE")
                || error.to_string().contains("Invalid SQL syntax"),
            "unexpected denial: {error}"
        );

        let error = validate_sql("select * from (select * into x from orders) y", "generic")
            .expect_err("nested SELECT INTO should be denied");
        assert!(
            error.to_string().contains("SELECT INTO")
                || error.to_string().contains("Invalid SQL syntax"),
            "unexpected denial: {error}"
        );
    }
}
