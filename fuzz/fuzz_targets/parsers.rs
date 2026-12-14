#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::parsers::Input| {
    smelt_fuzz::targets::parsers::run(input)
});
