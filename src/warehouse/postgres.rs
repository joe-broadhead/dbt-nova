#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::env;
use std::fmt::Write as _;
use std::pin::Pin;
use std::str::FromStr;
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures_util::TryStreamExt;
use serde_json::{Map as JsonMap, Value, json};
use tokio_postgres::config::SslMode;
use tokio_postgres::types::private::BytesMut;
use tokio_postgres::types::{Format, FromSql, IsNull, ToSql, Type, to_sql_checked};
use tokio_postgres::{Client, Config as PgConfig, NoTls, Row};
use tracing::warn;

use crate::error::{DbtNovaError, Result};
use crate::params::ExecuteSqlParams;
use crate::responses::SuccessResponse;
use crate::warehouse::SqlProvider;
use crate::warehouse::preflight::{
    PreflightReport, ProbePresence, build_configuration_failure_response, build_preflight_response,
    empty_preflight_probe_message, run_connectivity_check, run_optional_object_check,
};

const DEFAULT_ROW_LIMIT: u64 = 1_000;
const DEFAULT_BYTE_LIMIT: u64 = 25_000_000;
const DEFAULT_CONNECT_TIMEOUT_S: u64 = 10;
const DEFAULT_STATEMENT_TIMEOUT_S: u64 = 60;
const POSTGRES_EPOCH_DAYS: i64 = 10_957;
const POSTGRES_EPOCH_MICROS: i64 = POSTGRES_EPOCH_DAYS * 86_400 * 1_000_000;

fn pg_err(message: impl Into<String>) -> DbtNovaError {
    DbtNovaError::ServerError(format!("PostgreSQL error: {}", message.into()))
}

fn pg_config_error(message: impl Into<String>) -> DbtNovaError {
    DbtNovaError::InvalidParams(format!(
        "PostgreSQL configuration error: {}",
        message.into()
    ))
}

/// Configuration for read-only PostgreSQL SQL execution.
#[derive(Clone, Debug)]
pub struct PostgresConfig {
    pg: PgConfig,
    host_label: String,
    database: String,
    connect_timeout: Duration,
    statement_timeout_s: u64,
}

impl PostgresConfig {
    /// Build configuration from environment variables.
    ///
    /// # Errors
    /// Returns an error when required PostgreSQL configuration or credentials are missing or invalid.
    pub fn from_env() -> Result<Self> {
        let url = env::var("DBT_NOVA_POSTGRES_URL")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());

        let mut pg = if let Some(url) = url {
            PgConfig::from_str(&url).map_err(|_| {
                pg_config_error(
                    "DBT_NOVA_POSTGRES_URL is invalid; expected a postgres:// URL with valid parameters",
                )
            })?
        } else {
            let host = env::var("DBT_NOVA_POSTGRES_HOST")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| {
                    pg_config_error(
                        "DBT_NOVA_POSTGRES_HOST is required when DBT_NOVA_SQL_PROVIDER=postgres (or set DBT_NOVA_POSTGRES_URL)",
                    )
                })?;
            let port = env::var("DBT_NOVA_POSTGRES_PORT")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .map_or(Ok(5432u16), |value| {
                    value.parse::<u16>().map_err(|_| {
                        pg_config_error("DBT_NOVA_POSTGRES_PORT must be a valid TCP port")
                    })
                })?;
            if port == 0 {
                return Err(pg_config_error(
                    "DBT_NOVA_POSTGRES_PORT must be greater than zero",
                ));
            }
            let user = env::var("DBT_NOVA_POSTGRES_USER")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "postgres".to_string());
            let database = env::var("DBT_NOVA_POSTGRES_DB")
                .or_else(|_| env::var("DBT_NOVA_POSTGRES_DATABASE"))
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "postgres".to_string());

            let mut pg = PgConfig::new();
            pg.host(host)
                .port(port)
                .user(user)
                .dbname(database)
                .ssl_mode(SslMode::Disable);

            if let Some(password) = resolve_password_from_env()? {
                pg.password(password);
            }
            pg
        };

        if pg.get_ssl_mode() == SslMode::Require {
            return Err(pg_config_error(
                "PostgreSQL TLS (sslmode=require) is not supported by this build; use an sslmode that allows plaintext connections on a trusted private network or a local Unix socket",
            ));
        }
        if pg.get_application_name().is_none() {
            pg.application_name("dbt-nova");
        }

        let connect_timeout_s = env_u64(
            "DBT_NOVA_POSTGRES_CONNECT_TIMEOUT_S",
            DEFAULT_CONNECT_TIMEOUT_S,
        )
        .max(1);
        let connect_timeout = Duration::from_secs(connect_timeout_s);
        if pg.get_connect_timeout().is_none() {
            pg.connect_timeout(connect_timeout);
        }

        let statement_timeout_s = env_u64(
            "DBT_NOVA_POSTGRES_STATEMENT_TIMEOUT_S",
            DEFAULT_STATEMENT_TIMEOUT_S,
        )
        .max(1);
        let host_label = pg_host_label(&pg);
        let database = pg.get_dbname().unwrap_or("postgres").trim().to_string();
        if database.is_empty() {
            return Err(pg_config_error(
                "PostgreSQL database name must not be empty",
            ));
        }

        Ok(Self {
            pg,
            host_label,
            database,
            connect_timeout,
            statement_timeout_s,
        })
    }

    async fn connect(&self) -> Result<Client> {
        let (client, connection) =
            tokio::time::timeout(self.connect_timeout, self.pg.connect(NoTls))
                .await
                .map_err(|_| {
                    pg_err(format!(
                        "connection timed out after {}s",
                        self.connect_timeout.as_secs()
                    ))
                })?
                .map_err(|err| pg_err(format!("failed to connect: {err}")))?;
        tokio::spawn(async move {
            if let Err(err) = connection.await {
                warn!(error = %err, "PostgreSQL connection task ended with error");
            }
        });
        Ok(client)
    }
}

fn resolve_password_from_env() -> Result<Option<String>> {
    if let Some(password) = env::var("DBT_NOVA_POSTGRES_PASSWORD")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        return Ok(Some(password));
    }
    let Some(path) = env::var("DBT_NOVA_POSTGRES_PASSWORD_FILE")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let password = std::fs::read_to_string(&path)
        .map_err(|err| {
            pg_config_error(format!(
                "failed to read DBT_NOVA_POSTGRES_PASSWORD_FILE '{path}': {err}"
            ))
        })?
        .trim()
        .to_string();
    if password.is_empty() {
        return Err(pg_config_error(
            "DBT_NOVA_POSTGRES_PASSWORD_FILE must not be empty",
        ));
    }
    Ok(Some(password))
}

fn env_u64(key: &str, default: u64) -> u64 {
    env::var(key)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

fn pg_host_label(pg: &PgConfig) -> String {
    let Some(host) = pg.get_hosts().first() else {
        return "localhost".to_string();
    };
    match host {
        tokio_postgres::config::Host::Tcp(host) => host.clone(),
        tokio_postgres::config::Host::Unix(path) => path.display().to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RewrittenSql {
    sql: String,
    ordered_parameters: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RewriteState {
    Code,
    SingleQuotedString,
    DoubleQuotedIdentifier,
    LineComment,
    BlockComment,
}

fn is_identifier_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_identifier_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn rewrite_named_parameters(
    statement: &str,
    parameters: &HashMap<String, Value>,
) -> Result<RewrittenSql> {
    let mut rewritten = String::with_capacity(statement.len());
    let mut ordered_parameters: Vec<String> = Vec::new();
    let mut parameter_indexes: HashMap<String, usize> = HashMap::new();
    let mut state = RewriteState::Code;
    let bytes = statement.as_bytes();
    let mut index = 0usize;

    while index < bytes.len() {
        match state {
            RewriteState::Code => {
                if bytes[index] == b'\'' {
                    rewritten.push('\'');
                    index += 1;
                    state = RewriteState::SingleQuotedString;
                    continue;
                }
                if bytes[index] == b'"' {
                    rewritten.push('"');
                    index += 1;
                    state = RewriteState::DoubleQuotedIdentifier;
                    continue;
                }
                if bytes[index] == b'-' && index + 1 < bytes.len() && bytes[index + 1] == b'-' {
                    rewritten.push_str("--");
                    index += 2;
                    state = RewriteState::LineComment;
                    continue;
                }
                if bytes[index] == b'/' && index + 1 < bytes.len() && bytes[index + 1] == b'*' {
                    rewritten.push_str("/*");
                    index += 2;
                    state = RewriteState::BlockComment;
                    continue;
                }
                if bytes[index] == b':' {
                    if index + 1 < bytes.len() && bytes[index + 1] == b':' {
                        rewritten.push_str("::");
                        index += 2;
                        continue;
                    }
                    if index + 1 < bytes.len() && is_identifier_start(bytes[index + 1]) {
                        let mut end = index + 2;
                        while end < bytes.len() && is_identifier_continue(bytes[end]) {
                            end += 1;
                        }
                        let name = &statement[index + 1..end];
                        if !parameters.contains_key(name) {
                            return Err(DbtNovaError::InvalidParams(format!(
                                "Missing value for SQL parameter :{name}"
                            )));
                        }
                        let parameter_index = if let Some(existing) = parameter_indexes.get(name) {
                            *existing
                        } else {
                            let new_index = ordered_parameters.len() + 1;
                            ordered_parameters.push(name.to_string());
                            parameter_indexes.insert(name.to_string(), new_index);
                            new_index
                        };
                        let _ = write!(&mut rewritten, "${parameter_index}");
                        index = end;
                        continue;
                    }
                    rewritten.push(':');
                    index += 1;
                    continue;
                }

                let next = statement[index..]
                    .chars()
                    .next()
                    .ok_or_else(|| pg_err("failed to parse SQL while rewriting"))?;
                rewritten.push(next);
                index += next.len_utf8();
            }
            RewriteState::SingleQuotedString => {
                if bytes[index] == b'\'' {
                    if index + 1 < bytes.len() && bytes[index + 1] == b'\'' {
                        rewritten.push_str("''");
                        index += 2;
                    } else {
                        rewritten.push('\'');
                        index += 1;
                        state = RewriteState::Code;
                    }
                    continue;
                }
                let next = statement[index..]
                    .chars()
                    .next()
                    .ok_or_else(|| pg_err("failed to parse SQL while rewriting"))?;
                rewritten.push(next);
                index += next.len_utf8();
            }
            RewriteState::DoubleQuotedIdentifier => {
                if bytes[index] == b'"' {
                    if index + 1 < bytes.len() && bytes[index + 1] == b'"' {
                        rewritten.push_str("\"\"");
                        index += 2;
                    } else {
                        rewritten.push('"');
                        index += 1;
                        state = RewriteState::Code;
                    }
                    continue;
                }
                let next = statement[index..]
                    .chars()
                    .next()
                    .ok_or_else(|| pg_err("failed to parse SQL while rewriting"))?;
                rewritten.push(next);
                index += next.len_utf8();
            }
            RewriteState::LineComment => {
                let next = statement[index..]
                    .chars()
                    .next()
                    .ok_or_else(|| pg_err("failed to parse SQL while rewriting"))?;
                rewritten.push(next);
                index += next.len_utf8();
                if next == '\n' {
                    state = RewriteState::Code;
                }
            }
            RewriteState::BlockComment => {
                if bytes[index] == b'*' && index + 1 < bytes.len() && bytes[index + 1] == b'/' {
                    rewritten.push_str("*/");
                    index += 2;
                    state = RewriteState::Code;
                    continue;
                }
                let next = statement[index..]
                    .chars()
                    .next()
                    .ok_or_else(|| pg_err("failed to parse SQL while rewriting"))?;
                rewritten.push(next);
                index += next.len_utf8();
            }
        }
    }

    Ok(RewrittenSql {
        sql: rewritten,
        ordered_parameters,
    })
}

#[derive(Debug)]
enum PgParam {
    Null,
    Bool(bool),
    I64(i64),
    F64(f64),
    Text(String),
}

impl ToSql for PgParam {
    fn to_sql(
        &self,
        _ty: &Type,
        out: &mut BytesMut,
    ) -> std::result::Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match self {
            Self::Null => Ok(IsNull::Yes),
            Self::Bool(flag) => {
                out.extend_from_slice(if *flag { b"true" } else { b"false" });
                Ok(IsNull::No)
            }
            Self::I64(value) => {
                out.extend_from_slice(value.to_string().as_bytes());
                Ok(IsNull::No)
            }
            Self::F64(value) => {
                out.extend_from_slice(value.to_string().as_bytes());
                Ok(IsNull::No)
            }
            Self::Text(value) => {
                out.extend_from_slice(value.as_bytes());
                Ok(IsNull::No)
            }
        }
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }

    fn encode_format(&self, _ty: &Type) -> Format {
        Format::Text
    }

    to_sql_checked!();
}

fn json_to_pg_param(value: &Value) -> Result<PgParam> {
    match value {
        Value::Null => Ok(PgParam::Null),
        Value::Bool(flag) => Ok(PgParam::Bool(*flag)),
        Value::Number(number) => {
            if let Some(signed) = number.as_i64() {
                return Ok(PgParam::I64(signed));
            }
            if let Some(unsigned) = number.as_u64() {
                let signed = i64::try_from(unsigned).map_err(|_| {
                    DbtNovaError::InvalidParams(format!(
                        "SQL parameter value {unsigned} exceeds signed 64-bit integer range"
                    ))
                })?;
                return Ok(PgParam::I64(signed));
            }
            if let Some(float) = number.as_f64() {
                return Ok(PgParam::F64(float));
            }
            Err(DbtNovaError::InvalidParams(format!(
                "Unsupported numeric SQL parameter value: {number}"
            )))
        }
        Value::String(text) => Ok(PgParam::Text(text.clone())),
        Value::Array(_) | Value::Object(_) => Err(DbtNovaError::InvalidParams(
            "SQL parameters must be scalar values (null, bool, number, or string)".to_string(),
        )),
    }
}

fn build_bind_values(
    order: &[String],
    parameters: &HashMap<String, Value>,
) -> Result<Vec<PgParam>> {
    order
        .iter()
        .map(|name| {
            let value = parameters.get(name).ok_or_else(|| {
                DbtNovaError::InvalidParams(format!("Missing value for SQL parameter :{name}"))
            })?;
            json_to_pg_param(value)
        })
        .collect()
}

struct PgRaw(Vec<u8>);

impl FromSql<'_> for PgRaw {
    fn from_sql(
        _ty: &Type,
        raw: &[u8],
    ) -> std::result::Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(raw.to_vec()))
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }
}

fn read_i16(raw: &[u8]) -> Result<i16> {
    let bytes: [u8; 2] = raw
        .get(..2)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| pg_err("invalid PostgreSQL int2 value"))?;
    Ok(i16::from_be_bytes(bytes))
}

fn read_i32(raw: &[u8]) -> Result<i32> {
    let bytes: [u8; 4] = raw
        .get(..4)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| pg_err("invalid PostgreSQL int4 value"))?;
    Ok(i32::from_be_bytes(bytes))
}

fn read_i64(raw: &[u8]) -> Result<i64> {
    let bytes: [u8; 8] = raw
        .get(..8)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| pg_err("invalid PostgreSQL int8 value"))?;
    Ok(i64::from_be_bytes(bytes))
}

fn read_u16(raw: &[u8]) -> Result<u16> {
    let bytes: [u8; 2] = raw
        .get(..2)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| pg_err("invalid PostgreSQL u16 value"))?;
    Ok(u16::from_be_bytes(bytes))
}

fn read_u32(raw: &[u8]) -> Result<u32> {
    let bytes: [u8; 4] = raw
        .get(..4)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| pg_err("invalid PostgreSQL u32 value"))?;
    Ok(u32::from_be_bytes(bytes))
}

fn div_rem_floor(value: i64, divisor: i64) -> (i64, i64) {
    let mut quotient = value / divisor;
    let mut remainder = value % divisor;
    if remainder < 0 {
        quotient -= 1;
        remainder += divisor;
    }
    (quotient, remainder)
}

fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    let days = days_since_epoch + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_phase = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_phase + 2) / 5 + 1;
    let month = month_phase + if month_phase < 10 { 3 } else { -9 };
    let year = year + i64::from(month <= 2);
    (year, month, day)
}

fn format_date(year: i64, month: i64, day: i64) -> String {
    if (0..=9999).contains(&year) {
        format!("{year:04}-{month:02}-{day:02}")
    } else {
        format!("{year}-{month:02}-{day:02}")
    }
}

fn format_time_of_day(seconds_of_day: i64, nanos: i64) -> String {
    let hours = seconds_of_day / 3_600;
    let minutes = (seconds_of_day % 3_600) / 60;
    let seconds = seconds_of_day % 60;
    if nanos == 0 {
        return format!("{hours:02}:{minutes:02}:{seconds:02}");
    }
    let mut fraction = format!("{nanos:09}");
    while fraction.ends_with('0') {
        fraction.pop();
    }
    format!("{hours:02}:{minutes:02}:{seconds:02}.{fraction}")
}

fn pg_date_to_iso(days_since_2000: i32) -> String {
    let (year, month, day) = civil_from_days(i64::from(days_since_2000) + POSTGRES_EPOCH_DAYS);
    format_date(year, month, day)
}

fn pg_timestamp_to_iso(micros_since_2000: i64, with_timezone: bool) -> String {
    let micros_since_epoch = micros_since_2000.saturating_add(POSTGRES_EPOCH_MICROS);
    let (days, micros_of_day) = div_rem_floor(micros_since_epoch, 86_400_000_000);
    let (year, month, day) = civil_from_days(days);
    let seconds_of_day = micros_of_day / 1_000_000;
    let nanos = (micros_of_day % 1_000_000) * 1_000;
    let suffix = if with_timezone { "Z" } else { "" };
    format!(
        "{}T{}{}",
        format_date(year, month, day),
        format_time_of_day(seconds_of_day, nanos),
        suffix
    )
}

fn pg_time_to_iso(micros_of_day: i64) -> String {
    let micros = micros_of_day.rem_euclid(86_400_000_000);
    format_time_of_day(micros / 1_000_000, (micros % 1_000_000) * 1_000)
}

fn pg_numeric_to_string(raw: &[u8]) -> Result<String> {
    let ndigits = usize::from(read_u16(raw)?);
    let weight = i32::from(read_i16(raw.get(2..).unwrap_or_default())?);
    let sign = read_u16(raw.get(4..).unwrap_or_default())?;
    let dscale = usize::from(read_u16(raw.get(6..).unwrap_or_default())?);
    let digits_bytes = raw.get(8..).unwrap_or_default();
    if digits_bytes.len() < ndigits * 2 {
        return Err(pg_err("invalid PostgreSQL numeric value"));
    }
    let mut digits = Vec::with_capacity(ndigits);
    for index in 0..ndigits {
        digits.push(read_u16(&digits_bytes[index * 2..])?);
    }

    match sign {
        0xC000 => return Ok("NaN".to_string()),
        0xD000 => return Ok("Infinity".to_string()),
        0xF000 => return Ok("-Infinity".to_string()),
        _ => {}
    }

    let digit_at = |power: i32| -> u16 {
        weight
            .checked_sub(power)
            .and_then(|index| usize::try_from(index).ok())
            .and_then(|index| digits.get(index).copied())
            .unwrap_or(0)
    };

    let mut integer_part = String::new();
    if weight < 0 {
        integer_part.push('0');
    } else {
        for power in (0..=weight).rev() {
            let digit = digit_at(power);
            if power == weight {
                let _ = write!(&mut integer_part, "{digit}");
            } else {
                let _ = write!(&mut integer_part, "{digit:04}");
            }
        }
        if integer_part.is_empty() {
            integer_part.push('0');
        }
    }

    let mut result = String::new();
    if sign == 0x4000 && (ndigits != 0 && digits.iter().any(|digit| *digit != 0)) {
        result.push('-');
    }
    result.push_str(&integer_part);

    if dscale > 0 {
        let groups = dscale.div_ceil(4);
        let mut fractional = String::new();
        for step in 1..=groups {
            let digit = match u16::try_from(step) {
                Ok(step) => digit_at(-i32::from(step)),
                Err(_) => 0,
            };
            let _ = write!(&mut fractional, "{digit:04}");
        }
        fractional.truncate(dscale);
        result.push('.');
        result.push_str(&fractional);
    }
    Ok(result)
}

fn format_uuid(raw: &[u8]) -> Result<String> {
    if raw.len() != 16 {
        return Err(pg_err("invalid PostgreSQL uuid value"));
    }
    let mut output = String::with_capacity(36);
    for (index, byte) in raw.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            output.push('-');
        }
        let _ = write!(&mut output, "{byte:02x}");
    }
    Ok(output)
}

fn decode_pg_value(ty: &Type, raw: &[u8]) -> Result<Value> {
    match ty.name() {
        "bool" => Ok(Value::Bool(raw.first().is_some_and(|byte| *byte != 0))),
        "char" => Ok(Value::String(
            raw.first()
                .map_or(String::new(), |byte| (*byte as char).to_string()),
        )),
        "int2" => Ok(json!(read_i16(raw)?)),
        "int4" => Ok(json!(read_i32(raw)?)),
        "int8" => Ok(json!(read_i64(raw)?)),
        "oid" => Ok(json!(read_u32(raw)?)),
        "float4" => {
            let bytes: [u8; 4] = raw
                .get(..4)
                .and_then(|slice| slice.try_into().ok())
                .ok_or_else(|| pg_err("invalid PostgreSQL float4 value"))?;
            Ok(json!(f32::from_be_bytes(bytes)))
        }
        "float8" => {
            let bytes: [u8; 8] = raw
                .get(..8)
                .and_then(|slice| slice.try_into().ok())
                .ok_or_else(|| pg_err("invalid PostgreSQL float8 value"))?;
            Ok(json!(f64::from_be_bytes(bytes)))
        }
        "numeric" => Ok(Value::String(pg_numeric_to_string(raw)?)),
        "text" | "varchar" | "bpchar" | "name" | "citext" | "unknown" => {
            Ok(Value::String(String::from_utf8_lossy(raw).to_string()))
        }
        "bytea" => Ok(Value::String(
            base64::engine::general_purpose::STANDARD.encode(raw),
        )),
        "date" => Ok(Value::String(pg_date_to_iso(read_i32(raw)?))),
        "time" | "timetz" => Ok(Value::String(pg_time_to_iso(read_i64(raw)?))),
        "timestamp" => Ok(Value::String(pg_timestamp_to_iso(read_i64(raw)?, false))),
        "timestamptz" => Ok(Value::String(pg_timestamp_to_iso(read_i64(raw)?, true))),
        "interval" => {
            let micros = read_i64(raw)?;
            let days = read_i32(raw.get(8..).unwrap_or_default())?;
            let months = read_i32(raw.get(12..).unwrap_or_default())?;
            Ok(json!({
                "months": months,
                "days": days,
                "micros": micros,
            }))
        }
        "uuid" => Ok(Value::String(format_uuid(raw)?)),
        "json" | "jsonb" => {
            let json_bytes = if ty.name() == "jsonb" {
                raw.get(1..)
                    .ok_or_else(|| pg_err("invalid PostgreSQL jsonb value"))?
            } else {
                raw
            };
            Ok(serde_json::from_slice(json_bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(json_bytes).to_string())))
        }
        other => Err(pg_err(format!(
            "unsupported PostgreSQL column type '{other}'"
        ))),
    }
}

fn row_to_json(row: &Row) -> Result<Vec<Value>> {
    let mut values = Vec::with_capacity(row.len());
    for (index, column) in row.columns().iter().enumerate() {
        let raw: Option<PgRaw> = row
            .try_get(index)
            .map_err(|err| pg_err(format!("failed to read column {index}: {err}")))?;
        match raw {
            None => values.push(Value::Null),
            Some(PgRaw(bytes)) => values.push(decode_pg_value(column.type_(), &bytes)?),
        }
    }
    Ok(values)
}

fn normalized_limit(limit: Option<u64>, fallback: u64) -> u64 {
    limit.unwrap_or(fallback).max(1)
}

fn statement_timeout_ms(config: &PostgresConfig, wait_timeout_s: Option<u64>) -> u64 {
    let timeout_s = wait_timeout_s
        .filter(|seconds| *seconds > 0)
        .unwrap_or(config.statement_timeout_s)
        .max(1);
    timeout_s.saturating_mul(1_000)
}

fn read_only_transaction_statements(timeout_ms: u64) -> [String; 3] {
    [
        "BEGIN".to_string(),
        "SET TRANSACTION READ ONLY".to_string(),
        format!("SET LOCAL statement_timeout = {timeout_ms}"),
    ]
}

async fn begin_read_only_transaction(client: &Client, timeout_ms: u64) -> Result<()> {
    let statements = read_only_transaction_statements(timeout_ms);
    for (label, statement) in [
        ("begin transaction", &statements[0]),
        ("set transaction read only", &statements[1]),
        ("set statement_timeout", &statements[2]),
    ] {
        client
            .batch_execute(statement)
            .await
            .map_err(|err| pg_err(format!("failed to {label}: {err}")))?;
    }
    Ok(())
}

fn payload_fits_caps(
    returned_rows: u64,
    accumulated_bytes: u64,
    row_size_bytes: u64,
    row_limit: u64,
    byte_limit: u64,
) -> bool {
    let within_row_limit = returned_rows < row_limit;
    let within_byte_limit = accumulated_bytes.saturating_add(row_size_bytes) <= byte_limit;
    within_row_limit && within_byte_limit
}

async fn finish_read_only_transaction(client: &Client, commit: bool) -> Result<()> {
    let statement = if commit { "COMMIT" } else { "ROLLBACK" };
    client
        .batch_execute(statement)
        .await
        .map_err(|err| pg_err(format!("failed to finish transaction: {err}")))
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn execute_postgres_query(
    client: &Client,
    config: &PostgresConfig,
    statement_text: &str,
    parameters: &HashMap<String, Value>,
    row_limit: u64,
    byte_limit: u64,
    timeout_ms: u64,
) -> Result<Value> {
    let started = Instant::now();
    let rewritten = rewrite_named_parameters(statement_text, parameters)?;
    let bind_values = build_bind_values(&rewritten.ordered_parameters, parameters)?;

    begin_read_only_transaction(client, timeout_ms).await?;
    let execute_result: Result<Value> = async {
        let statement = client
            .prepare(&rewritten.sql)
            .await
            .map_err(|err| pg_err(format!("failed to prepare SQL statement: {err}")))?;
        let columns: Vec<String> = statement
            .columns()
            .iter()
            .map(|column| column.name().to_string())
            .collect();
        let column_types: Vec<String> = statement
            .columns()
            .iter()
            .map(|column| column.type_().name().to_ascii_uppercase())
            .collect();

        let mut stream = Box::pin(
            client
                .query_raw(&statement, bind_values.iter())
                .await
                .map_err(|err| pg_err(format!("failed to execute SQL statement: {err}")))?,
        );

        let mut rows = Vec::new();
        let mut accumulated_bytes = 0u64;
        let mut truncated = false;

        while let Some(row) = stream
            .try_next()
            .await
            .map_err(|err| pg_err(format!("failed while reading SQL rows: {err}")))?
        {
            let row_payload = Value::Array(row_to_json(&row)?);
            let row_size_bytes = u64::try_from(
                serde_json::to_vec(&row_payload)
                    .map_err(|err| pg_err(format!("failed to serialize row: {err}")))?
                    .len(),
            )
            .unwrap_or(u64::MAX);
            let returned_rows = u64::try_from(rows.len()).unwrap_or(u64::MAX);
            if payload_fits_caps(
                returned_rows,
                accumulated_bytes,
                row_size_bytes,
                row_limit,
                byte_limit,
            ) {
                rows.push(row_payload);
                accumulated_bytes = accumulated_bytes.saturating_add(row_size_bytes);
                continue;
            }
            truncated = true;
            break;
        }

        let total_row_count = u64::try_from(rows.len()).unwrap_or(u64::MAX);
        let payload = json!({
            "statement_id": uuid::Uuid::new_v4().to_string(),
            "state": "SUCCEEDED",
            "provider": "postgres",
            "postgres_host": config.host_label,
            "postgres_database": config.database,
            "read_only": true,
            "statement_timeout_ms": timeout_ms,
            "columns": columns,
            "column_types": column_types,
            "rows": rows,
            "elapsed_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "fetched_chunks": 1,
            "stats": {
                "total_row_count": if truncated { Value::Null } else { json!(total_row_count) },
                "total_byte_count": if truncated { Value::Null } else { json!(accumulated_bytes) },
                "total_chunk_count": 1,
            },
            "truncated": truncated,
        });
        let count = payload
            .get("rows")
            .and_then(Value::as_array)
            .map_or(0usize, Vec::len);
        serde_json::to_value(SuccessResponse::new(payload, count)).map_err(Into::into)
    }
    .await;

    match execute_result {
        Ok(payload) => {
            finish_read_only_transaction(client, true).await?;
            Ok(payload)
        }
        Err(err) => {
            let _ = finish_read_only_transaction(client, false).await;
            Err(err)
        }
    }
}

async fn execute_postgres(params: &ExecuteSqlParams) -> Result<Value> {
    let config = PostgresConfig::from_env()?;
    let statement_text = params.statement.trim();
    if statement_text.is_empty() {
        return Err(DbtNovaError::InvalidParams(
            "statement cannot be empty".to_string(),
        ));
    }
    let row_limit = normalized_limit(params.row_limit, DEFAULT_ROW_LIMIT);
    let byte_limit = normalized_limit(params.byte_limit, DEFAULT_BYTE_LIMIT);
    let timeout_ms = statement_timeout_ms(&config, params.wait_timeout_s);
    let parameters = params.parameters.clone().unwrap_or_default();
    let client = config.connect().await?;
    execute_postgres_query(
        &client,
        &config,
        statement_text,
        &parameters,
        row_limit,
        byte_limit,
        timeout_ms,
    )
    .await
}

fn normalize_preflight_identifier(segment: &str, context: &str) -> Result<String> {
    let trimmed = segment.trim();
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        || !trimmed
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
    {
        return Err(DbtNovaError::InvalidParams(format!(
            "Invalid {context} identifier segment '{segment}'"
        )));
    }
    Ok(trimmed.to_string())
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct NormalizedRelation {
    display: String,
    sql_reference: String,
}

fn normalize_preflight_relation(relation: &str) -> Result<NormalizedRelation> {
    let trimmed = relation.trim();
    if trimmed.is_empty() {
        return Err(DbtNovaError::InvalidParams(
            "preflight_relation cannot be empty".to_string(),
        ));
    }
    let parts: Vec<&str> = trimmed.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return Err(DbtNovaError::InvalidParams(format!(
            "Invalid relation '{trimmed}': expected table, schema.table, or catalog.schema.table"
        )));
    }
    let mut normalized_parts = Vec::with_capacity(parts.len());
    for part in parts {
        normalized_parts.push(normalize_preflight_identifier(part, "relation")?);
    }
    let display = normalized_parts.join(".");
    let sql_reference = normalized_parts
        .iter()
        .map(|part| format!("\"{part}\""))
        .collect::<Vec<_>>()
        .join(".");
    Ok(NormalizedRelation {
        display,
        sql_reference,
    })
}

fn detail_field(key: &str, value: impl AsRef<str>) -> JsonMap<String, Value> {
    let mut details = JsonMap::new();
    details.insert(key.to_string(), Value::String(value.as_ref().to_string()));
    details
}

async fn run_preflight_probe(
    client: &Client,
    sql: &str,
    bind_values: &[PgParam],
) -> Result<ProbePresence> {
    let mut stream = Box::pin(
        client
            .query_raw(sql, bind_values.iter())
            .await
            .map_err(|err| pg_err(format!("failed to execute preflight statement: {err}")))?,
    );
    match stream
        .try_next()
        .await
        .map_err(|err| pg_err(format!("failed to read preflight rows: {err}")))?
    {
        Some(_) => Ok(ProbePresence::Present),
        None => Ok(ProbePresence::Empty),
    }
}

fn postgres_metadata(
    config: Option<&PostgresConfig>,
    timeout_ms: Option<u64>,
) -> JsonMap<String, Value> {
    let mut metadata = JsonMap::new();
    metadata.insert(
        "postgres_host".to_string(),
        config.map_or(Value::Null, |config| {
            Value::String(config.host_label.clone())
        }),
    );
    metadata.insert(
        "postgres_database".to_string(),
        config.map_or(Value::Null, |config| Value::String(config.database.clone())),
    );
    metadata.insert(
        "statement_timeout_ms".to_string(),
        timeout_ms.map_or(Value::Null, |timeout| json!(timeout)),
    );
    metadata.insert("read_only".to_string(), Value::Bool(true));
    metadata
}

fn missing_configuration_preflight_payload(message: &str) -> Result<Value> {
    build_configuration_failure_response(
        "postgres",
        postgres_metadata(None, None),
        message.to_string(),
        "Set DBT_NOVA_POSTGRES_URL or DBT_NOVA_POSTGRES_HOST/USER/DATABASE for read-only PostgreSQL access",
    )
}

#[allow(clippy::too_many_lines)]
async fn preflight_postgres_async(params: &ExecuteSqlParams) -> Result<Value> {
    let config = match PostgresConfig::from_env() {
        Ok(config) => config,
        Err(err) => return missing_configuration_preflight_payload(&err.to_string()),
    };
    let timeout_ms = statement_timeout_ms(&config, params.wait_timeout_s);
    let metadata = postgres_metadata(Some(&config), Some(timeout_ms));
    let client = match config.connect().await {
        Ok(client) => client,
        Err(err) => {
            return build_configuration_failure_response(
                "postgres",
                metadata,
                err.to_string(),
                "Verify PostgreSQL host, port, database, and credentials",
            );
        }
    };

    if let Err(err) = begin_read_only_transaction(&client, timeout_ms).await {
        return build_configuration_failure_response(
            "postgres",
            metadata,
            err.to_string(),
            "Verify PostgreSQL allows read-only transactions",
        );
    }

    let mut report = PreflightReport::new();
    report.push_ok("configuration", JsonMap::new());
    run_connectivity_check(
        &mut report,
        "Verify PostgreSQL accepts read-only queries",
        || async {
            match run_preflight_probe(&client, "SELECT 1 AS connectivity_check", &[]).await? {
                ProbePresence::Present => Ok(()),
                ProbePresence::Empty => Err(pg_err(empty_preflight_probe_message("connectivity"))),
            }
        },
    )
    .await;

    run_optional_object_check(
        &mut report,
        params.preflight_catalog.as_deref(),
        "catalog_access",
        |catalog| normalize_preflight_identifier(catalog, "catalog"),
        |catalog| {
            let bind = [PgParam::Text(catalog.clone())];
            let statement =
                "SELECT schema_name FROM information_schema.schemata WHERE catalog_name = $1 LIMIT 1"
                    .to_string();
            let client = &client;
            async move {
                let rewritten = rewrite_named_parameters(&statement, &HashMap::new())?;
                run_preflight_probe(client, &rewritten.sql, &bind).await
            }
        },
        |catalog| detail_field("catalog", catalog),
        |catalog| detail_field("catalog", catalog),
        "Use an unquoted database/catalog identifier (letters, digits, underscore)",
        "Verify the database exists in information_schema.schemata",
        &empty_preflight_probe_message("catalog_access"),
    )
    .await;

    run_optional_object_check(
        &mut report,
        params.preflight_schema.as_deref(),
        "schema_access",
        |schema| normalize_preflight_identifier(schema, "schema"),
        |schema| {
            let bind = [PgParam::Text(schema.clone())];
            let statement =
                "SELECT schema_name FROM information_schema.schemata WHERE schema_name = $1 LIMIT 1"
                    .to_string();
            let client = &client;
            async move {
                let rewritten = rewrite_named_parameters(&statement, &HashMap::new())?;
                run_preflight_probe(client, &rewritten.sql, &bind).await
            }
        },
        |schema| detail_field("schema", schema),
        |schema| detail_field("schema", schema),
        "Use an unquoted schema identifier (letters, digits, underscore)",
        "Verify the schema exists in information_schema.schemata",
        &empty_preflight_probe_message("schema_access"),
    )
    .await;

    run_optional_object_check(
        &mut report,
        params.preflight_relation.as_deref(),
        "relation_access",
        normalize_preflight_relation,
        |relation| {
            let statement = format!(
                "SELECT 1 AS relation_access_check FROM {} LIMIT 1",
                relation.sql_reference
            );
            let client = &client;
            async move {
                let rewritten = rewrite_named_parameters(&statement, &HashMap::new())?;
                run_preflight_probe(client, &rewritten.sql, &[]).await
            }
        },
        |relation| detail_field("relation", relation),
        |relation| detail_field("relation", &relation.display),
        "Use table, schema.table, or catalog.schema.table with unquoted identifiers",
        "Verify the relation exists and is readable with the configured PostgreSQL role",
        &empty_preflight_probe_message("relation_access"),
    )
    .await;

    let _ = finish_read_only_transaction(&client, true).await;
    build_preflight_response("postgres", metadata, report)
}

pub struct PostgresProvider;

pub static POSTGRES_PROVIDER: PostgresProvider = PostgresProvider;

impl SqlProvider for PostgresProvider {
    fn name(&self) -> &'static str {
        "postgres"
    }

    fn read_only_capability(
        &self,
        _config: &crate::config::DbtNovaConfig,
    ) -> crate::warehouse::ReadOnlyCapability {
        crate::warehouse::ReadOnlyCapability {
            posture: crate::warehouse::ReadOnlyPosture::Enforced,
            basis: vec!["transaction_read_only", "statement_timeout"],
            external_access: crate::warehouse::ExternalAccess::OperatorManaged,
        }
    }

    fn execute<'a>(
        &'a self,
        params: &'a ExecuteSqlParams,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(execute_postgres(params))
    }

    fn preflight<'a>(
        &'a self,
        params: &'a ExecuteSqlParams,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(preflight_postgres_async(params))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_named_parameters_replaces_in_order_and_reuses_indexes() {
        let mut parameters = HashMap::new();
        parameters.insert("country".to_string(), json!("GB"));
        parameters.insert("week_start".to_string(), json!("2026-02-01"));

        let rewritten = rewrite_named_parameters(
            "select * from report where country = :country and week_start >= :week_start and country = :country",
            &parameters,
        )
        .expect("rewrite should succeed");

        assert_eq!(
            rewritten.sql,
            "select * from report where country = $1 and week_start >= $2 and country = $1"
        );
        assert_eq!(
            rewritten.ordered_parameters,
            vec!["country".to_string(), "week_start".to_string()]
        );
    }

    #[test]
    fn rewrite_named_parameters_skips_literals_comments_and_casts() {
        let mut parameters = HashMap::new();
        parameters.insert("country".to_string(), json!("GB"));

        let sql = "select ':country' as literal, value::double as casted -- :country\nfrom report /* :country */ where country = :country";
        let rewritten = rewrite_named_parameters(sql, &parameters)
            .expect("rewrite should preserve non-code contexts");

        assert_eq!(
            rewritten.sql,
            "select ':country' as literal, value::double as casted -- :country\nfrom report /* :country */ where country = $1"
        );
        assert_eq!(rewritten.ordered_parameters, vec!["country".to_string()]);
    }

    #[test]
    fn rewrite_named_parameters_requires_values() {
        let parameters = HashMap::new();
        let err =
            rewrite_named_parameters("select * from report where country = :country", &parameters)
                .expect_err("missing parameters should fail");
        assert!(
            err.to_string()
                .contains("Missing value for SQL parameter :country")
        );
    }

    #[test]
    fn build_bind_values_rejects_complex_values() {
        let mut parameters = HashMap::new();
        parameters.insert("invalid".to_string(), json!({"nested": true}));
        let err = build_bind_values(&["invalid".to_string()], &parameters)
            .expect_err("object value should fail");
        assert!(
            err.to_string()
                .contains("SQL parameters must be scalar values")
        );
    }

    #[test]
    fn normalize_preflight_relation_accepts_schema_table() {
        let relation =
            normalize_preflight_relation("analytics.orders").expect("relation should normalize");
        assert_eq!(relation.display, "analytics.orders");
        assert_eq!(relation.sql_reference, "\"analytics\".\"orders\"");
    }

    #[test]
    fn normalize_preflight_relation_rejects_invalid_identifier() {
        let err = normalize_preflight_relation("analytics.orders;drop")
            .expect_err("invalid relation should fail");
        assert!(
            err.to_string()
                .contains("Invalid relation identifier segment")
        );
    }

    #[test]
    fn read_only_transaction_sets_read_only_and_statement_timeout() {
        let statements = read_only_transaction_statements(30_000);
        assert_eq!(
            statements,
            [
                "BEGIN".to_string(),
                "SET TRANSACTION READ ONLY".to_string(),
                "SET LOCAL statement_timeout = 30000".to_string()
            ]
        );
    }

    #[test]
    fn payload_caps_enforce_row_and_byte_limits() {
        assert!(payload_fits_caps(0, 0, 10, 1, 10));
        assert!(!payload_fits_caps(1, 0, 10, 1, 100));
        assert!(!payload_fits_caps(0, 95, 10, 10, 100));
        assert!(payload_fits_caps(4, 90, 10, 5, 100));
    }

    #[test]
    fn statement_timeout_prefers_request_override_and_floor() {
        let config = PostgresConfig {
            pg: PgConfig::new(),
            host_label: "localhost".to_string(),
            database: "analytics".to_string(),
            connect_timeout: Duration::from_secs(10),
            statement_timeout_s: 60,
        };
        assert_eq!(statement_timeout_ms(&config, None), 60_000);
        assert_eq!(statement_timeout_ms(&config, Some(0)), 60_000);
        assert_eq!(statement_timeout_ms(&config, Some(5)), 5_000);
    }

    #[test]
    fn decode_pg_value_decodes_common_scalars() {
        assert_eq!(
            decode_pg_value(&Type::BOOL, &[1]).expect("bool"),
            json!(true)
        );
        assert_eq!(
            decode_pg_value(&Type::INT4, &42i32.to_be_bytes()).expect("int4"),
            json!(42)
        );
        assert_eq!(
            decode_pg_value(&Type::INT8, &(-9i64).to_be_bytes()).expect("int8"),
            json!(-9)
        );
        assert_eq!(
            decode_pg_value(&Type::FLOAT8, &1.5f64.to_be_bytes()).expect("float8"),
            json!(1.5)
        );
        assert_eq!(
            decode_pg_value(&Type::TEXT, b"GB").expect("text"),
            json!("GB")
        );
        assert_eq!(
            decode_pg_value(&Type::DATE, &0i32.to_be_bytes()).expect("date"),
            json!("2000-01-01")
        );
        assert_eq!(
            decode_pg_value(&Type::TIMESTAMP, &0i64.to_be_bytes()).expect("timestamp"),
            json!("2000-01-01T00:00:00")
        );
        assert_eq!(
            decode_pg_value(&Type::TIMESTAMPTZ, &0i64.to_be_bytes()).expect("timestamptz"),
            json!("2000-01-01T00:00:00Z")
        );
        assert_eq!(
            decode_pg_value(&Type::TIMESTAMP, &(1_500_000i64).to_be_bytes())
                .expect("timestamp frac"),
            json!("2000-01-01T00:00:01.5")
        );
    }

    #[test]
    fn pg_numeric_to_string_handles_scale_and_sign() {
        // 12.34 = digits [12, 3400], weight 0, positive, dscale 2
        let mut raw = Vec::new();
        raw.extend_from_slice(&2u16.to_be_bytes());
        raw.extend_from_slice(&0i16.to_be_bytes());
        raw.extend_from_slice(&0u16.to_be_bytes());
        raw.extend_from_slice(&2u16.to_be_bytes());
        raw.extend_from_slice(&12u16.to_be_bytes());
        raw.extend_from_slice(&3400u16.to_be_bytes());
        assert_eq!(pg_numeric_to_string(&raw).expect("numeric"), "12.34");

        // -0.0012 = digits [12], weight -1, negative, dscale 4
        let mut raw = Vec::new();
        raw.extend_from_slice(&1u16.to_be_bytes());
        raw.extend_from_slice(&(-1i16).to_be_bytes());
        raw.extend_from_slice(&0x4000u16.to_be_bytes());
        raw.extend_from_slice(&4u16.to_be_bytes());
        raw.extend_from_slice(&12u16.to_be_bytes());
        assert_eq!(pg_numeric_to_string(&raw).expect("numeric"), "-0.0012");
    }

    #[test]
    fn format_uuid_formats_hex_groups() {
        let raw = [
            0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc,
            0xde, 0xf0,
        ];
        assert_eq!(
            format_uuid(&raw).expect("uuid"),
            "12345678-9abc-def0-1234-56789abcdef0"
        );
    }

    #[test]
    fn missing_configuration_preflight_payload_is_structured() {
        let payload = missing_configuration_preflight_payload("missing url")
            .expect("payload should serialize");
        assert_eq!(payload["success"], json!(true));
        assert_eq!(payload["data"]["provider"], json!("postgres"));
        assert_eq!(payload["data"]["ready"], json!(false));
        assert_eq!(payload["data"]["checks"][0]["name"], json!("configuration"));
        assert_eq!(payload["data"]["checks"][0]["ok"], json!(false));
        assert_eq!(payload["data"]["read_only"], json!(true));
    }
}
