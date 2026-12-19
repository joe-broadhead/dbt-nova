# Response Format

All MCP tools return a consistent JSON envelope. CLI commands that support
`--json` return a separate command envelope.

## API Contract Marker

Nova-owned MCP response bodies and CLI JSON command envelopes include an
additive top-level `api` object:

```json
{
  "api": {
    "envelope": "nova.response.v1",
    "nova_version": "0.0.6"
  }
}
```

`api.envelope` identifies the response envelope contract. `api.nova_version`
reports the dbt-nova crate version that produced the response. During the
v0.0.x line, documented response fields follow additive compatibility rules:
clients should ignore unknown fields, and Nova should document any removal or
rename as a breaking change. `_nova_result_meta` remains transport and response
budget metadata; API contract data is not nested under it.

## Manifest Identity

Manifest-backed MCP data-tool success responses, CLI `tool call` envelopes for
manifest-backed tools, and CLI `health check` envelopes include an additive
top-level `manifest` object when the response resolved a manifest scope:

```json
{
  "manifest": {
    "manifest_id": "analytics_dev",
    "surface": "local",
    "storage_instance_id": "analytics-dev"
  }
}
```

`manifest_id` is the resolved scope, `surface` is the scope-grant surface that
served the call, and `storage_instance_id` is the storage instance backing the
scope. Scope-resolution errors carry the requested id and the available ids in
`details` instead of a resolved `manifest` block.

Process-level tools are not backed by a manifest scope and omit the top-level
`manifest` block. This includes `list_manifests`, eval/trace validation and
report helpers, configuration inspection/validation, and storage-admin tools.
`health` includes `manifest` only while a loaded manifest handle is active and
omits it when no manifest is resident (for example a failed or never-loaded
scope). `list_manifests` reports scope identities in its `data.scopes` entries
instead of a top-level `manifest` block.

## Success Response

```json
{
  "api": {
    "envelope": "nova.response.v1",
    "nova_version": "0.0.6"
  },
  "manifest": {
    "manifest_id": "default",
    "surface": "local",
    "storage_instance_id": "manifest-abc123"
  },
  "success": true,
  "count": 5,
  "total_available": 100,
  "truncated": true,
  "data": [...]
}
```

| Field | Description |
|---|---|
| `success` | Always `true` for successful responses |
| `count` | Number of primary records returned (tool-defined for object payloads) |
| `total_available` | Total matching items before limit |
| `truncated` | `true` when results were limited/truncated |
| `data` | Array of results or a single object |

Notes:
- For array payloads, `count` equals `data.len()`.
- For object payloads, each tool defines primary records explicitly.
- `get_undocumented` sets `count = entities_returned + columns_returned`.

## MCP Result Metadata

MCP responses may include `_nova_result_meta` for machine-readable transport
metadata:

```json
{
  "_nova_result_meta": {
    "next_offset": 25,
    "response_bytes": 42117,
    "budget_bytes": 65536,
    "truncated": true,
    "omitted_paths": ["$.data.0.compiled_code"],
    "original_count": 50
  }
}
```

`next_offset` is pagination metadata. It appears when a paginated MCP request
returned items and more results are available, even when truncation metadata is
disabled. The byte-budget fields appear only when central MCP response
budgeting attaches truncation metadata.

Search responses may include suggestions when no results are found:

```json
{
  "success": true,
  "count": 0,
  "suggestions": ["customers", "dim_customers"],
  "data": []
}
```

Search responses may also include analyst guidance hints when top candidates are near ties:

```json
{
  "success": true,
  "count": 10,
  "persona": "analyst",
  "analysis_hints": [
    "Top candidates `fct_sessions` and `fct_orders` are close (7.2% score gap). Use `get_entity` or `get_context` to verify metric definition, grain, and date/country dimensions before final SQL."
  ],
  "data": [...]
}
```

### Metadata Score Example

```json
{
  "success": true,
  "count": 1,
  "data": {
    "unique_id": "model.jaffle_shop.orders",
    "scope": "entity",
    "persona": "analyst",
    "overall_score": 72,
    "grade": "C",
    "categories": {
      "documentation": { "score": 85, "weight": 0.2, "weighted": 17.0 },
      "semantic": { "score": 65, "weight": 0.45, "weighted": 29.25 },
      "governance": { "score": 40, "weight": 0.15, "weighted": 6.0 },
      "quality": { "score": 98, "weight": 0.2, "weighted": 19.6 }
    },
    "breakdown": {
      "documentation": {
        "description": { "score": 24, "max": 30, "length": 78 },
        "column_descriptions": {
          "score": 32,
          "max": 40,
          "columns_total": 12,
          "columns_described": 10,
          "quality_ratio": 0.8
        },
        "doc_blocks": { "score": 15, "max": 15, "present": true },
        "owner": { "score": 15, "max": 15, "present": true }
      }
    },
    "recommendations": [
      {
        "category": "governance",
        "priority": "high",
        "impact": 25,
        "message": "Add meta.nova.governance.pii classification for sensitive fields",
        "field": "meta.nova.governance.pii"
      }
    ]
  }
}
```

When `detail=standard`, tools return persona‑optimized summaries.  
For `search`, standard summaries include a compact `persona_payload` contract tailored to
`analyst`, `engineer`, or `governance` workflows.  
When `detail=full`, tools return the complete entity payload (same as `get_entity` with `detail=full`).  
For `search`, `include_sql=false` will omit raw/compiled SQL from full payloads.

## Error Response

```json
{
  "api": {
    "envelope": "nova.response.v1",
    "nova_version": "0.0.6"
  },
  "success": false,
  "error": "Entity 'foo' not found (resource_type: model) Available resource types: analysis, exposure, macro, metric, model, seed, snapshot, source, test",
  "error_code": "NOT_FOUND",
  "searched": "foo",
  "resource_type": "model",
  "available_resource_types": ["analysis", "exposure", "macro", "metric", "model", "seed", "snapshot", "source", "test"]
}
```

For MCP clients, tool failures also set the protocol-level `isError` flag while
retaining this structured JSON body in `content[0].text`. This applies to hard
failures such as `NOT_FOUND`/`INVALID_PARAMS` and retryable states such as
`INDEX_BUILDING` or `RATE_LIMITED`, so clients can rely on MCP error handling
without losing Nova's machine-readable envelope.

Some tools (for example `run_recipe` preflight validation) also return a
structured `details` object on `INVALID_PARAMS` responses:

```json
{
  "success": false,
  "error": "Invalid parameter: Missing required recipe parameters: COUNTRY_CODE",
  "error_code": "INVALID_PARAMS",
  "details": {
    "missing_parameters": ["COUNTRY_CODE"],
    "unused_parameters": [],
    "type_mismatches": [],
    "by_query": []
  }
}
```

## CLI JSON Envelope

CLI subcommands that use `--json` return a command envelope (different from MCP tool envelopes):

```json
{
  "api": {
    "envelope": "nova.response.v1",
    "nova_version": "0.0.6"
  },
  "command": "manifest load",
  "status": "success",
  "data": { "...": "..." },
  "meta": {
    "elapsed_ms": 123,
    "timestamp_ms": 1772304167827,
    "version": "0.0.6"
  },
  "error": null
}
```

`schemas/response/cli_envelope_v1.json` defines the machine-checkable CLI
envelope shape.

For `dbt-nova tool call <tool> --json`, `data` is the tool payload itself, not a
nested MCP-style success wrapper. Tool-response bookkeeping such as `count`,
`total_available`, `truncated`, `persona`, `suggestions`, and
`_nova_result_meta` moves to `meta.tool_response`. The inner tool `success` flag
is not duplicated because CLI success/error state is carried by `status` and
`error`.

For example, both `dbt-nova audit agent-readiness --json` and
`dbt-nova tool call get_agent_readiness --json` expose the readiness report at
`.data.overall_score`; the tool-call form also exposes `.meta.tool_response.count`.

For errors, `status` is `"error"` and `error` contains the standard Nova error object.

### CLI Exit Codes

| Code | Meaning |
|---|---|
| `0` | Success |
| `1` | Invalid parameters |
| `2` | Manifest/index lifecycle failures |
| `3` | Runtime/provider/server failures |
