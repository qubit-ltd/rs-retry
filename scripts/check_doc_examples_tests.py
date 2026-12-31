"""Regression tests for the documentation executable-block contract."""
import importlib.util
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
from unittest import mock

SPEC = importlib.util.spec_from_file_location("check_doc_examples", Path(__file__).with_name("check_doc_examples.py"))
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


def package_version():
    root = Path(__file__).parents[1]
    package = MODULE.tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    return package["package"]["version"]


class ExampleContractTests(unittest.TestCase):
    def parse(self, text):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "guide.zh_CN.md"
            path.write_text(text, encoding="utf-8")
            return MODULE.extract(path)

    def test_unannotated_rust_is_rejected_with_location(self):
        with self.assertRaisesRegex(ValueError, r"guide.zh_CN.md:1.*annotation"):
            self.parse("```rust\nfn main() {}\n```\n")

    def test_both_feature_requirement_and_source_line_survive(self):
        examples = self.parse("# 指南\n\n<!-- retry-example: kind=run features=tokio,serde -->\n```rust\nfn main() {}\n```\n")
        self.assertEqual(examples[0]["features"], ["tokio", "serde"])
        self.assertEqual(examples[0]["line"], 5)
        self.assertEqual(examples[0]["code"], "fn main() {}\n")

    def test_worker_feature_is_accepted(self):
        examples = self.parse("<!-- retry-example: kind=run features=worker -->\n```rust\nfn main() {}\n```\n")
        self.assertEqual(examples[0]["features"], ["worker"])

    def test_async_feature_is_accepted(self):
        examples = self.parse("<!-- retry-example: kind=cargo features=async -->\n```toml\n[dependencies]\nqubit-retry = { version = \"0.24\", features = [\"async\"] }\n```\n")
        self.assertEqual(examples[0]["features"], ["async"])

    def test_legacy_annotation_has_no_consumer_dependencies(self):
        examples = self.parse("<!-- retry-example: kind=run features=none -->\n```rust\nfn main() {}\n```\n")
        self.assertEqual(examples[0]["deps"], [])

    def test_clock_dependency_is_parsed(self):
        examples = self.parse("<!-- retry-example: kind=run features=none deps=clock -->\n```rust\nfn main() {}\n```\n")
        self.assertEqual(examples[0]["deps"], ["clock"])

    def test_clock_test_util_dependency_is_parsed(self):
        examples = self.parse("<!-- retry-example: kind=run features=none deps=clock-test-util -->\n```rust\nfn main() {}\n```\n")
        self.assertEqual(examples[0]["deps"], ["clock-test-util"])

    def test_futures_executor_dependency_is_declared_for_async_example(self):
        manifest = self.consumer_manifest("kind=run features=async deps=futures-executor")
        self.assertIn('futures-executor = "0.3"', manifest)
        self.assertNotIn('tokio = ', manifest)

    def test_invalid_dependency_declarations_fail_with_location(self):
        cases = (
            ("kind=run features=none deps=unknown", "rust", "unknown or repeated"),
            ("kind=run features=none deps=clock,clock", "rust", "unknown or repeated"),
            ("kind=run features=none deps=", "rust", "empty consumer dependency"),
            ("kind=run features=none deps=clock deps=clock-test-util", "rust", "repeated deps"),
            ("kind=cargo features=none deps=clock", "toml", "Cargo example cannot"),
        )
        for annotation, language, message in cases:
            with self.subTest(annotation=annotation):
                with self.assertRaisesRegex(ValueError, rf"guide.zh_CN.md:2:.*{message}"):
                    self.parse(f"<!-- retry-example: {annotation} -->\n```{language}\nexample\n```\n")

    def test_consumer_manifest_omits_undeclared_clock_dependency(self):
        self.assertNotIn("qubit-clock", self.consumer_manifest("kind=run features=none"))

    def consumer_manifest(self, annotation):
        example = self.parse(f"<!-- retry-example: {annotation} -->\n```rust\nfn main() {{}}\n```\n")[0]
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "Cargo.toml").write_text('[package]\nversion = "0.26.0"\n[dependencies]\nqubit-clock = { version = "^0.14" }\ntokio = "^1.54"\n', encoding="utf-8")
            return MODULE.consumer_manifest(root, example)

    def test_consumer_manifest_adds_declared_clock_dependency(self):
        manifest = self.consumer_manifest("kind=run features=none deps=clock")
        self.assertIn('qubit-clock = "^0.14"', manifest)
        self.assertNotIn('serde_json = "1"', manifest)

    def test_consumer_manifest_adds_test_util_clock_dependency(self):
        manifest = self.consumer_manifest("kind=run features=none deps=clock-test-util")
        self.assertIn('qubit-clock = { version = "^0.14", features = ["test-util"] }', manifest)

    def test_consumer_manifest_preserves_tokio_fixture(self):
        manifest = self.consumer_manifest("kind=run features=tokio")
        self.assertIn('tokio = { version = "^1.54", features = ["rt", "macros", "time"] }', manifest)
        self.assertNotIn('serde_json = "1"', manifest)

    def test_serde_dependency_only_for_run_serde_examples(self):
        self.assertIn('serde_json = "1"', self.consumer_manifest("kind=run features=serde"))
        example = {"kind": "cargo", "features": ["serde"], "deps": []}
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "Cargo.toml").write_text('[dependencies]\nqubit-clock = "^0.14"\ntokio = "^1.54"\n', encoding="utf-8")
            self.assertNotIn('serde_json = "1"', MODULE.consumer_manifest(root, example))

    def test_bilingual_retry_session_guides_declare_test_clock_dependency(self):
        root = Path(__file__).parents[1]
        for name, heading in (
            ("user_guide.md", "### Let your scheduler own the wait"),
            ("user_guide.zh_CN.md", "### 让现有调度器负责等待"),
        ):
            with self.subTest(document=name):
                content = (root / "doc" / name).read_text(encoding="utf-8")
                section = content.split(heading, 1)[1].split("\n### ", 1)[0]
                example_offset = section.index("use qubit_clock::ManualMonotonicClock;")
                example_annotation = section.rfind("<!-- retry-example:", 0, example_offset)
                self.assertEqual(
                    section[example_annotation:section.index("\n", example_annotation)],
                    "<!-- retry-example: kind=run features=none deps=clock-test-util -->",
                )
                self.assertIn("cargo add qubit-clock@0.14 --features test-util", section[:example_annotation])

    def test_rust_modifiers_cannot_silently_skip_validation(self):
        with self.assertRaisesRegex(ValueError, "unsupported.*fence"):
            self.parse("```rust,ignore\nfn main() {}\n```\n")

    def test_unknown_features_and_unclosed_blocks_fail(self):
        with self.assertRaisesRegex(ValueError, "unknown feature"):
            self.parse("<!-- retry-example: kind=run features=magic -->\n```rust\nfn main() {}\n```\n")
        with self.assertRaisesRegex(ValueError, "unclosed"):
            self.parse("<!-- retry-example: kind=run features=none -->\n```rust\nfn main() {}\n")

    def test_cargo_annotation_cannot_hide_feature_mismatch(self):
        example = self.parse('<!-- retry-example: kind=cargo features=none -->\n```toml\n[dependencies]\nqubit-retry = { version = "0.22", features = ["tokio"] }\n```\n')[0]
        with self.assertRaisesRegex(ValueError, "features disagree"):
            MODULE.cargo_dependency(example, "0.22.0")

    def test_cargo_example_version_must_match_current_release(self):
        version = package_version()
        minor = MODULE.minor_line(version)
        caret = self.parse(f'<!-- retry-example: kind=cargo features=none -->\n```toml\n[dependencies]\nqubit-retry = "^{minor}"\n```\n')[0]
        self.assertEqual(MODULE.cargo_dependency(caret, version)["version"], f"^{minor}")
        example = self.parse('<!-- retry-example: kind=cargo features=none -->\n```toml\n[dependencies]\nqubit-retry = "0.21"\n```\n')[0]
        with self.assertRaisesRegex(ValueError, "version"):
            MODULE.cargo_dependency(example, "0.22.0")


class DocumentVersionTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.version = package_version()
        self.minor = MODULE.minor_line(self.version)
        major, minor = (int(part) for part in self.minor.split("."))
        self.previous_minor = f"{major}.{minor - 1}"
        for name in MODULE.VERSIONED_DOCUMENTS:
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            declaration = f"**qubit-retry ^{self.minor}**\n" if name in MODULE.VERSION_DECLARATIONS else ""
            path.write_text(
                f"{declaration}[API](https://docs.rs/qubit-retry/{self.minor}/qubit_retry/)\n",
                encoding="utf-8",
            )

    def test_all_current_versions_are_accepted(self):
        MODULE.check_document_versions(self.root, self.version)

    def test_each_guide_and_design_declaration_must_match(self):
        for name in MODULE.VERSION_DECLARATIONS:
            with self.subTest(document=name):
                path = self.root / name
                path.write_text(path.read_text(encoding="utf-8").replace(f"^{self.minor}", f"^{self.previous_minor}", 1), encoding="utf-8")
                with self.assertRaisesRegex(
                    ValueError,
                    rf"{name}:1.*\^{re.escape(self.previous_minor)}.*\^{re.escape(self.minor)}",
                ):
                    MODULE.check_document_versions(self.root, self.version)
                path.write_text(path.read_text(encoding="utf-8").replace(f"^{self.previous_minor}", f"^{self.minor}", 1), encoding="utf-8")

    def test_missing_and_repeated_declarations_are_rejected(self):
        path = self.root / "doc/user_guide.md"
        path.write_text(f"[API](https://docs.rs/qubit-retry/{self.minor}/qubit_retry/)\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, r"doc/user_guide.md:1.*missing"):
            MODULE.check_document_versions(self.root, self.version)
        path.write_text(f"**qubit-retry ^{self.minor}**\n**qubit-retry ^{self.minor}**\n[API](https://docs.rs/qubit-retry/{self.minor}/qubit_retry/)\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, r"doc/user_guide.md:2.*repeated"):
            MODULE.check_document_versions(self.root, self.version)

    def test_api_link_must_match_and_keeps_its_line(self):
        for name, prefix in (("README.md", "# README\n"), ("doc/user_guide.md", f"**qubit-retry ^{self.minor}**\n")):
            with self.subTest(document=name):
                path = self.root / name
                path.write_text(
                    f"{prefix}[API](https://docs.rs/qubit-retry/{self.previous_minor}/qubit_retry/)\n",
                    encoding="utf-8",
                )
                with self.assertRaisesRegex(ValueError, rf"{name}:2.*{self.previous_minor}.*{self.minor}"):
                    MODULE.check_document_versions(self.root, self.version)
                path.write_text(
                    f"{prefix}[API](https://docs.rs/qubit-retry/{self.minor}/qubit_retry/)\n",
                    encoding="utf-8",
                )

    def test_unversioned_docs_rs_links_are_allowed(self):
        path = self.root / "README.md"
        path.write_text("[API](https://docs.rs/qubit-retry/qubit_retry/)\n", encoding="utf-8")
        MODULE.check_document_versions(self.root, self.version)

    def test_historical_design_files_are_not_scanned(self):
        history = self.root / "doc/design-2025.md"
        history.write_text("**qubit-retry ^0.25**\n[API](https://docs.rs/qubit-retry/0.25/qubit_retry/)\n", encoding="utf-8")
        MODULE.check_document_versions(self.root, self.version)

    def test_package_version_change_requires_document_sync(self):
        major, minor = (int(part) for part in self.minor.split("."))
        next_minor = f"{major}.{minor + 1}"
        next_version = f"{next_minor}.0"
        with self.assertRaisesRegex(ValueError, self.minor):
            MODULE.check_document_versions(self.root, next_version)
        for name in MODULE.VERSIONED_DOCUMENTS:
            path = self.root / name
            path.write_text(path.read_text(encoding="utf-8").replace(self.minor, next_minor), encoding="utf-8")
        MODULE.check_document_versions(self.root, next_version)

    def test_guide_api_titles_match_the_target_version(self):
        root = Path(__file__).parents[1]
        version = package_version()
        minor = MODULE.minor_line(version)
        titles = {
            "doc/user_guide.md": f"API reference for ^{minor}",
            "doc/user_guide.zh_CN.md": f"^{minor} API 文档",
        }
        for name, expected in titles.items():
            with self.subTest(document=name):
                content = (Path(__file__).parents[1] / name).read_text(encoding="utf-8")
                self.assertIn(expected, content)


class FetchExecutionTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        version = package_version()
        minor = MODULE.minor_line(version)
        (self.root / "Cargo.toml").write_text(f'[package]\nversion = "{version}"\n[dependencies]\nqubit-clock = "^0.14"\ntokio = {{ version = "^1.54" }}\n', encoding="utf-8")
        (self.root / "Cargo.lock").write_text("version = 4\n", encoding="utf-8")
        (self.root / "rust-toolchain.toml").write_text('[toolchain]\nchannel = "stable"\n', encoding="utf-8")
        for name in MODULE.VERSIONED_DOCUMENTS:
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            declaration = f"**qubit-retry ^{minor}**\n" if name in MODULE.VERSION_DECLARATIONS else ""
            path.write_text(
                f"{declaration}[API](https://docs.rs/qubit-retry/{minor}/qubit_retry/)\n",
                encoding="utf-8",
            )
        self.document = self.root / "doc" / "user_guide.md"
        self.example = dict(
            path=self.document, line=12, kind="run", features=[], deps=[], code="fn main() {}\n"
        )

    def execute(self, fetch=False, run_results=()):
        calls = []
        self.last_calls = calls

        def run(command, **kwargs):
            calls.append((command, kwargs))
            self.assertEqual((kwargs["cwd"] / "rust-toolchain.toml").read_bytes(), (self.root / "rust-toolchain.toml").read_bytes())
            result = run_results[len(calls) - 1] if len(calls) <= len(run_results) else subprocess.CompletedProcess(command, 0, "")
            return result

        with mock.patch.object(MODULE.shutil, "which", return_value="/usr/bin/cargo"), \
                mock.patch.object(MODULE, "extract", side_effect=lambda path: [self.example] if path == self.document else []), \
                mock.patch.object(MODULE.subprocess, "run", side_effect=run):
            MODULE.run_examples(self.root, fetch=fetch)
        return calls

    def test_default_execution_stays_offline(self):
        calls = self.execute()
        self.assertEqual([call[0] for call in calls], [["cargo", "run", "--offline", "--quiet"]])

    def test_fetch_precedes_offline_run(self):
        calls = self.execute(fetch=True)
        self.assertEqual([call[0] for call in calls], [
            ["cargo", "fetch"], ["cargo", "run", "--offline", "--quiet"]
        ])
        self.assertEqual(calls[0][1]["timeout"], 120)
        self.assertEqual(calls[0][1]["cwd"], calls[1][1]["cwd"])

    def test_fetch_failure_skips_run(self):
        with self.assertRaisesRegex(ValueError, "documentation example failed"):
            self.execute(fetch=True, run_results=[subprocess.CompletedProcess(["cargo", "fetch"], 1, "fetch failed")])
        self.assertEqual([call[0] for call in self.last_calls], [["cargo", "fetch"]])

    def test_fetch_failure_retains_document_location(self):
        with self.assertRaisesRegex(ValueError, r"doc/user_guide.md:12"):
            self.execute(fetch=True, run_results=[subprocess.CompletedProcess(["cargo", "fetch"], 1, "fetch failed")])


if __name__ == "__main__":
    unittest.main()
