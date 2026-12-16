use open_runo_db::InMemoryBackend;
use open_runo_persisted_queries as direct;
use rporea::persisted_queries as bundled;
use std::sync::Arc;

#[tokio::test]
async fn trusted_operations_round_trip_between_frameworks() {
    let db = Arc::new(InMemoryBackend::new());
    let server = direct::PersistedQueryStore::new(db.clone(), direct::EnforcementMode::Enforce);
    let app = bundled::PersistedQueryStore::new(db, bundled::EnforcementMode::Enforce);

    let query = "query Calendar { today }";
    server.register(query).await.unwrap();
    let hash = bundled::hash_document(query);
    assert_eq!(app.resolve(Some(&hash), None).await.unwrap(), query);

    let other = "query Agenda { events { title } }";
    app.register(other).await.unwrap();
    let key = direct::hash_document(other);
    assert_eq!(server.resolve(Some(&key), None).await.unwrap(), other);
    assert!(app.resolve(None, Some(query)).await.is_err());
    assert!(server
        .resolve(Some(&direct::hash_document("{ unknown }")), None)
        .await
        .is_err());
    assert!(app.register("{ missing(id: $id) }").await.is_err());
}

#[test]
fn route_types_are_interchangeable() {
    let route: rporea::poem::Route = open_runo_poem_compat::Route::new();
    let _: open_runo_poem_compat::Route = route;
}
