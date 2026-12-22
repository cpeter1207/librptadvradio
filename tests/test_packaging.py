"""Keep the initial-alpha descriptor and dynamic artifact identifiers aligned."""

import re
import subprocess
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


class PackagingContracts(unittest.TestCase):
    """Reject artifacts that could silently use an incompatible descriptor layout."""

    def test_quality_image_uses_published_samplerate_abi2_pin(self):
        image = (ROOT / "containers/quality.Dockerfile").read_text()
        for package in ("librptadv-samplerate-adapter2", "librptadv-samplerate-adapter-dev"):
            self.assertIn(package + "=0.2.0~alpha4-1", image)
        self.assertIn("samplerate at `0.2.0~alpha4-1`", (ROOT / "QUALITY.md").read_text())

    def test_single_native_qualification_and_report_reuse(self):
        makefile = (ROOT / "Makefile").read_text()
        self.assertIn("platform-verify: coverage-generate", makefile)
        self.assertIn("platform-verify: test\n", makefile)
        self.assertIn("$(CARGO_LLVM_COV) --all-targets --locked --branch", makefile)
        self.assertIn('PACKAGE_BUILD_OPTIONS="nocheck $(DEB_BUILD_OPTIONS)"', makefile)
        self.assertIn("PACKAGE_BUILD_OPTIONS = $(DEB_BUILD_OPTIONS)", makefile)
        verify = makefile.split("coverage: coverage-host\n", 1)[1].split("\n\n", 1)[0]
        self.assertIn("$(COVERAGE_STAMP) verify $(COVERAGE_INPUTS)", verify)
        self.assertNotIn("$(CARGO", verify)
        self.assertNotIn("$(MAKE)", verify)
        rules = (ROOT / "debian/rules").read_text()
        self.assertIn("ifeq (,$(filter nocheck,$(DEB_BUILD_OPTIONS)))", rules)
        self.assertIn("$(MAKE) PACKAGE_VERSION=$(DEB_VERSION_UPSTREAM) test", rules)

    def test_candidate_version_and_abi_identifiers_match(self):
        manifest = tomllib.loads((ROOT / "Cargo.toml").read_text())
        lock = tomllib.loads((ROOT / "Cargo.lock").read_text())
        self.assertEqual(manifest["package"]["version"], "0.1.0-alpha.17")
        self.assertEqual(next(package for package in lock["package"] if package["name"] == manifest["package"]["name"])["version"], manifest["package"]["version"])
        self.assertEqual(manifest["lib"]["crate-type"], ["cdylib"])
        makefile = (ROOT / "Makefile").read_text()
        self.assertIn("PACKAGE_VERSION ?= 0.1.0-alpha.17", makefile)
        self.assertIn("SOVERSION := 5", makefile)
        self.assertIn("libstd-", makefile)
        header = (ROOT / "include/rptadvradio/rptadvradio.h").read_text()
        self.assertRegex(header, r"#define RPTADV_RADIO_ABI_VERSION 5U\b")
        self.assertIn("abi_version=@ABI_VERSION@", (ROOT / "rptadvradio.pc.in").read_text())

    def test_runtime_package_contains_only_the_current_soname(self):
        control = (ROOT / "debian/control").read_text()
        self.assertEqual(re.findall(r"^Package: (.+)$", control, re.MULTILINE),
                         ["librptadvradio5", "librptadvradio-dev"])
        self.assertIn("librptadvradio5 (= ${binary:Version})", control)
        self.assertIn("librptadvsquelch-dev (>= 0.1.0~alpha2-1)", control)
        self.assertIn("librptadvsquelch2 (>= 0.1.0~alpha2-1)", control)
        self.assertIn("librptadvctcss-dev (>= 0.1.0~alpha2-1)", control)
        self.assertIn("librptadvctcss2 (>= 0.1.0~alpha2-1)", control)
        self.assertIn("librptadvdcs-dev (>= 0.1.0~alpha1-1)", control)
        self.assertIn("librptadvdcs1 (>= 0.1.0~alpha1-1)", control)
        self.assertIn("librptadv-samplerate-adapter-dev (>= 0.2.0~alpha2-1)", control)
        self.assertIn("librptadv-samplerate-adapter2 (>= 0.2.0~alpha2-1)", control)
        self.assertFalse((ROOT / "debian/librptadvradio1.install").exists())
        self.assertFalse((ROOT / "debian/librptadvradio2.install").exists())
        self.assertFalse((ROOT / "debian/librptadvradio3.install").exists())
        self.assertEqual((ROOT / "debian/librptadvradio5.install").read_text().strip(),
                         "usr/lib/*/librptadvradio.so.5*\nusr/share/doc/librptadvradio5/copyright")
        self.assertTrue((ROOT / "debian/changelog").read_text().startswith(
            "librptadvradio (0.1.0~alpha17-1)"))

    def test_released_squelch_is_a_resolved_dynamic_dependency(self):
        subprocess.run(["make", "all"], cwd=ROOT, check=True,
                       capture_output=True, text=True)
        library = ROOT / "build" / "librptadvradio.so.5"
        dynamic = subprocess.check_output(["readelf", "-d", str(library)], text=True)
        self.assertIn("Shared library: [librptadvsquelch.so.2]", dynamic)
        self.assertNotIn("Shared library: [librptadvsquelch.so.1]", dynamic)
        self.assertNotRegex(dynamic, r"RPATH|RUNPATH")
        resolved = subprocess.check_output(["ldd", str(library)], text=True)
        self.assertRegex(resolved, r"librptadvsquelch\.so\.2 => /")
        self.assertNotIn("not found", resolved)
        self.assertNotIn(str(ROOT / "build"), resolved)

    def test_released_ctcss_is_a_resolved_dynamic_dependency(self):
        subprocess.run(["make", "all"], cwd=ROOT, check=True,
                       capture_output=True, text=True)
        library = ROOT / "build" / "librptadvradio.so.5"
        dynamic = subprocess.check_output(["readelf", "-d", str(library)], text=True)
        self.assertIn("Shared library: [librptadvctcss.so.2]", dynamic)
        self.assertNotIn("Shared library: [librptadvctcss.so.1]", dynamic)
        self.assertNotRegex(dynamic, r"RPATH|RUNPATH")
        resolved = subprocess.check_output(["ldd", str(library)], text=True)
        self.assertRegex(resolved, r"librptadvctcss\.so\.2 => /")
        self.assertNotIn("not found", resolved)
        self.assertNotIn(str(ROOT / "build"), resolved)

    def test_released_dcs_is_a_resolved_dynamic_dependency(self):
        subprocess.run(["make", "all"], cwd=ROOT, check=True,
                       capture_output=True, text=True)
        library = ROOT / "build" / "librptadvradio.so.5"
        dynamic = subprocess.check_output(["readelf", "-d", str(library)], text=True)
        self.assertIn("Shared library: [librptadvdcs.so.1]", dynamic)
        self.assertNotRegex(dynamic, r"RPATH|RUNPATH")
        resolved = subprocess.check_output(["ldd", str(library)], text=True)
        self.assertRegex(resolved, r"librptadvdcs\.so\.1 => /")
        self.assertNotIn("not found", resolved)
        self.assertNotIn(str(ROOT / "build"), resolved)

    def test_released_samplerate_is_a_resolved_dynamic_dependency(self):
        subprocess.run(["make", "all"], cwd=ROOT, check=True,
                       capture_output=True, text=True)
        library = ROOT / "build" / "librptadvradio.so.5"
        dynamic = subprocess.check_output(["readelf", "-d", str(library)], text=True)
        self.assertIn("Shared library: [librptadv_samplerate_adapter.so.2]", dynamic)
        self.assertNotRegex(dynamic, r"RPATH|RUNPATH")
        resolved = subprocess.check_output(["ldd", str(library)], text=True)
        self.assertRegex(resolved, r"librptadv_samplerate_adapter\.so\.2 => /")
        self.assertNotIn("not found", resolved)
        self.assertNotIn(str(ROOT / "build"), resolved)


if __name__ == "__main__":
    unittest.main()
