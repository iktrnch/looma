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
