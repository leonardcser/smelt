#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::attached_ops::Input| {
    smelt_fuzz::targets::attached_ops::run(input)
});
