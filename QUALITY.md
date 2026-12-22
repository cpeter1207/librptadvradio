# Quality checks

`make quality` runs formatting, strict Clippy and C smoke-source analysis,
ShellCheck, Doxygen and warning-free Rustdoc. `make test` runs the standalone
Python, Rust and C ABI suites.

Run `make platform-verify` once per native Debian 13 architecture.
AMD64 runs the full instrumented Rust suite and requires 100% production
line and branch coverage. ARM64 runs the ordinary Rust suite. Both run
Python tests, the C ABI client, staged installation, Debian package checks
and installation from the unpacked source archive. Only the nested Debian
build uses `nocheck` after these suites pass. Independent Debian builds
keep their default tests. `make ci` combines quality and platform verification.

Follow with `make coverage` on AMD64 in the same workspace. It verifies
the existing report, source and fixture identities, named Rust toolchain,
C compiler and SDK bytes
without running Cargo. Missing, changed or incomplete evidence fails.
For a separate instrumented run use `make coverage-generate`. This replaces
the prior report. The three Rust files included exclusively by the existing
test modules need no production counters. The verifier checks any counters
reported for them and records their source bytes.

The optional `make container-coverage` target rebuilds a labeled, disposable
Debian 13 quality container and removes project-owned stale test containers on
exit. Its source-owned image installs the released squelch, CTCSS, DCS and samplerate
development/runtime packages from the signed USBRadioPlus APT repository:
squelch and CTCSS at `0.1.0~alpha3-1`, DCS at `0.1.0~alpha2-1`, and samplerate at `0.2.0~alpha4-1`. No provider
source is built into the image. It does not alter source files.

The radio-only minimum compiler is Rust 1.87.0; coverage uses
`nightly-2025-06-01`. The source-owned image also installs real Debian
backports compiler packages satisfying the Debian build dependencies.
Rustup selects the minimum compiler for ordinary Rust checks.
