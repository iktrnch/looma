use crate::agent::{
    Role,
    codex::{DynamicToolFunction, DynamicToolSpec},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, thiserror::Error)]
pub enum Fault {
    #[error("requires intervention: {0}")]
    Block(String),
    #[error("temporary: {0}")]
    Retry(String, Option<u64>),
    #[error("temporary completed turn: {0}")]
    TurnRetry(String, Option<u64>),
    #[error("rate limited")]
    RateLimited(Option<u64>),
    #[error("cancelled")]
    Cancelled,
    #[error("saved Codex thread is missing")]
    ThreadMissing,
    #[error("remote changed")]
    Changed,
}
pub(crate) type Result<T> = std::result::Result<T, Fault>;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Candidate,
    NeedsInput,
    Failed,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Development {
    pub status: Status,
    pub summary: String,
    pub tests: String,
    pub limitations: Vec<String>,
    #[serde(alias = "decisions")]
    pub human_questions: Vec<String>,
    #[serde(default)]
    pub addressed: Vec<String>,
    #[serde(default)]
    pub disputed: Vec<String>,
    #[serde(default)]
    pub pr_replies: Vec<PrReply>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PrReply {
    pub id: String,
    pub body: String,
    pub actionable: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Fail,
}
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    High,
    Medium,
    Advisory,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    #[serde(default)]
    pub id: Option<String>,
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

fn invalid() -> Fault {
    Fault::Block("missing, contradictory or invalid structured agent output".into())
}
fn decode<T: serde::de::DeserializeOwned>(v: &str) -> Result<T> {
    if v.len() > 20000 {
        return Err(invalid());
    }
    serde_json::from_str(v).map_err(|_| invalid())
}
pub fn development(v: &str) -> Result<Development> {
    let d: Development = decode(v).map_err(|_| {
        Fault::Block("developer response did not match the structured output contract".into())
    })?;
    if d.summary.trim().is_empty() {
        return Err(Fault::Block(
            "developer response has an empty summary".into(),
        ));
    }
    if d.status == Status::Candidate {
        if !d.human_questions.is_empty() {
            return Err(Fault::Block(
                "developer marked the response as candidate with unanswered human_questions".into(),
            ));
        }
        if d.tests.trim().is_empty() {
            return Err(Fault::Block(
                "developer candidate is missing the tests report".into(),
            ));
        }
    }
    if d.status == Status::NeedsInput
        && !matches!(d.human_questions.as_slice(), [question] if !question.trim().is_empty())
    {
        return Err(Fault::Block(
            "developer clarification requires exactly one nonempty question".into(),
        ));
    }
    Ok(d)
}
pub fn review(v: &str, head: &str, base: &str) -> Result<Review> {
    let r: Review = decode(v)?;
    let actionable = r.findings.iter().any(|f| f.severity != Severity::Advisory);
    if r.schema_version != 1
        || r.head_sha != head
        || r.base_sha != base
        || r.summary.trim().is_empty()
        || [head, base]
            .iter()
            .any(|s| s.len() != 40 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
        || (r.verdict == Verdict::Fail) != actionable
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

impl Development {
    pub(crate) fn redact(&mut self, clean: impl Fn(&str) -> String) {
        for value in [&mut self.summary, &mut self.tests]
            .into_iter()
            .chain(&mut self.human_questions)
            .chain(&mut self.limitations)
            .chain(&mut self.addressed)
            .chain(&mut self.disputed)
            .chain(self.pr_replies.iter_mut().map(|reply| &mut reply.body))
        {
            *value = clean(value);
        }
    }
}

impl Review {
    pub(crate) fn redact(&mut self, clean: impl Fn(&str) -> String) {
        self.summary = clean(&self.summary);
        for value in self
            .limitations
            .iter_mut()
            .chain(self.findings.iter_mut().flat_map(|f| {
                [
                    &mut f.title,
                    &mut f.path,
                    &mut f.evidence,
                    &mut f.impact,
                    &mut f.requested_change,
                ]
            }))
        {
            *value = clean(value);
        }
    }
}

pub fn schema(role: Role) -> Value {
    let string = json!({"type":"string"});
    let list = json!({"type":"array","items":string});
    let object = |props: Value| json!({"type":"object","additionalProperties":false,"required":props.as_object().unwrap().keys().collect::<Vec<_>>(),"properties":props});
    match role {
        Role::Developer => object(json!({
            "status": {
                "type": "string",
                "enum": ["candidate", "needs_input", "failed"],
                "description": "Use needs_input if development needs an answer from a human."
            },
            "summary": {
                "type": "string",
                "description": "Summarize the result, including useful implementation choices already made."
            },
            "tests": string,
            "limitations": list,
            "addressed": list,
            "disputed": list,
            "pr_replies": {"type":"array","items":object(json!({
                "id": string,
                "body": string,
                "actionable": {"type":"boolean"}
            }))},
            "human_questions": {
                "type": "array",
                "items": string,
                "description": "Return exactly one question for needs_input. Otherwise return an empty array."
            }
        })),
        Role::Reviewer => {
            let finding = object(
                json!({"id":{"type":["string","null"]},"severity":{"type":"string","enum":["high","medium","advisory"]},"title":string,"path":string,"line_start":{"type":"integer"},"line_end":{"type":"integer"},"evidence":string,"impact":string,"requested_change":string}),
            );
            object(
                json!({"schema_version":{"type":"integer","enum":[1]},"head_sha":string,"base_sha":string,"verdict":{"type":"string","enum":["pass","fail"]},"summary":string,"findings":{"type":"array","items":finding},"limitations":list}),
            )
        }
    }
}

pub fn progress_tool() -> DynamicToolSpec {
    DynamicToolSpec::Function(DynamicToolFunction {
        name: "report_progress".into(),
        description: "Post a brief, substantive progress update to the current Linear session."
            .into(),
        input_schema: json!({"type":"object","required":["message"],"additionalProperties":false,"properties":{"message":{"type":"string"}}}),
        output_schema: None,
        defer_loading: None,
    })
}
