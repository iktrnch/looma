//! Simulate an abrupt supervisor exit with a surviving process.
use looma::engine::guard;
use std::{
    fs::File,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

#[tokio::test]
async fn lock_survives_supervisor() {
    if let Ok(path) = std::env::var("LOOMA_LOCK_FIXTURE") {
        let _lock = guard::acquire(Path::new(&path)).unwrap();
        let mut child = tokio::process::Command::new("sleep");
        child.arg("1").stdout(Stdio::null()).stderr(Stdio::null());
        guard::protect(&mut child).unwrap();
        child.spawn().unwrap();
        std::process::exit(0)
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let result = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "lock_survives_supervisor"])
        .env("LOOMA_LOCK_FIXTURE", &db)
        .status()
        .unwrap();
    assert!(result.success());
    File::open(dir.path().join("db.lock"))
        .unwrap()
        .try_lock()
        .unwrap();
    assert!(guard::acquire(&db).is_err());
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let _lock = guard::acquire(&db).unwrap();
    assert!(guard::acquire(&db).is_err());
}
