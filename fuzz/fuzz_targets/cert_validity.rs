#![no_main]

use davy::monitor::cert::validity;
use libfuzzer_sys::fuzz_target;

// Bytes read as the DER of a server's certificate, for the dates a check
// stores: a validity read always starts no later than it ends.
fuzz_target!(|data: &[u8]| {
    if let Some(v) = validity(data) {
        assert!(v.not_before <= v.not_after);
    }
});
