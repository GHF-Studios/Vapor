# Managed Tool Provider Lifecycle Implementation Plan

> **For agentic workers:** Follow this plan task by task; keep all Cargo work behind Vapor.

**Goal:** Add and apply a reusable safe lifecycle for Vapor-managed external tools while preserving per-tool acquisition and readiness contracts.

**Architecture:** Core owns provider identity, managed path/staging rules, and transactional promotion. Each provider keeps its own acquisition and validation strategy. Existing Developer reconciliation remains the role/bootstrap entry point.

**Tech Stack:** Rust, existing Vapor Core filesystem/download/archive facilities, Vapor-managed command runner.

**Spec:** `docs/superpowers/specs/2026-12-01-managed-tool-provider-lifecycle-design.md`

## Global Constraints

- Provider data and staging remain beneath the resolved Vapor User Data root.
- Do not use ambient PATH tools to satisfy a declared Vapor-managed tool.
- Preserve existing signature, digest, licensing, and archive-validation rules.
- Keep Player installation independent from Developer tools.
- Do not change Vapor's installation/source root layout in this tranche.
- Do not publish the Linux Git candidate; its signed distribution/legal gates remain open.

## Review Focus

- A malicious or malformed provider ID/destination attempts to escape `tools/` — rejected before any write.
- A pre-existing incomplete SteamCMD install is present — preserved and reported, never overwritten.
- Replacement validation fails — prior managed provider remains usable.
- Concurrent setup calls for one provider — serialize through readiness checks and activation.
- A rollback is obstructed by a filesystem change — retain the prior good payload in staging and surface the recovery path.
- Staging parent is a symlink or crosses outside User Data — rejected.
- A provider's own acquisition trust requirements are accidentally weakened by common lifecycle code — provider-specific tests remain authoritative.

---

### Task 1: Shared staged installation transaction

**Files:** `Vapor/crates/vapor_core/src/managed_tool.rs` and its tests.

- Add a unique RAII stage rooted beneath `tools/.staging/<provider-id>/`.
- Add explicit `PreserveExisting` and `ReplaceVerified` activation policies.
- Require staged payload validation before activation; preserve or restore the previous destination on failure.
- Add tests for path confinement, stage cleanup, preserve-existing, replacement, and rollback.

### Task 2: Provider adapters

**Files:** Core `managed_git.rs`, `steamcmd.rs`, `tracy.rs`, and `cross_target_toolchain.rs`.

- Move each provider's temporary directory and final promotion through the shared transaction.
- Keep downloads, signatures/digests, archive parsing, runtime checks, and license handling in each provider.
- Preserve SteamCMD's incomplete-install refusal and Git's verified replacement behavior.
- Tracy profiler and csvexport use distinct provider IDs and retain their verified release asset/source-build routes and license/readiness checks.
- LLVM-MinGW uses the shared transaction after its own pinned archive verification, extraction, and UCRT marker validation.
- Add adapter tests proving provider readiness, license, replacement, and trust behavior.
- Keep Zig's split compiler/wrapper installation and Rustup/Cargo's stateful toolchain installation specialized until their resource contracts can be represented without hiding partial readiness or broadening this directory transaction.

### Task 3: Developer lifecycle integration

**Files:** Core `developer_environment.rs` and relevant Core/Installer integration tests.

- Existing `DeveloperEnvironment::reconcile` already owns Git and SteamCMD
  provisioning for setup, promotion, and repair; provider routines now hold
  their shared transaction lock across readiness inspection and install.
- No integration changes were needed in this tranche. Preserve the existing
  provider-specific error details and host-tool refusal.
- Player setup and Rustup behavior remain unchanged.

### Task 4: Vapor-managed verification and issue evidence

- Run focused provider tests, then the Core test/check and relevant Installer workspace tests through Vapor.
- Run `git diff --check`.
- Record shared lifecycle evidence on Vapor#8; keep Git/Vapor#4 ACTIVE until
  managed Git is legally distributable and blank-machine bootstrap is proven.
- Push/publish only after local checks and review confirm no release trust gate is bypassed.

**Current checkpoint (2026-12-01):** Vapor SDK workspace test compiled all
targets and reported 182 passed, 0 failed. The stale Client snapshot recipe
identity was updated to Vapor's current glibc-2.35 Zig provider identity. The
Tracy csvexport readiness regression passes: an existing non-executable file
is not considered installed, so normal reconciliation repairs it. The shared
per-provider lock was exercised across two Vapor test processes and serialized
correctly. The 3.5 GB test-generated Vapor output was removed after the process
exited. `git diff --check` passes. The existing Windows candidate run verified
the signed bootstrap, installed App Instance, managed toolchain, and pinned
source checkout, then failed at release build because MSVC could not create an
output under the current long `%LOCALAPPDATA%/Vapor/cache/build/...` path. That
candidate predates these provider extensions. Vapor code commit `1ffafe5` and
checkpoint-docs commit `a38f38c` are pushed to `dev`; the Client parent pointer
is committed locally but not pushed. A fresh cross-machine install candidate
is deferred until review of the canonical home/path proposal and a decision on
the known Windows output-path failure.
