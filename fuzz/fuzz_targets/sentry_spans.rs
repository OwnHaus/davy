#![no_main]

use davy::traces::{Batch, charge, sentry};
use libfuzzer_sys::fuzz_target;
use peak_alloc::PeakAlloc;

/// Counts what each shape really allocates, so the charge is checked
/// against the heap and not only against the batch's own sum.
#[global_allocator]
static ALLOC: PeakAlloc = PeakAlloc;

fuzz_target!(|data: &[u8]| {
    // Each shape reads any input without a panic and holds no more than
    // the charge of its bytes at its peak.
    let cx = sentry::Context {
        project_id: 1,
        sample_rate: None,
    };
    for parse in [sentry::transaction, sentry::span, sentry::container] {
        ALLOC.reset_peak_usage();
        let before = ALLOC.current_usage();
        let mut out = Batch::new();
        parse(data, &cx, &mut out);
        let peak = ALLOC.peak_usage().saturating_sub(before);
        assert!(
            peak <= charge(data.len()),
            "{peak} past {}",
            charge(data.len())
        );
        assert!(out.heap() <= out.room());
    }
});
