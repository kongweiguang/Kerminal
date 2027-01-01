# @author kongweiguang
"""Verify target selection, new/legacy private key process isolation and probe classification of the candidate signing tools."""

from __future__ import annotations

import base64
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import build_manifests
import sign_candidates


def _minisign_public_text(seed: int) -> str:
    """Build structurally valid test public key text; real verification is patched in tests to avoid depending on host Minisign."""
    raw = b"Ed" + bytes([seed]) * 40
    return (
        f"untrusted comment: minisign public key: TEST{seed}\n"
        f"{base64.b64encode(raw).decode('ascii')}"
    )


def _encoded_public_key(text: str) -> str:
    """Wrap the two public key lines into Base64 per the repository updater contract, for reuse by the environment variable read path."""
    return base64.b64encode(text.encode("ascii")).decode("ascii")


class CandidateSigningTests(unittest.TestCase):
    """Verify the unique output path and sensitive environment passing without using real signing private keys."""

    def test_separates_trust_roots_and_moves_signatures_without_overwrite(self) -> None:
        """Windows packages must be signed separately; the two child processes must not receive each other's credentials or tools."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            target = root / "x86_64-pc-windows-msvc"
            target.mkdir()
            artifact = target / "fixture-setup.exe"
            artifact.write_bytes(b"unsigned test payload")
            summary = [{"target": target.name, "kind": "nsis", "path": f"{target.name}/{artifact.name}"}]
            environments = []
            commands = []

            def simulate_signer(command: list[str], **kwargs: object) -> SimpleNamespace:
                """Simulate official tool output, checking the arguments actually passed and the isolated environment."""
                commands.append(list(command))
                environments.append(kwargs["env"])
                signed_file = Path(command[-1])
                signed_file.with_name(signed_file.name + ".sig").write_bytes(b"test sidecar")
                return SimpleNamespace(returncode=0)

            test_environment = {
                "KERMINAL_GPUI_SIGNING_PRIVATE_KEY": "isolated-new-key",
                "KERMINAL_GPUI_SIGNING_PRIVATE_KEY_PASSWORD": "new-password",
                "TAURI_SIGNING_PRIVATE_KEY": "isolated-legacy-key",
                "TAURI_SIGNING_PRIVATE_KEY_PASSWORD": "legacy-password",
                "TAURI_SIGNING_PRIVATE_KEY_PATH": "inherited-path-must-not-leak",
            }
            with (
                patch.dict(os.environ, test_environment, clear=True),
                patch.object(sign_candidates.build_candidate_inventory, "validate_unsigned_candidate_set", return_value=summary),
                patch.object(sign_candidates.shutil, "which", side_effect=lambda name: name),
                patch.object(sign_candidates.subprocess, "run", side_effect=simulate_signer),
            ):
                sign_candidates.sign_candidates(root, "cargo-packager", "tauri")
            self.assertEqual(len(environments), 2)
            self.assertEqual(environments[0]["CARGO_PACKAGER_SIGN_PRIVATE_KEY"], "isolated-new-key")
            self.assertEqual(environments[0]["CARGO_PACKAGER_SIGN_PRIVATE_KEY_PASSWORD"], "new-password")
            self.assertEqual(environments[1]["TAURI_SIGNING_PRIVATE_KEY"], "isolated-legacy-key")
            self.assertEqual(environments[1]["TAURI_SIGNING_PRIVATE_KEY_PASSWORD"], "legacy-password")
            for environment in environments:
                self.assertNotIn("KERMINAL_GPUI_SIGNING_PRIVATE_KEY", environment)
                self.assertNotIn("KERMINAL_GPUI_SIGNING_PRIVATE_KEY_PASSWORD", environment)
                self.assertNotIn("TAURI_SIGNING_PRIVATE_KEY_PATH", environment)
            self.assertNotIn("TAURI_SIGNING_PRIVATE_KEY", environments[0])
            self.assertNotIn("CARGO_PACKAGER_SIGN_PRIVATE_KEY", environments[1])
            # GPUI still uses the pinned cargo-packager; legacy keys must go to Tauri CLI to be recognized.
            self.assertEqual(commands[0][1:4], ["signer", "-q", "sign"])
            self.assertEqual(commands[1][1:4], ["signer", "sign", str(artifact)])
            self.assertEqual(Path(commands[0][0]).name, "cargo-packager")
            self.assertEqual(Path(commands[1][0]).name, "tauri")
            self.assertTrue((root / "signatures/new" / target.name / (artifact.name + ".sig")).is_file())
            self.assertTrue((root / "signatures/legacy" / target.name / (artifact.name + ".sig")).is_file())
            self.assertFalse(artifact.with_name(artifact.name + ".sig").exists())

    def test_probe_signs_and_verifies_each_trust_root_with_fixed_fixture(self) -> None:
        """The probe must sign separately with a fixed small file and verify with each public key, without touching real artifacts."""
        gpui_text = _minisign_public_text(1)
        legacy_text = _minisign_public_text(2)
        signer_calls = []
        verify_calls = []
        environments = []
        commands = []
        run_options = []

        def simulate_signer(command: list[str], **kwargs: object) -> SimpleNamespace:
            """Record signing commands and mark the fixed probe file as signed."""
            artifact = Path(command[-1])
            signer_calls.append((artifact.name, artifact.read_bytes()))
            environments.append(kwargs["env"])
            commands.append(list(command))
            run_options.append(kwargs)
            artifact.with_name(artifact.name + ".sig").write_bytes(b"probe sidecar")
            return SimpleNamespace(returncode=0)

        def record_verify(root: Path, artifact: Path, sidecar: Path, public_key: str, verifier: str, *, environment: dict[str, str]) -> None:
            """Verify the public key check inherits neither signing private key and does not invoke host Minisign."""
            self.assertFalse(any("SIGNING_PRIVATE_KEY" in key or "SIGN_PRIVATE_KEY" in key for key in environment))
            verify_calls.append((artifact.read_bytes(), public_key, verifier))

        with tempfile.TemporaryDirectory() as directory:
            legacy_key_path = Path(directory) / "legacy.pub"
            legacy_key_path.write_text(legacy_text, encoding="ascii")
            test_environment = {
                "KERMINAL_GPUI_SIGNING_PRIVATE_KEY": "probe-new-key",
                "KERMINAL_GPUI_SIGNING_PRIVATE_KEY_PASSWORD": "new-password",
                "TAURI_SIGNING_PRIVATE_KEY": "probe-legacy-key",
                "TAURI_SIGNING_PRIVATE_KEY_PASSWORD": "legacy-password",
                "TAURI_SIGNING_PRIVATE_KEY_PATH": "inherited-path-must-not-leak",
                "KERMINAL_GPUI_UPDATER_PUBLIC_KEY": _encoded_public_key(gpui_text),
            }
            with (
                patch.dict(os.environ, test_environment, clear=True),
                patch.object(sign_candidates.shutil, "which", side_effect=lambda name: name),
                patch.object(sign_candidates.subprocess, "run", side_effect=simulate_signer),
                patch.object(sign_candidates.build_manifests, "verify_signature", side_effect=record_verify),
            ):
                sign_candidates.probe_signing("cargo-packager", "tauri", legacy_key_path)

        self.assertEqual(
            [name for name, _ in signer_calls],
            ["gpui-signing-probe.bin", "legacy-signing-probe.bin"],
        )
        for _, payload in signer_calls:
            self.assertEqual(payload, b"kerminal signing probe\n")
        self.assertEqual(
            [key for _, key, _ in verify_calls],
            [gpui_text.splitlines()[1], legacy_text.splitlines()[1]],
        )
        self.assertEqual([verifier for _, _, verifier in verify_calls], ["minisign", "minisign"])
        self.assertEqual(environments[0]["CARGO_PACKAGER_SIGN_PRIVATE_KEY"], "probe-new-key")
        self.assertEqual(environments[0]["CARGO_PACKAGER_SIGN_PRIVATE_KEY_PASSWORD"], "new-password")
        self.assertEqual(environments[1]["TAURI_SIGNING_PRIVATE_KEY"], "probe-legacy-key")
        self.assertEqual(environments[1]["TAURI_SIGNING_PRIVATE_KEY_PASSWORD"], "legacy-password")
        for environment in environments:
            self.assertNotIn("KERMINAL_GPUI_SIGNING_PRIVATE_KEY", environment)
            self.assertNotIn("KERMINAL_GPUI_SIGNING_PRIVATE_KEY_PASSWORD", environment)
            self.assertNotIn("TAURI_SIGNING_PRIVATE_KEY_PATH", environment)
        self.assertNotIn("TAURI_SIGNING_PRIVATE_KEY", environments[0])
        self.assertNotIn("CARGO_PACKAGER_SIGN_PRIVATE_KEY", environments[1])
        self.assertEqual(commands[0][1:4], ["signer", "-q", "sign"])
        self.assertEqual(commands[1][1:3], ["signer", "sign"])
        self.assertEqual(Path(commands[1][-1]).name, "legacy-signing-probe.bin")
        self.assertEqual(Path(commands[0][0]).name, "cargo-packager")
        self.assertEqual(Path(commands[1][0]).name, "tauri")
        for options in run_options:
            self.assertIs(options["stdout"], subprocess.DEVNULL)
            self.assertIs(options["stderr"], subprocess.DEVNULL)

    def test_probe_classifies_signing_failure_by_purpose(self) -> None:
        """Signing-stage failures must distinguish legacy credentials so they do not fall back to a generic candidate signing failure."""
        legacy_text = _minisign_public_text(2)

        def fail_legacy_signing(command: list[str], **kwargs: object) -> SimpleNamespace:
            """Make GPUI succeed and legacy fail, verifying the failure label follows the specific purpose."""
            artifact = Path(command[-1])
            if artifact.name.startswith("legacy"):
                return SimpleNamespace(returncode=1)
            artifact.with_name(artifact.name + ".sig").write_bytes(b"probe sidecar")
            return SimpleNamespace(returncode=0)

        with tempfile.TemporaryDirectory() as directory:
            legacy_key_path = Path(directory) / "legacy.pub"
            legacy_key_path.write_text(legacy_text, encoding="ascii")
            test_environment = {
                "KERMINAL_GPUI_SIGNING_PRIVATE_KEY": "probe-new-key",
                "TAURI_SIGNING_PRIVATE_KEY": "probe-legacy-key",
                "KERMINAL_GPUI_UPDATER_PUBLIC_KEY": _encoded_public_key(_minisign_public_text(1)),
            }
            with (
                patch.dict(os.environ, test_environment, clear=True),
                patch.object(sign_candidates.shutil, "which", side_effect=lambda name: name),
                patch.object(sign_candidates.subprocess, "run", side_effect=fail_legacy_signing),
                patch.object(sign_candidates.build_manifests, "verify_signature"),
            ):
                with self.assertRaises(sign_candidates.CandidateSigningError) as raised:
                    sign_candidates.probe_signing("cargo-packager", "tauri", legacy_key_path)
        self.assertEqual(raised.exception.code, "legacy-signing-failed")

    def test_probe_classifies_public_key_verification_failure_by_purpose(self) -> None:
        """A signing success with failed verification must be classified as the public key stage, separating key pairing issues from signing tool issues."""
        legacy_text = _minisign_public_text(2)

        def simulate_signer(command: list[str], **kwargs: object) -> SimpleNamespace:
            """Generate sidecars for both purposes so the flow reaches the public key verification stage."""
            artifact = Path(command[-1])
            artifact.with_name(artifact.name + ".sig").write_bytes(b"probe sidecar")
            return SimpleNamespace(returncode=0)

        def reject_gpui_verify(root: Path, artifact: Path, sidecar: Path, public_key: str, verifier: str, *, environment: dict[str, str]) -> None:
            """Only make GPUI verification fail, confirming the failure label carries purpose and stage."""
            if artifact.name.startswith("gpui"):
                raise build_manifests.ManifestError("minisign 验签失败")

        with tempfile.TemporaryDirectory() as directory:
            legacy_key_path = Path(directory) / "legacy.pub"
            legacy_key_path.write_text(legacy_text, encoding="ascii")
            test_environment = {
                "KERMINAL_GPUI_SIGNING_PRIVATE_KEY": "probe-new-key",
                "TAURI_SIGNING_PRIVATE_KEY": "probe-legacy-key",
                "KERMINAL_GPUI_UPDATER_PUBLIC_KEY": _encoded_public_key(_minisign_public_text(1)),
            }
            with (
                patch.dict(os.environ, test_environment, clear=True),
                patch.object(sign_candidates.shutil, "which", side_effect=lambda name: name),
                patch.object(sign_candidates.subprocess, "run", side_effect=simulate_signer),
                patch.object(sign_candidates.build_manifests, "verify_signature", side_effect=reject_gpui_verify),
            ):
                with self.assertRaises(sign_candidates.CandidateSigningError) as raised:
                    sign_candidates.probe_signing("cargo-packager", "tauri", legacy_key_path)
        self.assertEqual(raised.exception.code, "gpui-public-key-verification-failed")

    def test_missing_legacy_credentials_is_classified(self) -> None:
        """Missing legacy credentials must yield an independent classification before launching signing tools, to locate secret configuration."""
        with patch.dict(
            os.environ,
            {"KERMINAL_GPUI_SIGNING_PRIVATE_KEY": "probe-new-key"},
            clear=True,
        ), patch.object(sign_candidates.shutil, "which", side_effect=lambda name: name):
            with self.assertRaises(sign_candidates.CandidateSigningError) as raised:
                sign_candidates.probe_signing("cargo-packager", "tauri", Path("unused.pub"))
        self.assertEqual(raised.exception.code, "legacy-signing-credentials-missing")

    def test_missing_signer_is_classified_by_trust_root(self) -> None:
        """The two chains use different tools; a missing one must name the specific purpose instead of being misreported as a credential or password problem."""
        credentials = {
            "KERMINAL_GPUI_SIGNING_PRIVATE_KEY": "probe-new-key",
            "TAURI_SIGNING_PRIVATE_KEY": "probe-legacy-key",
        }
        for missing, expected in (
            ("cargo-packager", "gpui-signer-unavailable"),
            ("tauri", "legacy-signer-unavailable"),
        ):
            with self.subTest(missing=missing), patch.dict(os.environ, credentials, clear=True), patch.object(
                sign_candidates.shutil,
                "which",
                side_effect=lambda name, missing=missing: None if name == missing else name,
            ):
                with self.assertRaises(sign_candidates.CandidateSigningError) as raised:
                    sign_candidates.probe_signing("cargo-packager", "tauri", Path("unused.pub"))
            self.assertEqual(raised.exception.code, expected)


if __name__ == "__main__":
    unittest.main()
