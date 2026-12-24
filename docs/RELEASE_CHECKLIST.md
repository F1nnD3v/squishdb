# Release checklist

Run every step on the exact commit you will tag. Record the CI run and the command output in the release notes or the tracking issue.

## Every release

- [ ] CI passes on Linux, Windows, and macOS.
- [ ] `cargo test --all-targets` and `cargo test --release --all-targets` pass.
- [ ] `python3 scripts/format_compat.py check --bin target/release/squishdb` passes. It opens files from this build with every published release.
- [ ] If the bytes on disk changed, the file format version changed too. The matrix and layout in [FILE_FORMAT.md](FILE_FORMAT.md) match the code.
- [ ] `CHANGELOG.md` states the format version, whether the release upgrades files, and any step that cannot be reversed.
- [ ] Upgrade a copy of a real database from the previous release. Compare row counts and query results before and after.
- [ ] Back up a database with `BACKUP TO`, restore it under a new name, and compare its contents with the source.
- [ ] Known limitations in `README.md` are current.
- [ ] After publishing, check that each archive matches `SHA256SUMS.txt`, then add fixtures from the published binary as described in [FILE_FORMAT.md](FILE_FORMAT.md#fixtures).

## Supported platforms

Release archives cover these targets:

| Target | Test suite in CI |
|---|---|
| `x86_64-unknown-linux-gnu` | Yes |
| `x86_64-pc-windows-msvc` | Yes |
| `aarch64-apple-darwin` | Yes, on `macos-latest` |
| `x86_64-apple-darwin` | No, the archive is only built |

The WebAssembly build has a smoke test only. Nothing tests a big-endian machine. Network filesystems are not supported, because the locks need a local disk.

## Evidence for a 1.0 stability statement

- [ ] The owner has accepted or changed every rule marked **Proposal** in [FILE_FORMAT.md](FILE_FORMAT.md).
- [ ] Fixtures from every published release pass, including those from the 1.0 release candidate.
- [ ] The backup fixes for #20 and #21 are released.
- [ ] The recovery tests for #47 pass on the release candidate, including a power-loss test.
- [ ] The integrity check for #45 accepts every fixture and every upgraded copy.
- [ ] The scheduled fuzzing for #46 has run on the release candidate with no open crash or wrong result.
- [ ] No open issue describes lost or wrong data.
- [ ] The release notes state which formats 1.x reads, which one it writes, and how to go back.
