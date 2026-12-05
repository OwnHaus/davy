#![no_main]

use davy::traces::store::cold::bench::read;
use libfuzzer_sys::fuzz_target;

// Bytes read as a cold span file: the footer and its blooms, then every
// block's columns alone and whole, then a trace through the blooms. Each
// frame may take at most 16 MiB decompressed, so a bomb shows up as an
// error and not as an out of memory.
fuzz_target!(|data: &[u8]| {
    let _ = read(data, &[1; 16]);
});
