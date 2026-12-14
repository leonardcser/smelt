#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::provider_stream::Input| {
    smelt_fuzz::targets::provider_stream::run(input)
});
