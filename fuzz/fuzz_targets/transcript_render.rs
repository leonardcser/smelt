#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::transcript_render::Input| {
    smelt_fuzz::targets::transcript_render::run(input)
});
