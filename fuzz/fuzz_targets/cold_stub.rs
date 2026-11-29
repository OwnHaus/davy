#![no_main]

use davy::logs::store::cold::bench::stub;
use libfuzzer_sys::fuzz_target;

// Bytes read as the stub of a cold file in the object store, as they are
// and with their checksum appended: the fields checked against each other,
// encoded back to the same bytes, then the footer read from the tail and
// each block asked of no store.
fuzz_target!(|data: &[u8]| {
    let _ = stub(data);
});
