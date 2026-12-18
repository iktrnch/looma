use crate::domain::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Candidate,
    NeedsInput,
    Failed,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Development {
    pub status: Status,
    pub summary: String,
    pub tests: String,
    pub limitations: Vec<String>,
    pub decisions: Vec<String>,
    pub addressed: Vec<String>,
    pub disputed: Vec<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Approved,
    ChangesRequested,
    Blocked,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    High,
    Medium,
    Advisory,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub severity: Severity,
    pub title: String,
    pub path: String,
    pub line_start: u32,
    pub line_end: u32,
    pub evidence: String,
    pub impact: String,
    pub requested_change: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub schema_version: u8,
    pub head_sha: String,
    pub base_sha: String,
    pub verdict: Verdict,
    pub summary: String,
    pub findings: Vec<Finding>,
    pub limitations: Vec<String>,
}

pub fn schema(role: Role) -> Value {
    let string = json!({"type":"string"});
    let list = json!({"type":"array","items":string});
    let object = |props: Value| json!({"type":"object","additionalProperties":false,"required":props.as_object().unwrap().keys().collect::<Vec<_>>(),"properties":props});
    match role {
        Role::Developer => object(
            json!({"status":{"type":"string","enum":["candidate","needs_input","failed"]},"summary":string,"tests":string,"limitations":list,"decisions":list,"addressed":list,"disputed":list}),
        ),
        Role::Reviewer => {
            let finding = object(
                json!({"severity":{"type":"string","enum":["high","medium","advisory"]},"title":string,"path":string,"line_start":{"type":"integer"},"line_end":{"type":"integer"},"evidence":string,"impact":string,"requested_change":string}),
            );
            object(
                json!({"schema_version":{"type":"integer","enum":[1]},"head_sha":string,"base_sha":string,"verdict":{"type":"string","enum":["approved","changes_requested","blocked"]},"summary":string,"findings":{"type":"array","items":finding},"limitations":list}),
            )
        }
    }
}
fn invalid() -> Fault {
    Fault::Block("missing, contradictory or invalid structured agent output".into())
}
fn decode<T: serde::de::DeserializeOwned>(v: Value) -> Result<T> {
    if v.to_string().len() > 20000 {
        return Err(invalid());
    }
    serde_json::from_value(v).map_err(|_| invalid())
}
pub fn development(v: Value) -> Result<Development> {
    let d: Development = decode(v)?;
    if d.summary.trim().is_empty()
        || d.status == Status::Candidate && (d.tests.trim().is_empty() || !d.decisions.is_empty())
    {
        return Err(invalid());
    }
    Ok(d)
}
pub fn review(v: Value, head: &str, base: &str) -> Result<Review> {
    let r: Review = decode(v)?;
    let blocked = r.findings.iter().any(|f| f.severity != Severity::Advisory);
    if r.schema_version != 1
        || r.head_sha != head
        || r.base_sha != base
        || r.summary.trim().is_empty()
        || [head, base]
            .iter()
            .any(|s| s.len() != 40 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
        || (r.verdict == Verdict::Approved && blocked)
        || (r.verdict == Verdict::ChangesRequested && !blocked)
        || r.findings.iter().any(|f| {
            f.line_end < f.line_start
                || [&f.title, &f.evidence, &f.impact, &f.requested_change]
                    .iter()
                    .any(|s| s.trim().is_empty())
        })
    {
        return Err(invalid());
    }
    Ok(r)
}
