#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::transcript_ops::Input| {
    smelt_fuzz::targets::transcript_ops::run(input)
});
