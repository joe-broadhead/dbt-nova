# Read-only SQL Policy

`execute_sql` and `run_recipe` share one statement policy that runs before a
warehouse provider is called. This page documents the rules, the provider
posture model, and the residual risk that operators own.

The policy is a statement-shape guard. It is not a data-access policy and it is
not tenant isolation. Warehouse ACLs remain authoritative.

## Pipeline

1. Resolve the configured provider.
2. Parse the statement with the provider dialect (Generic, plus Snowflake).
3. Reject multi-statement input.
4. Classify the top-level statement; only one `SELECT` or `EXPLAIN` of a
   `SELECT` is accepted.
5. Walk the AST for locking clauses, provider functions, and provider-owned
   external relations.
6. Hand the original text to the provider only after every rule passes.

A parse failure is a denial. A denied statement never reaches provider
configuration, credentials, or the network.

## Rule catalogue

| Rule | Providers | Example | Reason |
| --- | --- | --- | --- |
| Single statement | all | `select 1; select 2` | Multi-statement payloads are rejected |
| Read-only statement allowlist | all | `drop table`, `insert`, `create` | Only `SELECT`/`EXPLAIN` are accepted |
| No `SELECT INTO` | all | `select * into backup from t` | Creates a relation |
| No `EXPLAIN ANALYZE` | all | `explain analyze select * from t` | Executes the statement |
| No `EXPLAIN ESTIMATE` / `(ANALYZE ...)` | all | `explain estimate select ...` | Executes the statement on some providers |
| No locking reads | all | `select * from t for update` | Acquires row locks |
| No DuckDB file scans | duckdb, generic | `read_csv`, `read_parquet`, `glob` | Reads files or URLs outside the warehouse |
| No Databricks external reads | databricks | `read_files('/path')`, `parquet.`\`s3://…\``, `http_request(...)`, `read_kafka(...)`, `secret(...)`, `ai_query(...)` | Reads external storage or secrets |
| No BigQuery external queries | bigquery | `external_query('conn', '...')` | Reaches an external database |
| No Snowflake external functions | snowflake | `infer_schema(...)`, `get_presigned_url(...)` | Reads external stage data |
| No Snowflake system functions | snowflake | `system$cancel_all_queries(...)` | Side-effecting control functions |
| No Snowflake stage relations | snowflake | `select $1 from @stage` | Reads external stage files; parse failure is reported as a stage denial |

Provider rules are scoped: `read_csv(order_id)` is a legitimate user function on
Databricks and is not blocked there. The provider tables are known-function
denylists, not an exhaustive inventory of every UDF or provider extension.
BigQuery ML functions such as `ML.GENERATE_TEXT` are not name-inspected.

## Provider posture

`health.sql.read_only` reports what Nova can prove:

| Posture | Meaning | Providers |
| --- | --- | --- |
| `enforced` | Nova controls the execution surface | DuckDB (`AccessMode::ReadOnly`, external access disabled unless explicitly bounded) |
| `declared` | Nova enforces the statement policy only; the credential decides | Databricks, BigQuery, Snowflake |

No provider is reported as `enforced` without code-level evidence. Treat
`declared` as a prompt to audit the warehouse credential.

## Residual risk

- Unknown user-defined functions are not inspected by name. A warehouse UDF can
  still have side effects; provision read-only credentials. The provider tables
  cover the known dangerous families, not every extension.
- System tables and views (`INFORMATION_SCHEMA`, `ACCOUNT_USAGE`, and provider
  equivalents) are not blocked. A credential with access to them can read
  account metadata; grant only what the deployment needs.
- "Fail-closed" applies to statement shape. Function and external-access rules
  are denylists, so an unknown provider extension is not denied by name.
- The statement policy cannot prove that a credential is read-only.
- A parse failure denies the statement, so a valid provider-specific statement
  may be rejected until the parser or dialect mapping learns it. This is
  fail-closed, not a bypass.
- `run_recipe` inherits the policy because every recipe statement goes through
  `ManifestSearch::execute_sql`.

## Adding a provider rule

1. Add the function name or prefix to the provider's rule table in
   `src/sql_policy/mod.rs`.
2. Add a positive case, a denial case, and a negative control on another
   provider to the unit matrix.
3. Add the denial to the fuzz corpus.
4. Update this page and `docs/operations/security.md`.
5. Bump `STATEMENT_POLICY_VERSION` if the accepted surface changes.

Keep rules provider-scoped. A global rule that breaks a legitimate provider
function is a regression, not a hardening win.
