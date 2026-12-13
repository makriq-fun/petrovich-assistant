import sys
import tempfile
from unittest.mock import Mock, patch, call
from types import SimpleNamespace
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import petrovich_install as ji


class Tests(unittest.TestCase):
    def test_host_rollback_checks_all_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            t = Mock()
            t.script.return_value.returncode = 0
            t.script.return_value.stdout = ji.hashlib.sha256(b"release").hexdigest().encode()
            t.pull.side_effect = lambda src, path: path.write_bytes(b"release")
            folder = ji.cache_release(t, Path(tmp), "0.3.19")
            self.assertEqual(ji.verify_release(folder), "0.3.19")
            (folder / "supervise.sh").write_bytes(b"modified")
            with self.assertRaises(ji.InstallError):
                ji.verify_release(folder)

    def test_rollback_restores_current_if_health_fails(self):
        args = SimpleNamespace(from_dir=None, release="1", dry_run=False, timeout=1)
        device = SimpleNamespace(installed=True, current="releases/2")
        transport = Mock()
        with (
            patch.object(ji, "detect_transport", return_value=transport),
            patch.object(ji, "require_device", return_value=device),
            patch.object(ji, "list_releases", return_value=["1", "2"]),
            patch.object(ji, "set_current") as switch,
            patch.object(ji, "stop_petrovich"),
            patch.object(ji, "start_petrovich"),
            patch.object(ji, "health", side_effect=[False, True]),
        ):
            with self.assertRaises(ji.InstallError):
                ji.rollback(args)
        self.assertEqual(switch.call_args_list, [call(transport, "1"), call(transport, "2")])

    def test_prune_host_backups_keeps_latest_and_foreign_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = Path(tmp)
            names = [f"install-202611{day:02d}T080000Z" for day in range(1, 6)]
            names.append("manual-20261210T080000Z")
            for name in names:
                (d / f"{name}.tar.gz").write_bytes(b"x")
                (d / f"{name}.json").write_text("{}")
            (d / "my-notes.tar.gz").write_bytes(b"x")
            (d / "release-0.3.19-abc").mkdir()
            ji.prune_host_backups(d, 3)
            left = sorted(p.name for p in d.glob("*.tar.gz"))
            self.assertEqual(
                left,
                [
                    "install-20261104T080000Z.tar.gz",
                    "install-20261105T080000Z.tar.gz",
                    "manual-20261210T080000Z.tar.gz",
                    "my-notes.tar.gz",
                ],
            )
            self.assertFalse((d / "install-20261101T080000Z.json").exists())
            self.assertTrue((d / "release-0.3.19-abc").is_dir())
            self.assertEqual(ji.prune_host_backups(d, 0), [])

    def _fake_root(self, tmp: str) -> Path:
        d = Path(tmp) / "petrovich"
        for rel in ("0.3.20", "0.3.19"):
            r = d / "releases" / rel
            r.mkdir(parents=True)
            (r / "petrovichd").write_bytes(b"bin")
            (r / "petrovichd").chmod(0o755)
            (r / "libtensorflowlite_c.so").write_bytes(b"tflite")
        (d / "current").symlink_to("releases/0.3.20")
        cache = d / "state" / "tts_cache"
        cache.mkdir(parents=True)
        (cache / "a.pcm").write_bytes(b"x")
        (d / "state" / "memory.json").write_text("{}")
        backups = d / "backups"
        (backups / "quasar-init").mkdir(parents=True)
        (backups / "quasar-init" / "S99quasar.orig").write_text("#!/bin/sh\n")
        for i, name in enumerate(
            ("install-20261206T203257Z", "manual-20261210T100000Z", "install-20261213T195553Z")
        ):
            archive = backups / f"{name}.tar.gz"
            archive.write_bytes(b"tgz")
            ji.os.utime(archive, (1_800_000_000 + i * 60, 1_800_000_000 + i * 60))
        return d

    def _backups(self, d: Path) -> list[str]:
        return sorted(p.name for p in (d / "backups").iterdir())

    def test_free_space_keeps_current_release_and_state(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = self._fake_root(tmp)
            script = ji.FREE_SPACE_SCRIPT.replace("__ROOT__", str(d))
            out = ji.subprocess.run(["sh", "-c", script], capture_output=True, text=True, check=True)
            self.assertTrue((d / "releases/0.3.20/petrovichd").is_file())
            self.assertFalse((d / "releases/0.3.19").exists())
            self.assertEqual(list((d / "state/tts_cache").iterdir()), [])
            self.assertTrue((d / "state/memory.json").is_file())
            self.assertIn("кэш озвучки", out.stdout)
            self.assertEqual(self._backups(d), ["install-20261213T195553Z.tar.gz", "quasar-init"])
            self.assertIn("удалены старые backup на колонке (2)", out.stdout)

    def test_prune_keeps_current_release_and_latest_device_backup(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = self._fake_root(tmp)
            script = ji.PRUNE_SCRIPT.replace("__ROOT__", str(d)).replace(
                "__KEEP__", str(ji.DEVICE_BACKUPS_KEEP)
            )
            ji.subprocess.run(["sh", "-c", script], capture_output=True, check=True)
            self.assertEqual(sorted(p.name for p in (d / "releases").iterdir()), ["0.3.20"])
            self.assertEqual(self._backups(d), ["install-20261213T195553Z.tar.gz", "quasar-init"])
            self.assertTrue((d / "backups/quasar-init/S99quasar.orig").is_file())

    def test_tflite_is_hard_linked_not_copied(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = self._fake_root(tmp)
            new = d / "releases" / "0.3.21"
            new.mkdir()
            script = (
                ji.TFLITE_LINK_SCRIPT.replace("__ROOT__", str(d)).replace("__DST__", str(new))
            )
            ji.subprocess.run(["sh", "-c", script], check=True, capture_output=True)
            old = d / "releases/0.3.20/libtensorflowlite_c.so"
            self.assertEqual((new / "libtensorflowlite_c.so").stat().st_ino, old.stat().st_ino)

    def test_unchanged_file_is_not_uploaded_again(self):
        with tempfile.TemporaryDirectory() as tmp:
            local = Path(tmp, "oww.bin")
            local.write_bytes(b"model")
            t = Mock()
            t.script.return_value.stdout = f"{ji.sha256(local)}  /x/oww.bin\n".encode()
            ji.upload_file(t, local, "/x/oww.bin", skip_unchanged=True)
            t.push.assert_not_called()
            t.script.return_value.stdout = b""
            ji.upload_file(t, local, "/x/oww.bin", skip_unchanged=True)
            t.push.assert_called_once()

    def test_space_reserve_fits_station_after_cleanup(self):
        # Станция Мини 2, 13.12.2026: после очистки кэша озвучки df показал
        # 21 684 КиБ свободных.
        with tempfile.TemporaryDirectory() as tmp:
            daemon, ctl = Path(tmp, "d"), Path(tmp, "c")
            daemon.write_bytes(b"\0" * 11_993_420)
            ctl.write_bytes(b"\0" * 4_980_348)
            self.assertLessEqual(ji.space_needed_kb(daemon, ctl), 21_684)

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
        for bad in ["../x", ".", "..", "a b", "", "x" * 41]:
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
