#![no_main]

libfuzzer_sys::fuzz_target!(|input: smelt_fuzz::targets::lua_loop::Input| {
    smelt_fuzz::targets::lua_loop::run(input)
});
