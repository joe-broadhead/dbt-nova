//! Schema validation tests for fixture manifests.
use std::fs;

use jsonschema::draft202012;
use serde_json::Value;

fn load_json(path: &str) -> Value {
    let contents = fs::read_to_string(path).expect("Failed to read JSON file");
    serde_json::from_str(&contents).expect("Failed to parse JSON file")
}

#[test]
fn nova_recipe_schema_accepts_typed_parameters_and_output_columns() {
    let schema = load_json("schemas/nova/v0.json");
    let compiled = draft202012::options()
        .build(&schema)
        .expect("Failed to compile nova schema");

    let valid = serde_json::json!({
        "nova": {
            "recipe": {
                "parameters": {
                    "COUNTRY_CODE": {
                        "type": "string",
                        "required": true,
                        "description": "ISO country code"
                    },
                    "TOP_N": {
                        "type": "number",
                        "required": false,
                        "default": 10
                    }
                },
                "output_columns": [
                    { "name": "country_code", "type": "string", "nullable": false },
                    { "name": "revenue", "type": "numeric", "description": "Gross revenue" }
                ]
            }
        }
    });
    assert!(
        compiled.is_valid(&valid),
        "valid recipe metadata should pass schema validation"
    );

    let array_parameters = serde_json::json!({
        "nova": {
            "recipe": {
                "parameters": [
                    { "name": "START_DATE", "type": "string", "required": true }
                ],
                "output_columns": [
                    { "name": "week_start", "type": "date" }
                ]
            }
        }
    });
    assert!(
        compiled.is_valid(&array_parameters),
        "array parameter form should pass schema validation"
    );

    let invalid_output_column = serde_json::json!({
        "nova": {
            "recipe": {
                "output_columns": [
                    { "type": "string" }
                ]
            }
        }
    });
    assert!(
        !compiled.is_valid(&invalid_output_column),
        "output columns must declare a name"
    );

    let recipe_fixture = load_json("tests/fixtures/recipes_by_analysis.json");
    assert!(
        compiled.is_valid(
            &recipe_fixture["nodes"]["analysis.test.analysis__weekly_headline__01"]["meta"]
        ),
        "fixture recipe metadata should pass schema validation"
    );
}

#[test]
fn fixture_manifest_matches_dbt_schema_v12() {
    let schema = load_json("schemas/dbt/manifest_v12.json");
    let instance = load_json("tests/fixtures/nova_manifest.json");
    let compiled = draft202012::options()
        .build(&schema)
        .expect("Failed to compile dbt schema");

    if !compiled.is_valid(&instance) {
        let messages: Vec<String> = compiled
            .iter_errors(&instance)
            .take(5)
            .map(|e| e.to_string())
            .collect();
        panic!(
            "Fixture manifest does not match dbt v12 schema. Sample errors: {:?}",
            messages
        );
    }
}
