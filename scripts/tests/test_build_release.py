"""Tests for packaging a prebuilt binary with scripts/build-release.sh."""

import hashlib
import struct
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path

PACKAGER = Path(__file__).resolve().parents[1] / "build-release.sh"
ARM = 40
X86_64 = 62
PT_LOAD = 1
PT_INTERP = 3


def write_elf(path, *, machine=ARM, interpreter=False):
    ident = b"\x7fELF\x01\x01\x01" + bytes(9)
    header = struct.pack("<16sHHIIIIIHHHHHH", ident, 2, machine, 1, 0x8000, 52,
                         0, 0x05000400, 52, 32, 1, 0, 0, 0)
    segment = struct.pack("<IIIIIIII", PT_INTERP if interpreter else PT_LOAD, 0, 0x8000,
                          0x8000, 84, 84, 5, 4)
    path.write_bytes(header + segment)


class BuildReleaseTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.binary = self.root / "wrt-proxy"
        self.bundle = self.root / "wrt-proxy-release.tar.gz"

    def package(self):
        return subprocess.run(["sh", str(PACKAGER), str(self.binary), str(self.bundle)],
                              capture_output=True, text=True, timeout=30)

    def test_builds_reproducible_bundle_with_component_checksums(self):
        write_elf(self.binary)

        first = self.package()
        original = self.bundle.read_bytes()
        second = self.package()

        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual(original, self.bundle.read_bytes())
        with tarfile.open(self.bundle, "r:gz") as archive:
            self.assertEqual(set(archive.getnames()), {"wrt-proxy", "SHA256SUMS"})
            self.assertEqual(archive.extractfile("wrt-proxy").read(), self.binary.read_bytes())
            self.assertIn(hashlib.sha256(self.binary.read_bytes()).hexdigest().encode(),
                          archive.extractfile("SHA256SUMS").read())

    def test_rejects_a_host_build_and_dynamic_arm_without_replacing_bundle(self):
        self.bundle.write_bytes(b"previous-release")
        for args in ({"machine": X86_64}, {"interpreter": True}):
            with self.subTest(args=args):
                write_elf(self.binary, **args)

                result = self.package()

                self.assertNotEqual(result.returncode, 0)
                self.assertIn("ELF", result.stderr)
                self.assertEqual(self.bundle.read_bytes(), b"previous-release")

    def test_enforces_binary_and_archive_budgets_before_replacing_bundle(self):
        self.bundle.write_bytes(b"previous-release")
        for padding, limit in (
            (bytes(2 * 1024 * 1024), "2 MiB"),
            (hashlib.shake_128(b"wrt-proxy-size-fixture").digest(1100 * 1024), "1 MiB"),
        ):
            with self.subTest(limit=limit):
                write_elf(self.binary)
                with self.binary.open("ab") as executable:
                    executable.write(padding)

                result = self.package()

                self.assertNotEqual(result.returncode, 0)
                self.assertIn(limit, result.stderr)
                self.assertEqual(self.bundle.read_bytes(), b"previous-release")


if __name__ == "__main__":
    unittest.main()
