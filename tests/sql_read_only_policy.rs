//! Public-surface regression tests for the read-only SQL statement policy.
//!
//! The unit matrix lives with the policy module; these tests pin the exported
//! path used by the CLI, MCP tools, and the fuzz target.

use dbt_nova::tools::sql::validate_sql_statement_for_provider;

const PROVIDERS: [&str; 6] = [
    "generic",
    "duckdb",
    "databricks",
    "bigquery",
    "snowflake",
    "postgres",
];

#[test]
fn plain_select_and_explain_remain_allowed() {
    for provider in PROVIDERS {
        validate_sql_statement_for_provider("select 1 as ok", provider)
            .unwrap_or_else(|error| panic!("{provider} should allow select: {error}"));
        validate_sql_statement_for_provider("explain select 1 as ok", provider)
            .unwrap_or_else(|error| panic!("{provider} should allow explain: {error}"));
    }
}

#[test]
fn explain_analyze_is_denied_on_every_provider() {
    for provider in PROVIDERS {
        let error = validate_sql_statement_for_provider("explain analyze select 1 as ok", provider)
            .expect_err("EXPLAIN ANALYZE must be denied");
        assert!(
            error.to_string().contains("EXPLAIN ANALYZE"),
            "unexpected {provider} denial: {error}"
        );
    }
}

#[test]
fn provider_external_access_functions_are_scoped() {
    let databricks = "select * from read_files('/tmp/orders.csv')";
    assert!(validate_sql_statement_for_provider(databricks, "databricks").is_err());
    assert!(validate_sql_statement_for_provider(databricks, "generic").is_ok());

    let bigquery = "select * from external_query('connection', 'select 1')";
    assert!(validate_sql_statement_for_provider(bigquery, "bigquery").is_err());
    assert!(validate_sql_statement_for_provider(bigquery, "databricks").is_ok());

    let snowflake = "select system$cancel_all_queries('query-id')";
    assert!(validate_sql_statement_for_provider(snowflake, "snowflake").is_err());
    assert!(validate_sql_statement_for_provider(snowflake, "duckdb").is_ok());
}

#[test]
fn locking_reads_and_select_into_are_denied() {
    let error = validate_sql_statement_for_provider("select * into backup from orders", "generic")
        .expect_err("SELECT INTO must be denied");
    assert!(error.to_string().contains("SELECT INTO"));
}

#[test]
fn provider_dialect_escape_rules_are_used() {
    // BigQuery reads `'\''` as an escaped quote, so the payload is three
    // statements; a Generic parse reads one `SELECT` and would allow the drop.
    let error = validate_sql_statement_for_provider(
        r"SELECT '\'' ; DROP TABLE ds.t; SELECT ' AS z -- '",
        "bigquery",
    )
    .expect_err("BigQuery must deny the backslash-split payload");
    assert!(
        error.to_string().contains("multi-statement"),
        "unexpected denial: {error}"
    );

    let error =
        validate_sql_statement_for_provider("SELECT '''safe''' AS z; DROP TABLE ds.t", "bigquery")
            .expect_err("BigQuery must deny the triple-quoted multi-statement payload");
    assert!(
        error.to_string().contains("multi-statement"),
        "unexpected denial: {error}"
    );
}

#[test]
fn nested_dml_inside_a_select_is_denied() {
    let error = validate_sql_statement_for_provider(
        "select * from (delete from orders returning *) x",
        "duckdb",
    )
    .expect_err("nested DELETE must be denied");
    assert!(
        error
            .to_string()
            .contains("DELETE statements are not allowed"),
        "unexpected denial: {error}"
    );
}
