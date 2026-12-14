#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::term_input::Input| {
    smelt_fuzz::targets::term_input::run(input)
});
