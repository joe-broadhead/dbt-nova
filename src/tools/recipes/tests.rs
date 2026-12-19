use super::placeholder::{
    PlaceholderBindStyle, PlaceholderRenderOptions, SqlStringDialect,
    apply_runtime_parameter_substitution, render_placeholder_sql,
};
use super::*;
use std::path::PathBuf;

#[test]
fn test_query_order_parsing() {
    assert_eq!(parse_query_order("query__1.sql"), 1);
    assert_eq!(parse_query_order("query_2.sql"), 2);
    assert_eq!(parse_query_order("analysis__weekly_headline__01.sql"), 1);
    assert_eq!(parse_query_order("query.sql"), usize::MAX);
    assert_eq!(parse_query_order("query_foo.sql"), usize::MAX);
}

#[test]
fn test_select_recipe_queries_by_name_and_index() {
    let recipe = RecipeRecord {
        id: "marketing/retention".to_string(),
        path: PathBuf::from("/tmp/recipes/marketing/retention"),
        queries: vec![
            RecipeQuery {
                name: "query__2.sql".to_string(),
                path: PathBuf::from("/tmp/q2.sql"),
                order: 2,
                source: RecipeQuerySource::ManifestAnalysis {
                    analysis_id: "analysis.test.query_2".to_string(),
                },
            },
            RecipeQuery {
                name: "query__1.sql".to_string(),
                path: PathBuf::from("/tmp/q1.sql"),
                order: 1,
                source: RecipeQuerySource::ManifestAnalysis {
                    analysis_id: "analysis.test.query_1".to_string(),
                },
            },
        ],
    };

    let by_name = select_recipe_queries(
        &recipe,
        &RunRecipeParams {
            recipe_id: "marketing/retention".to_string(),
            query_names: vec!["query__1".to_string()],
            query_indexes: vec![],
            stop_on_failure: true,
            include_sql: false,
            row_limit: None,
            byte_limit: None,
            max_poll_seconds: None,
            poll_interval_ms: None,
            wait_timeout_s: None,
            parameters: None,
            placeholder_types: None,
            sql_parameter_types: None,
            parameter_types: None,
            fetch_all_chunks: None,
            max_chunks: None,
        },
    )
    .expect("Expected query by name");
    assert_eq!(by_name.len(), 1);
    assert_eq!(by_name[0].name, "query__1.sql");

    let by_index = select_recipe_queries(
        &recipe,
        &RunRecipeParams {
            recipe_id: "marketing/retention".to_string(),
            query_names: vec![],
            query_indexes: vec![2],
            stop_on_failure: false,
            include_sql: false,
            row_limit: None,
            byte_limit: None,
            max_poll_seconds: None,
            poll_interval_ms: None,
            wait_timeout_s: None,
            parameters: None,
            placeholder_types: None,
            sql_parameter_types: None,
            parameter_types: None,
            fetch_all_chunks: None,
            max_chunks: None,
        },
    )
    .expect("Expected query by index");
    assert_eq!(by_index.len(), 1);
    assert_eq!(by_index[0].name, "query__2.sql");

    let all = select_recipe_queries(
        &recipe,
        &RunRecipeParams {
            recipe_id: "marketing/retention".to_string(),
            query_names: vec![],
            query_indexes: vec![],
            stop_on_failure: false,
            include_sql: false,
            row_limit: None,
            byte_limit: None,
            max_poll_seconds: None,
            poll_interval_ms: None,
            wait_timeout_s: None,
            parameters: None,
            placeholder_types: None,
            sql_parameter_types: None,
            parameter_types: None,
            fetch_all_chunks: None,
            max_chunks: None,
        },
    )
    .expect("Expected all queries");
    assert_eq!(all[0].order, 1);
    assert_eq!(all[1].order, 2);
}

#[test]
fn test_select_recipe_queries_invalid_index() {
    let recipe = RecipeRecord {
        id: "marketing/retention".to_string(),
        path: PathBuf::from("/tmp/recipes/marketing/retention"),
        queries: vec![RecipeQuery {
            name: "query__1.sql".to_string(),
            path: PathBuf::from("/tmp/q1.sql"),
            order: 1,
            source: RecipeQuerySource::ManifestAnalysis {
                analysis_id: "analysis.test.query_1".to_string(),
            },
        }],
    };

    let err = select_recipe_queries(
        &recipe,
        &RunRecipeParams {
            recipe_id: "marketing/retention".to_string(),
            query_names: vec![],
            query_indexes: vec![2],
            stop_on_failure: false,
            include_sql: false,
            row_limit: None,
            byte_limit: None,
            max_poll_seconds: None,
            poll_interval_ms: None,
            wait_timeout_s: None,
            parameters: None,
            placeholder_types: None,
            sql_parameter_types: None,
            parameter_types: None,
            fetch_all_chunks: None,
            max_chunks: None,
        },
    )
    .expect_err("Expected invalid index error");
    assert!(err.to_string().contains("out of range"));
}

#[test]
fn test_apply_runtime_parameter_substitution() {
    let mut parameters = HashMap::new();
    parameters.insert("COUNTRY".to_string(), JsonValue::String("us".to_string()));
    parameters.insert("IS_ACTIVE".to_string(), JsonValue::Bool(true));
    parameters.insert(
        "TARGET_TABLE".to_string(),
        JsonValue::String("analytics__events".to_string()),
    );
    let mut parameter_types = HashMap::new();
    parameter_types.insert("TARGET_TABLE".to_string(), "identifier".to_string());

    let rendered = apply_runtime_parameter_substitution(
            "select * from __TARGET_TABLE__ where country = '__COUNTRY__' and is_active = __IS_ACTIVE__",
            &parameters,
            Some(&parameter_types),
        )
        .expect("render");

    assert_eq!(
        rendered,
        "select * from analytics__events where country = 'us' and is_active = true"
    );
}

#[test]
fn test_apply_runtime_parameter_substitution_missing_param() {
    let mut parameters = HashMap::new();
    parameters.insert("OTHER".to_string(), JsonValue::String("foo".to_string()));
    let err =
        apply_runtime_parameter_substitution("select * from __TARGET_TABLE__", &parameters, None)
            .expect_err("expected missing param");
    assert!(
        err.to_string()
            .contains("Missing runtime parameter for placeholder '__TARGET_TABLE__'")
    );
}

#[test]
fn test_resolve_recipe_placeholder_types_legacy_fallback_normalizes_keys() {
    let mut legacy = HashMap::new();
    legacy.insert("country_code".to_string(), "string".to_string());

    let resolved = resolve_recipe_placeholder_types(None, Some(&legacy), "get_recipe")
        .expect("expected successful fallback resolution")
        .expect("expected merged fallback map");

    assert_eq!(resolved.get("country_code"), Some(&"string".to_string()));
}

#[test]
fn test_resolve_recipe_placeholder_types_rejects_conflicting_hints() {
    let mut primary = HashMap::new();
    primary.insert("COUNTRY_CODE".to_string(), "identifier".to_string());
    let mut legacy = HashMap::new();
    legacy.insert("country_code".to_string(), "string".to_string());

    let err = resolve_recipe_placeholder_types(Some(&primary), Some(&legacy), "run_recipe")
        .expect_err("expected conflicting hint error");
    let message = err.to_string();
    assert!(message.contains("conflicting type hints"));
    assert!(message.contains("placeholder_types"));
    assert!(message.contains("parameter_types"));
}

#[test]
fn test_render_placeholder_escapes_backslashes_for_backslash_escape_dialects() {
    let mut parameters = HashMap::new();
    parameters.insert(
        "VAL".to_string(),
        JsonValue::String(r"a\' or 1=1 --".to_string()),
    );
    let options = PlaceholderRenderOptions {
        dialect: SqlStringDialect::BackslashEscape,
        bind_style: PlaceholderBindStyle::None,
        prefer_binds: false,
        strict: false,
    };
    let rendered = render_placeholder_sql(
        "select * from t where name = '__VAL__'",
        &parameters,
        None,
        options,
    )
    .expect("render");
    assert_eq!(
        rendered.sql,
        r"select * from t where name = 'a\\'' or 1=1 --'"
    );
}

#[test]
fn test_render_placeholder_postgres_only_escapes_backslashes_in_escape_strings() {
    let mut parameters = HashMap::new();
    parameters.insert("VAL".to_string(), JsonValue::String(r"a\'".to_string()));
    let options = PlaceholderRenderOptions {
        dialect: SqlStringDialect::Postgres,
        bind_style: PlaceholderBindStyle::None,
        prefer_binds: false,
        strict: false,
    };
    let plain = render_placeholder_sql(
        "select * from t where name = '__VAL__'",
        &parameters,
        None,
        options,
    )
    .expect("render plain");
    assert_eq!(plain.sql, r"select * from t where name = 'a\'''");

    let escaped = render_placeholder_sql("select E'__VAL__' as value", &parameters, None, options)
        .expect("render escape string");
    assert_eq!(escaped.sql, r"select E'a\\''' as value");
    assert_eq!(
        SqlStringDialect::from_provider("duckdb"),
        SqlStringDialect::Postgres
    );
}

#[test]
fn test_render_placeholder_strict_rejects_raw_types_and_overrides() {
    let mut parameters = HashMap::new();
    parameters.insert("EXPR".to_string(), JsonValue::String("1".to_string()));
    let mut types = HashMap::new();
    types.insert("EXPR".to_string(), "raw".to_string());
    let options = PlaceholderRenderOptions {
        dialect: SqlStringDialect::Standard,
        bind_style: PlaceholderBindStyle::Colon,
        prefer_binds: true,
        strict: true,
    };
    let err = render_placeholder_sql(
        "select * from t where x = __EXPR__",
        &parameters,
        Some(&types),
        options,
    )
    .expect_err("raw types should be forbidden in strict mode");
    assert!(err.to_string().contains("Strict recipe mode forbids raw"));

    assert!(
        ensure_placeholder_type_permitted("raw", true, "test")
            .expect_err("raw should be rejected")
            .to_string()
            .contains("Strict recipe mode forbids raw")
    );
    assert!(ensure_placeholder_type_permitted("string", true, "test").is_ok());
    assert!(ensure_placeholder_type_permitted("raw", false, "test").is_ok());
}

#[test]
fn test_render_placeholder_prefers_bind_parameters() {
    let mut parameters = HashMap::new();
    parameters.insert("COUNTRY".to_string(), JsonValue::String("GB".to_string()));
    parameters.insert("TOP_N".to_string(), JsonValue::from(10));
    let options = PlaceholderRenderOptions {
        dialect: SqlStringDialect::Standard,
        bind_style: PlaceholderBindStyle::Colon,
        prefer_binds: true,
        strict: true,
    };
    let rendered = render_placeholder_sql(
        "select * from t where country = '__COUNTRY__' and top_n = __TOP_N__",
        &parameters,
        None,
        options,
    )
    .expect("render binds");
    assert_eq!(
        rendered.sql,
        "select * from t where country = :COUNTRY and top_n = :TOP_N"
    );
    assert_eq!(
        rendered.bind_parameters.get("COUNTRY"),
        Some(&JsonValue::String("GB".to_string()))
    );
    assert_eq!(
        rendered.bind_parameters.get("TOP_N"),
        Some(&JsonValue::from(10))
    );

    let bigquery_options = PlaceholderRenderOptions {
        dialect: SqlStringDialect::BackslashEscape,
        bind_style: PlaceholderBindStyle::At,
        prefer_binds: true,
        strict: true,
    };
    let bigquery = render_placeholder_sql(
        "select * from t where country = '__COUNTRY__'",
        &parameters,
        None,
        bigquery_options,
    )
    .expect("render bigquery binds");
    assert_eq!(bigquery.sql, "select * from t where country = @COUNTRY");
}

#[test]
fn test_render_placeholder_does_not_bind_identifiers_or_raw_values() {
    let mut parameters = HashMap::new();
    parameters.insert(
        "TARGET_TABLE".to_string(),
        JsonValue::String("analytics__events".to_string()),
    );
    let mut types = HashMap::new();
    types.insert("TARGET_TABLE".to_string(), "identifier".to_string());
    let options = PlaceholderRenderOptions {
        dialect: SqlStringDialect::Standard,
        bind_style: PlaceholderBindStyle::Colon,
        prefer_binds: true,
        strict: false,
    };
    let rendered = render_placeholder_sql(
        "select * from __TARGET_TABLE__",
        &parameters,
        Some(&types),
        options,
    )
    .expect("render identifier");
    assert_eq!(rendered.sql, "select * from analytics__events");
    assert_eq!(rendered.bind_parameters.len(), 0);
}

#[test]
fn test_reject_strict_recipe_type_overrides() {
    let mut overrides = HashMap::new();
    overrides.insert("country".to_string(), "raw".to_string());
    let err = reject_strict_recipe_type_overrides(true, "run_recipe", Some(&overrides), None)
        .expect_err("strict mode should reject overrides");
    assert!(err.to_string().contains("placeholder_types"));
    assert!(err.to_string().contains("Strict recipe mode"));

    let legacy = reject_strict_recipe_type_overrides(true, "run_recipe", None, Some(&overrides))
        .expect_err("strict mode should reject legacy overrides");
    assert!(legacy.to_string().contains("parameter_types"));

    assert!(
        reject_strict_recipe_type_overrides(false, "run_recipe", Some(&overrides), None).is_ok()
    );
    assert!(reject_strict_recipe_type_overrides(true, "run_recipe", None, None).is_ok());
}

#[test]
fn test_validate_prepared_recipe_strict_rejects_metadata_raw_type() {
    let prepared = vec![PreparedRecipeQuery {
        query: RecipeQuery {
            name: "query__1.sql".to_string(),
            path: PathBuf::from("/tmp/recipes/test/query__1.sql"),
            order: 1,
            source: RecipeQuerySource::ManifestAnalysis {
                analysis_id: "analysis.test.query__1".to_string(),
            },
        },
        base_sql: "select __EXPR__".to_string(),
        parameter_specs: vec![RecipeParameterSpec {
            key: "expr".to_string(),
            name: "EXPR".to_string(),
            required: true,
            placeholder_type: Some("raw".to_string()),
            default_value: None,
            description: None,
            source: "metadata",
        }],
        analysis_unique_id: "analysis.test.query__1".to_string(),
        sql_source: RecipeSqlSource::CompiledCode,
    }];
    let err = validate_prepared_recipe_strict("test", &prepared)
        .expect_err("metadata raw type should be forbidden in strict mode");
    assert!(err.to_string().contains("Strict recipe mode forbids raw"));
}

#[test]
fn test_hash_executed_sql_matches_sha256_and_is_order_sensitive() {
    assert_eq!(
        hash_executed_sql(&["abc"]),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        hash_executed_sql(&["select 1", "select 2"]),
        hash_executed_sql(&["select 1\nselect 2"])
    );
    assert_ne!(
        hash_executed_sql(&["select 1", "select 2"]),
        hash_executed_sql(&["select 2", "select 1"])
    );
}

#[test]
fn test_recipe_query_jinja_markers_detects_comment_blocks() {
    let markers = recipe_query_jinja_markers("{# comment #}\nselect 1");
    assert_eq!(markers, vec!["{#"]);
}

#[test]
fn test_recipe_query_jinja_markers_ignores_sql_literals() {
    let markers = recipe_query_jinja_markers(
        "select '{{' as open_token, '{%' as block_token, '{#' as comment_token",
    );
    assert_eq!(markers.len(), 0);
}

#[test]
fn test_recipe_query_jinja_markers_ignores_sql_comments() {
    let markers = recipe_query_jinja_markers(
        "-- {{ in line comment }}\nselect 1 /* {% in block comment %} */",
    );
    assert_eq!(markers.len(), 0);
}

#[test]
fn test_recipe_query_jinja_markers_ignores_backslash_escaped_quote_literals() {
    let markers =
        recipe_query_jinja_markers("select E'It\\'s {{ok}} and {% raw %} and {# note #}' as msg");
    assert_eq!(markers.len(), 0);
}

#[test]
fn test_recipe_query_jinja_markers_detects_after_standard_sql_backslash_literal() {
    let markers = recipe_query_jinja_markers("select 'C:\\' as path; {{ ref('model') }}");
    assert_eq!(markers, vec!["{{"]);
}

#[test]
fn test_recipe_query_jinja_markers_ignores_dollar_quoted_literals() {
    let markers = recipe_query_jinja_markers("select $$ {{ok}} {% block %} {# note #} $$ as body");
    assert_eq!(markers.len(), 0);
}

#[test]
fn test_recipe_query_jinja_markers_ignores_tagged_dollar_quoted_literals() {
    let markers =
        recipe_query_jinja_markers("select $tag$ {{ok}} {% block %} {# note #} $tag$ as body");
    assert_eq!(markers.len(), 0);
}
