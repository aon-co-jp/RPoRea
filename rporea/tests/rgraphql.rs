use rporea::{persisted_queries, RGraphQL};
#[test]
fn uses_the_same_engine_as_rpoem() {
    let query = "query Calendar { today }";
    let result = RGraphQL::check(query).unwrap();
    assert_eq!(result, persisted_queries::RGraphQL::check(query).unwrap());
    assert!(RGraphQL::check("{ missing(id: $id) }").is_err());
    assert_eq!(persisted_queries::hash_document(query).len(), 64);
}
