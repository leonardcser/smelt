#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::grid_invariants::Input| {
    smelt_fuzz::targets::grid_invariants::run(input)
});
