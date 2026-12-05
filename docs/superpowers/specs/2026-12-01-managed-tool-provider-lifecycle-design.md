# Shared Managed Tool Provider Lifecycle

## Intent

Give Vapor-managed external tools one reusable ownership and installation
lifecycle while leaving acquisition, trust, licensing, payload validation, and
runtime setup specific to each tool.

## Goals

- Preserve Vapor's existing `ManagedToolRequest` for providers that need its
  version/capability-derived roots; keep stable IDs and compatible destinations
  explicit for existing directory providers.
- Share safe staging, per-provider setup serialization,
  validation-before-activation, promotion, and rollback rules for directory
  payloads.
- Keep readiness evidence and provenance explicit: the common transaction does
  not claim to verify a tool's version or trust beyond provider callbacks.
- Keep each provider responsible for its own URLs, signatures or checksums,
  archive format, licenses/notices, and runtime environment.
- Make Developer setup, role promotion, repair, and CI use Core's existing
  Developer capability reconciliation.
- Detect compatible host Git as a prerequisite; never treat it as a
  Vapor-managed capability.

## Non-goals

- Container runtime or image management.
- Linux distro package-manager orchestration or sudo installation.
- A generic build-from-source framework or distributed build cache.
- Player setup acquiring Developer tools.
- Combining tool acquisition formats or weakening a provider's trust rules.
- Relocating Vapor roots; the separate one-home question is a later step.

## Selected approach

Use a shared managed-tool lifecycle with per-tool acquisition adapters.
`ManagedToolRequest` remains the request/host-capability model for consumers
such as Tracy, while SteamCMD and other managed providers keep their current
stable installation paths. A common staged-install facility confines staging and destinations to
Vapor User Data, serializes concurrent setup for the same provider, validates a
staged payload before activation, and applies an explicit preserve-or-replace
policy. Each provider continues to acquire its own payload and supply its own
staged and active readiness checks. Validation errors preserve their typed
source chain. This is a shared filesystem lifecycle, not a universal provider
registry or shared acquisition/compatibility engine.

The lifecycle is used by SteamCMD, Tracy profiler, Tracy csvexport, and
LLVM-MinGW. These consumers share directory staging,
per-provider serialization, staged and active readiness validation, and
replacement rollback. Their acquisition remains separate: SteamCMD safely
extracts Valve's mutable HTTPS archive, Tracy uses its verified GitHub assets
or a Linux source build, and LLVM-MinGW checks its pinned archive digest and
UCRT bundle marker. Git is not part of this lifecycle: Vapor detects
compatible system Git and leaves system-wide installation and removal to the
operator and OS package manager.

This is deliberately a shared lifecycle, not a provider registry or a
universal installer. Rustup/Cargo remains specialized because it provisions a
stateful Rustup home and toolchain through Rustup's own command protocol. Zig
remains specialized because its compiler payload and target wrapper scripts
are currently installed at separate paths; combining them transactionally
would first require an explicit bundle/path contract. Do not force either into
the directory lifecycle solely for uniformity.

## Invariants

- All provider-owned installations and staging are under `<Vapor User Data>`.
- Provider IDs and relative destinations cannot escape `tools/` or cross a
  symlink boundary.
- A failed download, validation, or activation never removes a previously
  usable provider.
- Returned activation and health-check failures restore the prior directory.
  Replacement uses two same-volume directory renames, so the active path is
  briefly absent; Vapor-managed reconcilers serialize against each other, but
  arbitrary external readers are not protected from that short gap.
  Process-crash recovery between directory renames is not implemented in this
  tranche; interrupted staging data remains under `tools/.staging` and may
  need manual recovery. No automatic staging reaper is added here.
- SteamCMD's upstream does not publish an immutable version/digest; its status
  must not claim stronger provenance than HTTPS and bounded safe extraction.
- Older signed release manifests may contain a legacy Git payload field; the
  verifier may ignore that field for compatibility, but Vapor does not install
  or consume the payload.
- Managed providers never silently substitute a host `PATH` tool for their
  declared managed capability. System Git is the explicit host-prerequisite
  exception.

## Validation

Focused tests cover unique staging, path confinement, symlink rejection,
concurrent setup, preserve-existing, verified replacement, successful rollback,
and retaining the previous payload if rollback itself is obstructed. Adapter
tests cover SteamCMD acquisition constraints, Tracy payload/license
readiness (including post-lock readiness and executable validation for
csvexport), and LLVM-MinGW verified activation. The latest Vapor SDK workspace
test compiled all targets: 182 passed, 0 failed. The stale Client snapshot
recipe identity was updated to the current glibc-2.35 Zig provider pin. The
3.5 GB test-generated Vapor output was removed after test completion. An
existing Windows candidate reached bootstrap, managed toolchain setup, and
pinned source checkout, but failed in release build at a long `%LOCALAPPDATA%`
output path; it predates provider commit `1ffafe5`, now pushed to `dev`, and
docs checkpoint `a38f38c`. The Client parent pointer is committed locally but
not pushed. No fresh-install candidate for these changes has been published.
