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
    assert_eq!(check(&Refused::default(), D), expected);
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
           (9,'email','mailto:ops@localhost',0),
           (11,'teams','https://10.0.0.9/workflow',0),
           (12,'pagerduty','https://127.0.0.1/v2/enqueue',0);",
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
             at every run: monitors 4, 5; channels 7, 11",
            "give each monitor a public URL with davy monitor edit ID --url URL --data /var/lib/davy, \
             and replace each channel: davy channel remove ID --data /var/lib/davy, then add it with a public URL",
        )
    );
    let channels = Refused {
        channels: vec![2, 11],
        ..Refused::default()
    };
    assert_eq!(
        check(&channels, D).detail,
        "with --reach public, as given to doctor: checks and channels connect only to public \
         addresses that are not this host's own, so these fail with \"address is not public\" at \
         every run: channels 2, 11"
    );
}

#[test]
fn public_reach_names_the_tcp_monitors_it_refuses_by_id_with_their_fix() {
    let data = crate::test_support::scratch("doctor-reach-tcp");
    std::fs::create_dir_all(&data).unwrap();
    let c = crate::store::open(&data).unwrap();
    c.execute_batch(
        "INSERT INTO projects(id,slug,public_key,created_at) VALUES (100,'web','k',0);
         INSERT INTO monitors(id,project_id,name,kind,host,port,tls,timeout_s,every_s,state,created_at) VALUES
           (3,100,'db','tcp','db.example.com',5432,0,10,60,'pending',0),
           (4,100,'loop','tcp','127.0.0.1',5432,0,10,60,'pending',0),
           (5,100,'name','tcp','localhost',6379,1,10,60,'pending',0),
           (6,100,'six','tcp','::1',22,0,10,60,'pending',0),
           (7,100,'self','tcp','203.0.114.7',22,0,10,60,'pending',0),
           (8,100,'broken','tcp','not a host',22,0,10,60,'pending',0),
           (9,100,'public','tcp','203.0.114.8',22,0,10,60,'pending',0),
           (10,100,'blob','tcp',x'00',22,0,10,60,'pending',0),
           (11,100,'bytes','tcp',CAST(x'ff' AS TEXT),22,0,10,60,'pending',0);",
    )
    .unwrap();
    let host = ["203.0.114.7".parse().unwrap()];
    assert_eq!(refused_tcp(&c, &host).unwrap(), [4, 5, 6, 7]);
    drop(c);
    let tcp_fix = "give each TCP monitor a public host with davy monitor edit ID --tcp HOST:PORT \
                   --data /var/lib/davy";
    let checked = reach(&data, Reach::Public, D);
    assert_eq!(checked.status, Status::Warn);
    assert_eq!(
        checked.detail,
        "with --reach public, as given to doctor: checks and channels connect only to public \
         addresses that are not this host's own, so these fail with \"address is not public\" at \
         every run: monitors 4, 5, 6"
    );
    assert_eq!(checked.fix.as_deref(), Some(tcp_fix));
    let all = Refused {
        http: vec![9],
        tcp: vec![2],
        channels: vec![11],
        ..Refused::default()
    };
    let checked = check(&all, D);
    assert!(
        checked
            .detail
            .ends_with("every run: monitors 2, 9; channels 11"),
        "{}",
        checked.detail
    );
    assert_eq!(
        checked.fix.as_deref(),
        Some(
            "give each HTTP monitor a public URL with davy monitor edit ID --url URL --data \
             /var/lib/davy; give each TCP monitor a public host with davy monitor edit ID --tcp \
             HOST:PORT --data /var/lib/davy; replace each channel: davy channel remove ID --data \
             /var/lib/davy, then add it with a public URL"
        )
    );
}

#[test]
fn public_reach_names_the_dns_monitors_whose_resolver_it_refuses_with_their_fix() {
    let data = crate::test_support::scratch("doctor-reach-dns");
    std::fs::create_dir_all(&data).unwrap();
    let resolv_conf = data.join("resolv.conf");
    std::fs::write(&resolv_conf, "nameserver 127.0.0.53\noptions edns0\n").unwrap();
    let c = crate::store::open(&data).unwrap();
    c.execute_batch(
        "INSERT INTO projects(id,slug,public_key,created_at) VALUES (100,'web','k',0);
         INSERT INTO monitors(id,project_id,name,kind,host,dns_type,resolver,timeout_s,every_s,state,created_at) VALUES
           (3,100,'quad9','dns','example.com','A','9.9.9.9:53',10,60,'pending',0),
           (4,100,'system','dns','example.com','A',NULL,10,60,'pending',0),
           (5,100,'loop','dns','example.com','A','127.0.0.1:53',10,60,'pending',0),
           (6,100,'port','dns','example.com','A','9.9.9.9:5353',10,60,'pending',0),
           (7,100,'self','dns','example.com','A','203.0.114.7:53',10,60,'pending',0),
           (8,100,'broken','dns','example.com','A','nine',10,60,'pending',0),
           (9,100,'blob','dns','example.com','A',x'00',10,60,'pending',0),
           (10,100,'bytes','dns','example.com','A',CAST(x'ff' AS TEXT),10,60,'pending',0);",
    )
    .unwrap();
    let host = ["203.0.114.7".parse().unwrap()];
    assert_eq!(refused_dns(&c, &host, &resolv_conf).unwrap(), [4, 5, 6, 7]);
    std::fs::write(&resolv_conf, "nameserver 9.9.9.9\n").unwrap();
    assert_eq!(refused_dns(&c, &host, &resolv_conf).unwrap(), [5, 6, 7]);
    std::fs::write(&resolv_conf, "nameserver 127.0.0.53\n").unwrap();
    drop(c);
    let checked = reading(&data, Reach::Public, D, &resolv_conf);
    assert_eq!(checked.status, Status::Warn);
    assert!(
        checked.detail.ends_with("every run: monitors 4, 5, 6"),
        "{}",
        checked.detail
    );
    assert_eq!(
        checked.fix.as_deref(),
        Some(
            "give each DNS monitor a public resolver on port 53 with davy monitor edit ID \
             --resolver 9.9.9.9 --data /var/lib/davy"
        )
    );
}
