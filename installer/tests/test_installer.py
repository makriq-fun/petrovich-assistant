import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import petrovich_install as ji


class Tests(unittest.TestCase):
    def test_parse_compatible(self):
        self.assertEqual(ji.parse_compatible("yandex,station-mini2\x00amlogic,axg"), "station-mini2")
        self.assertEqual(ji.parse_compatible("amlogic,axg"), "")
        self.assertEqual(ji.parse_compatible("yandex,station-mini2"), "station-mini2")

    def test_previous_release_semver(self):
        self.assertEqual(ji.previous_release(["0.9.0", "0.10.0"], "0.10.1"), "0.10.0")
        self.assertEqual(ji.previous_release(["0.9.0", "0.10.0"], "0.10.0"), "0.9.0")
        self.assertIsNone(ji.previous_release(["1.0.0"], "1.0.0"))

    def test_previous_release_mixed_suffix(self):
        # Сравнение не должно падать на смеси числовых и текстовых сегментов.
        self.assertEqual(
            ji.previous_release(["1.0.0a", "1.0.2"], "1.0.3"), "1.0.2"
        )
        self.assertEqual(
            ji.previous_release(["0.2.9", "0.1.10"], "0.2.10"), "0.2.9"
        )
        self.assertEqual(
            ji.previous_release(["1.0.0a", "1.0.0b"], "1.0.1"), "1.0.0b"
        )

    def test_shim_keeps_original_and_marker(self):
        text = ji.shim_for("S97quasar")
        self.assertIn(ji.MARKER, text)
        self.assertIn("/data/petrovich/backups/quasar-init/S97quasar.orig", text)
        self.assertIn("/data/petrovich/enabled", text)

    def test_package_version_matches_cargo(self):
        version = ji.package_version()
        self.assertEqual(version, ji.validate_version(version))
        self.assertIn(f'version = "{version}"', (ji.ROOT / "Cargo.toml").read_text())

    def test_version_validation(self):
        self.assertEqual(ji.validate_version("0.1.0"), "0.1.0")
        for bad in ["../x", "a b", "", "x" * 41]:
            with self.assertRaises(ji.InstallError):
                ji.validate_version(bad)

    def test_supported_models(self):
        self.assertIn("station-mini2", ji.SUPPORTED)

    def test_default_model_is_single_tflite(self):
        model = ji.ROOT / "assets/wakeword/petrovich.tflite"
        uploads = ji.model_uploads(model)
        self.assertEqual(
            uploads,
            [(model, "/data/petrovich/models/petrovich.tflite")],
        )

    def test_byedpi_is_embedded_not_installed(self):
        self.assertFalse(hasattr(ji, "download_byedpi"))
        self.assertFalse(hasattr(ji, "BYEDPI_ASSETS"))

    def test_set_wakeword_model_only_in_section(self):
        text = (
            '[stt]\nmodel = "whisper"\n\n'
            '[wakeword]\nmodel = "/data/skynet/models/wakeword.json"\n'
            'assets = "/data/petrovich/assets/oww.bin"\n'
        )
        updated = ji._set_wakeword_model(
            text, "/data/petrovich/models/petrovich.tflite"
        )
        self.assertIn('[stt]\nmodel = "whisper"', updated)
        self.assertIn('model = "/data/petrovich/models/petrovich.tflite"', updated)
        self.assertIn('assets = "/data/petrovich/assets/oww.bin"', updated)
        self.assertNotIn("wakeword.json", updated)

    def test_pick_release_assets_and_verify_sha256(self):
        import hashlib
        import tempfile

        release = {
            "tag_name": "v0.4.0",
            "assets": [
                {
                    "name": "petrovich-assistant-0.4.0-armv7.tar.gz",
                    "browser_download_url": "https://example.invalid/petrovich-assistant-0.4.0-armv7.tar.gz",
                },
                {
                    "name": "SHA256SUMS",
                    "browser_download_url": "https://example.invalid/SHA256SUMS",
                },
                {
                    "name": "SHA256SUMS.minisig",
                    "browser_download_url": "https://example.invalid/SHA256SUMS.minisig",
                },
            ],
        }
        ver, tar_url, sums_url, sig_url = ji.pick_release_assets(release, "armv7")
        self.assertEqual(ver, "0.4.0")
        self.assertTrue(tar_url.endswith(".tar.gz"))
        self.assertTrue(sums_url.endswith("SHA256SUMS"))
        self.assertTrue(sig_url.endswith(".minisig"))

        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "petrovich-assistant-0.4.0-armv7.tar.gz"
            p.write_bytes(b"release-bytes")
            good = hashlib.sha256(b"release-bytes").hexdigest()
            self.assertEqual(
                ji.verify_sha256_file(p, f"{good}  petrovich-assistant-0.4.0-armv7.tar.gz\n"),
                good,
            )
            with self.assertRaises(ji.InstallError):
                ji.verify_sha256_file(p, f"{'0' * 64}  petrovich-assistant-0.4.0-armv7.tar.gz\n")

    def test_update_extracts_binaries_from_archive(self):
        # `update` скачивает tar.gz: без распаковки на колонку уезжает сам
        # архив под именем petrovichd и проверка версии падает без вывода.
        import io
        import tarfile
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            archive = root / "petrovich-assistant-0.3.17-armv7.tar.gz"
            with tarfile.open(archive, "w:gz") as tar:
                for name, body in (
                    ("petrovich-assistant-0.3.17-armv7/bin/petrovichd", b"daemon"),
                    ("petrovich-assistant-0.3.17-armv7/bin/petrovichctl", b"ctl"),
                    ("petrovich-assistant-0.3.17-armv7/README.md", b"readme"),
                ):
                    info = tarfile.TarInfo(name)
                    info.size = len(body)
                    tar.addfile(info, io.BytesIO(body))

            daemon_bin, ctl_bin = ji.extract_release_binaries(archive, root / "out")
            self.assertEqual(daemon_bin.read_bytes(), b"daemon")
            self.assertEqual(ctl_bin.read_bytes(), b"ctl")
            self.assertTrue(daemon_bin.stat().st_mode & 0o111)

            broken = root / "broken.tar.gz"
            with tarfile.open(broken, "w:gz") as tar:
                info = tarfile.TarInfo("pkg/bin/petrovichd")
                info.size = 1
                tar.addfile(info, io.BytesIO(b"x"))
            with self.assertRaises(ji.InstallError):
                ji.extract_release_binaries(broken, root / "out2")


if __name__ == "__main__":
    unittest.main()
