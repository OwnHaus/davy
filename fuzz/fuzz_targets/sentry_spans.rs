#![no_main]

use davy::traces::{Batch, sentry};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Each shape reads any input without a panic and holds no more than
    // its room.
    let cx = sentry::Context {
        project_id: 1,
        sample_rate: None,
    };
    for parse in [sentry::transaction, sentry::span, sentry::container] {
        let mut out = Batch::new();
        parse(data, &cx, &mut out);
        assert!(out.heap() <= out.room());
    }
});
