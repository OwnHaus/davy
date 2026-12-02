use super::*;
#[test]
fn authentication_precedence() {
    let mut headers = HeaderMap::new();
    let dsn = Some("https://dsn-key@example.com/1");
    assert_eq!(key(&headers, None, dsn).as_deref(), Some("dsn-key"));
    assert_eq!(
        key(&headers, Some("sentry_key=query-key"), dsn).as_deref(),
        Some("query-key")
    );
    headers.insert(
        "x-sentry-auth",
        "Sentry sentry_version=7, sentry_key=header-key"
            .parse()
            .unwrap(),
    );
    assert_eq!(
        key(&headers, Some("sentry_key=query-key"), dsn).as_deref(),
        Some("header-key")
    );
}

#[test]
fn a_removed_projects_key_is_refused_once_its_cached_lookup_is_stale() {
    let root = crate::test_support::scratch("http-key-removed");
    let c = store::open(&root).unwrap();
    let (id, key) = store::create_project(&c, "shop").unwrap();
    let keys = Keys::new(store::open(&root).unwrap());
    let found = Instant::now();
    assert_eq!(keys.project_for_at(&key, found).unwrap(), Some(id));
    crate::removal::remove(&c, id, "shop", 1).unwrap().unwrap();
    let soon = found.checked_add(Duration::from_secs(4)).unwrap();
    assert_eq!(keys.project_for_at(&key, soon).unwrap(), Some(id));
    let stale = found.checked_add(KEY_FRESH).unwrap();
    assert_eq!(keys.project_for_at(&key, stale).unwrap(), None);
    // Gone from the cache too, so a later look asks the store again.
    assert_eq!(keys.project_for_at(&key, found).unwrap(), None);
}
