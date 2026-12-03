#![no_main]

use davy::logs::otlp::Encoding;
use davy::traces::{Batch, charge, otlp};
use libfuzzer_sys::fuzz_target;
use peak_alloc::PeakAlloc;

/// Counts what each step really allocates, so the charge is checked
/// against the heap and not only against the batch's own sum.
#[global_allocator]
static ALLOC: PeakAlloc = PeakAlloc;

/// The most `f` held at once beyond what was held before it.
fn peak<T>(f: impl FnOnce() -> T) -> (T, usize) {
    ALLOC.reset_peak_usage();
    let before = ALLOC.current_usage();
    let out = f();
    (out, ALLOC.peak_usage().saturating_sub(before))
}

fuzz_target!(|data: &[u8]| {
    // Both encodings read any input without a panic. The walk that prices
    // a request fits the charge of its bytes, which the budget is charged
    // before it, and parsing fits the price.
    for encoding in [Encoding::Protobuf, Encoding::Json] {
        let (price, walk) = peak(|| otlp::price(data, encoding));
        assert!(walk <= charge(data.len()), "the walk took {walk}");
        let Ok(price) = price else { continue };
        let mut out = Batch::new();
        let (_, parsed) = peak(|| otlp::parse(data, encoding, price, 1, &mut out));
        assert!(parsed <= price.charge(), "{parsed} past {}", price.charge());
        assert!(out.heap() <= out.room());
    }
});
