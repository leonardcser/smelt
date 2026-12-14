#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::html::Input| {
    smelt_fuzz::targets::html::run(input)
});
