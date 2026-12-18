use twillom::store::Store;
#[tokio::test]
async fn leases_controls_and_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("test.db");
    let s = Store::open(&db).await.unwrap();
    let (a, b) = tokio::join!(s.reserve("a", 1, 30), s.reserve("a", 1, 30));
    assert_ne!(a.unwrap(), b.unwrap());
    assert!(!s.reserve("b", 1, 30).await.unwrap());
    s.pause(true, true).await.unwrap();
    assert!(s.interrupt("a").await.unwrap());
    let s = Store::open(&db).await.unwrap();
    s.recover().await.unwrap();
    assert!(s.paused().await.unwrap());
    s.pause(false, false).await.unwrap();
    assert!(s.reserve("b", 1, 30).await.unwrap());
    s.cancel("b").await.unwrap();
    assert!(s.interrupt("b").await.unwrap());
}

#[tokio::test]
async fn pause_and_cancel_are_checked_inside_the_reservation() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(&dir.path().join("db")).await.unwrap();
    s.pause(true, false).await.unwrap();
    assert!(!s.reserve("paused", 2, 30).await.unwrap());
    s.pause(false, false).await.unwrap();
    s.cancel("cancelled").await.unwrap();
    assert!(!s.reserve("cancelled", 2, 30).await.unwrap());
}

#[tokio::test]
async fn cooldown_is_durable_and_cannot_be_shortened() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let s = Store::open(&db).await.unwrap();
    let until = twillom::store::now() + 7200;
    s.defer("model", until).await.unwrap();
    s.defer("model", until - 60).await.unwrap();
    let s = Store::open(&db).await.unwrap();
    assert_eq!(s.cooldown("model").await.unwrap(), Some(until));
    assert!(s.cooldown("other").await.unwrap().is_none());
}
