use looma::engine::store::Store;

#[tokio::test]
async fn cooldown_is_durable_and_cannot_be_shortened() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let s = Store::open(&db).await.unwrap();
    let until = looma::engine::store::now() + 7200;
    s.defer("model", until).await.unwrap();
    s.defer("model", until - 60).await.unwrap();
    let s = Store::open(&db).await.unwrap();
    assert_eq!(s.cooldown("model").await.unwrap(), Some(until));
    assert!(s.cooldown("other").await.unwrap().is_none());
}
