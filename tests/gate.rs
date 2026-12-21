use looma::{
    agent::{Role, schema},
    engine::types::{development, review},
};
use serde_json::json;
#[test]
fn exact_binding() {
    let h = "a".repeat(40);
    let b = "b".repeat(40);
    let mut v = json!({"schema_version":1,"head_sha":h,"base_sha":b,"verdict":"approved","summary":"tested","limitations":[],"findings":[]});
    assert!(review(&v.clone().to_string(), &h, &b).is_ok());
    assert!(review(&v.clone().to_string(), &b, &h).is_err());
    v["verdict"] = json!("changes_requested");
    assert!(review(&v.clone().to_string(), &h, &b).is_err());
    v["findings"] = json!([{"severity":"high","title":"Data loss","evidence":"step 1","impact":"loss","requested_change":"fix","path":"src/x","line_start":1,"line_end":1}]);
    assert!(review(&v.clone().to_string(), &h, &b).is_ok());
    v["verdict"] = json!("approved");
    assert!(review(&v.clone().to_string(), &h, &b).is_err());
    v["findings"][0]["severity"] = json!("advisory");
    assert!(review(&v.clone().to_string(), &h, &b).is_ok());
    v["extra"] = json!(false);
    assert!(review(&v.to_string(), &h, &b).is_err());
    assert!(review(&json!({}).to_string(), &h, &b).is_err());
}

#[test]
fn developer_contract_distinguishes_implementation_choices_from_human_questions() {
    let schema = schema(Role::Developer);
    assert!(schema["properties"]["human_questions"]["description"].is_string());
    assert!(schema["properties"].get("decisions").is_none());
    let mut value = json!({
        "status": "candidate",
        "summary": "Reused the existing compiler and kept relationship editing out of scope.",
        "tests": "Studio component tests passed.",
        "limitations": [],
        "human_questions": [],
        "addressed": [],
        "disputed": []
    });
    assert!(development(&value.clone().to_string()).is_ok());

    let mut legacy = value.clone();
    let fields = legacy.as_object_mut().unwrap();
    fields.remove("human_questions");
    fields.insert("decisions".into(), json!([]));
    assert!(development(&legacy.to_string()).is_ok());

    value["human_questions"] = json!(["Which tenant may edit the relationships?"]);
    let error = development(&value.clone().to_string())
        .unwrap_err()
        .to_string();
    assert!(error.contains("human_questions"));
    assert!(!error.contains("Which tenant"));
    value["status"] = json!("needs_input");
    assert!(development(&value.to_string()).is_ok());
}
