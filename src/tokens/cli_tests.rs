use super::{Token, run};
use crate::tokens::PREFIX;
use serde_json::{Value, json};

fn out(command: Token) -> anyhow::Result<String> {
    let mut out = Vec::new();
    run(&mut out, command)?;
    Ok(String::from_utf8(out).unwrap())
}

#[test]
fn add_prints_the_secret_once_and_list_never_does() {
    let data = crate::test_support::scratch("token-cli");
    let add = Token::Add {
        name: "ci".into(),
        level: "triage".into(),
        data: data.clone(),
    };
    let printed: Value = serde_json::from_str(&out(add).unwrap()).unwrap();
    let secret = printed["secret"].as_str().unwrap();
    assert!(secret.starts_with(PREFIX), "{secret}");
    assert_eq!(secret.len(), PREFIX.len() + 43);
    assert_eq!(
        (
            &printed["token"]["name"],
            &printed["token"]["level"],
            &printed["token"]["destructive"],
            &printed["token"]["used_at"]
        ),
        (&json!("ci"), &json!("triage"), &json!(false), &Value::Null)
    );
    let list = |json| Token::List {
        data: data.clone(),
        json,
    };
    assert_eq!(out(list(false)).unwrap(), "ci\ttriage\t-\tnever\n");
    let listed = out(list(true)).unwrap();
    assert!(!listed.contains(secret));
    let level = Token::Level {
        name: "ci".into(),
        level: "full".into(),
        data: data.clone(),
    };
    out(level).unwrap();
    let unlock = Token::Unlock {
        name: "ci".into(),
        publish: false,
        data: data.clone(),
    };
    let unlocked: Value = serde_json::from_str(&out(unlock).unwrap()).unwrap();
    assert_eq!(
        (
            &unlocked["token"]["destructive"],
            &unlocked["token"]["unlocked_by"]
        ),
        (&json!(true), &json!("davy CLI"))
    );
    assert_eq!(out(list(false)).unwrap(), "ci\tfull\tdestructive\tnever\n");
    let revoke = Token::Revoke {
        name: "ci".into(),
        data: data.clone(),
    };
    out(revoke).unwrap();
    let text = out(list(false)).unwrap();
    assert!(text.starts_with("ci\tfull\t-\tnever\trevoked"), "{text}");
    let c = crate::query::open(&data).unwrap();
    let rows: Vec<(String, String, String)> = crate::ledger::list(&c, None, None, 50)
        .unwrap()
        .into_iter()
        .rev()
        .map(|r| (r.actor, r.action, r.summary))
        .collect();
    let row = |action: &str, summary: &str| {
        ("davy CLI".to_owned(), action.to_owned(), summary.to_owned())
    };
    assert_eq!(
        rows,
        [
            row("token_add", "added at level triage"),
            row("token_level", "set level full"),
            row("token_unlock", "unlocked destructive changes"),
            row("token_revoke", "revoked"),
        ]
    );
    assert!(!format!("{rows:?}").contains(secret));
}

#[test]
fn a_change_names_what_is_wrong() {
    let data = crate::test_support::scratch("token-cli-wrong");
    let add = |name: &str, level: &str| Token::Add {
        name: name.into(),
        level: level.into(),
        data: data.clone(),
    };
    assert_eq!(
        out(add("ci", "admin")).unwrap_err().to_string(),
        "unknown level \"admin\": give read, triage or full"
    );
    assert_eq!(
        out(add("CI", "read")).unwrap_err().to_string(),
        "a token name is 1 to 64 of a-z, 0-9, '.', '_' and '-', starting with a letter or a digit"
    );
    out(add("ci", "read")).unwrap();
    let unlock = Token::Unlock {
        name: "ci".into(),
        publish: false,
        data: data.clone(),
    };
    assert_eq!(
        out(unlock).unwrap_err().to_string(),
        "token \"ci\" has level read: only a token of level full can be unlocked for destructive changes"
    );
    let revoke = Token::Revoke {
        name: "bot".into(),
        data: data.clone(),
    };
    assert_eq!(
        out(revoke).unwrap_err().to_string(),
        "no token named \"bot\", or it was revoked"
    );
}

#[test]
fn the_publish_unlock_is_set_and_cleared_apart_from_the_destructive_one() {
    let data = crate::test_support::scratch("token-cli-publish");
    let add = |name: &str, level: &str| Token::Add {
        name: name.into(),
        level: level.into(),
        data: data.clone(),
    };
    out(add("ops", "full")).unwrap();
    out(add("ci", "triage")).unwrap();
    let unlock = |name: &str, publish| Token::Unlock {
        name: name.into(),
        publish,
        data: data.clone(),
    };
    let lock = |publish| Token::Lock {
        name: "ops".into(),
        publish,
        data: data.clone(),
    };
    let list = || Token::List {
        data: data.clone(),
        json: false,
    };
    assert_eq!(
        out(unlock("ci", true)).unwrap_err().to_string(),
        "token \"ci\" has level triage: only a token of level full can be unlocked for publishing"
    );
    let unlocked: Value = serde_json::from_str(&out(unlock("ops", true)).unwrap()).unwrap();
    assert_eq!(
        (
            &unlocked["token"]["publish"],
            &unlocked["token"]["publish_unlocked_by"],
            &unlocked["token"]["destructive"],
            &unlocked["note"]
        ),
        (
            &json!(true),
            &json!("davy CLI"),
            &json!(false),
            &json!(
                "the token may now draft and publish its own text to status pages in one session, with no person reading it first. davy token lock NAME --publish takes it back"
            )
        )
    );
    // ci was added last, so it lists first.
    let listed = |unlocks: &str| format!("ci\ttriage\t-\tnever\nops\tfull\t{unlocks}\tnever\n");
    assert_eq!(out(list()).unwrap(), listed("publish"));
    out(unlock("ops", false)).unwrap();
    assert_eq!(out(list()).unwrap(), listed("destructive,publish"));
    out(lock(true)).unwrap();
    assert_eq!(out(list()).unwrap(), listed("destructive"));
    out(unlock("ops", true)).unwrap();
    out(lock(false)).unwrap();
    assert_eq!(out(list()).unwrap(), listed("-"));
    // A plain lock ends publishing too, and says so only when it did.
    out(lock(false)).unwrap();
    let c = crate::query::open(&data).unwrap();
    let rows: Vec<(String, String)> = crate::ledger::list(&c, None, None, 50)
        .unwrap()
        .into_iter()
        .rev()
        .skip(3)
        .map(|r| (r.action, r.summary))
        .collect();
    // The two adds and the refused unlock of ci come first.
    let row = |action: &str, summary: &str| (action.to_owned(), summary.to_owned());
    assert_eq!(
        rows,
        [
            row("token_unlock", "unlocked publishing"),
            row("token_unlock", "unlocked destructive changes"),
            row("token_lock", "locked publishing"),
            row("token_unlock", "unlocked publishing"),
            row("token_lock", "locked destructive changes and publishing"),
            row("token_lock", "locked destructive changes"),
        ]
    );
}

#[test]
fn revoking_a_token_expires_its_drafts_and_says_how_many() {
    let data = crate::test_support::scratch("token-cli-drafts");
    for name in ["bot", "other"] {
        let add = Token::Add {
            name: name.into(),
            level: "triage".into(),
            data: data.clone(),
        };
        out(add).unwrap();
    }
    let c = crate::store::open(&data).unwrap();
    crate::store::create_project(&c, "shop").unwrap();
    let far = crate::time::now_ms() + 86_400_000;
    c.execute(
        "INSERT INTO rules(project_id, name, state, kind, condition, severity, max_per_hour, created_at, created_by, token_id, expires_at)
         SELECT 1, 'd' || n, 'draft', 'issue.new', '{}', 'error', 20, 1, 'x', t, ?1
         FROM (SELECT 1 AS n, 1 AS t UNION ALL SELECT 2, 1 UNION ALL SELECT 3, 2)",
        [far],
    )
    .unwrap();
    let revoke = |name: &str| Token::Revoke {
        name: name.into(),
        data: data.clone(),
    };
    let printed: Value = serde_json::from_str(&out(revoke("bot")).unwrap()).unwrap();
    assert_eq!(printed["drafts_expired"], 2);
    assert_eq!(
        printed["note"],
        "its 2 alert rule drafts made over MCP expired with it: they no longer show or count, and the running server deletes them"
    );
    let left: i64 = c
        .query_row(
            "SELECT count(*) FROM rules WHERE expires_at>?1",
            [crate::time::now_ms()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(left, 1, "the other token's draft is kept");
    c.execute("UPDATE rules SET expires_at=1 WHERE token_id=2", [])
        .unwrap();
    let printed: Value = serde_json::from_str(&out(revoke("other")).unwrap()).unwrap();
    assert!(printed.get("drafts_expired").is_none(), "{printed}");
}
