#![no_main]

use davy::logs::otlp::Encoding;
use davy::traces::{Batch, SCRATCH, charge, otlp};
use libfuzzer_sys::fuzz_target;
use peak_alloc::PeakAlloc;

/// Counts what each step really allocates, so the charge is checked
/// against the heap and not only against the batch's own sum.
#[global_allocator]
static ALLOC: PeakAlloc = PeakAlloc;

/// The most `f` held at once beyond what was held before it, and what it
/// still holds after.
fn peak<T>(f: impl FnOnce() -> T) -> (T, usize, usize) {
    ALLOC.reset_peak_usage();
    let before = ALLOC.current_usage();
    let out = f();
    let held = ALLOC.current_usage().saturating_sub(before);
    (out, ALLOC.peak_usage().saturating_sub(before), held)
}

/// What parsing may hold beyond the decoded request and the spans kept:
/// the span being built, at most [`SCRATCH`], and far less for a small
/// input, so the bound means something at the sizes libFuzzer tries and
/// not only past the fixed MiB of the charge. `tests/span_heap` measures
/// no OTLP request past the decoded request and the spans kept.
fn slack(len: usize) -> usize {
    (16 * 1024 + 16 * len).min(SCRATCH)
}

fuzz_target!(|data: &[u8]| {
    // Both encodings read any input without a panic. The walk that prices
    // a request fits the charge of its bytes, which the budget is charged
    // before it, and parsing fits the price: the decoded request, the
    // spans kept, which fit their room, and a little more. What the batch
    // keeps is no more than its heap says, which the trace queue weighs.
    for encoding in [Encoding::Protobuf, Encoding::Json] {
        let (price, walk, _) = peak(|| otlp::price(data, encoding));
        assert!(walk <= charge(data.len()), "the walk took {walk}");
        let Ok(price) = price else { continue };
        let mut out = Batch::new();
        // Only whether it parsed, so an error's text is not counted as
        // held by the batch.
        let (_, parsed, held) =
            peak(|| otlp::parse(data, encoding, price, 1, &mut otlp::keep, &mut out).is_ok());
        assert!(parsed <= price.charge(), "{parsed} past {}", price.charge());
        let bound = price.decoded + out.heap() + slack(data.len());
        assert!(
            parsed <= bound,
            "{parsed} past {bound}: {price:?}, heap {}",
            out.heap()
        );
        assert!(held <= out.heap(), "{held} held, heap {}", out.heap());
        assert!(out.heap() <= out.room());
    }
});
