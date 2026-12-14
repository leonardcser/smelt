#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::ansi_parser::Input| {
    smelt_fuzz::targets::ansi_parser::run(input)
});
