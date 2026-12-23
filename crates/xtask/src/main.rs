//! Dev tooling. Invoke as `cargo xtask <command>` (see `.cargo/config.toml`).

#[global_allocator]
static ALLOCATOR: smelt_core::allocator::Allocator = smelt_core::allocator::ALLOCATOR;

mod bench;
#[cfg(unix)]
mod fuzz;
mod gen_file_icons;
mod gen_lua_docs;
mod lua_api_lint;
mod prepare_release;
mod synth;
mod update_model_catalog;

fn repo_root() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|path| path.parent())
        .expect("xtask is at crates/xtask/")
        .to_path_buf()
}

fn main() {
    let mut args = std::env::args().skip(1);
    let cmd = args.next();
    match cmd.as_deref() {
        Some("bench") => bench::run(args.collect()),
        Some("gen-file-icons") => gen_file_icons::run(args.collect()),
        Some("gen-lua-docs") => gen_lua_docs::run(),
        Some("prepare-release") => prepare_release::run(args.collect()),
        Some("synth") => synth::run(),
        Some("update-model-catalog") => update_model_catalog::run(args.collect()),
        #[cfg(unix)]
        Some("fuzz") => fuzz::run(args.collect()),
        Some(other) => {
            eprintln!("xtask: unknown command `{other}`");
            print_usage();
            std::process::exit(2);
        }
        None => {
            print_usage();
            std::process::exit(2);
        }
    }
}

fn print_usage() {
    eprintln!("usage: cargo xtask <command> [args]");
    eprintln!();
    eprintln!("commands:");
    eprintln!(
        "  bench <suite> [options]               measure performance; `bench --help` lists suites"
    );
    eprintln!("  gen-file-icons [DEVICONS_DIR]          regenerate nvim-web-devicons registry");
    eprintln!("  gen-lua-docs                          regenerate Lua API stubs + reference docs");
    eprintln!("  prepare-release VERSION               materialize a tag version in this checkout");
    eprintln!(
        "  synth                                 generate a synthetic session for perf testing"
    );
    eprintln!("  update-model-catalog [API_JSON]       refresh the embedded models.dev snapshot");
    eprintln!("  fuzz session [target...]             rotate targets within a worker budget");
    eprintln!("  fuzz run <target> [--fork N] [--cmin] fuzz a target until crash or Ctrl-C");
    eprintln!("  fuzz triage <target> <artifact>       shrink a crash into a JSON regression seed");
    eprintln!("  fuzz verify [target...]               build targets and replay regression seeds");
    eprintln!("  fuzz status | list | build | coverage see `cargo xtask fuzz --help`");
}
