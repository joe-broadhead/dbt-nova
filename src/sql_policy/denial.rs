use std::fmt;

use crate::error::DbtNovaError;

/// A typed reason a statement was rejected by the read-only policy.
///
/// The variants are intentionally small and stable so future policy layers
/// (data-access decisions, audit records) can carry a reason code without
/// re-parsing the statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReadOnlyDenial {
    /// More than one statement was sent in a single request.
    MultiStatement,
    /// The top-level statement type is not a read-only query or EXPLAIN.
    StatementNotAllowed { statement: &'static str },
    /// `EXPLAIN ANALYZE` executes the statement on several providers.
    ExplainAnalyze,
    /// `EXPLAIN ESTIMATE` executes the statement on `ClickHouse`.
    ExplainEstimate,
    /// `EXPLAIN` wraps something other than a query.
    ExplainNonQuery,
    /// `SELECT ... INTO` creates a relation.
    SelectInto,
    /// `FOR UPDATE` / `FOR SHARE` and related locking clauses.
    LockingRead { clause: String },
    /// A provider function that reaches outside the warehouse.
    ExternalAccessFunction {
        provider: &'static str,
        function: String,
    },
    /// A provider function with side effects (Snowflake `SYSTEM$*`).
    SystemFunction {
        provider: &'static str,
        function: String,
    },
    /// An external stage or equivalent provider-owned relation.
    ExternalSourceRelation {
        provider: &'static str,
        relation: String,
    },
}

impl ReadOnlyDenial {
    /// Build the caller-facing error for this denial.
    pub(crate) fn into_error(self) -> DbtNovaError {
        DbtNovaError::InvalidParams(self.to_string())
    }
}

impl fmt::Display for ReadOnlyDenial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MultiStatement => {
                write!(f, "execute_sql does not support multi-statement requests")
            }
            Self::StatementNotAllowed { statement } => write_statement_not_allowed(f, statement),
            Self::ExplainAnalyze => write!(
                f,
                "EXPLAIN ANALYZE is not allowed in execute_sql because it executes the statement"
            ),
            Self::ExplainEstimate => write!(
                f,
                "EXPLAIN ESTIMATE is not allowed in execute_sql because it executes the statement"
            ),
            Self::ExplainNonQuery => {
                write!(f, "Only EXPLAIN SELECT statements are allowed")
            }
            Self::SelectInto => write!(f, "SELECT INTO statements are not allowed"),
            Self::LockingRead { clause } => write!(
                f,
                "Locking reads are not allowed in execute_sql (found FOR {clause})"
            ),
            Self::ExternalAccessFunction { provider, function } => write!(
                f,
                "{provider} external access function '{function}' is not allowed in execute_sql"
            ),
            Self::SystemFunction { provider, function } => write!(
                f,
                "{provider} system function '{function}' is not allowed in execute_sql"
            ),
            Self::ExternalSourceRelation { provider, relation } => write!(
                f,
                "{provider} external source relation '{relation}' is not allowed in execute_sql"
            ),
        }
    }
}

fn write_statement_not_allowed(f: &mut fmt::Formatter<'_>, statement: &str) -> fmt::Result {
    match statement {
        "DROP" => write!(f, "DROP statements are not allowed"),
        "DELETE" => write!(f, "DELETE statements are not allowed"),
        "TRUNCATE" => write!(f, "TRUNCATE statements are not allowed"),
        "INSERT" => write!(f, "INSERT statements are not allowed"),
        "UPDATE" => write!(f, "UPDATE statements are not allowed"),
        "CREATE" => write!(f, "CREATE statements are not allowed"),
        "ALTER" => write!(f, "ALTER statements are not allowed"),
        "MERGE" => write!(f, "MERGE statements are not allowed"),
        _ => write!(
            f,
            "Statement type not allowed: only SELECT queries permitted"
        ),
    }
}
