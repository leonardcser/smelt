#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::text_ops::Input| {
    smelt_fuzz::targets::text_ops::run(input)
});
