use super::*;
use crate::rules::{
    Params,
    fixture::{self, HOUR, memory, plan},
};

/// Rule 1 of shop telling channels 1 and 4, a GitHub channel, with a
/// firing 1 of issue 3 that told both, and a firing 2 with no issue.
fn fired(c: &Connection) -> Stored {
    c.execute_batch(
        "INSERT INTO channels(id,project_id,kind,url,secret,created_at,confirmed_at)
         VALUES (4,1,'github','https://api.github.com/repos/acme/shop/issues','t',1,1),
                (5,1,'linear','https://api.linear.app/graphql','t',1,1);",
    )
    .unwrap();
    fixture::issue(c, 3, "error", HOUR);
    let rule = fixture::rule(c, "issue.new", Params::default(), &[1, 4], State::Live);
    c.execute(
        "INSERT INTO rule_firings(rule_id,issue_id,opened_at,value,outcome) VALUES (?1,3,?2,1,'sent'),
           (?1,NULL,?2,1,'sent')",
        params![rule, HOUR],
    )
    .unwrap();
    c.execute_batch(
        "INSERT INTO notifications(channel_id,type,payload,created_at,next_at,firing_id)
         VALUES (1,'rule.fired','{}',0,0,1),(4,'rule.fired','{}',0,0,1),(1,'rule.fired','{}',0,0,2);",
    )
    .unwrap();
    store::get(c, rule, HOUR).unwrap().unwrap()
}

fn link(c: &Connection, stored: &Stored) -> Vec<Option<String>> {
    firings(c, stored, 10)
        .unwrap()
        .into_iter()
        .map(|f| f.link)
        .collect()
}

#[test]
fn a_firing_links_the_open_ticket_of_its_issue_in_a_channel_it_told() {
    let c = memory();
    let stored = fired(&c);
    assert_eq!(link(&c, &stored), [None, None], "no ticket yet");
    let ticket = "INSERT INTO issue_links(issue_id,channel_id,kind,state,url,external_id,created_at,created_by)
                  VALUES (3,?1,?2,?3,?4,'x',1,'ann')";
    // A ticket opened by hand in a channel the firing did not tell.
    c.execute(
        ticket,
        params![5, "linear", "open", "https://linear.app/acme/issue/ENG-1"],
    )
    .unwrap();
    assert_eq!(link(&c, &stored), [None, None]);
    c.execute(ticket, params![4, "github", "opening", None::<String>])
        .unwrap();
    assert_eq!(link(&c, &stored), [None, None], "still opening");
    c.execute(
        "UPDATE issue_links SET state='open', url='https://github.com/acme/shop/issues/7' WHERE channel_id=4",
        [],
    )
    .unwrap();
    let opened = Some("https://github.com/acme/shop/issues/7".to_owned());
    assert_eq!(link(&c, &stored), [None, opened], "the newest firing first");
    c.execute(
        "UPDATE issue_links SET url='javascript:alert(1)' WHERE channel_id=4",
        [],
    )
    .unwrap();
    assert_eq!(link(&c, &stored), [None, None], "only a web address");
}

#[test]
fn the_ticket_of_a_firing_is_read_by_the_links_key_and_its_notifications() {
    let c = memory();
    assert_eq!(
        plan(&c, TICKET),
        [
            "SEARCH l USING PRIMARY KEY (issue_id=?)",
            "SEARCH n USING INDEX notifications_firing (firing_id=?)",
        ]
    );
}
