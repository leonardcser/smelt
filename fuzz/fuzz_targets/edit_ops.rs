#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::edit_ops::Input| {
    smelt_fuzz::targets::edit_ops::run(input)
});
