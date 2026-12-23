"""Select CI jobs from a PR merge diff. No base means full validation.

With --local, print the commands CI would run for the working tree's changes.
"""

import json
import os
import subprocess
import sys
from pathlib import Path


def metadata(manifest):
    return json.loads(
        subprocess.check_output(
            [
                os.environ.get("CARGO", "cargo"),
                "metadata",
                "--locked",
                "--no-deps",
                "--format-version=1",
                "--manifest-path",
                manifest,
            ]
        )
    )


def workspace():
    root = metadata("Cargo.toml")
    packages = {p["name"]: p for p in root["packages"]}
    public = set(root["metadata"]["smelt"]["release"]["independent-crates"])
    if public - packages.keys():
        raise ValueError(f"unknown independent crates: {public - packages.keys()}")
    for name, package in packages.items():
        expected = None if name in public else []
        if package["publish"] != expected:
            raise ValueError(
                f"{name}: expected publish = {'true' if name in public else 'false'}"
            )
    # Cargo treats fuzz as a separate workspace, but it consumes our path crates.
    (fuzz,) = metadata("fuzz/Cargo.toml")["packages"]
    packages[fuzz["name"]] = fuzz
    return packages, public


def changed_paths(base):
    if not base:
        return None
    # HEAD is GitHub's test merge commit. Include both sides of moves across crates.
    diff = subprocess.run(
        ["git", "diff", "--no-renames", "--name-only", "-z", base, "HEAD"],
        check=False,
        stdout=subprocess.PIPE,
    )
    if diff.returncode:
        print("::warning::Missing PR base; running full CI")
        return None
    return [os.fsdecode(path) for path in diff.stdout.split(b"\0") if path]


def local_paths():
    """Working tree changes, including untracked files, since branching from main."""
    base = subprocess.check_output(["git", "merge-base", "main", "HEAD"], text=True)
    paths = subprocess.check_output(
        ["git", "diff", "--no-renames", "--name-only", "-z", base.strip()]
    ) + subprocess.check_output(
        ["git", "ls-files", "--others", "--exclude-standard", "-z"]
    )
    return [os.fsdecode(path) for path in paths.split(b"\0") if path]


LUA_DOCS = (
    "crates/core/src/config.rs",
    "crates/core/src/lua/",
    "crates/lua-cats/src/",
    "crates/lua-doc-derive/src/",
    "crates/tui/src/lua/",
    "crates/tui/src/theme.rs",
    "crates/xtask/src/gen_lua_docs.rs",
    "crates/xtask/src/lua_api_lint.rs",
    "runtime/lua/smelt/",
    "docs/docs/reference/api/",
    "docs/docs/customize/settings.md",
    "docs/docs/extend/bundled-plugins.md",
    "docs/zensical.toml",
)


def classify(packages, paths):
    """Return sources and package-local checks separately. None means full CI."""
    if paths is None:
        return None
    owners = {
        Path(p["manifest_path"]).parent.relative_to(Path.cwd()): name
        for name, p in packages.items()
    }
    sources, local = set(), set()
    for path in paths:
        file = Path(path)
        if file.name in ("Cargo.toml", "Cargo.lock", "build.rs"):
            return None
        if path.startswith(
            ("docs/lua-examples/", "docs/shots/gallery/", "docs/docs/extend/paint.md")
        ):
            local.add("smelt-tui")
            continue
        if path.startswith(("docs/", ".github/ISSUE_TEMPLATE/")) or (
            file.parent == Path(".") and file.suffix == ".md"
        ):
            continue
        if file.name == "README.md" and path != "crates/term/README.md":
            continue
        if path.startswith("runtime/"):
            sources.update(("smelt-core", "smelt-engine"))
            continue
        if path.startswith("tests/fixtures/"):
            # Engine tests also embed the CLI's mock provider scripts.
            local.add("smelt-engine")
        root = next((p for p in file.parents if p in owners), None)
        if root is None:
            return None
        folder = file.relative_to(root).parts[0]
        if folder in ("tests", "examples"):
            local.add(owners[root])
        elif root.parts or folder == "src":
            sources.add(owners[root])
        else:
            # Unknown root files, removed crates and CI inputs affect everything.
            return None
    return sources, local


def plan(packages, public, paths):
    # Include optional, build and dev dependencies, even when features are off.
    deps = {
        name: {d["name"] for d in p["dependencies"] if "path" in d}
        for name, p in packages.items()
    }
    changes = classify(packages, paths)
    full = changes is None
    affected, local = (set(packages), set()) if full else changes
    while (
        extra := {name for name, inputs in deps.items() if inputs & affected} - affected
    ):
        affected.update(extra)

    selected = (affected | local) - {"smelt-fuzz"}
    args = ["--workspace"] if full else [f"-p {p}" for p in sorted(selected)]
    if "smelt-tui" in selected:
        args.append("--features smelt-tui/harness")
    msrv = []
    for name in sorted(public & affected):
        msrv.append(
            {
                "crate": name,
                "rust": packages[name]["rust_version"],
                "targets": "--lib" if name == "smelt-term" else "--all-targets",
                "local_deps": " ".join(sorted(deps[name] & public)),
            }
        )
    return {
        "args": " ".join(args),
        "doctests": any(t["doctest"] for p in selected for t in packages[p]["targets"]),
        "sdk": "smelt-sdk" in selected,
        "test_tools": bool(
            selected & {"smelt-agent", "smelt-tools", "smelt-sandbox", "smelt-tui"}
        ),
        "linux": "smelt-agent" in affected,
        "macos": "smelt-sandbox" in selected,
        "fuzz": "smelt-fuzz" in affected or "smelt-fuzz" in local,
        "benchmark": "smelt-tui" in affected,
        "lua_docs": full or any(path.startswith(LUA_DOCS) for path in paths),
        "msrv": msrv,
        "full": full,
    }


def commands(plan):
    """Return the CI steps a plan selects that run on any machine."""
    args = plan["args"]
    run = ["rumdl fmt --check"]
    if plan["full"]:
        run.append("python3 scripts/test_ci.py")
    if args:
        run += [
            "cargo fmt --all --check",
            f"cargo clippy --locked {args} --all-targets -- -D warnings",
            f"cargo nextest run --locked {args}",
        ]
    if plan["doctests"]:
        run.append(f"cargo test --locked --doc {args}")
    if plan["benchmark"]:
        run.append(
            'cargo clippy --locked -p smelt-tui --tests --features "harness transcript-bench" -- -D warnings'
        )
    if plan["lua_docs"]:
        run.append("cargo xtask gen-lua-docs")
    if plan["sdk"]:
        run += [
            "cargo nextest run --locked -p smelt-sdk --no-default-features",
            "cargo test --locked -p smelt-sdk --doc --no-default-features",
            "cargo clippy --locked -p smelt-sdk --all-targets --all-features -- -D warnings",
        ]
    if plan["fuzz"]:
        run += [
            "cargo fmt --manifest-path fuzz/Cargo.toml --check",
            "cargo clippy --locked --manifest-path fuzz/Cargo.toml --all-targets --features scenario-tools -- -D warnings",
            "cargo test --locked --profile seeds --manifest-path fuzz/Cargo.toml --lib",
        ]
    return run


if __name__ == "__main__":
    if sys.argv[1:] == ["--local"]:
        print("\n".join(commands(plan(*workspace(), local_paths()))))
        sys.exit()
    result = plan(*workspace(), changed_paths(os.environ.get("PR_BASE")))
    print(json.dumps(result, indent=2))
    if output := os.environ.get("GITHUB_OUTPUT"):
        with open(output, "a") as out:
            print("plan=" + json.dumps(result), file=out)
