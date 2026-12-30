use super::*;

#[test]
fn writes_schemas_the_way_ollama_accepts_them() {
    let schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "searchArguments",
        "type": "object",
        "$defs": { "Sort": { "type": "string", "enum": ["new", "old"], "title": "Sort" } },
        "properties": {
            // A parameter that is called like a keyword.
            "title": { "type": "string", "title": "Title", "description": "Exact" },
            "sort": { "$ref": "#/$defs/Sort", "description": "Order" },
            "limit": { "anyOf": [{ "type": "integer" }, { "type": "null" }], "default": null },
            "nullable": { "anyOf": [{ "type": "integer" }, { "type": "null" }] },
            "anything": true,
            "odd": { "type": 5, "description": ["no"], "enum": "no", "required": "no" },
            "list": { "type": "array", "items": { "$ref": "#/$defs/Sort" } },
        },
        "required": ["title", 7],
        "additionalProperties": false,
    });
    assert_eq!(
        simplify(&schema),
        json!({
            "type": "object",
            "properties": {
                "title": { "type": "string", "description": "Exact" },
                "sort": { "type": "string", "enum": ["new", "old"], "description": "Order" },
                "limit": { "type": "integer" },
                "nullable": { "anyOf": [{ "type": "integer" }, { "type": "null" }] },
                "anything": {},
                "odd": {},
                "list": { "type": "array", "items": { "type": "string", "enum": ["new", "old"] } },
            },
            "required": ["title"],
        })
    );
    for empty in [json!(null), json!(true), json!({"type": "object"})] {
        assert_eq!(
            simplify(&empty),
            json!({"type": "object", "properties": {}})
        );
    }
}

#[test]
fn survives_schemas_without_end() {
    let node = json!({
        "$defs": { "Node": { "type": "object", "properties": {
            "left": { "$ref": "#/$defs/Node" }, "right": { "$ref": "#/$defs/Node" },
            "self": { "$ref": "#" },
        } } },
        "$ref": "#/$defs/Node",
    });
    assert!(simplify(&node).to_string().len() < 100_000);
}

#[test]
fn finds_arguments_for_headers() {
    let marked = |kind: &str| json!({ "type": kind, "x-mcp-header": "Region" });
    let schema = json!({ "type": "object", "properties": {
        "region": marked("string"),
        "where": { "type": "object", "properties": {
            "zone": { "type": "integer", "x-mcp-header": "Zone" }
        } },
        "dry": { "type": "boolean", "x-mcp-header": "Dry" },
    } });
    let found = header_args(&schema).unwrap();
    let values = |args: Value| -> Vec<Option<String>> {
        found.iter().map(|header| header.value(&args)).collect()
    };
    let names: Vec<_> = found.iter().map(|f| f.header.as_str()).collect();
    assert_eq!(
        names,
        ["Mcp-Param-Region", "Mcp-Param-Zone", "Mcp-Param-Dry"]
    );
    let some = |s: &str| Some(s.to_owned());
    assert_eq!(
        values(json!({"region": "eu", "where": {"zone": 42.0}, "dry": false})),
        [some("eu"), some("42"), some("false")]
    );
    assert_eq!(
        values(json!({"region": null, "where": 1})),
        [None, None, None]
    );

    for wrong in [
        json!({ "properties": { "a": marked("number") } }),
        json!({ "properties": { "a": marked("string"), "b": marked("string") } }),
        json!({ "properties": { "a": { "type": "array", "items": marked("string") } } }),
        json!({ "properties": { "a": { "anyOf": [marked("string")] } } }),
        json!({ "properties": { "a": { "type": "string", "x-mcp-header": "a\r\nb" } } }),
        json!({ "type": "string", "x-mcp-header": "Root" }),
    ] {
        assert!(header_args(&wrong).is_err(), "{wrong}");
    }
    // Not annotations: data, and a parameter with this name.
    for fine in [
        json!({ "properties": { "a": { "default": { "x-mcp-header": "" } } } }),
        json!({ "properties": { "x-mcp-header": { "type": "string" } } }),
    ] {
        assert_eq!(header_args(&fine).unwrap(), [], "{fine}");
    }
}
