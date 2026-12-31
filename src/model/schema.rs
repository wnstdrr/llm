//! Reduces the JSON Schemas of MCP tools to what Ollama accepts. It rejects a request
//! over any part it does not expect, and every word takes up context.

use anyhow::{Result, bail};
use serde_json::{Map, Value, json};

/// For schemas that refer to themselves or grow when written out.
const MAX_DEPTH: usize = 12;
const MAX_NODES: usize = 2000;

/// Their values are data rather than schemas.
const DATA: [&str; 5] = ["const", "default", "enum", "examples", "required"];

/// Writes out references, and removes what does not help to fill in parameters.
pub fn simplify(schema: &Value) -> Value {
    let mut nodes = MAX_NODES;
    let mut simple = node(schema, schema, 0, &mut nodes);
    simple["type"] = "object".into();
    if !simple["properties"].is_object() {
        simple["properties"] = json!({});
    }
    simple
}

fn node(schema: &Value, root: &Value, depth: usize, nodes: &mut usize) -> Value {
    let mut out = Map::new();
    // `true` and `false` are schemas too, but Ollama only takes objects.
    let Some(schema) = schema.as_object() else {
        return Value::Object(out);
    };
    if depth > MAX_DEPTH || *nodes == 0 {
        return Value::Object(out);
    }
    *nodes -= 1;
    let mut next = |schema: &Value| node(schema, root, depth + 1, nodes);

    if let Some(target) = schema
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|r| r.strip_prefix('#'))
        .and_then(|pointer| root.pointer(pointer))
        && let Value::Object(target) = next(target)
    {
        out = target;
    }
    for (key, value) in schema {
        let value = match (key.as_str(), value) {
            ("properties", Value::Object(properties)) => properties
                .iter()
                .map(|(name, schema)| (name.clone(), next(schema)))
                .collect::<Map<_, _>>()
                .into(),
            ("anyOf" | "oneOf" | "allOf", Value::Array(options)) => {
                options.iter().map(&mut next).collect()
            }
            ("items" | "additionalProperties", Value::Object(_)) => next(value),
            ("required", Value::Array(names)) => {
                names.iter().filter(|n| n.is_string()).cloned().collect()
            }
            ("type", Value::String(_)) | ("description", Value::String(_)) => value.clone(),
            ("type", Value::Array(types)) if types.iter().all(Value::is_string) => value.clone(),
            ("enum", Value::Array(_)) => value.clone(),
            // Not in a form that Ollama accepts.
            ("properties" | "anyOf" | "required" | "type" | "description" | "enum", _) => continue,
            ("default", Value::Null) => continue,
            (
                "const" | "default" | "examples" | "format" | "pattern" | "minimum" | "maximum"
                | "minLength" | "maxLength" | "minItems" | "maxItems",
                _,
            ) => value.clone(),
            _ => continue,
        };
        out.insert(key.clone(), value);
    }

    // Optional parameters can be left out, so they do not need a null option.
    if schema.contains_key("default")
        && let Some(Value::Array(options)) = out.get("anyOf")
    {
        let mut options = options.iter().filter(|o| o["type"] != "null");
        if let (Some(Value::Object(only)), None) = (options.next(), options.next()) {
            let only = only.clone();
            out.remove("anyOf");
            for (key, value) in only {
                out.entry(key).or_insert(value);
            }
        }
    }
    Value::Object(out)
}

/// An argument that is also sent in an HTTP header.
#[derive(Debug, PartialEq)]
pub struct HeaderArg {
    pub header: String,
    path: Vec<String>,
}

impl HeaderArg {
    /// None if the argument was left out.
    pub fn value(&self, args: &Value) -> Option<String> {
        match self.path.iter().try_fold(args, |v, key| v.get(key))? {
            Value::String(s) => Some(s.clone()),
            Value::Bool(b) => Some(b.to_string()),
            // Models may write an integer as 42.0.
            Value::Number(n) => match n.as_f64() {
                Some(f) if f.fract() == 0.0 && n.is_f64() => Some(format!("{f:.0}")),
                _ => Some(n.to_string()),
            },
            _ => None,
        }
    }
}

/// Those marked with `x-mcp-header`. A tool that uses it wrongly must not be used.
pub fn header_args(schema: &Value) -> Result<Vec<HeaderArg>> {
    let mut found = Vec::new();
    find_header_args(schema, Some(&mut Vec::new()), &mut found)?;
    Ok(found)
}

/// `path` is None where a value could not be found by property names alone.
fn find_header_args(
    schema: &Value,
    mut path: Option<&mut Vec<String>>,
    found: &mut Vec<HeaderArg>,
) -> Result<()> {
    if let Value::Array(schemas) = schema {
        return schemas
            .iter()
            .try_for_each(|schema| find_header_args(schema, None, found));
    }
    let Some(object) = schema.as_object() else {
        return Ok(());
    };
    if let Some(name) = object.get("x-mcp-header") {
        let name = name.as_str().unwrap_or_default();
        let token = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
        if name.is_empty() || !name.chars().all(token) {
            bail!("x-mcp-header is not a valid header name");
        }
        if !["string", "integer", "boolean"].contains(&schema["type"].as_str().unwrap_or_default())
        {
            bail!("x-mcp-header `{name}` is on something other than text, an integer or a boolean");
        }
        let header = format!("Mcp-Param-{name}");
        if found.iter().any(|f| f.header.eq_ignore_ascii_case(&header)) {
            bail!("x-mcp-header `{name}` is used twice");
        }
        match &path {
            Some(path) if !path.is_empty() => found.push(HeaderArg {
                header,
                path: path.to_vec(),
            }),
            _ => bail!("x-mcp-header `{name}` is not on a plain property"),
        }
    }
    for (key, value) in object {
        if key == "properties" {
            for (name, schema) in value.as_object().into_iter().flatten() {
                match &mut path {
                    Some(path) => {
                        path.push(name.clone());
                        find_header_args(schema, Some(path), found)?;
                        path.pop();
                    }
                    None => find_header_args(schema, None, found)?,
                }
            }
        } else if !DATA.contains(&key.as_str()) {
            find_header_args(value, None, found)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/schema.rs"]
mod tests;
