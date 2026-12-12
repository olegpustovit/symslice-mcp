//! Check and coerce the six tools' published argument shapes.

use std::marker::PhantomData;
use std::sync::LazyLock;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::service::helpers::{ToolError, ToolErrorCategory};

/// Proof that a value has been coerce-then-validated against the registered
/// `tools.json` schema for its tool, and successfully deserialized into `T`.
///
/// Handlers should consume `ValidatedArgs<T>` instead of calling `serde_json::from_value`
/// on the raw envelope. Construct via [`ValidatedArgs::from_validated`] (when the
/// dispatcher already ran [`coerce_and_validate`]) or [`ValidatedArgs::take`]
/// (validates inline — useful in tests and adapters).
pub struct ValidatedArgs<T> {
    inner: T,
    _marker: PhantomData<fn() -> T>,
}

impl<T> ValidatedArgs<T> {
    pub fn into_inner(self) -> T {
        self.inner
    }
}

impl<T: DeserializeOwned> ValidatedArgs<T> {
    /// Deserialize a value that the dispatcher already coerced + schema-validated.
    ///
    /// Failures here are not schema violations (those are caught upstream); they
    /// are typed-deserialization mismatches between `tools.json` and the Rust
    /// arg struct, which are operator-facing bugs reported as
    /// `InvalidArgument` so MCP clients see a categorized error.
    pub fn from_validated(value: Value) -> Result<Self, ToolError> {
        match serde_json::from_value::<T>(value) {
            Ok(inner) => Ok(Self {
                inner,
                _marker: PhantomData,
            }),
            Err(error) => Err(ToolError::new(
                ToolErrorCategory::InvalidArgument,
                "INVALID_ARGUMENT",
                format!("failed to deserialize validated arguments: {error}"),
                json!({ "error": error.to_string() }),
            )),
        }
    }

    /// Coerce + validate against the schema for `tool`, then deserialize.
    #[allow(dead_code)]
    pub fn take(tool: &str, value: Value) -> Result<Self, ToolError> {
        let validated = coerce_and_validate(tool, value)?;
        Self::from_validated(validated)
    }
}

static TOOLS: LazyLock<Result<Vec<Value>, serde_json::Error>> =
    LazyLock::new(|| serde_json::from_str(include_str!("../../tools.json")));

pub fn init_schemas() -> anyhow::Result<()> {
    TOOLS
        .as_ref()
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("{e}"))
}

/// The published tool definitions, parsed once at startup.
pub fn tool_definitions() -> &'static [Value] {
    TOOLS.as_ref().map(Vec::as_slice).unwrap_or_default()
}

/// Check the subset used by tools.json: required fields, primitive types,
/// string arrays and enums. Unknown properties remain allowed by the contract.
pub fn coerce_and_validate(tool: &str, mut arguments: Value) -> Result<Value, ToolError> {
    let Some(definition) = tool_definitions().iter().find(|row| row["name"] == tool) else {
        return Ok(arguments);
    };
    check_value(&mut arguments, &definition["inputSchema"], "").map_err(|(pointer, reason)| {
        ToolError::new(
            ToolErrorCategory::InvalidArgument,
            "INVALID_ARGUMENT",
            format!("invalid argument for tool '{tool}' at '{pointer}': {reason}"),
            json!({ "tool": tool, "pointer": pointer, "reason": reason }),
        )
    })?;
    Ok(arguments)
}

#[cfg(test)]
pub(crate) fn assert_output_schema(payload: &Value, schema: &Value) {
    let mut checked = payload.clone();
    assert!(
        check_value(&mut checked, schema, "").is_ok(),
        "payload {payload}, schema {schema}"
    );
    assert_eq!(&checked, payload, "output must validate without coercion");
}

fn check_value(value: &mut Value, schema: &Value, pointer: &str) -> Result<(), (String, String)> {
    let Some(kind) = schema["type"].as_str() else {
        return Ok(());
    };
    if let Some(raw) = value.as_str() {
        let promoted = match kind {
            "boolean" => raw.parse::<bool>().ok().map(Value::from),
            "integer" | "number" | "array" | "object" => serde_json::from_str(raw).ok(),
            _ => None,
        };
        if let Some(promoted) = promoted {
            *value = promoted;
        }
    }
    let invalid = |reason| (pointer.to_owned(), reason);
    let matches_type = match kind {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    };
    if !matches_type {
        return Err(invalid(format!("expected {kind}")));
    }
    if let Some(choices) = schema["enum"].as_array()
        && !choices.contains(value)
    {
        return Err(invalid(format!("expected one of {}", schema["enum"])));
    }
    if let Some(map) = value.as_object_mut() {
        if let Some(required) = schema["required"].as_array() {
            for field in required.iter().filter_map(Value::as_str) {
                if !map.contains_key(field) {
                    return Err(invalid(format!("'{field}' is a required property")));
                }
            }
        }
        for (field, child) in map {
            if let Some(spec) = schema["properties"].get(field) {
                check_value(child, spec, &format!("{pointer}/{field}"))?;
            }
        }
    } else if let Some(array) = value.as_array_mut() {
        for (index, child) in array.iter_mut().enumerate() {
            check_value(child, &schema["items"], &format!("{pointer}/{index}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_and_coerces_published_shapes() {
        for (tool, args, expected) in [
            (
                "read",
                json!({"refs":"[\"x.rs:1-2\"]"}),
                json!({"refs":["x.rs:1-2"]}),
            ),
            (
                "outline",
                json!({"path":"x.rs", "limit":"42"}),
                json!({"path":"x.rs", "limit":"42"}),
            ),
            (
                "read",
                json!({"refs":["src/foo.rs:40-120", "src/bar.rs::X#function"]}),
                json!({"refs":["src/foo.rs:40-120", "src/bar.rs::X#function"]}),
            ),
        ] {
            assert_eq!(coerce_and_validate(tool, args).unwrap(), expected);
        }
    }

    #[test]
    fn errors_include_the_field_and_internal_tools_pass_through() {
        for (tool, args, pointer) in [
            ("search", json!({"mode":"nl"}), ""),
            ("read", json!({"refs":[{}]}), "/refs/0"),
            (
                "impact",
                json!({"ref":"x", "analysis":"unknown"}),
                "/analysis",
            ),
            (
                "impact",
                json!({"analysis":"rename_safety","ref":9}),
                "/ref",
            ),
        ] {
            let err = coerce_and_validate(tool, args).unwrap_err();
            assert_eq!(err.category, ToolErrorCategory::InvalidArgument);
            assert_eq!(err.detail["pointer"], pointer);
        }
        assert_eq!(
            coerce_and_validate("internal", json!({"x":1})).unwrap(),
            json!({"x":1})
        );
    }
}
