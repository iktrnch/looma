use looma::{
    config::Config,
    engine::{order, tracker::Issue},
};
#[test]
fn deterministic_dispatch() {
    let issue = |priority, created: &str, id: &str| Issue {
        priority,
        created: created.into(),
        id: id.into(),
        ..Issue::default()
    };
    let mut q = vec![
        (issue(0, "1", "last"), true),
        (issue(1, "2", "b"), false),
        (issue(1, "1", "c"), false),
        (issue(1, "2", "a"), false),
        (issue(1, "3", "r"), true),
    ];
    q.sort_by_key(|(i, resume)| order(i, *resume));
    assert_eq!(
        q.into_iter().map(|(i, _)| i.id).collect::<Vec<_>>(),
        ["r", "c", "a", "b", "last"]
    );
}
#[test]
fn ambiguous_states() {
    let l = Config::parse(include_str!("../looma.example.toml"))
        .unwrap()
        .linear;
    let mut pairs: Vec<_> = [
        "Todo",
        "Rework",
        "In Review",
        "Human Review",
        "Blocked",
        "Done",
        "Canceled",
        "In Progress",
    ]
    .into_iter()
    .enumerate()
    .map(|(i, s)| (s.to_string(), i.to_string()))
    .collect();
    assert_eq!(l.resolve(&pairs).unwrap().dev, "7");
    pairs.push(("Done".into(), "9".into()));
    assert!(l.resolve(&pairs).is_err());
}
