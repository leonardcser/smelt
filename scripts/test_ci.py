"""Exercise PR selection against the repository's real dependency graph."""

import unittest

import ci


class Selection(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.packages, cls.public = ci.workspace()

    def select(self, *files):
        return ci.plan(self.packages, self.public, files)

    def test_sdk_is_a_leaf(self):
        plan = self.select("crates/sdk/src/lib.rs")
        self.assertEqual(plan["args"], "-p smelt-sdk")
        self.assertTrue(plan["sdk"] and plan["doctests"])
        self.assertFalse(
            any(plan[key] for key in ("linux", "macos", "fuzz", "msrv", "lua_docs"))
        )

    def test_shared_inputs_cover_optional_and_transitive_consumers(self):
        for path in (
            "crates/kernel/src/compact_task.md",
            "crates/sandbox/src/lib.rs",
            "crates/perf/src/lib.rs",
            "crates/llm/src/lib.rs",
        ):
            with self.subTest(path=path):
                plan = self.select(path)
                self.assertTrue(plan["linux"] and plan["sdk"] and plan["fuzz"])
                self.assertIn("--features smelt-tui/harness", plan["args"])
        self.assertEqual(
            self.select("crates/perf/src/lib.rs")["msrv"][0]["crate"], "smelt-perf"
        )

    def test_msrv_includes_consumers_but_not_unrelated_crates(self):
        plan = self.select("crates/style/src/lib.rs")
        self.assertEqual(
            {row["crate"] for row in plan["msrv"]},
            {"smelt-style", "smelt-ansi", "smelt-term"},
        )

    def test_non_cargo_inputs(self):
        self.assertFalse(
            self.select(
                "docs/docs/guide/design.md",
                "crates/sdk/README.md",
                ".github/ISSUE_TEMPLATE/bug.yml",
            )["args"]
        )
        self.assertTrue(self.select("crates/term/README.md")["doctests"])
        self.assertTrue(self.select("docs/zensical.toml")["lua_docs"])
        self.assertIn("smelt-tui", self.select("docs/shots/gallery/demo.lua")["args"])
        self.assertTrue(self.select("runtime/skills/brief/SKILL.md")["linux"])
        self.assertTrue(self.select("fuzz/src/lib.rs")["fuzz"])
        self.assertEqual(self.select("tests/startup.rs")["args"], "-p smelt-agent")

    def test_tests_and_examples_stay_local(self):
        plan = self.select(
            "crates/term/examples/demo.rs", "crates/engine/tests/turn.rs"
        )
        self.assertEqual(plan["args"], "-p smelt-engine -p smelt-term")
        self.assertFalse(plan["msrv"] or plan["linux"] or plan["fuzz"])
        self.assertFalse(self.select("tests/startup.rs")["linux"])
        self.assertTrue(self.select("crates/sdk/examples/headless.rs")["sdk"])
        self.assertIn(
            "smelt-engine", self.select("tests/fixtures/acp_agent.py")["args"]
        )

    def test_source_changes_still_propagate_in_mixed_prs(self):
        plan = self.select("crates/llm/src/lib.rs", "crates/term/tests/split.rs")
        self.assertTrue(plan["sdk"] and plan["linux"])
        self.assertFalse(plan["msrv"])
        self.assertIn("smelt-term", plan["args"])

    def test_lua_docs_follow_api_inputs_not_the_xtask_dependency_graph(self):
        for path in (
            "crates/tui/src/theme.rs",
            "crates/core/src/lua/api/engine.rs",
            "runtime/lua/smelt/dialog.lua",
            "crates/xtask/src/gen_lua_docs.rs",
        ):
            self.assertTrue(self.select(path)["lua_docs"], path)
        self.assertFalse(self.select("crates/kernel/src/turn.rs")["lua_docs"])
        self.assertFalse(self.select("crates/xtask/src/fuzz/mod.rs")["lua_docs"])

    def test_local_commands(self):
        self.assertEqual(
            ci.commands(self.select("docs/docs/guide/design.md")),
            ["rumdl fmt --check"],
        )
        self.assertIn(
            "cargo nextest run --locked -p smelt-sdk",
            ci.commands(self.select("crates/sdk/src/lib.rs")),
        )

    def test_uncertain_inputs_run_everything(self):
        full = ci.plan(self.packages, self.public, None)
        self.assertEqual(full["args"], "--workspace --features smelt-tui/harness")
        for path in (
            "Cargo.lock",
            "crates/sdk/Cargo.toml",
            "rust-toolchain.toml",
            ".github/workflows/ci.yml",
            "crates/removed/src/lib.rs",
            "unknown",
        ):
            self.assertEqual(self.select(path), full)


if __name__ == "__main__":
    unittest.main()
