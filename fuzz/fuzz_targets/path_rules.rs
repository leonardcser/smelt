#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::path_rules::Input| {
    smelt_fuzz::targets::path_rules::run(input)
});
