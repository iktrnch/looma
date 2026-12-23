//! Simulate an abrupt supervisor exit with a surviving process.
use looma::engine::guard;
use std::{fs::File, path::Path, process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

#[tokio::test]
async fn lock_survives_supervisor() {
    if let Some(path) = std::env::var_os("LOOMA_LOCK_FIXTURE") {
        let _lock = guard::acquire(Path::new(&path)).unwrap();
        let mut child = Command::new("/bin/cat");
        child
            .stdin(Stdio::inherit())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        guard::protect(&mut child).unwrap();
        child.spawn().unwrap();
        std::process::exit(0)
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let mut supervisor = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "lock_survives_supervisor"])
        .env_clear()
        .env("LOOMA_LOCK_FIXTURE", &db)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let keep_child_alive = supervisor.stdin.take().unwrap();
    assert!(
        timeout(Duration::from_secs(5), supervisor.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    File::open(dir.path().join("db.lock"))
        .unwrap()
        .try_lock()
        .unwrap();
    assert!(guard::acquire(&db).is_err());

    drop(keep_child_alive);
    let _replacement = timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(lock) = guard::acquire(&db) {
                break lock;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(guard::acquire(&db).is_err());
}
