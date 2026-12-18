use twillom::config::Config;
const SAMPLE: &str = include_str!("../factory.example.toml");

#[test]
fn defaults_and_closed_policy() {
    let cfg = Config::parse(SAMPLE).unwrap();
    assert_eq!(cfg.workflow.max_review_rounds, 5);
    for (from, to) in [
        ("auto_merge = false", "auto_merge = true"),
        ("auto_merge", "merge"),
        ("codex", "mystery"),
        ("main", "../main"),
        ("= 2\n", "= 0\n"),
        ("[\"test\"]", "[]"),
        ("/var/lib", "../var/lib"),
        ("api_key_env", "api_key"),
    ] {
        assert!(Config::parse(&SAMPLE.replace(from, to)).is_err(), "{from}");
    }
    let repo = SAMPLE.split("[[repositories]]").nth(1).unwrap();
    for key in ["core", "other"] {
        assert!(
            Config::parse(&format!(
                "{SAMPLE}\n[[repositories]]{}",
                repo.replace("key = \"core\"", &format!("key = \"{key}\""))
            ))
            .is_err()
        );
    }
}

#[test]
fn codex_subscription_roles_require_no_model_key_reference() {
    let cfg = Config::parse(SAMPLE).unwrap();
    assert_eq!(cfg.keys(), ["LINEAR_API_KEY", "GITHUB_TOKEN"]);
    assert!(
        Config::parse(&SAMPLE.replace("provider = \"codex\"", "provider = \"claude\"")).is_err()
    );
    assert!(
        Config::parse(&SAMPLE.replace(
            "/var/lib/twillom/codex-auth",
            "/var/lib/twillom/workspaces/auth"
        ))
        .is_err()
    );
    assert!(
        Config::parse(&SAMPLE.replace(
            "codex_auth_dir",
            "api_key_env = \"OPENAI_API_KEY\"\ncodex_auth_dir"
        ))
        .is_err()
    );

    let legacy = SAMPLE.replacen(
        "codex_auth_dir = \"/var/lib/twillom/codex-auth\"",
        "api_key_env = \"OPENAI_API_KEY\"",
        1,
    );
    let legacy = Config::parse(&legacy).unwrap();
    assert!(legacy.keys().contains(&"OPENAI_API_KEY"));
}

#[test]
fn reports_all_missing_statuses_with_their_linear_categories() {
    use twillom::config::{MissingStatuses, StatusCategory::*};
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
        [
            ("AI Review", Started),
            ("Rework", Started),
            ("Human Review", Started),
            ("Blocked", Started)
        ]
    );
}
