use looma::config::Config;
use std::{fs, path::Path, process::Command};

const EXAMPLE: &str = include_str!("../looma.example.toml");

#[test]
fn minimal_example_uses_compose_defaults() {
    let cfg = Config::parse(EXAMPLE).unwrap();
    assert_eq!(cfg.service.listen.to_string(), "0.0.0.0:5661");
    assert_eq!(cfg.service.poll_interval_seconds, 30);
    assert_eq!(
        cfg.github.private_key,
        Path::new("/run/secrets/looma-github-app.pem")
    );
    assert_eq!(cfg.repositories[0].key, "your-repository");
    assert_eq!(cfg.repositories[0].base_branch, "main");
}

#[test]
fn duplicate_derived_keys_require_an_explicit_override() {
    let two = format!(
        r#"{EXAMPLE}
[[repositories]]
linear_team_id = "another-team"
github_repo = "another-org/your-repository"
installation_id = 42
required_checks = ["build"]
"#
    );
    assert!(Config::parse(&two).is_err());
    assert!(Config::parse(&format!("{two}key = \"\"")).is_err());
    let cfg = Config::parse(&format!(
        "{two}key = \"existing\"\nbase_branch = \"stable\""
    ))
    .unwrap();
    assert_eq!(cfg.repositories[1].key, "existing");
    assert_eq!(cfg.repositories[1].base_branch, "stable");
}

#[test]
fn failed_doctor_stops_startup_before_listening() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("git");
    fs::create_dir(&workspace).unwrap();
    let config = format!(
        r#"{}
[service]
workspace_root = {workspace:?}
database = {:?}
[sandbox]
socket = {:?}
"#,
        EXAMPLE.replacen("webhook_secret = \"\"", "webhook_secret = \"test\"", 1),
        dir.path().join("state.sqlite3"),
        dir.path().join("missing.sock")
    );
    fs::write(dir.path().join("settings.toml"), config).unwrap();
    for command in ["doctor", "run"] {
        let output = Command::new(env!("CARGO_BIN_EXE_looma"))
            .arg(command)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("local Docker Sandboxes API"), "{error}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains("Listening for webhooks"));
    }
}
