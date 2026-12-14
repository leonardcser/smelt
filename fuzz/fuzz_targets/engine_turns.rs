#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::engine_turns::Input| {
    smelt_fuzz::targets::engine_turns::run(input)
});
