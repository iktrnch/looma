use serde_json::json;
use twillom::output::*;
#[test]
fn exact_binding() {
    let h = "a".repeat(40);
    let b = "b".repeat(40);
    let mut v = json!({"schema_version":1,"head_sha":h,"base_sha":b,"verdict":"approved","summary":"tested","limitations":[],"findings":[]});
    assert!(review(v.clone(), &h, &b).is_ok());
    assert!(review(v.clone(), &b, &h).is_err());
    v["verdict"] = json!("changes_requested");
    assert!(review(v.clone(), &h, &b).is_err());
    v["findings"] = json!([{"severity":"high","title":"Data loss","evidence":"step 1","impact":"loss","requested_change":"fix","path":"src/x","line_start":1,"line_end":1}]);
    assert!(review(v.clone(), &h, &b).is_ok());
    v["verdict"] = json!("approved");
    assert!(review(v.clone(), &h, &b).is_err());
    v["findings"][0]["severity"] = json!("advisory");
    assert!(review(v.clone(), &h, &b).is_ok());
    v["extra"] = json!(false);
    assert!(review(v, &h, &b).is_err());
    assert!(review(json!({}), &h, &b).is_err());
}
