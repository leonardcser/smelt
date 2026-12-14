#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::smelt_loop::Input| {
    smelt_fuzz::targets::smelt_loop::run(input)
});
