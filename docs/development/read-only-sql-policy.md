# Read-only SQL Policy

`execute_sql` and `run_recipe` share one statement policy that runs before a
warehouse provider is called. This page documents the rules, the provider
posture model, and the residual risk that operators own.

The policy is a statement-shape guard. It is not a data-access policy and it is
not tenant isolation. Warehouse ACLs remain authoritative.

## Pipeline

1. Resolve the configured provider.
2. Parse the statement with that provider's dialect: `BigQuery`, `Databricks`,
   `DuckDB`, `PostgreSQL`, or `Snowflake`, and `Generic` for an unknown or
   generic SQL dialect.
3. Reject multi-statement input. The dialect matches the engine, so a payload
   that reads as one `SELECT` under a generic dialect can split into several
   statements here. BigQuery backslash escapes and triple-quoted literals are
   the canonical example.
4. Classify the top-level statement; only one `SELECT` or `EXPLAIN` of a
   `SELECT` is accepted.
5. Walk the AST for mutating statements nested inside a query, `SELECT INTO`,
   locking clauses, provider functions, provider-owned external relations, and
   provider path relations.
6. Hand the original text to the provider only after every rule passes.

`STATEMENT_POLICY_VERSION` in `src/sql_policy/mod.rs` identifies the accepted
surface and is reported as `nova.sql.read_only/v3`; it changes whenever a rule
changes.

A parse failure is a denial. A denied statement never reaches provider
configuration, credentials, or the network.

## Rule catalogue

| Rule | Providers | Example | Reason |
| --- | --- | --- | --- |
| Single statement | all | `select 1; select 2` | Multi-statement payloads are rejected |
| Read-only statement allowlist | all | `drop table`, `insert`, `create` | Only `SELECT`/`EXPLAIN` are accepted |
| No nested DML | all | `select * from (delete from t returning *) x` | A mutating statement inside a derived table, subquery, or CTE body is still a write |
| No `SELECT INTO` | all | `select * into backup from t` | Creates a relation, including inside a nested query |
| No `EXPLAIN ANALYZE` | all | `explain analyze select * from t` | Executes the statement |
| No `EXPLAIN ESTIMATE` / `(ANALYZE ...)` | all | `explain estimate select ...` | Executes the statement on some providers |
| No locking reads | all | `select * from t for update` | Acquires row locks |
| No DuckDB file scans | duckdb, generic | `read_csv`, `read_parquet`, `read_json`, `read_text`, `read_blob`, `glob`, `query` | Reads files or URLs outside the warehouse |
| No Databricks external functions | databricks | `read_files('/path')`, `http_request(...)`, `read_kafka(...)`, `read_kinesis(...)`, `read_pubsub(...)`, `read_pulsar(...)`, `ai_query(...)`, `try_secret(...)`, `secret(...)` | Reaches external storage, a network endpoint, or a secret |
| No Databricks path relations | databricks | `parquet.`\`s3://bucket/orders.parquet\`` | Reads a path outside the warehouse; matches only a format allowlist |
| No BigQuery external queries | bigquery | `external_query('conn', '...')` | Reaches an external database |
| No Snowflake external functions | snowflake | `infer_schema(...)`, `get_presigned_url(...)`, `build_scoped_file_url(...)`, `build_stage_file_url(...)` | Reads external stage data |
| No Snowflake system functions | snowflake | `system$cancel_all_queries(...)` | Side-effecting control functions |
| No Snowflake stage relations | snowflake | `select $1 from @stage` | Reads external stage files; parse failure is reported as a stage denial |
| No PostgreSQL file, LOB, and dblink functions | postgres | `pg_read_file('/etc/passwd')`, `pg_ls_dir('/tmp')`, `lo_import('/etc/passwd')`, `dblink(...)`, `dblink_exec(...)` | Reads server files, large objects, or remote databases outside the warehouse query surface |

The Databricks path rule is a format allowlist, not a general path check. It
matches a two-part `format.`\`path\`` name only when the format is one of `csv`,
`json`, `parquet`, `delta`, `orc`, `avro`, `text`, or `binaryfile` and the path
contains `:/` or starts with `/`. `namespace.`\`s3://bucket/orders.parquet\``
with another prefix, and any path form outside that shape, is not matched. A
credential that cannot read the bucket is still the authoritative control.

Provider rules are scoped: `read_csv(order_id)` is a legitimate user function on
Databricks and is not blocked there. The provider tables are known-function
denylists, not an exhaustive inventory of every UDF or provider extension.
BigQuery ML functions such as `ML.GENERATE_TEXT` are not name-inspected.

The PostgreSQL rules cover `pg_read_file`, `pg_read_binary_file`, `pg_stat_file`,
the `pg_ls_*` directory helpers, large-object functions
(`lo_import`, `lo_export`, `lo_get`, `lo_open`, `lo_put`, `lo_create`), and the
`dblink*` family. They are still a denylist: other extensions and user-defined
functions are not denied by name.

## Provider posture

`health.sql.read_only` reports what Nova can prove:

| Posture | Meaning | Providers |
| --- | --- | --- |
| `enforced` | Nova controls the execution surface | DuckDB (`AccessMode::ReadOnly`, external access disabled unless explicitly bounded); PostgreSQL (`SET TRANSACTION READ ONLY` with `statement_timeout`) |
| `declared` | Nova enforces the statement policy only; the credential decides | Databricks, BigQuery, Snowflake |

No provider is reported as `enforced` without code-level evidence. Treat
`declared` as a prompt to audit the warehouse credential, and still pair
PostgreSQL `SET TRANSACTION READ ONLY` with a least-privilege database role.

## Residual risk

- Unknown user-defined functions are not inspected by name. A warehouse UDF can
  still have side effects; provision read-only credentials. The provider tables
  cover the known dangerous families, not every extension. This covers SQL,
  Python, and JavaScript UDFs alike: the policy sees the call site, not the
  body, and a UDF body can issue DML under the caller's grants.
- Snowflake `TABLE(proc(...))` in a query position executes a stored procedure,
  and Nova does not resolve procedure bodies. A procedure with side effects is
  not denied by the statement policy; keep `EXECUTE` grants off the credential.
- A sequence reference such as `SELECT orders_seq.NEXTVAL` advances a sequence,
  which is a write. The policy classifies it as a column reference, so it is not
  denied. Revoke sequence `USAGE` where reads must stay pure.
- System tables and views (`INFORMATION_SCHEMA`, `ACCOUNT_USAGE`, and provider
  equivalents) are not blocked. A credential with access to them can read
  account metadata; grant only what the deployment needs.
- "Fail-closed" applies to statement shape. Function and external-access rules
  are denylists, so an unknown provider extension is not denied by name.
- The statement policy cannot prove that a credential is read-only. PostgreSQL
  and DuckDB also enforce surface-level read-only controls, but credentials and
  grants remain part of the deployment contract.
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
