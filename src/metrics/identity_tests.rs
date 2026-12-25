use super::*;

fn masked(text: &str) -> String {
    mask(text).into_owned()
}

#[test]
fn an_email_becomes_its_marker() {
    assert_eq!(masked("jane.doe+shop@example.co.uk"), "<email>");
    assert_eq!(
        masked("sent to jane@example.com twice"),
        "sent to <email> twice"
    );
    // A path or a query ends the address before it.
    assert_eq!(masked("/user/john@x.com/profile"), "/user/<email>/profile");
    assert_eq!(masked("to=john@x.com"), "to=<email>");
    assert_eq!(
        masked("?to=john@x.com&cc=jane@y.org"),
        "?to=<email>&cc=<email>"
    );
    // A repository address is no person.
    assert_eq!(masked("git@github.com:org/repo"), "git@github.com:org/repo");
    assert_eq!(
        masked("clone git@gitlab.example.com:team/app.git failed"),
        "clone git@gitlab.example.com:team/app.git failed"
    );
}

/// Only an address whose local part is `git` names a repository: a
/// person's before a `:` is masked, whatever follows it.
#[test]
fn an_email_before_a_colon_becomes_its_marker() {
    assert_eq!(masked("joe@example.com: bounced"), "<email>: bounced");
    assert_eq!(masked("error for joe@example.com:"), "error for <email>:");
    assert_eq!(masked("a@b.co:c@d.org"), "<email>:<email>");
    assert_eq!(masked("joe@example.com:8080"), "<email>:8080");
    assert_eq!(masked("joe@example.com:/x"), "<email>:/x");
    assert_eq!(masked("joe@example.com:org/repo"), "<email>:org/repo");
    assert_eq!(masked("git@example.com:8080"), "git@example.com:8080");
}

/// A domain beyond ASCII and an address literal are addresses too.
#[test]
fn an_email_at_any_domain_becomes_its_marker() {
    assert_eq!(masked("joe@exämple.com"), "<email>");
    assert_eq!(masked("to joe@[127.0.0.1] now"), "to <email> now");
    assert_eq!(masked("joe@[IPv6:2001:db8::1]"), "<email>");
}

/// 1 MiB of addresses each followed by `:`: masking reads each local
/// part once beyond the pattern's own pass, where a scan to the next
/// space from each address read the rest of the text again.
#[test]
fn masking_reads_a_text_once() {
    let text = "a@b.c:".repeat(174_762);
    let (out, read) = emails(&text);
    assert_eq!(out, "<email>:".repeat(174_762));
    assert!(read <= text.len(), "{read} bytes read for {}", text.len());
}

#[test]
fn a_long_text_is_masked_over_its_window() {
    let text = "a@b.c:".repeat(174_762);
    assert_eq!(window(&text).len(), WINDOW);
    assert_eq!(window("short"), "short");
    // Cut back to the last space past the limit, so no address is split.
    let spaced = format!("{} {}", "x".repeat(300), "a@b.c ".repeat(1000));
    let head = window(&spaced);
    assert!(
        head.len() <= WINDOW && head.len() > WINDOW - 6,
        "{}",
        head.len()
    );
    assert!(head.ends_with("a@b.c"), "{}", &head[head.len() - 10..]);
    // A space before the limit is not a cut: the window keeps its size.
    let early = format!(" {}", "é".repeat(WINDOW));
    let head = window(&early);
    assert_eq!(head.len(), WINDOW - 1);
    assert!(early.is_char_boundary(head.len()));
}

#[test]
fn an_email_beyond_ascii_becomes_its_marker() {
    assert_eq!(masked("é@example.com"), "<email>");
    assert_eq!(masked("to josé.núñez@example.es"), "to <email>");
    assert_eq!(masked("用户@example.cn bounced"), "<email> bounced");
}

#[test]
fn a_uuid_becomes_its_marker() {
    assert_eq!(masked("550e8400-e29b-41d4-a716-446655440000"), "<uuid>");
    assert_eq!(
        masked("/carts/550E8400-E29B-41D4-A716-446655440000/items"),
        "/carts/<uuid>/items"
    );
}

#[test]
fn a_long_hex_run_with_a_digit_becomes_its_marker() {
    assert_eq!(masked("9f86d081884c7d65"), "<hex>");
    assert_eq!(masked("/sessions/a1b2c3d4e5f6a7b8c9d0"), "/sessions/<hex>");
    // 16 hex letters without a digit are a word, not an id.
    assert_eq!(masked("deadbeefcafebabe"), "deadbeefcafebabe");
    // 15 hex digits with short digit runs are kept.
    assert_eq!(masked("deadbeef1234abc"), "deadbeef1234abc");
}

#[test]
fn six_or_more_digits_become_their_marker() {
    assert_eq!(masked("123456"), "<number>");
    assert_eq!(masked("order 98765432 failed"), "order <number> failed");
    assert_eq!(masked("12345"), "12345");
    assert_eq!(masked("ab1234567"), "ab<number>");
}

#[test]
fn a_status_code_a_port_and_a_route_are_left_alone() {
    for kept in [
        "200",
        "503",
        "8080",
        "65535",
        "/api/orders/:id",
        "/users/{user_id}/cart",
        "GET",
    ] {
        assert!(matches!(mask(kept), Cow::Borrowed(_)), "{kept} was masked");
    }
}

#[test]
fn release_environment_service_version_and_host_name_are_exempt() {
    assert_eq!(
        EXEMPT,
        ["release", "environment", "service.version", "host.name"]
    );
    assert!(exempt("host.name"));
    assert!(exempt("release"));
    assert!(exempt("environment"));
    assert!(exempt("service.version"));
    assert!(!exempt("sentry.release"));
    assert!(!exempt("deployment.environment.name"));
    assert!(!exempt("build"));
}
