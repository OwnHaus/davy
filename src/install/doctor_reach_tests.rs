use super::*;

const D: &str = "/var/lib/davy";

#[test]
fn any_reach_is_ok_without_reading_the_database() {
    assert_eq!(
        reach(Path::new("/nowhere"), Reach::Any, D),
        ok(
            NAME,
            "with --reach any, as given to doctor: checks and channels may connect to any \
             address, this host and its network included"
        )
    );
}

#[test]
fn public_reach_without_refused_urls_is_ok() {
    let expected = ok(
        NAME,
        "with --reach public, as given to doctor: checks and channels connect only to public \
         addresses that are not this host's own",
    );
    assert_eq!(check(&[], &[], D), expected);
    assert_eq!(reach(Path::new("/nowhere"), Reach::Public, D), expected);
}

#[test]
fn public_reach_names_the_monitors_and_channels_it_refuses_by_id() {
    let data = crate::test_support::scratch("doctor-reach");
    std::fs::create_dir_all(&data).unwrap();
    let c = crate::store::open(&data).unwrap();
    c.execute_batch(
        "INSERT INTO projects(id,slug,public_key,created_at) VALUES (100,'web','k',0);
         INSERT INTO monitors(id,project_id,name,kind,url,every_s,state,created_at) VALUES
           (3,100,'shop','http','https://shop.example/',60,'pending',0),
           (4,100,'loop','http','http://127.0.0.1:9/',60,'pending',0),
           (5,100,'name','http','http://api.localhost/',60,'pending',0),
           (10,100,'self','http','http://203.0.114.7/',60,'pending',0);
         INSERT INTO monitors(id,project_id,name,kind,heartbeat_token,every_s,grace_s,state,created_at)
           VALUES (6,100,'beat','heartbeat','0123456789abcdef0123456789abcdef',60,60,'pending',0);
         INSERT INTO channels(id,kind,url,created_at) VALUES
           (7,'webhook','http://10.0.0.8/hook',0),
           (8,'slack','https://hooks.slack.com/services/x',0),
           (9,'email','mailto:ops@localhost',0);",
    )
    .unwrap();
    let sql = "SELECT id,url FROM monitors WHERE kind='http'";
    let host = ["203.0.114.7".parse().unwrap()];
    assert_eq!(refused(&c, sql, &host).unwrap(), [4, 5, 10]);
    drop(c);
    assert_eq!(
        reach(&data, Reach::Public, D),
        not_ok(
            NAME,
            Status::Warn,
            "with --reach public, as given to doctor: checks and channels connect only to public \
             addresses that are not this host's own, so these fail with \"address is not public\" \
             at every run: monitors 4, 5; channels 7",
            "give each monitor a public URL with davy monitor edit ID --url URL --data /var/lib/davy, \
             and replace each channel: davy channel remove ID --data /var/lib/davy, then add it with a public URL",
        )
    );
    assert_eq!(
        check(&[], &[2, 11], D).detail,
        "with --reach public, as given to doctor: checks and channels connect only to public \
         addresses that are not this host's own, so these fail with \"address is not public\" at \
         every run: channels 2, 11"
    );
}
