#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::mermaid::Input| {
    smelt_fuzz::targets::mermaid::run(input)
});
