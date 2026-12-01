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
- Ignore ambient system copies for required Vapor-managed capabilities.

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
such as Tracy, while Git and SteamCMD keep their current stable installation
paths. A common staged-install facility confines staging and destinations to
Vapor User Data, serializes concurrent setup for the same provider, validates a
staged payload before activation, and applies an explicit preserve-or-replace
policy. Each provider continues to acquire its own payload and supply its own
staged and active readiness checks. Validation errors preserve their typed
source chain. This is a shared filesystem lifecycle, not a universal provider
registry or shared acquisition/compatibility engine.

The first consumers are managed Git and SteamCMD. They both acquire complete
directory payloads and need the same staged validation, activation, and
rollback boundary while retaining distinct signed versus mutable-upstream
trust policies. Tracy's profiler and analysis tools have separate file-level
and source-build destinations, so its existing download helper remains in use
until a shared lifecycle can cover those contracts without flattening them.
Rustup/Cargo and cross-toolchains retain their existing specialized contracts
until a concrete shared lifecycle boundary is demonstrated.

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
- Git remains unavailable for release until its existing signed payload and
  redistribution gates are satisfied.
- No provider silently substitutes a host `PATH` tool for the managed one.

## Validation

Focused tests cover unique staging, path confinement, symlink rejection,
concurrent setup, preserve-existing, verified replacement, successful rollback,
and retaining the previous payload if rollback itself is obstructed. Git and
SteamCMD keep their acquisition-specific trust and archive checks. The Vapor
SDK workspace test run compiled all workspace test targets: 170 passed, and
one unrelated Build Cache snapshot recipe test failed against a stale expected
Zig provider identity. No release or cross-machine runtime validation has run.
