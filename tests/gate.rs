use looma::{
    agent::Role,
    engine::types::{development, review, schema},
};
use serde_json::json;
#[test]
fn exact_binding() {
    let h = "a".repeat(40);
    let b = "b".repeat(40);
    let mut v = json!({"schema_version":1,"head_sha":h,"base_sha":b,"verdict":"pass","summary":"tested","limitations":[],"findings":[]});
    assert_eq!(
        schema(Role::Reviewer)["properties"]["verdict"]["enum"],
        json!(["pass", "fail"])
    );
    for legacy in ["approved", "changes_requested", "blocked", "needs_input"] {
        v["verdict"] = json!(legacy);
        assert!(review(&v.to_string(), &h, &b).is_err());
    }
    v["verdict"] = json!("pass");
    assert!(review(&v.clone().to_string(), &h, &b).is_ok());
    assert!(review(&v.clone().to_string(), &b, &h).is_err());
    v["verdict"] = json!("fail");
    assert!(review(&v.clone().to_string(), &h, &b).is_err());
    v["findings"] = json!([{"severity":"high","title":"Data loss","evidence":"step 1","impact":"loss","requested_change":"fix","path":"src/x","line_start":1,"line_end":1}]);
    assert!(review(&v.clone().to_string(), &h, &b).is_ok());
    v["verdict"] = json!("pass");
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
