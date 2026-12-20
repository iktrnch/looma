use looma::config::Config;
const SAMPLE: &str = include_str!("../looma.example.toml");

#[test]
fn validates_scope_and_execution_settings() {
    let cfg = Config::parse(SAMPLE).unwrap();
    assert_eq!(cfg.workflow.max_review_rounds, 5);
    assert!(
        cfg.repositories[0]
            .clone_url
            .starts_with("https://github.com/")
    );
    for (from, to) in [
        ("main", "../main"),
        ("= 2\n", "= 0\n"),
        ("[\"test\"]", "[]"),
        ("client_secret", "api_key"),
        (
            "max_review_rounds = 5",
            "max_review_rounds = 5\nauto_merge = true",
        ),
    ] {
        assert!(Config::parse(&SAMPLE.replace(from, to)).is_err(), "{from}");
    }
    let repo = SAMPLE.split("[[repositories]]").nth(1).unwrap();
    let other = repo.replace("key = \"example\"", "key = \"second\"");
    assert!(Config::parse(&format!("{SAMPLE}\n[[repositories]]{other}")).is_err());
    let team_wide = other
        .lines()
        .filter(|line| !line.starts_with("linear_project_id ="))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(Config::parse(&format!("{SAMPLE}\n[[repositories]]\n{team_wide}")).is_err());
}

#[test]
fn reports_missing_statuses_with_linear_categories() {
    use looma::config::{MissingStatuses, StatusCategory::*};
    let cfg = Config::parse(SAMPLE).unwrap();
    let states = ["Todo", "In Progress", "Done", "Canceled"]
        .into_iter()
        .enumerate()
        .map(|(id, name)| (name.into(), id.to_string()))
        .collect::<Vec<_>>();
    let error = cfg.linear.resolve(&states).unwrap_err();
    let missing = error.downcast_ref::<MissingStatuses>().unwrap();
    assert_eq!(
        missing
            .0
            .iter()
            .map(|s| (s.name.as_str(), s.category))
            .collect::<Vec<_>>(),
        [("In Review", Started), ("Blocked", Started)]
    );
}
