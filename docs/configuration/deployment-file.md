# Deployment Scopes

Nova can run one manifest (legacy, environment-only) or several operator-defined
manifest scopes from a single `nova.deploy.yaml` file. A scope is the unit of
manifest identity, storage identity, SQL provider selection, and SQL limits.

The deployment contract is opt-in. Set `DBT_NOVA_DEPLOY_FILE` to load it. When
it is unset, Nova keeps the legacy single `default` scope and every environment
variable behaves as before.

## Minimal example

```yaml
schema: nova.deploy/v1
default_scope: analytics_dev

scopes:
  - manifest_id: analytics_dev
    manifest:
      path: ./target/dev/manifest.json
    storage:
      instance_id: analytics-dev
    sql:
      provider: duckdb
      max_row_limit: 500

  - manifest_id: analytics_prod
    manifest:
      uri: s3://analytics-prod/manifest.json
    storage:
      instance_id: analytics-prod
    sql:
      provider: snowflake
```

Relative paths resolve against the directory that contains
`nova.deploy.yaml`. Exactly one of `manifest.path` or `manifest.uri` is
required.

## Scope fields

| Field | Required | Meaning |
| --- | --- | --- |
| `manifest_id` | yes | Stable id, `[a-z0-9][a-z0-9_-]{0,63}`, unique |
| `manifest.path` / `manifest.uri` | one | Manifest source |
| `catalog.path` / `catalog.uri` | no | Optional `catalog.json` |
| `storage.instance_id` | no | Explicit storage alias; required to share an instance between scopes |
| `storage.dir` | no | Storage base directory for this scope |
| `sql.provider` | no | `databricks`, `bigquery`, `snowflake`, `duckdb`, or `postgres` |
| `sql.max_*` | no | Per-scope result caps (`max_row_limit`, `max_byte_limit`, `max_chunks`, `max_poll_seconds`, `min_poll_interval_ms`); concurrency and queue limits stay process-level. A scope value of `0` inherits the process value and never widens it |
| `recipes_dir` | no | Recipe analysis prefix |

`defaults.sql` applies to every scope before its own `sql` overrides.

## Surfaces

Surfaces are named scope grants and tool profiles. They are **exposure
boundaries, not authorization**: any caller that passes the process auth layer
can choose a surface path, so a hosted operator must apply a separate proxy ACL
to each `/mcp/<surface>` path. Authentication stays process-level in v1;
surfaces do not create per-surface auth profiles yet. Set `default_surface` to
the narrowest surface in a hosted deployment, or disable the bare `/mcp` alias at
the proxy.

```yaml
default_surface: hosted

surfaces:
  - name: local
    scopes: ["*"]
    tool_profile: all
  - name: hosted
    scopes: [analytics_prod]
    default_scope: analytics_prod
    tool_profile: agent
```

`scopes: ["*"]` means every configured scope and must be the only entry in the
list. A surface `default_scope` must be allowed by that surface. Surface names
use the same character set as `manifest_id`; `healthz`, `readyz`, and `metrics`
are reserved.

Hosted HTTP mounts one MCP endpoint per surface:

- `/mcp/<surface>` for each declared surface
- `/mcp` and `/mcp/` for the `default_surface`

Each surface has its own MCP session manager, so a session created on
`/mcp/hosted` cannot be reused on `/mcp/local`. The bare `/mcp` alias and the
explicit `/mcp/<default_surface>` path serve the same surface and share its
session manager.

Surface tool profiles are a narrowing layer over the process tool policy. The
effective tool catalog for a surface is the intersection of its
`tool_profile` and the process-exposed tools selected by
`DBT_NOVA_TOOL_PROFILE`, `DBT_NOVA_TOOL_ALLOWLIST`, and
`DBT_NOVA_TOOL_DENYLIST`. A surface profile can only remove tools; it cannot
widen the process policy. For example, with the default process
`DBT_NOVA_TOOL_PROFILE=agent`, a surface declaring `tool_profile: all` still
does not expose `execute_sql` or operator tools. To allow SQL tools on such a
surface, set the process policy explicitly (for example
`DBT_NOVA_TOOL_PROFILE=all`, or an allowlist containing the desired tools) and
keep the surface profile at least as broad as the intended surface catalog. The
same intersection lets a discovery-only `agent` surface sit next to a
SQL-enabled surface when the process policy allows SQL tools.

## Residency

Scopes are loaded lazily. The first request for a scope waits for its manifest
to load; later requests reuse it. The residency pool is bounded by
`DBT_NOVA_SCOPE_MAX_RESIDENT` (default `1`) and evicts the least recently used
scope when full. The plan default scope and every surface default scope are
pinned: they are never evicted by capacity or idle time. A multi-scope plan is
raised to at least one working slot beyond the pinned set, so the readiness
scope and the agent's working scope stay warm. Raise the value for larger
working sets. `DBT_NOVA_SCOPE_IDLE_TTL_SECS` evicts idle non-pinned scopes even
when the pool is not full. Idle eviction is request-driven: the registry runs it
when a request for a scope arrives, so an idle scope is dropped on the next
request rather than by a background timer.

Eviction cancels the scope's background refresh loop and drops the pool
entry. A request that already holds an `Arc` to its searcher keeps it alive
until that request completes; the next request reloads the scope. The
`loading` status reports a scope whose load is in flight. `/readyz`, `/metrics`,
and `health` read the current state without loading a working scope. `/readyz`
and `/metrics` may retry the pinned readiness scope when it is `failed` or
`configured`, subject to the 30-second failure backoff, so a transient startup
failure can recover. Other pinned surface defaults recover when their surface
receives a tool call.

`list_manifests` reports `resident`, `configured`, `loading`, `failed`, and
`invalid` scopes, plus the residency pool stats
(`resident_count`, `loading_count`, `max_resident`, `idle_ttl_secs`) and
per-scope `last_used_age_ms`. Restricted surfaces redact `source_hint` to the
source kind and sanitize `last_error` paths.

## Per-call selection

Manifest-backed tools accept an optional `manifest_id` argument:

```json
{"name":"search","arguments":{"query":"orders","manifest_id":"analytics_prod"}}
```

The CLI `tool call` path accepts the same JSON field:

```bash
dbt-nova tool call search --params-json '{"query":"orders","manifest_id":"analytics_prod"}'
```

Omit it to use the surface default. The id must be allowed by the surface and
declared in the deployment file. Unknown or disallowed ids fail explicitly
with `INVALID_PARAMS` and a `details.reason` (`manifest_not_found`,
`manifest_not_allowed_for_surface`, or `manifest_load_failed`). A request for a
configured but non-resident scope loads it lazily.

## Precedence and conflicts

1. Process environment and CLI set the base configuration.
2. `defaults` in the deployment file apply to every scope.
3. The scope block overrides the base.
4. `DBT_NOVA_MANIFEST_ID` selects the active scope; otherwise `default_scope`
   applies.

`DBT_NOVA_DEPLOY_FILE` cannot be combined with an explicit manifest path or URI
(`DBT_MANIFEST_PATH`, `DBT_NOVA_MANIFEST_URI`, or their CLI flags). Declare the
source in the deployment file instead.

## Current limitations

- Warehouse credentials stay process-level. A scope selects a provider name,
  not a credential. Per-scope credentials are a later workstream.
- Surfaces grant scopes and tool profiles, but per-surface auth profiles are
  not implemented yet.
- `reload_manifest` cannot repoint a deployment-controlled scope. Change
  `DBT_NOVA_MANIFEST_ID` and restart to serve a different scope.
- `show_config`, `validate_config`, `inspect_storage`, `prune_storage`, and
  `cleanup_storage` are process-level admin tools. They do not accept a
  `manifest_id` selector. Expose them only on an `all`-scopes surface and keep
  `DBT_NOVA_MCP_ENABLE_STORAGE_ADMIN` off for normal agent endpoints.
- Nova does not route a query to another scope's provider. Warehouse
  credentials are process-level in v1, so those credentials may still permit
  reads across tables; warehouse ACLs remain authoritative.

## Boundary status and merge preconditions

This schema is a strict subset of the RFC's proposed `nova.deploy/v1`; later
versions add fields without renaming this subset. It extends ADR-001 from one
manifest to one manifest **per operator-declared scope**. Before treating this
as stable, the maintainer must accept the RFC's ADR impact and the G0 gate:

- ADR-001: operator-configured scope workspace, not a semantic registry or
  tenant control plane.
- ADR-002: surfaces are exposure controls; per-path proxy ACLs are required.
- ADR-004: deploy-file precedence and the `min(process, scope, request)` cap
  rule.
- ADR-006: "one manifest per scope"; identity-driven scope selection remains
  out of bounds. ADR-007 is deferred.
- S1 (multiple auth surfaces) and S2 (multi-resident memory) are not executed.
  This slice ships with one auth profile and pinned residency; do not claim
  those gates are met.
