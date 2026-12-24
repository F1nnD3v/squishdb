#![no_main]
//! Fails on purpose so `campaign.py self-test` can check how failures are
//! reported. It does not touch SquishDB.

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    if data.windows(5).any(|w| w == b"PANIC") {
        panic!("fixture panic");
    }
    if data.windows(5).any(|w| w == b"SLEEP") {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
    if data.windows(5).any(|w| w == b"ALLOC") {
        std::hint::black_box(vec![1u8; 2 << 30]);
    }
    if data.windows(5).any(|w| w == b"EXIT!") {
        std::process::exit(3);
    }
});
