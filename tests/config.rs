use looma::config::Config;
const SAMPLE: &str = concat!(
    "[service]\nmax_concurrent_issues = 2\n",
    include_str!("../looma.example.toml"),
    "\nkey = \"example\"\nbase_branch = \"main\"\n",
);

#[test]
fn validates_scope_and_execution_settings() {
    let cfg = Config::parse(SAMPLE).unwrap();
    assert!(
        Config::parse(&SAMPLE.replace("[\"test\"]", "[]"))
            .unwrap()
            .repositories[0]
            .required_checks
            .is_empty()
    );
    assert_eq!(cfg.workflow.max_review_rounds, 5);
    assert!(cfg.repositories[0].mixins.is_empty());
    assert!(
        cfg.repositories[0]
            .clone_url
            .starts_with("https://github.com/")
    );
    for (from, to) in [
        ("main", "../main"),
        ("= 2\n", "= 0\n"),
        ("[\"test\"]", "[\" \"]"),
        ("client_secret", "api_key"),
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
    let mut cfg = Config::parse(&format!("{SAMPLE}\n[[repositories]]\n{team_wide}")).unwrap();
    let team = cfg.repositories[0].linear_team_id.clone();
    let project = cfg.repositories[0].linear_project_id.clone();
    for _ in 0..2 {
        assert_eq!(cfg.destination(&team, &project).unwrap().key, "example");
        for p in ["", "unknown"] {
            assert_eq!(cfg.destination(&team, p).unwrap().key, "second");
        }
        assert!(cfg.destination("other", &project).is_none());
        cfg.repositories.reverse();
    }
    assert!(
        Config::parse(&format!(
            "{SAMPLE}\n[[repositories]]\n{team_wide}\n[[repositories]]\n{}",
            team_wide.replace("second", "third")
        ))
        .is_err()
    );
}

#[test]
fn reads_repository_mixins() {
    let cfg = Config::parse(&format!(
        "{SAMPLE}\nmixins = [\"docker.io/iktrnch/rust-mixin:1.0.0\"]"
    ))
    .unwrap();
    assert_eq!(
        cfg.repositories[0].mixins,
        ["docker.io/iktrnch/rust-mixin:1.0.0"]
    );
}

#[test]
fn codex_roles_inherit_defaults_and_override_independently() {
    use looma::agent::Role;
    let sample = format!(
        "{SAMPLE}\n[codex]\nmodel = \"shared\"\nreasoning_effort = \"medium\"\n[ codex.reviewer ]\nmodel = \"review-model\""
    );
    let cfg = Config::parse(&sample).unwrap();
    let developer = cfg.codex.settings(Role::Developer);
    let reviewer = cfg.codex.settings(Role::Reviewer);
    assert_eq!(developer.model.as_deref(), Some("shared"));
    assert_eq!(reviewer.model.as_deref(), Some("review-model"));
    assert_eq!(reviewer.reasoning_effort.as_deref(), Some("medium"));
}
