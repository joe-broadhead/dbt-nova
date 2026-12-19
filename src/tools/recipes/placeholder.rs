use std::collections::HashMap;

use serde_json::Value as JsonValue;

use crate::error::{DbtNovaError, Result};

pub(super) fn normalize_recipe_query_key(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

/// SQL string escaping rules for the active warehouse provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SqlStringDialect {
    /// Standard SQL string literals: quote escaping only (`''`).
    Standard,
    /// Dialects where backslash escapes are honoured in string literals.
    BackslashEscape,
    /// PostgreSQL-style string literals (PostgreSQL, DuckDB): standard by default,
    /// backslash escapes in `E'...'`.
    Postgres,
}

impl SqlStringDialect {
    #[must_use]
    pub(super) fn from_provider(provider: &str) -> Self {
        match provider.trim().to_ascii_lowercase().as_str() {
            "bigquery" | "databricks" | "snowflake" => Self::BackslashEscape,
            "duckdb" | "postgres" | "postgresql" => Self::Postgres,
            _ => Self::Standard,
        }
    }
}

/// Preferred SQL bind marker syntax for the active warehouse provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PlaceholderBindStyle {
    /// Provider has no supported named bind parameter syntax.
    None,
    /// Named bind parameters use `:name` (`DuckDB`, `Snowflake`, `Databricks`, `PostgreSQL`).
    Colon,
    /// Named bind parameters use `@name` (`BigQuery`).
    At,
}

impl PlaceholderBindStyle {
    #[must_use]
    pub(super) fn from_provider(provider: &str) -> Self {
        match provider.trim().to_ascii_lowercase().as_str() {
            "bigquery" => Self::At,
            "databricks" | "duckdb" | "postgres" | "postgresql" | "snowflake" => Self::Colon,
            _ => Self::None,
        }
    }

    fn marker(self, name: &str) -> Option<String> {
        match self {
            Self::None => None,
            Self::Colon => Some(format!(":{name}")),
            Self::At => Some(format!("@{name}")),
        }
    }
}

/// Options controlling recipe placeholder rendering.
#[derive(Debug, Clone, Copy)]
pub(super) struct PlaceholderRenderOptions {
    pub(super) dialect: SqlStringDialect,
    pub(super) bind_style: PlaceholderBindStyle,
    pub(super) prefer_binds: bool,
    pub(super) strict: bool,
}

impl PlaceholderRenderOptions {
    #[must_use]
    pub(super) fn literal(dialect: SqlStringDialect, strict: bool) -> Self {
        Self {
            dialect,
            bind_style: PlaceholderBindStyle::None,
            prefer_binds: false,
            strict,
        }
    }
}

/// Rendered recipe SQL plus any bind parameters generated for preferred binds.
#[derive(Debug, Clone)]
pub(super) struct RenderedPlaceholderSql {
    pub(super) sql: String,
    pub(super) bind_parameters: HashMap<String, JsonValue>,
}

pub(super) fn resolve_placeholder_value_type<'a>(
    key: &str,
    parameter_types: Option<&'a HashMap<String, String>>,
) -> Option<&'a str> {
    let lookup = [
        key.to_string(),
        key.to_ascii_lowercase(),
        key.to_ascii_uppercase(),
        normalize_recipe_query_key(key),
    ];

    parameter_types.and_then(|types| {
        for candidate in &lookup {
            if let Some(value) = types.get(candidate) {
                return Some(value.as_str());
            }
        }
        None
    })
}

fn get_parameter_value<'a>(
    key: &str,
    parameters: &'a HashMap<String, JsonValue>,
) -> Option<&'a JsonValue> {
    let lookup = [
        key.to_string(),
        key.to_ascii_lowercase(),
        key.to_ascii_uppercase(),
        normalize_recipe_query_key(key),
    ];
    for candidate in &lookup {
        if let Some(value) = parameters.get(candidate) {
            return Some(value);
        }
    }
    None
}

fn is_token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

pub(super) fn parse_placeholder_at(text: &str, index: usize) -> Option<(usize, usize, String)> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    if index + 1 >= len || bytes[index] != b'_' || bytes[index + 1] != b'_' {
        return None;
    }
    let name_start = index + 2;
    if name_start >= len || !is_token_char(bytes[name_start]) {
        return None;
    }

    let mut name_end = name_start;
    while name_end + 1 < len {
        if bytes[name_end] == b'_' && bytes[name_end + 1] == b'_' {
            break;
        }
        if !is_token_char(bytes[name_end]) {
            return None;
        }
        name_end += 1;
    }

    if name_end + 1 >= len || bytes[name_end] != b'_' || bytes[name_end + 1] != b'_' {
        return None;
    }

    let token = std::str::from_utf8(&bytes[name_start..name_end]).ok()?;
    Some((index, name_end + 2, token.to_string()))
}

fn wrapping_quote(text: &str, start: usize, end: usize) -> Option<u8> {
    if start == 0 || end >= text.len() {
        return None;
    }
    let quote = text.as_bytes()[start - 1];
    if !matches!(quote, b'\'' | b'"') {
        return None;
    }
    (text.as_bytes()[end] == quote).then_some(quote)
}

fn is_escape_string_prefix(sql: &str, quote_index: usize) -> bool {
    if quote_index == 0 {
        return false;
    }
    let prefix_index = quote_index - 1;
    let bytes = sql.as_bytes();
    if !matches!(bytes[prefix_index], b'e' | b'E') {
        return false;
    }
    if prefix_index == 0 {
        return true;
    }
    !is_token_char(bytes[prefix_index - 1])
}

fn escape_sql_single_quote(value: &str, escape_backslash: bool) -> String {
    if escape_backslash {
        value.replace('\\', "\\\\").replace('\'', "''")
    } else {
        value.replace('\'', "''")
    }
}

fn escape_sql_double_quote(value: &str, escape_backslash: bool) -> String {
    if escape_backslash {
        value.replace('\\', "\\\\").replace('"', "\"\"")
    } else {
        value.replace('"', "\"\"")
    }
}

fn quote_or_escape_string(value: &str, quote: Option<u8>, escape_backslash: bool) -> String {
    match quote {
        Some(b'\'') => escape_sql_single_quote(value, escape_backslash),
        Some(b'"') => escape_sql_double_quote(value, escape_backslash),
        _ => format!("'{}'", escape_sql_single_quote(value, escape_backslash)),
    }
}

fn sanitize_sql_identifier(value: &str) -> Result<String> {
    let normalized = value.trim();
    if normalized.is_empty() {
        return Err(DbtNovaError::InvalidParams(
            "Identifier parameter is empty".to_string(),
        ));
    }
    if !normalized
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '`' | '"'))
    {
        return Err(DbtNovaError::InvalidParams(format!(
            "Identifier parameter contains invalid characters: {normalized}"
        )));
    }
    Ok(normalized.to_string())
}

#[must_use]
pub(super) fn is_raw_placeholder_type(placeholder_type: &str) -> bool {
    matches!(
        placeholder_type.trim().to_ascii_lowercase().as_str(),
        "raw" | "expression" | "sql"
    )
}

/// Reject raw SQL placeholder types when strict recipe mode is active.
///
/// # Errors
/// Returns an invalid parameter error when strict mode forbids the placeholder type.
pub(super) fn ensure_placeholder_type_permitted(
    placeholder_type: &str,
    strict: bool,
    context: &str,
) -> Result<()> {
    if strict && is_raw_placeholder_type(placeholder_type) {
        return Err(DbtNovaError::InvalidParams(format!(
            "Strict recipe mode forbids raw SQL placeholder type '{}' for {context}; use a typed scalar or identifier placeholder",
            placeholder_type.trim()
        )));
    }
    Ok(())
}

fn escape_backslash_for_context(
    sql: &str,
    dialect: SqlStringDialect,
    quote: Option<u8>,
    start: usize,
) -> bool {
    match dialect {
        SqlStringDialect::BackslashEscape => true,
        SqlStringDialect::Postgres => {
            quote == Some(b'\'') && start > 0 && is_escape_string_prefix(sql, start - 1)
        }
        SqlStringDialect::Standard => false,
    }
}

pub(super) fn coerce_placeholder_value(
    value: &JsonValue,
    placeholder_type: &str,
    quote: Option<u8>,
    escape_backslash: bool,
) -> Result<String> {
    match placeholder_type {
        "identifier" | "ident" | "id" => match value {
            JsonValue::String(text) => Ok(sanitize_sql_identifier(text)?),
            JsonValue::Number(number) => Ok(number.to_string()),
            JsonValue::Bool(flag) => Ok(flag.to_string()),
            _ => Err(DbtNovaError::InvalidParams(format!(
                "Identifier placeholder expects a string or numeric JSON value: {value}"
            ))),
        },
        "number" | "numeric" | "int" | "integer" | "float" | "decimal" => match value {
            JsonValue::Number(number) => Ok(number.to_string()),
            JsonValue::String(text) => {
                if text.parse::<f64>().is_ok() {
                    Ok(text.clone())
                } else {
                    Err(DbtNovaError::InvalidParams(format!(
                        "Expected numeric value for placeholder, got: {text}"
                    )))
                }
            }
            JsonValue::Bool(flag) => Ok(if *flag {
                "1".to_string()
            } else {
                "0".to_string()
            }),
            _ => Err(DbtNovaError::InvalidParams(format!(
                "Expected numeric value for placeholder: {value}"
            ))),
        },
        "boolean" | "bool" => match value {
            JsonValue::Bool(flag) => Ok(if *flag {
                "true".to_string()
            } else {
                "false".to_string()
            }),
            JsonValue::String(text) => {
                let value = text.trim().to_ascii_lowercase();
                match value.as_str() {
                    "true" | "t" | "1" => Ok("true".to_string()),
                    "false" | "f" | "0" => Ok("false".to_string()),
                    _ => Err(DbtNovaError::InvalidParams(format!(
                        "Expected boolean string for placeholder, got: {text}"
                    ))),
                }
            }
            JsonValue::Number(number) => Ok(if number.to_string() == "0" {
                "false"
            } else {
                "true"
            }
            .to_string()),
            _ => Err(DbtNovaError::InvalidParams(format!(
                "Expected boolean value for placeholder: {value}"
            ))),
        },
        "raw" | "expression" | "sql" => match value {
            JsonValue::String(text) => Ok(text.clone()),
            _ => Ok(value.to_string()),
        },
        _ => match value {
            JsonValue::String(text) => Ok(quote_or_escape_string(text, quote, escape_backslash)),
            JsonValue::Bool(flag) => Ok(if *flag {
                "true".to_string()
            } else {
                "false".to_string()
            }),
            JsonValue::Number(number) => Ok(number.to_string()),
            JsonValue::Null => Ok("NULL".to_string()),
            _ => Ok(quote_or_escape_string(
                &value.to_string(),
                quote,
                escape_backslash,
            )),
        },
    }
}

fn placeholder_can_bind(placeholder_type: &str, value: &JsonValue, quote: Option<u8>) -> bool {
    if matches!(
        placeholder_type,
        "identifier" | "ident" | "id" | "raw" | "expression" | "sql"
    ) {
        return false;
    }
    match value {
        JsonValue::String(_) => matches!(quote, None | Some(b'\'')),
        JsonValue::Number(_) | JsonValue::Bool(_) => quote.is_none(),
        JsonValue::Null | JsonValue::Array(_) | JsonValue::Object(_) => false,
    }
}

/// Render runtime placeholders into SQL using dialect-aware escaping and optional binds.
///
/// # Errors
/// Returns an error for missing parameters, invalid coercion, or strict raw-type rejection.
pub(super) fn render_placeholder_sql(
    sql: &str,
    parameters: &HashMap<String, JsonValue>,
    parameter_types: Option<&HashMap<String, String>>,
    options: PlaceholderRenderOptions,
) -> Result<RenderedPlaceholderSql> {
    if parameters.is_empty() {
        return Ok(RenderedPlaceholderSql {
            sql: sql.to_string(),
            bind_parameters: HashMap::new(),
        });
    }

    let mut output = String::with_capacity(sql.len());
    let mut bind_parameters = HashMap::new();
    let bytes = sql.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if let Some((start, end, name)) = parse_placeholder_at(sql, i) {
            let placeholder_value = get_parameter_value(&name, parameters).ok_or_else(|| {
                DbtNovaError::InvalidParams(format!(
                    "Missing runtime parameter for placeholder '__{name}__'"
                ))
            })?;
            let placeholder_type = resolve_placeholder_value_type(&name, parameter_types)
                .unwrap_or("auto")
                .to_ascii_lowercase();
            ensure_placeholder_type_permitted(
                &placeholder_type,
                options.strict,
                &format!("placeholder '__{name}__'"),
            )?;
            let quote = wrapping_quote(sql, start, end);
            let inside_postgres_escape_string = options.dialect == SqlStringDialect::Postgres
                && quote == Some(b'\'')
                && start > 0
                && is_escape_string_prefix(sql, start - 1);

            if options.prefer_binds
                && !inside_postgres_escape_string
                && placeholder_can_bind(&placeholder_type, placeholder_value, quote)
                && let Some(marker) = options.bind_style.marker(&name)
            {
                match quote {
                    None => {
                        output.push_str(&marker);
                        bind_parameters.insert(name.clone(), placeholder_value.clone());
                        i = end;
                        continue;
                    }
                    Some(b'\'') if matches!(placeholder_value, JsonValue::String(_)) => {
                        if output.ends_with('\'') {
                            output.pop();
                        }
                        output.push_str(&marker);
                        bind_parameters.insert(name.clone(), placeholder_value.clone());
                        i = if end < bytes.len() && bytes[end] == b'\'' {
                            end + 1
                        } else {
                            end
                        };
                        continue;
                    }
                    _ => {}
                }
            }

            let escape_backslash = escape_backslash_for_context(sql, options.dialect, quote, start);
            let replacement = coerce_placeholder_value(
                placeholder_value,
                &placeholder_type,
                quote,
                escape_backslash,
            )?;
            output.push_str(&replacement);
            i = end;
            continue;
        }

        let Some(next_char) = sql[i..].chars().next() else {
            return Err(DbtNovaError::ServerError(
                "Invalid SQL payload encoding".to_string(),
            ));
        };
        let next_width = next_char.len_utf8();
        output.push_str(&sql[i..i + next_width]);
        i += next_width;
    }

    Ok(RenderedPlaceholderSql {
        sql: output,
        bind_parameters,
    })
}

#[cfg(test)]
pub(super) fn apply_runtime_parameter_substitution(
    sql: &str,
    parameters: &HashMap<String, JsonValue>,
    parameter_types: Option<&HashMap<String, String>>,
) -> Result<String> {
    render_placeholder_sql(
        sql,
        parameters,
        parameter_types,
        PlaceholderRenderOptions::literal(SqlStringDialect::Standard, false),
    )
    .map(|rendered| rendered.sql)
}

pub(super) fn contains_query_placeholders(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if parse_placeholder_at(sql, i).is_some() {
            return true;
        }

        let Some(next_char) = sql[i..].chars().next() else {
            break;
        };
        i += next_char.len_utf8();
    }
    false
}
