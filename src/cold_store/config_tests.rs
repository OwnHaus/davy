use super::*;

fn config(store: &str, endpoint: &str) -> anyhow::Result<Config> {
    Config::new(store, endpoint, "auto", Style::Path)
}

#[test]
fn a_store_names_its_bucket_and_prefix() {
    let c = config(
        "s3://davy-logs/prod/eu",
        "https://acct.r2.cloudflarestorage.com",
    )
    .unwrap();
    assert_eq!(
        (c.bucket.as_str(), c.prefix.as_str()),
        ("davy-logs", "prod/eu")
    );
    assert_eq!(c.host(), "acct.r2.cloudflarestorage.com");
    assert_eq!(c.store(), "s3://davy-logs/prod/eu");
    let bare = config("s3://davy-logs", "https://fsn1.your-objectstorage.com").unwrap();
    assert_eq!(bare.prefix, "");
    assert_eq!(bare.store(), "s3://davy-logs");
    let port = config("s3://abc", "http://127.0.0.1:9000").unwrap();
    assert_eq!(port.host(), "127.0.0.1:9000");
}

#[test]
fn a_store_outside_the_rules_is_refused() {
    let endpoint = "https://s3.example.com";
    for store in [
        "davy-logs/p",
        "https://davy-logs/p",
        "s3://ab",
        "s3://Davy",
        "s3://davy_logs",
        "s3://davy-logs/",
        "s3://davy-logs/a//b",
        "s3://davy-logs/a/../b",
        "s3://davy-logs/./b",
        "s3://davy-logs/a b",
        "s3://davy-logs/a%2F",
    ] {
        assert!(config(store, endpoint).is_err(), "{store}");
    }
    let long = format!("s3://davy-logs/{}", "a".repeat(201));
    assert!(config(&long, endpoint).is_err());
}

#[test]
fn an_endpoint_needs_https_except_to_this_host() {
    let store = "s3://davy-logs";
    for ok in [
        "https://s3.example.com",
        "https://s3.example.com:8443/",
        "http://127.0.0.1:9000",
        "http://[::1]:9000",
        "http://localhost:9000",
    ] {
        assert!(config(store, ok).is_ok(), "{ok}");
    }
    for bad in [
        "http://s3.example.com",
        "ftp://s3.example.com",
        "https://s3.example.com/bucket",
        "https://user:pass@s3.example.com",
        "https://s3.example.com/?x=1",
        "s3.example.com",
    ] {
        let e = config(store, bad).unwrap_err().to_string();
        assert!(!e.contains("pass"), "{e}");
    }
    assert!(Config::new(store, "https://s3.example.com", "eu central", Style::Path).is_err());
}

#[test]
fn the_key_splits_at_the_first_colon_and_is_never_printed() {
    let env = |value: &'static str| move |k: &str| (k == KEY_VAR).then(|| value.to_owned());
    let read = key(env("AKID:se:cret")).unwrap().unwrap();
    assert_eq!(read.id, "AKID");
    assert!(!format!("{read:?}").contains("se:cret"));
    assert!(key(|_| None).unwrap().is_none());
    for bad in ["nocolon-secret", ":secret", "AKID:", "AKID:sec ret"] {
        let e = key(env(bad)).unwrap_err().to_string();
        assert!(!e.contains("secret") || !e.contains(bad), "{e}");
    }
}
