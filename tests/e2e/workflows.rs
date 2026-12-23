use crate::harness::Harness;
use serde_json::Value;

pub(super) fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

pub(super) fn number(job: &Value) -> u64 {
    job["pr"]["number"].as_u64().unwrap()
}

pub(super) async fn candidate(h: &Harness, issue: &str, previous: Option<&str>) -> Value {
    let job = h
        .wait(
            issue,
            "published draft and pending CI for the new candidate",
            |job| {
                job["phase"] == "AwaitingCI"
                    && job["pr"]["draft"] == true
                    && job["pr"]["head"]
                        .as_str()
                        .is_some_and(|head| Some(head) != previous)
            },
        )
        .await;
    assert_remote_draft(h, &job);
    job
}

pub(super) fn assert_remote_draft(h: &Harness, job: &Value) {
    let remote = h.github.data.lock().unwrap().current(number(job));
    assert_eq!(remote["draft"], true, "remote PR must be draft");
    assert_eq!(remote["head"]["sha"], job["head"], "remote PR head");
    assert_eq!(remote["head"]["sha"], job["pr"]["head"], "observed PR head");
    assert_eq!(
        remote["head"]["ref"], job["work"]["branch"],
        "remote PR branch"
    );
}

pub(super) async fn approve(h: &Harness, issue: &str, draft: &Value) -> Value {
    let pr = number(draft);
    let head = text(&draft["pr"]["head"]);
    h.ci(pr, head, "success").await;
    let job = h
        .wait(
            issue,
            "ready PR and terminal response on the Linear session",
            |job| {
                job["phase"] == "ReadyForHuman"
                    && job["head"] == head
                    && h.status(issue) == "In Review"
                    && h.activity(issue, "response", "ready for human review")
            },
        )
        .await;
    let remote = h.github.data.lock().unwrap();
    let current = remote.current(pr);
    assert_eq!(current["draft"], false);
    assert_eq!(current["head"]["sha"], head);
    let (_, review) = remote
        .reviews
        .iter()
        .rfind(|(number, _)| *number == pr)
        .unwrap();
    assert_eq!(review["commit_id"], head);
    assert!(text(&review["body"]).contains("Independent review · Pass"));
    assert!(text(&review["body"]).contains(text(&current["base"]["sha"])));
    assert!(job["approved_spec"].is_string());
    job
}

pub(super) async fn ready(
    h: &Harness,
    issue: &str,
    developer: &[&str],
    reviewer: &[&str],
) -> Value {
    h.issue(
        issue,
        "Todo",
        "Implement the explicit format",
        developer,
        reviewer,
    );
    h.delegate(issue).await;
    let draft = candidate(h, issue, None).await;
    approve(h, issue, &draft).await
}

pub(super) async fn held(h: &Harness, issue: &str) -> Value {
    h.wait(issue, "active developer turn at fixture barrier", |job| {
        job["attempt"].is_array()
            && h.turns(issue, "developer").last().is_some_and(|turn| {
                h.trace()
                    .iter()
                    .any(|event| event["kind"] == "held" && event["turn"] == turn["turn"])
            })
    })
    .await
}

pub(super) async fn steer_pr(h: &Harness, issue: &str, job: &Value, body: &str) {
    let turn = h.turns(issue, "developer").pop().unwrap();
    let (webhook, id) = h
        .github
        .data
        .lock()
        .unwrap()
        .comment(number(job), body, false);
    h.github_hook("issue_comment", &webhook).await;
    h.wait(
        issue,
        "GitHub feedback steers the active developer RPC",
        |current| {
            current["attempt"] == job["attempt"]
                && h.activity(issue, "thought", "Input sent to the developer turn.")
                && h.trace().iter().any(|event| {
                    if event["kind"] != "turn/steer"
                        || event["thread"] != turn["thread"]
                        || event["turn"] != turn["turn"]
                    {
                        return false;
                    }
                    let input = text(&event["input"][0]["text"]);
                    let json_start = input.find('{').unwrap();
                    let message: Value = serde_json::from_str(&input[json_start..]).unwrap();
                    message["id"] == format!("comment-{id}")
                        && message["author"] == "human"
                        && message["body"] == body
                })
        },
    )
    .await;
}
