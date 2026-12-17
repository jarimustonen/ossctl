---
created: 2026-12-17
updated: 2026-12-17
type: feature
reporter: jari
status: open
priority: normal
preparation: ready
---

# Attested release assets for projects with their own build command

_Source: chat_

## Description

Shipshape releases Rust projects with cargo-dist, whose GitHub workflow builds and attests the binaries. A project that builds its own release artifacts with its own command (for example a Go/Node/systemd bundle built on the maintainer's machine) currently has no route to verifiable provenance: its contract can only say "unsigned, no provenance".

Add one narrow build mode next to cargo-dist:

- On the release tag, a generated GitHub Actions workflow runs the project's own, declared build command in a clean runner.
- It signs the outputs with `actions/attest-build-provenance`.
- It compares the outputs byte for byte with the assets the maintainer built and published for the same tag. If they are identical, the attestation covers the published assets (consumers verify with `gh attestation verify`). If they differ, the workflow fails loudly and the release is flagged as unverified.
- The contract (`OSS-RELEASE.md`) declares the mode, the build command and the asset set; `shipshape audit` checks that the workflow, the declaration and the published attestation agree.

Out of scope: GoReleaser support, a general build platform, building on GitHub instead of locally.

The first consumer and acceptance test is Open Habitat (Open-Habitat/open-habitat): the work is done when one of its real releases verifies this way. A prerequisite on that side is a bit-for-bit reproducible release build, being investigated separately.

## Acceptance Criteria

- [ ] Contract schema and validation for the mode (build command, asset set, comparison).
- [ ] Generated tag-triggered workflow: build, attest, byte comparison against the published release assets, clear failure on mismatch.
- [ ] `shipshape audit` reports missing/mismatched workflow, declaration or attestation.
- [ ] Documentation for adopters, including how consumers verify.
- [ ] An Open Habitat release verifies end to end.
