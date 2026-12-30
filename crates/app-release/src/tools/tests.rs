use super::*;

fn spec() -> Value {
    json!({"openapi":"openapi.yml","include":["listNotes"]})
}
fn doc() -> Value {
    json!({"openapi":"3.1.0","paths":{"/api/notes":{"get":{
        "operationId":"listNotes","description":"List notes",
        "responses":{"200":{"description":"Notes","content":{"application/json":{"schema":{"type":"array","items":{"$ref":"#/components/schemas/Note"}}}}}}
    }}},"components":{"schemas":{"Note":{"type":"string"}}}})
}
fn build(source: &Value) -> Result<Value> {
    from_openapi("notes", &spec(), source)
}

#[test]
fn rebuild_each_hash_and_refuse_a_difference() -> Result<()> {
    let mut part = build(&doc())?;
    let spec = json!({"tools":spec()});
    let summaries = check("notes", &spec, Some(&part))?;
    assert_eq!(summaries[0]["name"], "notes__listNotes");
    assert_eq!(summaries[0]["effect"], "read");
    assert_eq!(
        summaries[0]["hash"],
        "sha256:4d7a55d8d8e566779cecf070c0c18cfecf42b3b5e3cc5ac304bb13e84723c035"
    );
    assert!(check("notes", &spec, None).is_err());
    assert!(check("notes", &json!({}), Some(&part)).is_err());
    part["tools"][0]["effect"] = json!("write");
    assert!(check("notes", &spec, Some(&part)).is_err());
    let mut next = doc();
    next["components"]["schemas"]["Note"]["type"] = json!("integer");
    assert_ne!(build(&next)?["tools"][0]["hash"], summaries[0]["hash"]);
    Ok(())
}

#[test]
fn effects_follow_the_method_body_and_higher_declared_risk() -> Result<()> {
    assert_eq!(effect("get", &json!({"requestBody":{}}))?, "write");
    assert_eq!(effect("head", &json!({}))?, "read");
    assert_eq!(effect("post", &json!({}))?, "write");
    assert_eq!(effect("delete", &json!({}))?, "destructive");
    assert_eq!(
        effect("get", &json!({"x-ever-effect":"destructive"}))?,
        "destructive"
    );
    assert!(effect("delete", &json!({"x-ever-effect":"write"})).is_err());
    assert!(effect("put", &json!({"x-ever-effect":"read"})).is_err());
    Ok(())
}

#[test]
fn only_unambiguous_named_parameters_and_local_references() -> Result<()> {
    let mut source = doc();
    let op = &mut source["paths"]["/api/notes"]["get"];
    op["parameters"] = json!([{"name":"limit","in":"query","schema":{"type":"integer"}}]);
    let part = build(&source)?;
    assert_eq!(
        part["tools"][0]["input"]["properties"]["limit"]["x-ever-in"],
        "query"
    );
    for name in [
        "X-Ever-Identity",
        "api_key",
        "Authorization",
        "coOkie",
        "host",
        "accessToken",
    ] {
        source["paths"]["/api/notes"]["get"]["parameters"][0]["name"] = json!(name);
        assert!(build(&source).is_err());
    }
    for reference in [
        "https://outside.invalid/",
        "../elsewhere",
        "not-a-pointer",
        "#/components/schemas/Note",
    ] {
        let mut source = doc();
        source["components"]["schemas"]["Note"] = json!({"$ref":reference});
        assert!(build(&source).is_err());
    }
    Ok(())
}

#[test]
fn reject_ambiguous_names_paths_sources_and_excessive_schemas() {
    for path in ["/../x", "//host", "/a?b", "/a/", "/x/%2e", "/api/{missing}"] {
        let mut source = doc();
        let routes = source["paths"]["/api/notes"].take();
        source["paths"] = json!({(path):routes});
        assert!(build(&source).is_err(), "{path}");
    }
    let mut d = doc();
    d["paths"]["/other"] = d["paths"]["/api/notes"].clone();
    assert!(build(&d).is_err());
    let mut d = doc();
    d["components"]["schemas"]["Note"] = json!({"type":"string","description":"x".repeat(65536)});
    assert!(build(&d).is_err());
    let mut d = doc();
    for _ in 0..15 {
        let inner = d["components"]["schemas"]["Note"].take();
        d["components"]["schemas"]["Note"] = json!({"items":inner});
    }
    assert!(build(&d).is_err());
}
