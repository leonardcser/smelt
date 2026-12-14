#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::provider_body::Input| {
    smelt_fuzz::targets::provider_body::run(input)
});
