//! Precompiles the embedded `runtime/lua/smelt/` tree to Lua bytecode so
//! startup loads chunks instead of lexing and parsing them. The bytecode is
//! produced by the same vendored Lua the runtime links, with debug info kept
//! so tracebacks still carry file names and line numbers. Also embeds the
//! bundled trees with a key of their content, so startup need not hash them,
//! and the schemas of the option tables that bundled Lua checks.

#[path = "build_support/option_classes.rs"]
mod option_classes;

use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Read-only sources and reference material shipped with this build: where
/// each tree is extracted, and where it lives in the repository.
const BUILTINS: &[(&str, &str)] = &[
    ("lua/smelt", "runtime/lua/smelt"),
    ("skills", "runtime/skills"),
    ("docs/customize", "docs/docs/customize"),
    ("docs/extend", "docs/docs/extend"),
    ("docs/reference", "docs/docs/reference"),
];

fn main() {
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let root = manifest_dir.join("../../runtime/lua/smelt");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build_support");
    for (_, path) in BUILTINS {
        println!("cargo:rerun-if-changed=../../{path}");
    }

    let mut files = Vec::new();
    collect_lua_files(&root, &root, &mut files);
    files.sort();

    let lua = mlua::Lua::new();
    let mut index = String::from("pub(crate) static EMBEDDED_BYTECODE: &[(&str, &[u8])] = &[\n");
    for rel in &files {
        let source = std::fs::read(root.join(rel)).unwrap();
        let bytecode = lua
            .load(&source)
            .set_name(format!("smelt/{rel}"))
            .into_function()
            .unwrap_or_else(|error| panic!("compile runtime/lua/smelt/{rel}: {error}"))
            .dump(false);
        let target = out_dir.join("bytecode").join(format!("{rel}c"));
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, bytecode).unwrap();
        writeln!(
            index,
            "    ({rel:?}, include_bytes!({:?})),",
            target.display().to_string()
        )
        .unwrap();
    }
    index.push_str("];\n");
    std::fs::write(out_dir.join("embedded_bytecode.rs"), index).unwrap();
    let sources: Vec<_> = files
        .iter()
        .map(|rel| std::fs::read_to_string(root.join(rel)).unwrap())
        .collect();
    std::fs::write(
        out_dir.join("option_classes.rs"),
        option_classes::generate(&sources),
    )
    .unwrap();
    std::fs::write(
        out_dir.join("builtins.rs"),
        embed_builtins(&manifest_dir.join("../..")),
    )
    .unwrap();
}

/// The table of bundled trees, and a key that changes with their content.
fn embed_builtins(repository: &Path) -> String {
    let mut hasher = Sha256::new();
    let mut table = String::from("static BUILTINS: &[(&str, Dir<'_>)] = &[\n");
    for (name, path) in BUILTINS {
        hash_tree(&mut hasher, name, &repository.join(path));
        writeln!(
            table,
            "    ({name:?}, include_dir!(\"$CARGO_MANIFEST_DIR/../../{path}\")),"
        )
        .unwrap();
    }
    table.push_str("];\n");
    let key: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    writeln!(table, "const BUILTINS_KEY: &str = {key:?};").unwrap();
    table
}

fn hash_tree(hasher: &mut Sha256, name: &str, path: &Path) {
    hasher.update(name);
    hasher.update([0]);
    if path.is_file() {
        let content = std::fs::read(path).unwrap();
        hasher.update((content.len() as u64).to_le_bytes());
        hasher.update(content);
        return;
    }
    let mut entries: Vec<_> = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap())
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    hasher.update((entries.len() as u64).to_le_bytes());
    for entry in entries {
        hash_tree(hasher, entry.file_name().to_str().unwrap(), &entry.path());
    }
}

/// Collects `.lua` files under `dir` as `/`-separated paths relative to `root`.
fn collect_lua_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_lua_files(root, &path, out);
        } else if path.extension().is_some_and(|ext| ext == "lua") {
            let rel = path.strip_prefix(root).unwrap();
            let parts: Vec<_> = rel.iter().map(|part| part.to_str().unwrap()).collect();
            out.push(parts.join("/"));
        }
    }
}
