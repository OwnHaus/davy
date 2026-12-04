#![no_main]

use davy::traces::{Batch, SCRATCH, charge, sentry};
use libfuzzer_sys::fuzz_target;
use peak_alloc::PeakAlloc;

/// Counts what each shape really allocates, so the charge is checked
/// against the heap and not only against the batch's own sum.
#[global_allocator]
static ALLOC: PeakAlloc = PeakAlloc;

/// What parsing may hold beyond the spans kept: the span being built, at
/// most [`SCRATCH`], and far less for a small input, so the bound means
/// something at the sizes libFuzzer tries and not only past the fixed MiB
/// of the charge. `tests/span_heap` measures at most 128 KB past the spans
/// kept for 9 MB built to cost more, and 7 times its bytes for 9 KB.
fn slack(len: usize) -> usize {
    (16 * 1024 + 16 * len).min(SCRATCH)
}

fuzz_target!(|data: &[u8]| {
    // Each shape reads any input without a panic and holds no more than
    // the charge of its bytes at its peak, nor more than the spans it keeps
    // and a little more. What the batch keeps is no more than its heap
    // says, which the trace queue weighs.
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
        let held = ALLOC.current_usage().saturating_sub(before);
        let charged = charge(data.len());
        assert!(peak <= charged, "{peak} past {charged}");
        let bound = out.heap() + slack(data.len());
        assert!(peak <= bound, "{peak} past {bound}, heap {}", out.heap());
        assert!(held <= out.heap(), "{held} held, heap {}", out.heap());
        assert!(out.heap() <= out.room());
    }
});
