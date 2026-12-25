# Changelog

This project uses [Semantic Versioning](https://semver.org). Each release has a
section with its version and date. Name and link the related issue if there is one.

## Unreleased

### Added

- Static Linux binaries for x86_64 and arm64, with checksums and license files,
  and a container image on GitHub Container Registry.
- One command, `scripts/check.sh`, that runs all the checks locally and in CI.

### Security

- Update `serde_json`. Crafted JSON in a request could overflow the stack and
  stop the Proxy ([RUSTSEC-2026-0650](https://rustsec.org/advisories/RUSTSEC-2026-0650)).
- Update `url`. A crafted `blob:` URL could overflow the stack
  ([RUSTSEC-2026-0592](https://rustsec.org/advisories/RUSTSEC-2026-0592)).
- Update `jsonwebtoken` to use RSA and elliptic-curve code with the fixes for
  [RUSTSEC-2023-0071](https://rustsec.org/advisories/RUSTSEC-2023-0071),
  [RUSTSEC-2026-0387](https://rustsec.org/advisories/RUSTSEC-2026-0387) and
  [RUSTSEC-2026-0620](https://rustsec.org/advisories/RUSTSEC-2026-0620).
