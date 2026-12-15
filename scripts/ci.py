"""Select CI jobs from a PR merge diff. No base means full validation."""

import json
import os
import subprocess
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


LUA_DOCS = (
    "crates/core/src/config.rs",
    "crates/core/src/lua/",
    "crates/lua-doc-derive/src/",
    "crates/tui/src/lua/",
    "crates/tui/src/theme.rs",
    "crates/xtask/src/gen_lua_docs.rs",
    "runtime/lua/smelt/",
    "runtime/skills/customize/SKILL.md",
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
        if path.startswith("docs/") or (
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


if __name__ == "__main__":
    result = plan(*workspace(), changed_paths(os.environ.get("PR_BASE")))
    print(json.dumps(result, indent=2))
    if output := os.environ.get("GITHUB_OUTPUT"):
        with open(output, "a") as out:
            print("plan=" + json.dumps(result), file=out)
