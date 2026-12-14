#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::claude_code::Input| {
    smelt_fuzz::targets::claude_code::run(input)
});
