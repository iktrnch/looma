use std::{fs, path::Path, process::Command};

fn doctor_error(directory: &Path) -> String {
    let result = Command::new(env!("CARGO_BIN_EXE_looma"))
        .arg("doctor")
        .current_dir(directory)
        .output()
        .unwrap();
    assert!(!result.status.success());
    String::from_utf8(result.stderr).unwrap()
}

#[test]
fn doctor_names_the_missing_configuration_file() {
    let temp = tempfile::tempdir().unwrap();
    let error = doctor_error(temp.path());
    assert!(
        error.contains("read configuration") && error.contains("settings.toml"),
        "{error}"
    );
}

#[test]
fn doctor_identifies_missing_startup_paths() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let workspace = temp.path().join("workspaces");
    let config = format!(
        "{}\n[service]\nworkspace_root = {:?}\ndatabase = {:?}",
        include_str!("../looma.example.toml").replacen(
            "webhook_secret = \"\"",
            "webhook_secret = \"test\"",
            1,
        ),
        workspace,
        state.join("state.sqlite3")
    );
    fs::write(temp.path().join("settings.toml"), config).unwrap();

    let error = doctor_error(temp.path());
    assert!(
        error.contains("service.workspace_root") && error.contains(workspace.to_str().unwrap()),
        "{error}"
    );
    fs::create_dir(&workspace).unwrap();

    let error = doctor_error(temp.path());
    assert!(
        error.contains("service.database") && error.contains(state.to_str().unwrap()),
        "{error}"
    );
    fs::create_dir(&state).unwrap();

    let error = doctor_error(temp.path());
    assert!(error.contains("local Docker Sandboxes API"), "{error}");
}
