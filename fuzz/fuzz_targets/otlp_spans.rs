#![no_main]

use davy::logs::otlp::Encoding;
use davy::traces::{Batch, otlp};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // Both encodings read any input without a panic, and the spans they
    // keep hold no more than the batch's room.
    for encoding in [Encoding::Protobuf, Encoding::Json] {
        let mut out = Batch::new();
        let _ = otlp::parse(data, encoding, 1, &mut out);
        assert!(out.heap() <= out.room());
    }
});
