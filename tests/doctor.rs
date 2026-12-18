use std::{fs, path::Path, process::Command};

fn doctor_error(directory: &Path) -> String {
    let result = Command::new(env!("CARGO_BIN_EXE_factory"))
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
        error.contains("read configuration") && error.contains("factory.toml"),
        "{error}"
    );
}

#[test]
fn doctor_identifies_missing_startup_paths() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let workspace = temp.path().join("workspaces");
    let config = include_str!("../factory.example.toml")
        .replace("/var/lib/twillom/workspaces", workspace.to_str().unwrap())
        .replace(
            "/var/lib/twillom/state.sqlite3",
            state.join("state.sqlite3").to_str().unwrap(),
        );
    fs::write(temp.path().join("factory.toml"), config).unwrap();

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
    let prompt = temp
        .path()
        .canonicalize()
        .unwrap()
        .join("prompts/developer.md");
    assert!(
        error.contains("developer_prompt") && error.contains(prompt.to_str().unwrap()),
        "{error}"
    );
}
