#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::engine_events::Input| {
    smelt_fuzz::targets::engine_events::run(input)
});
