#![no_main]
use libfuzzer_sys::fuzz_target;

// Deep nesting overflows the stack (known, see tests/sql_fuzz.rs). Parse on a
// large stack so the fuzzer can look for other bugs past that one.
fuzz_target!(|data: &[u8]| {
    if let Ok(s) = std::str::from_utf8(data) {
        let s = s.to_string();
        std::thread::Builder::new()
            .stack_size(256 << 20)
            .spawn(move || {
                let _ = squishdb::sql::parse_sql(&s);
                let _ = squishdb::sql::parse_expr_str(&s);
            })
            .unwrap()
            .join()
            .unwrap();
    }
});
