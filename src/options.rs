//! Typed accessors for untyped `serde_json` request options and inputs.

use serde_json::{Map, Value};
use std::path::PathBuf;

use crate::error::SdkError;

pub(crate) fn reject_unknown(
    options: &Map<String, Value>,
    allowed: &[&str],
    operation: &str,
) -> Result<(), SdkError> {
    let mut unknown: Vec<&str> = options
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .map(String::as_str)
        .collect();
    if unknown.is_empty() {
        Ok(())
    } else {
        unknown.sort_unstable();
        Err(SdkError::invalid(format!(
            "unknown option(s) for {operation}: {}",
            unknown.join(", ")
        )))
    }
}

pub(crate) fn opt_string(
    options: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, SdkError> {
    match options.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(SdkError::invalid(format!(
            "option `{key}` must be a string"
        ))),
    }
}

pub(crate) fn opt_bool(options: &Map<String, Value>, key: &str) -> Result<Option<bool>, SdkError> {
    match options.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(SdkError::invalid(format!(
            "option `{key}` must be a boolean"
        ))),
    }
}

pub(crate) fn opt_u64(options: &Map<String, Value>, key: &str) -> Result<Option<u64>, SdkError> {
    match options.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number.as_u64().map(Some).ok_or_else(|| {
            SdkError::invalid(format!("option `{key}` must be a non-negative integer"))
        }),
        Some(_) => Err(SdkError::invalid(format!(
            "option `{key}` must be a non-negative integer"
        ))),
    }
}

pub(crate) fn opt_i64(options: &Map<String, Value>, key: &str) -> Result<Option<i64>, SdkError> {
    match options.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_i64()
            .map(Some)
            .ok_or_else(|| SdkError::invalid(format!("option `{key}` must be an integer"))),
        Some(_) => Err(SdkError::invalid(format!(
            "option `{key}` must be an integer"
        ))),
    }
}

pub(crate) fn opt_object<'a>(
    options: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<&'a Map<String, Value>>, SdkError> {
    match options.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(object)) => Ok(Some(object)),
        Some(_) => Err(SdkError::invalid(format!(
            "option `{key}` must be a JSON object"
        ))),
    }
}

pub(crate) fn opt_string_list(
    options: &Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>, SdkError> {
    match options.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(
            value
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(ToString::to_string)
                .collect(),
        )),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let string = item.as_str().ok_or_else(|| {
                    SdkError::invalid(format!("option `{key}` must contain strings"))
                })?;
                out.push(string.to_string());
            }
            Ok(Some(out))
        }
        Some(_) => Err(SdkError::invalid(format!(
            "option `{key}` must be a string or array of strings"
        ))),
    }
}

pub(crate) fn opt_page_list(
    options: &Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<u64>>, SdkError> {
    match options.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let mut pages = Vec::new();
            for part in value.split(',') {
                let trimmed = part.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let page = trimmed.parse::<u64>().map_err(|_| {
                    SdkError::invalid(format!("option `{key}` must contain page numbers"))
                })?;
                if page == 0 {
                    return Err(SdkError::invalid(format!(
                        "option `{key}` page numbers must be >= 1"
                    )));
                }
                pages.push(page);
            }
            if pages.is_empty() {
                return Err(SdkError::invalid(format!(
                    "option `{key}` must not be empty"
                )));
            }
            Ok(Some(pages))
        }
        Some(Value::Array(items)) => {
            let mut pages = Vec::with_capacity(items.len());
            for item in items {
                let page = item.as_u64().ok_or_else(|| {
                    SdkError::invalid(format!("option `{key}` must contain positive integers"))
                })?;
                if page == 0 {
                    return Err(SdkError::invalid(format!(
                        "option `{key}` page numbers must be >= 1"
                    )));
                }
                pages.push(page);
            }
            if pages.is_empty() {
                return Err(SdkError::invalid(format!(
                    "option `{key}` must not be empty"
                )));
            }
            Ok(Some(pages))
        }
        Some(_) => Err(SdkError::invalid(format!(
            "option `{key}` must be an array of page numbers or a comma-separated string"
        ))),
    }
}

pub(crate) fn input_path(
    input: &Map<String, Value>,
    keys: &[&str],
) -> Result<Option<PathBuf>, SdkError> {
    for key in keys {
        if let Some(value) = input.get(*key) {
            match value {
                Value::String(path) if !path.trim().is_empty() => {
                    return Ok(Some(PathBuf::from(path)));
                }
                Value::Null => continue,
                _ => {
                    return Err(SdkError::invalid(format!(
                        "input `{key}` must be a non-empty path string"
                    )));
                }
            }
        }
    }
    Ok(None)
}

pub(crate) fn input_string(
    input: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, SdkError> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(SdkError::invalid(format!("input `{key}` must be a string"))),
    }
}

pub(crate) fn input_string_list(
    input: &Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>, SdkError> {
    match input.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let string = item.as_str().ok_or_else(|| {
                    SdkError::invalid(format!("input `{key}` must contain strings"))
                })?;
                if string.trim().is_empty() {
                    return Err(SdkError::invalid(format!(
                        "input `{key}` must not contain empty strings"
                    )));
                }
                out.push(string.to_string());
            }
            Ok(Some(out))
        }
        Some(Value::String(value)) => Ok(Some(vec![value.clone()])),
        Some(_) => Err(SdkError::invalid(format!(
            "input `{key}` must be an array of strings"
        ))),
    }
}
