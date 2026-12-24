use super::*;

#[test]
fn the_old_unstable_flags_are_refused_by_every_command_that_took_them() {
    use clap::error::ErrorKind::UnknownArgument;
    let (u, c, r) = (
        "--unstable-uptime",
        "--unstable-compare",
        "--unstable-rules",
    );
    let lines = [
        ("serve --data d", u),
        ("monitor list --data d", u),
        ("maintenance list --data d", u),
        ("doctor --data d", u),
        ("monitor add s x --data d --heartbeat", u),
        ("serve --data d", c),
        ("compare release 1 2 --project s --data d", c),
        ("serve --data d", r),
        ("rule list --data d", r),
        ("channel issues 1 all --data d", r),
        (
            "channel add webhook https://x.example --project s --data d",
            r,
        ),
    ];
    for (line, flag) in lines {
        let ok: Vec<&str> = std::iter::once("davy").chain(line.split(' ')).collect();
        let old = [ok.as_slice(), &[flag]].concat();
        let kind = |args: &[&str]| Cli::try_parse_from(args).err().map(|e| e.kind());
        assert_ne!(kind(&ok), Some(UnknownArgument), "{ok:?}");
        assert_eq!(kind(&old), Some(UnknownArgument), "{old:?}");
    }
}
